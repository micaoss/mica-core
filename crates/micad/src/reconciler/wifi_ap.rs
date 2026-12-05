//! WiFi access-point reconciler: renders hostapd configuration from `wifi.ap`,
//! drives `hostapd@<interface>.service`, and renders the networkd unit that
//! gives the access point its address and its DHCP server. Three system
//! effects, in this order:
//!
//! - `/etc/hostapd/<interface>.conf` is rendered from `wifi.ap`. It carries the
//!   pre-shared key, so it is written at 0600.
//! - a networkd `.network` unit for the interface is rendered, carrying the
//!   AP-side address and `DHCPServer=yes`. An access point clients can
//!   associate with but which hands out no address is an access point nothing
//!   can reach, the provisioning UI included.
//! - `hostapd@<interface>.service` is brought to the state `wifi.ap.mode` asks
//!   for.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use micad_settings::{ApMode, ApSecurity, Settings, WifiApSettings};
use serde_json::json;

use super::Reconciler;
use super::network::{NetworkReload, Networkd, NoReload};
use super::systemd::{Systemd, UnitControl, is_active, is_enabled};
use crate::device_code;
use crate::fswrite::write_config_if_changed;
use crate::identity;
use crate::openrc::{Commands, Host};

mod pause;
mod render;
pub use pause::{ApPause, UnitPause};
use render::*;

/// Directory hostapd opens its control socket in.
///
/// The socket is how the device can answer "who is connected": hostapd speaks
/// the same request/reply protocol wpa_supplicant does, and without this line
/// it opens no socket at all and the question has no answer.
///
/// Under `/run`, so it is a runtime path on a read-only root and disappears
/// with the boot that made it.
const CONTROL_DIR: &str = "/run/hostapd";

/// Directory the `hostapd@.service` template reads its per-interface
/// configuration from.
const DEFAULT_CONFIG_DIR: &str = "/etc/hostapd";
/// Environment variable overriding the hostapd configuration directory.
const CONFIG_DIR_ENV: &str = "MICAD_HOSTAPD_DIR";
/// Directory networkd reads runtime unit files from.
///
/// Deliberately the same directory and the same override the network and
/// station reconcilers use: all three render into networkd's runtime drop-in
/// directory, and a test that redirects one must redirect the others with it.
const DEFAULT_NETWORK_DIR: &str = "/run/systemd/network";
/// Environment variable overriding the networkd unit directory.
const NETWORK_DIR_ENV: &str = "MICAD_NETWORK_DIR";
/// Environment variable naming the settings file, whose directory is the
/// STATE-backed directory the per-device AP key lives under.
const SETTINGS_PATH_ENV: &str = "MICAD_SETTINGS_PATH";
/// Mode of the rendered configuration: owner-only, because it carries the
/// pre-shared key.
const CONFIG_MODE: u32 = 0o600;
/// Prefix of the networkd units this reconciler owns.
///
/// Two independent properties, both required.
const NETWORKD_PREFIX: &str = "90-wifi-ap-";
/// Header of the rendered configuration.
const CONFIG_HEADER: &str = "# Managed by micad from wifi.ap. Do not edit.\n";
/// Longest SSID IEEE 802.11 allows, in bytes.
const MAX_SSID_BYTES: usize = 32;
/// Prefix of a derived SSID, matching the derived hostname's family so a
/// device's access point is recognisably the same device.
const SSID_PREFIX: &str = "mica-";
/// Characters of the device identifier a derived SSID carries; the same count
/// the derived hostname uses.
const SSID_ID_CHARS: usize = 8;
/// How long hostapd is given to choose a channel itself. A 2.4 GHz survey is
/// a few sweeps of a few hundred milliseconds per channel.
const ACS_WAIT: Duration = Duration::from_secs(30);
/// How often hostapd is asked whether it has.
const ACS_POLL: Duration = Duration::from_millis(500);
/// Highest 2.4 GHz channel number; `wifi.ap.channel` is documented as 2.4 GHz.
const MAX_CHANNEL: u8 = 14;
/// Shortest prefix length that still leaves a usable subnet.
const MIN_PREFIX_LEN: u32 = 1;
/// Longest prefix length that can still hold a host and a one-address pool.
const MAX_PREFIX_LEN: u32 = 30;

/// What the reconciler did to the access-point role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccessPoint {
    /// Something changed: the configuration, the networkd unit, or the unit's
    /// runtime state.
    Applied,
    /// The access point was already exactly as configured; nothing was written
    /// and no unit call was made.
    Unchanged,
    /// `wifi.ap.mode` is `off`, so hostapd is stopped and disabled.
    Stopped,
    /// The access point and the station role were both asked for on the same
    /// interface, which one radio cannot do.
    Conflict,
}

impl AccessPoint {
    /// Live-state spelling of this outcome.
    fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Unchanged => "unchanged",
            Self::Stopped => "stopped",
            Self::Conflict => "conflict",
        }
    }
}

/// Live-state spelling of an [`ApMode`].
fn mode_str(mode: ApMode) -> &'static str {
    match mode {
        ApMode::Off => "off",
        ApMode::Provisioning => "provisioning",
        ApMode::Always => "always",
    }
}

/// Reconciler for the `wifi.ap` settings subtree.
pub struct WifiApReconciler<C: UnitControl, R: NetworkReload> {
    /// On an OpenRC root, where the access-point service reads its
    /// parameters and addresses the link and serves DHCP itself; `None` under
    /// networkd.
    openrc_env: Option<PathBuf>,
    config_dir: PathBuf,
    network_dir: PathBuf,
    state_dir: PathBuf,
    control: C,
    reloader: R,
    /// Whether hostapd can select a channel itself, for channel 0.
    acs: bool,
    /// The root the device code is read under, for the default SSID; `None`
    /// reads none.
    device_root: Option<PathBuf>,
    /// Where hostapd is asked whether its channel selection finished; `None`
    /// does not ask.
    acs_watch: Option<AcsWatch>,
    /// The root and the commands the radio is asked through whether it runs
    /// SAE as an access point; `None` cannot ask, so `wpa2-wpa3` runs as WPA2.
    radio: Option<(PathBuf, Arc<dyn Commands>)>,
    /// Why channel selection failed, once it has. Until micad restarts --
    /// normally the next boot -- channel 0 is then the country's first
    /// channel rather than another survey that fails the same way.
    acs_failed: Mutex<Option<String>>,
}

/// hostapd's control-socket directory, and how long and how often it is
/// asked whether channel selection finished.
struct AcsWatch {
    control_dir: PathBuf,
    wait: Duration,
    poll: Duration,
}

/// Where the access point's key comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PskSource {
    /// `wifi.ap.psk`, the user's key.
    Settings,
    /// The per-device key generated on STATE at first boot, used only while
    /// the device is unclaimed.
    Generated,
}

impl PskSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Generated => "generated",
        }
    }
}

/// Why an access point the settings turn on is not running: the device is
/// claimed and its user set no key, and the generated key is only for an
/// unclaimed device (`docs/factory-ap-key.md`).
pub const KEY_REQUIRED: &str = "key_required";

impl<C: UnitControl, R: NetworkReload> WifiApReconciler<C, R> {
    /// Create an access-point reconciler writing hostapd configuration into
    /// `config_dir`, networkd units into `network_dir`, reading the per-device
    /// AP key from under `state_dir`, driving the hostapd unit through
    /// `control` and reloading networkd through `reloader`.
    pub fn new(
        config_dir: PathBuf,
        network_dir: PathBuf,
        state_dir: PathBuf,
        control: C,
        reloader: R,
    ) -> Self {
        Self {
            openrc_env: None,
            config_dir,
            network_dir,
            state_dir,
            control,
            reloader,
            acs: false,
            device_root: None,
            acs_watch: None,
            radio: None,
            acs_failed: Mutex::new(None),
        }
    }

    /// Ask the radio under `root`, through `commands`, whether it runs SAE as
    /// an access point.
    #[must_use]
    pub fn with_radio(mut self, root: PathBuf, commands: Arc<dyn Commands>) -> Self {
        self.radio = Some((root, commands));
        self
    }

    /// Whether hostapd can select a channel itself.
    #[must_use]
    pub fn with_acs(mut self, acs: bool) -> Self {
        self.acs = acs;
        self
    }

    /// Read the device code under `root`, for the default SSID.
    #[must_use]
    pub fn with_device_root(mut self, root: PathBuf) -> Self {
        self.device_root = Some(root);
        self
    }

    /// Ask hostapd on its control socket under `control_dir`, every `poll`
    /// for up to `wait`, whether channel selection finished.
    #[must_use]
    pub fn with_acs_watch(mut self, control_dir: PathBuf, wait: Duration, poll: Duration) -> Self {
        self.acs_watch = Some(AcsWatch {
            control_dir,
            wait,
            poll,
        });
        self
    }
}

/// The access-point service of an OpenRC root, mica-wifi-ap's (Base): one
/// service told its interface by its environment file.
pub(super) const OPENRC_UNIT: &str = "mica-wifi-ap.service";
/// What micad tells that service: `interface=`, `config=`, `address=` and
/// `udhcpd=`.
/// On DATA, so the service starts at boot as last configured.
const OPENRC_ENV: &str = "/var/lib/mica/wifi/ap.env";
/// busybox udhcpd's configuration, on DATA beside it, and the pidfile it names.
const OPENRC_UDHCPD: &str = "/var/lib/mica/wifi/ap-udhcpd.conf";
const OPENRC_UDHCPD_PID: &str = "/run/mica-wifi-ap.udhcpd.pid";
/// The configuration on STATE, writable on an OpenRC root, where no mount
/// binds `/etc/hostapd`.
const OPENRC_CONFIG_DIR: &str = "/var/lib/mica/hostapd";

impl<C: UnitControl> WifiApReconciler<C, NoReload> {
    /// The access point on an OpenRC root: the configuration under
    /// `config_dir`, the service's environment at `env` and udhcpd's
    /// configuration at `udhcpd`, the key read from under `state_dir`.
    pub fn openrc_at(
        config_dir: PathBuf,
        env: PathBuf,
        udhcpd: PathBuf,
        state_dir: PathBuf,
        control: C,
    ) -> Self {
        Self {
            openrc_env: Some(env),
            ..Self::new(config_dir, udhcpd, state_dir, control, NoReload)
        }
    }

    /// Production access point on an OpenRC root.
    pub fn openrc(control: C) -> Self {
        Self::openrc_at(
            PathBuf::from(OPENRC_CONFIG_DIR),
            PathBuf::from(OPENRC_ENV),
            PathBuf::from(OPENRC_UDHCPD),
            production_state_dir(),
            control,
        )
        .with_acs(production_acs())
        .with_device_root(PathBuf::from("/"))
        .with_acs_watch(PathBuf::from(CONTROL_DIR), ACS_WAIT, ACS_POLL)
        .with_radio(PathBuf::from("/"), Arc::new(Host))
    }
}

/// Whether this root's hostapd can select a channel itself.
fn production_acs() -> bool {
    crate::network_state::hostapd_has_acs(
        &Path::new("/").join(crate::network_state::HOSTAPD_BINARY),
    )
}

/// The directory of the settings file, where the per-device AP key lives.
fn production_state_dir() -> PathBuf {
    std::env::var(SETTINGS_PATH_ENV)
        .ok()
        .and_then(|path| {
            Path::new(&path)
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(Path::to_path_buf)
        })
        .unwrap_or_else(|| PathBuf::from(identity::DEFAULT_STATE_DIR))
}

impl WifiApReconciler<super::enabled::Saved<Systemd>, Networkd> {
    /// Production reconciler: paths from [`CONFIG_DIR_ENV`],
    /// [`NETWORK_DIR_ENV`] and the directory of [`SETTINGS_PATH_ENV`] if set,
    /// else the system locations.
    pub fn production() -> Self {
        let config_dir = std::env::var(CONFIG_DIR_ENV)
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(DEFAULT_CONFIG_DIR));
        let network_dir = std::env::var(NETWORK_DIR_ENV)
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(DEFAULT_NETWORK_DIR));
        Self::new(
            config_dir,
            network_dir,
            production_state_dir(),
            super::enabled::Saved::new(Systemd::new()),
            Networkd,
        )
        .with_acs(production_acs())
        .with_device_root(PathBuf::from("/"))
        .with_acs_watch(PathBuf::from(CONTROL_DIR), ACS_WAIT, ACS_POLL)
        .with_radio(PathBuf::from("/"), Arc::new(Host))
    }
}

/// Name of the configuration file `hostapd@<interface>.service` reads.
fn config_file_name(interface: &str) -> String {
    format!("{interface}.conf")
}

/// Name of the hostapd unit instance for `interface`.
pub(super) fn unit_name(interface: &str) -> String {
    format!("hostapd@{interface}.service")
}

/// Name of the networkd unit this reconciler renders for `interface`.
fn networkd_file_name(interface: &str) -> String {
    format!("{NETWORKD_PREFIX}{interface}.network")
}

/// Whether `file_name` is a networkd unit owned by this reconciler.
fn is_wifi_ap_managed(file_name: &str) -> bool {
    file_name.starts_with(NETWORKD_PREFIX) && file_name.ends_with(".network")
}

/// Wait for hostapd on `interface` to finish choosing a channel: `Ok` once
/// it reports `state=ENABLED`, otherwise why not -- it gave up
/// (`state=DISABLED`), or the wait ran out, which also covers a hostapd that
/// exits on the failure and is restarted into the same survey.
async fn await_acs(watch: &AcsWatch, interface: &str) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + watch.wait;
    let mut last = "no answer on its control socket".to_string();
    loop {
        let dir = watch.control_dir.clone();
        let name = interface.to_string();
        let status = tokio::task::spawn_blocking(move || {
            crate::network_state::wpa_query(
                &dir,
                &name,
                "STATUS",
                crate::network_state::WPA_TIMEOUT,
            )
        })
        .await;
        if let Ok(Ok(text)) = status {
            let state = text
                .lines()
                .find_map(|line| line.strip_prefix("state="))
                .unwrap_or_default();
            match state {
                "ENABLED" => return Ok(()),
                "DISABLED" => {
                    return Err("hostapd gave up choosing a channel (state DISABLED)".to_string());
                }
                _ => last = format!("state {state}"),
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "hostapd did not choose a channel within {} s ({last})",
                watch.wait.as_secs()
            ));
        }
        tokio::time::sleep(watch.poll).await;
    }
}

impl<C: UnitControl, R: NetworkReload> WifiApReconciler<C, R> {
    /// Why channel selection failed on this run of micad, if it has.
    fn acs_failure(&self) -> Option<String> {
        match self.acs_failed.lock() {
            Ok(failed) => failed.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn record_acs_failure(&self, detail: &str) {
        match self.acs_failed.lock() {
            Ok(mut failed) => *failed = Some(detail.to_string()),
            Err(poisoned) => *poisoned.into_inner() = Some(detail.to_string()),
        }
    }

    /// This device's code, if its board declares a source that has a value.
    /// A board that declares none is not worth a warning; one whose source
    /// has no value is.
    fn device_code(&self) -> Option<String> {
        let root = self.device_root.as_deref()?;
        if !root.join(device_code::CONFIG_PATH).exists() {
            return None;
        }
        match device_code::device_code(root) {
            Ok(code) => Some(code.code),
            Err(reason) => {
                tracing::warn!(%reason, "this device has no device code");
                None
            }
        }
    }

    /// The SSID this device advertises, if one can be known.
    ///
    /// `wifi.ap.ssid` when the operator set one, otherwise derived from the
    /// device code, or without one from `provisioning.deviceId`. `None` only
    /// on a device that has none of them — an unprovisioned tree — which is a
    /// hard error when the access point is actually meant to run and merely
    /// unknown when it is not.
    fn resolve_ssid(&self, settings: &Settings, code: Option<&str>) -> Option<String> {
        settings.wifi.ap.ssid.clone().or_else(|| {
            code.map(device_code::ssid_of)
                .or_else(|| settings.provisioning.device_id.as_deref().map(derived_ssid))
        })
    }

    /// The pre-shared key the access point should use, and where it came
    /// from; `None` on a claimed device whose user set no key, which keeps the
    /// access point off.
    ///
    /// `wifi.ap.psk` when the user set one. Otherwise, only while the device
    /// is unclaimed, the per-device key generated on STATE at first boot. There
    /// is deliberately no constant fallback: the signed rootfs is
    /// byte-identical on every device, so a baked default would be one WiFi key
    /// for the entire fleet.
    fn resolve_psk(&self, settings: &Settings) -> Result<Option<(String, PskSource)>> {
        if let Some(psk) = &settings.wifi.ap.psk {
            return Ok(Some((psk.clone(), PskSource::Settings)));
        }
        if settings.access.web_admin.is_some() {
            return Ok(None);
        }
        identity::read_ap_psk(&self.state_dir)
            .context("read the per-device access-point key")?
            .map(|psk| Some((psk, PskSource::Generated)))
            .ok_or_else(|| {
                anyhow!(
                    "wifi.ap.psk is unset and this device has no access-point key on STATE; \
                     a fleet-wide default is not an option"
                )
            })
    }

    /// The security the access point runs, and why it is not the one asked
    /// for. `wpa2-wpa3` needs SAE in access-point mode and a passphrase:
    /// without either it runs as `wpa2-psk`, which every WPA2 client joins.
    async fn effective_security(
        &self,
        ap: &WifiApSettings,
        psk: Option<&str>,
    ) -> (ApSecurity, Option<&'static str>) {
        if ap.security != ApSecurity::Wpa2Wpa3 {
            return (ap.security, None);
        }
        if psk.is_some_and(is_raw_pmk) {
            return (ApSecurity::Wpa2Psk, Some("raw_pmk"));
        }
        let info = match &self.radio {
            Some((root, commands)) => {
                crate::network_state::phy_info(root, commands.as_ref(), &ap.interface).await
            }
            None => None,
        };
        match info {
            Some(info) if crate::network_state::ap_security(&info).contains(&"wpa2-wpa3") => {
                (ApSecurity::Wpa2Wpa3, None)
            }
            Some(_) => (ApSecurity::Wpa2Psk, Some("no_sae")),
            None => (ApSecurity::Wpa2Psk, Some("sae_unknown")),
        }
    }

    /// Write the service's environment and udhcpd's configuration; report
    /// whether either changed.
    fn apply_openrc(
        &self,
        env: &Path,
        ap: &WifiApSettings,
        dns: &[String],
        config: &Path,
    ) -> Result<bool> {
        let udhcpd = &self.network_dir;
        let mut changed = write_config_if_changed(
            udhcpd,
            &render_udhcpd(
                &ap.interface,
                &ap.address,
                ap.pool,
                ap.lease_seconds,
                dns,
                OPENRC_UDHCPD_PID,
            )?,
            0o644,
        )?;
        let (host, prefix) = parse_cidr(&ap.address)?;
        changed |= write_config_if_changed(
            env,
            &format!(
                "# Managed by micad from wifi.ap. Do not edit.\n\
                 interface={}\nconfig={}\naddress={host}/{prefix}\nudhcpd={}\n",
                ap.interface,
                config.display(),
                udhcpd.display()
            ),
            0o644,
        )?;
        Ok(changed)
    }

    /// Render the networkd unit for `interface` when the access point is meant
    /// to be up, remove every unit of this reconciler's that is not the wanted
    /// one, and report the wanted name plus whether anything changed.
    fn apply_networkd(
        &self,
        ap: &WifiApSettings,
        dns: &[String],
        up: bool,
    ) -> Result<(Option<String>, bool)> {
        let interface = ap.interface.as_str();
        std::fs::create_dir_all(&self.network_dir)
            .with_context(|| format!("create {}", self.network_dir.display()))?;

        let wanted = up.then(|| networkd_file_name(interface));
        let mut changed = false;
        if let Some(name) = &wanted {
            let path = self.network_dir.join(name);
            let rendered = render_networkd(interface, &ap.address, ap.pool, ap.lease_seconds, dns)?;
            if std::fs::read_to_string(&path).ok() != Some(rendered.clone()) {
                std::fs::write(&path, &rendered)
                    .with_context(|| format!("render {}", path.display()))?;
                changed = true;
            }
        }
        for entry in std::fs::read_dir(&self.network_dir)
            .with_context(|| format!("read {}", self.network_dir.display()))?
        {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            if is_wifi_ap_managed(file_name) && Some(file_name) != wanted.as_deref() {
                std::fs::remove_file(entry.path())
                    .with_context(|| format!("remove {}", entry.path().display()))?;
                changed = true;
            }
        }
        Ok((wanted, changed))
    }

    /// Bring the hostapd unit to the state the settings ask for, and report
    /// whether any call was needed.
    async fn apply_unit(&self, unit: &str, up: bool, config_changed: bool) -> Result<bool> {
        let mut changed = false;
        if up {
            if !is_enabled(&self.control.unit_file_state(unit).await?) {
                self.control.enable(unit).await?;
                changed = true;
            }
            if is_active(&self.control.active_state(unit).await?) {
                if config_changed {
                    self.control.restart(unit).await?;
                    changed = true;
                }
            } else {
                self.control.start(unit).await?;
                changed = true;
            }
        } else {
            if is_active(&self.control.active_state(unit).await?) {
                self.control.stop(unit).await?;
                changed = true;
            }
            if is_enabled(&self.control.unit_file_state(unit).await?) {
                self.control.disable(unit).await?;
                changed = true;
            }
        }
        Ok(changed)
    }
}

#[async_trait::async_trait]
impl<C: UnitControl, R: NetworkReload> Reconciler for WifiApReconciler<C, R> {
    fn name(&self) -> &'static str {
        "wifiAp"
    }

    fn subtree(&self) -> &'static str {
        // The whole `wifi` tree, not just `wifi.ap`: the conflict check below
        // reads `wifi.client`, so a write there must re-run this reconciler
        // too. Declaring only the narrower subtree left the cross-subtree
        // dependency invisible to the bus's overlap test — enabling the
        // station reported no conflict until the next full `apply_all`, and
        // disabling it left an access point parked in `conflict` until
        // something happened to touch `wifi.ap`. The station reconciler keeps
        // its narrow subtree: it reads nothing outside `wifi.client`.
        "wifi"
    }

    fn reads(&self) -> &'static [&'static str] {
        // The clients are handed the global DNS servers while they are on, and
        // the claim decides whether the generated key may still be used.
        &["dns", "access"]
    }

    async fn apply(&self, settings: &Settings) -> Result<serde_json::Value> {
        let ap = &settings.wifi.ap;
        validate_interface(&ap.interface)?;
        let unit = match self.openrc_env {
            Some(_) => OPENRC_UNIT.to_string(),
            None => unit_name(&ap.interface),
        };
        let config_path = self.config_dir.join(config_file_name(&ap.interface));
        let code = self.device_code();
        let ssid = self.resolve_ssid(settings, code.as_deref());
        let up = ap.mode != ApMode::Off;

        // One radio cannot be a station and an access point at once. Reported,
        // never fought over: see `AccessPoint::Conflict`. This returns before
        // any I/O and before any bus call, so a conflicting tree leaves the
        // radio exactly as the station reconciler set it.
        if up && settings.wifi.client.enabled && settings.wifi.client.interface == ap.interface {
            return Ok(json!({
                "mode": mode_str(ap.mode),
                "interface": ap.interface,
                "accessPoint": AccessPoint::Conflict.as_str(),
                "ssid": ssid,
                "unit": unit,
                "conflict": format!(
                    "wifi.client is enabled on {}, so the access point cannot use it: \
                     one radio cannot be a station and an access point at once",
                    ap.interface
                ),
            }));
        }

        // A claimed device runs its access point only on its user's key: the
        // generated one is for first contact. Without one the access point is
        // stopped, as `off` stops it, and the state says why.
        let key = if up && ap.security != ApSecurity::Open {
            self.resolve_psk(settings)?
        } else {
            None
        };
        let held = up && ap.security != ApSecurity::Open && key.is_none();
        let up = up && !held;

        // The configuration is rendered only while the access point is meant to
        // run. Unlike the station's, it cannot be rendered "for later": its key
        // comes from STATE, and a device that has not been provisioned yet has
        // none — rendering unconditionally would make the default tree
        // (`mode: off`) fail on every reconcile.
        let mut config_changed = false;
        let mut psk_source = None;
        let mut rendered_with = None;
        let mut security = (ap.security, None);
        let acs = self.acs && self.acs_failure().is_none();
        if up {
            let ssid = ssid.as_deref().ok_or_else(|| {
                anyhow!("wifi.ap.ssid is unset and this device has no identity to derive one from")
            })?;
            let psk = key.map(|(psk, source)| {
                psk_source = Some(source.as_str());
                psk
            });
            security = self.effective_security(ap, psk.as_deref()).await;
            let ap = WifiApSettings {
                channel: resolve_channel(ap, acs),
                security: security.0,
                ..ap.clone()
            };
            let rendered = render_config(&ap, ssid, psk.as_deref())?;
            config_changed = write_config_if_changed(&config_path, &rendered, CONFIG_MODE)?;
            rendered_with = Some((ssid.to_string(), psk));
        }

        // Global DNS stops the uplinks learning servers, so the clients are
        // handed the global ones; otherwise each init's own choice stands.
        let dns: &[String] = if settings.dns.global.enabled {
            &settings.dns.global.servers
        } else {
            &[]
        };
        let (networkd_unit, networkd_changed) = match &self.openrc_env {
            Some(env) if up => {
                config_changed |= self.apply_openrc(env, ap, dns, &config_path)?;
                (None, false)
            }
            Some(_) => (None, false),
            None => self.apply_networkd(ap, dns, up)?,
        };
        if networkd_changed {
            self.reloader.reload().await?;
        }
        let unit_changed = self.apply_unit(&unit, up, config_changed).await?;

        // hostapd choosing the channel can fail where the driver reports no
        // survey data, and it then exits rather than fall back. An access
        // point on channel 0 must not stay down for that: it is restarted on
        // the country's first channel, and the failure is recorded.
        if let (Some(watch), Some((ssid, psk))) = (&self.acs_watch, &rendered_with)
            && acs
            && ap.channel == 0
            && (config_changed || unit_changed)
            && let Err(detail) = await_acs(watch, &ap.interface).await
        {
            tracing::warn!(%detail, "automatic channel selection failed; using the country's first channel");
            self.record_acs_failure(&detail);
            let fallback = WifiApSettings {
                channel: resolve_channel(ap, false),
                security: security.0,
                ..ap.clone()
            };
            write_config_if_changed(
                &config_path,
                &render_config(&fallback, ssid, psk.as_deref())?,
                CONFIG_MODE,
            )?;
            self.control.restart(&unit).await?;
        }
        let acs_fallback = (up && ap.channel == 0)
            .then(|| self.acs_failure())
            .flatten()
            .map(|detail| json!({"channel": resolve_channel(ap, false), "detail": detail}));

        let access_point = if !up {
            AccessPoint::Stopped
        } else if config_changed || networkd_changed || unit_changed {
            AccessPoint::Applied
        } else {
            AccessPoint::Unchanged
        };

        let ssid_source = if ap.ssid.is_some() {
            "settings"
        } else {
            "derived"
        };

        // Every value below is public: an SSID is broadcast over the air, and
        // `secured` reports only whether a key exists, `pskSource` only where it
        // came from. The key itself never
        // leaves the 0600 configuration file — this tree is served over D-Bus.
        Ok(json!({
            "mode": mode_str(ap.mode),
            "interface": ap.interface,
            "accessPoint": access_point.as_str(),
            "reason": held.then_some(KEY_REQUIRED),
            "ssid": ssid,
            "ssidSource": ssid_source,
            "pskSource": psk_source,
            "channel": ap.channel,
            "acsFallback": acs_fallback,
            "countryCode": ap.country_code,
            "address": ap.address,
            "secured": ap.security != ApSecurity::Open,
            "security": security.0,
            "securityReason": security.1,
            "config": config_path.display().to_string(),
            "networkdUnit": networkd_unit,
            "unit": unit,
            "activeState": self.control.active_state(&unit).await?,
            "unitFileState": self.control.unit_file_state(&unit).await?,
        }))
    }
}

#[cfg(test)]
mod tests;
