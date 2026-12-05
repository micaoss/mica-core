//! micad — management-plane daemon.
//!
//! Owns the settings tree (persisted via `micad-settings`) and a live-state
//! tree, exposed on D-Bus as `com.mica.micad` / `/com/mica/micad` /
//! `com.mica.micad1`. Configuration comes from the environment:
//!
//! `--version` (or `-V`) is answered before any of the above is read: it prints
//! `micad <package version>` and exits 0 without provisioning,
//! connecting to a bus or writing a file (see [`main`]).
//!
//! The daemon claims its bus name before it reads or writes anything, without
//! queueing and without allowing replacement: a second micad finds the name
//! owned, says `micad is already running` and exits 1 having touched nothing.
//! It serves its interface and reports ready (systemd's `READY=1`) only after
//! its startup reconcile.

#![forbid(unsafe_code)]

mod admin_password;
mod apply_queue;
pub mod ble_provisioning;
mod bluetooth;
pub mod board;
mod board_defaults;
mod bus;
pub mod cli;
mod compose;
mod containerd;
mod containers;
pub mod ctr_cli;
mod deployment;
pub mod device_code;
mod diagnostics;
mod docker;
mod drivers;
mod factory_reset;
pub mod factory_reset_cli;
mod fswrite;
mod identity;
mod logs;
pub mod mdns_cli;
mod media;
mod netlink;
mod network_state;
mod openrc;
mod power;
mod provisioning;
mod provisioning_doc;
mod ready;
mod reconciler;
mod recovery;
mod reset;
mod rollback_outcome;
mod scan;
pub mod ssdp_cli;
mod storage_status;
mod system_info;
mod telemetry;
mod time_status;
mod transient;
pub mod unit_cli;
mod update_auto;
pub mod update_cli;
mod update_codes;
mod update_lifecycle;
mod update_policy;
mod uplink;
mod user_units;
pub mod web_cli;
mod wgkeys;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use mica_apid::{version_line, wants_version};
use micad_settings::Store;
use serde_json::Value;
use tokio::signal::unix::{SignalKind, signal};

/// The daemon entry point: the `micad` binary runs it as `micad daemon`.
pub fn main() -> anyhow::Result<()> {
    // `--version` is answered and returned from here, above every line that
    // makes this process a daemon -- before the tokio runtime, the subscriber,
    // any environment read and the settings store. The position is the
    // requirement: first-boot provisioning writes /var/lib/mica/settings.toml
    // and /var/lib/mica/secrets/ before the daemon reaches the bus, so a handler
    // below it would answer a question and MUTATE the machine that asked.
    if wants_version(std::env::args().skip(1)) {
        println!("{}", version_line("micad"));
        return Ok(());
    }
    serve()
}

#[tokio::main]
async fn serve() -> anyhow::Result<()> {
    // INFO by default, not ERROR.
    //
    // `tracing_subscriber::fmt::init` falls back to ERROR when RUST_LOG is
    // unset, which on a device means micad records what FAILED and never what
    // it did. RUST_LOG still wins, so a debug session is one variable away.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let settings_path = std::env::var("MICAD_SETTINGS_PATH")
        .unwrap_or_else(|_| micad_settings::DEFAULT_PATH.to_string());
    // The `/mica/config/` namespace. Relocatable for the same reason the
    // settings path is — the bus tests run a real daemon against a temporary
    // tree — and by a variable of its own rather than derived from
    // `MICA_DATA_ROOT`, because what micad reads is the `/mica` BIND and what
    // `mica-data-layout` and `reset.rs` write is the pool underneath it.
    let config_dir = std::env::var("MICAD_CONFIG_DIR")
        .unwrap_or_else(|_| micad_settings::DEFAULT_CONFIG_DIR.to_string());
    let bus_kind = std::env::var("MICAD_BUS").unwrap_or_else(|_| "system".to_string());
    let dry_run = std::env::var("MICAD_DRY_RUN").is_ok_and(|value| value == "1");
    // FIRST, before the settings are read and before anything is written: a
    // second micad must find the name owned and stop here, not reset, seed or
    // reconcile under the running one.
    let connection = claim_bus_name(&bus_kind).await?;

    let store = Store::new(&settings_path, &config_dir);
    // **Fail closed on the medium**. System configuration
    // lives on DATA, so a DATA pool that does not mount is a device with
    // no configuration — and a device that cannot read its configuration must
    // not render a different one. Without this it would come up on schema
    // defaults, DHCP on every interface and sshd off, and look fine to
    // everything except the operator who configured a static address.
    // `RequiresMountsFor=/mica` on the unit is the first half; this is the half
    // that names the mount in the journal, and the error carries that name.
    // The recovery route is the serial console and the reset tiers, not a
    // silently degraded network.
    let micad_settings::LoadedStore {
        mut settings,
        refusals,
    } = store
        .load_with_refusals()
        .with_context(|| format!("load settings from {settings_path} and {config_dir}"))?;
    // Loud, and at ERROR: a poured document that did not load is a device
    // running with a capability deliberately switched off, and the operator
    // who poured it has no other way to find out which file it was. The
    // message names the file, which is what the pour gate requires of it.
    for refusal in &refusals {
        // `detail` is the parser's own sentence and it is logged HERE and
        // nowhere else, with the values it quoted replaced: a poured
        // document's site key could be one, and a log may leave the device,
        // while `configuration.refused` is served over the API.
        tracing::error!(
            document = refusal.document,
            subtrees = ?refusal.subtrees,
            detail = refusal.detail,
            "{}",
            refusal.message
        );
    }
    // **Narrowed here and once**, before anything on the boot path can save.
    // `provisioning::ensure_provisioned` writes the store on the very boot that
    // finds a pour — it mints the device identity — and `save` writes every
    // document out of an addressed tree in which a refused subtree sits at its
    // schema default. Without this the first boot after a bad pour would
    // overwrite the integrator's file with the default nobody chose, and the
    // second boot would come up clean on it (`Store::preserving`).
    let store = store.preserving(
        &refusals
            .iter()
            .map(|refusal| refusal.document.as_str())
            .collect::<Vec<_>>(),
    );
    // Before the reconcilers exist, so the very first reconcile already sees a
    // seeded tree rather than the built-in defaults. Skipped under dry-run,
    // which must not write to STATE at all.
    if dry_run {
        tracing::info!("dry run: first-boot provisioning skipped");
    } else {
        let state_dir = state_dir_for(&settings_path);
        // BEFORE both of the steps below, and before every reconciler: a
        // staged reset is what the operator asked this boot to do, so the rest
        // of the boot has to see the device the reset produced rather than
        // reconcile settings that are about to be taken away. Tier 1
        // hands the seeded values back to `ensure_provisioned` below by putting
        // `provisioning.state` to `Pending`, which is why this call comes
        // first and not merely early.
        match recovery::apply_boot_intent(&store, &mut settings, &recovery::Paths::from_env()) {
            Ok(outcome) => tracing::info!(?outcome, "boot recovery intent checked"),
            Err(err) => tracing::error!(
                error = %err,
                "a board-declared recovery action mapped and could not be carried out; \
                 the device boots normally and nothing is asserted"
            ),
        }
        match reset::apply_pending(&store, &mut settings, &reset::Roots::from_env()) {
            Ok(outcome) => {
                tracing::info!(?outcome, "staged reset checked");
                if outcome == reset::Outcome::Applied(micad_settings::ResetTier::ApplicationData) {
                    reset::rebuild_accounts();
                }
            }
            Err(error) => {
                // Keep application writers stopped until the staged scope is
                // complete; shared DATA failure needs recovery, not a new root.
                std::fs::write(
                    "/run/mica/shared-data-failure",
                    format!("staged reset failed: {error:#}"),
                )?;
                return Err(error).context("staged reset failed; DATA recovery required");
            }
        }
        // BEFORE seeding, and that order is the point: a factory-injected
        // `provisioning.deviceId` has to be in the tree when `ensure_identity`
        // decides whether to mint one, and when the hostname is derived from
        // it. Applied the other way round the device would mint an identity,
        // name itself after it, and only then be handed the identity the
        // factory recorded.
        match provisioning_doc::import(
            &store,
            &mut settings,
            &provisioning_doc::staging_root_from_env(),
        ) {
            Ok(outcome) => tracing::info!(?outcome, "provisioning document checked"),
            Err(err) => tracing::error!(
                error = %err,
                "the provisioning document import could not be recorded; the device is \
                 unchanged and the next boot retries"
            ),
        }
        // Hard failure on purpose: an unwritable STATE means no device identity
        // and no device credential, so there is no usable device to serve. A
        // loud exit is better than a daemon that quietly serves an
        // unprovisioned tree the operator cannot log in to.
        let outcome = provisioning::ensure_provisioned(
            &store,
            &state_dir,
            &mut settings,
            &product_features(std::path::Path::new(micad_settings::PRODUCT_FILE)),
            micad_settings::product_ssh(
                &std::fs::read_to_string(micad_settings::PRODUCT_FILE).unwrap_or_default(),
            ),
        )
        .context("first-boot provisioning")?;
        tracing::info!(?outcome, state_dir = %state_dir.display(), "provisioning checked");
        // After provisioning, so a provisioning document's entry is the tree's
        // and the board's default never overrides it.
        if let Err(err) = board_defaults::seed(
            &store,
            &state_dir,
            &mut settings,
            &board_defaults::defaults_dir(),
        ) {
            tracing::error!(error = %err, "board defaults could not be added; the next boot retries");
        }
    }

    // What the product carries decides what runs. A dry-run daemon and a host
    // with no product file serve everything.
    let features = if dry_run {
        micad_settings::Features::all()
    } else {
        product_features(std::path::Path::new(micad_settings::PRODUCT_FILE))
    };
    tracing::info!(features = ?features.words(), "product features");
    // The init the product runs decides every backend, once. An init this
    // build does not drive is a product it cannot manage: refused, not
    // guessed at.
    let init = if dry_run {
        micad_settings::Init::Systemd
    } else {
        micad_settings::Init::load(std::path::Path::new(micad_settings::PRODUCT_FILE))
            .context("read the product's init")?
    };
    tracing::info!(init = init.as_str(), "product init");
    let openrc = init == micad_settings::Init::Openrc;
    // The container engine, on the same rule: one this build does not drive
    // is refused.
    let container_engine = if dry_run {
        micad_settings::ContainerEngine::Podman
    } else {
        micad_settings::ContainerEngine::load(std::path::Path::new(micad_settings::PRODUCT_FILE))
            .context("read the product's container engine")?
    };
    tracing::info!(
        container_engine = container_engine.as_str(),
        "product container engine"
    );
    let units = (!dry_run).then(|| Arc::new(user_units::UserUnits::production(init)));
    let reconcilers = if dry_run {
        Vec::new()
    } else {
        reconciler::for_features(&features, init, container_engine)
    };
    // Under dry-run the production control is never constructed, so a daemon
    // started by a test cannot reach systemd's manager at all.
    let power: Box<dyn power::PowerControl> = if dry_run {
        Box::new(power::DryRunPower)
    } else if openrc {
        Box::new(openrc::OpenrcPower::production())
    } else {
        Box::new(power::Systemd::new())
    };
    // The service registry exists only when a scan does, so that a daemon
    // running no scan answers `ForgetService` with "there is no registry"
    // rather than with an empty one it would never fill.
    let scan_enabled = service_scan_enabled(dry_run, std::env::var("MICAD_SCAN").ok().as_deref());
    let registry = scan_enabled.then(|| Arc::new(scan::Registry::new()));
    tracing::info!(
        settings_path,
        config_dir,
        dry_run,
        reconcilers = reconcilers.len(),
        service_scan = scan_enabled,
        "micad starting"
    );

    let mut state = serde_json::Map::new();
    if dry_run {
        state.insert("dry_run".to_string(), Value::Bool(true));
    }
    // Layer 1, read here and only here: the manifest is inside
    // the read-only dm-verity root, so its value cannot change while this
    // process runs and a re-read per decision would answer the same thing.
    // Read under dry-run too -- it is a read of one file in /usr/share and
    // touches nothing -- so a test daemon reports the same shape a device
    // does, with the error saying the host has no baked manifest.
    let meta_path = std::env::var("MICAD_META_MANIFEST_PATH").map_or_else(
        |_| PathBuf::from(micad_settings::configuration::DEFAULT_MANIFEST_PATH),
        PathBuf::from,
    );
    let meta = micad_settings::configuration::load_manifest(&meta_path);
    if let Some(error) = &meta.error {
        // Not fatal: the reader always answers with a document, and every
        // action the missing values gate refuses on its own terms. A build
        // refuses a manifest this reader would reject, so reaching this on a
        // device means the image is not the one the build produced.
        tracing::warn!(error, "baked update configuration unavailable");
    }
    state.insert("meta".to_string(), meta.to_json());

    let mut pairing_agent: Option<Arc<bluetooth::Agent>> = None;
    let mut ble_provisioning: Option<Arc<ble_provisioning::Provisioning>> = None;

    let mut service = bus::MicadService::new(
        store,
        settings,
        reconcilers,
        power,
        transient::production_shadow_path(),
        Value::Object(state),
    )
    .with_features(features.clone());
    let mut dns_probe: Option<Arc<network_state::DnsProbe>> = None;
    let mut uplinks: Option<uplink::Shared> = None;
    // The device code as printed, for the login prompt micad keeps.
    let mut printed_code: Option<String> = None;
    if !dry_run {
        // What the init itself answers: the network, the clock and the
        // failure evidence are systemd's services on one root and OpenRC's
        // commands and busybox's on the other.
        if openrc {
            service = service.with_network_state(Arc::new(openrc::IpNetworkState::production()));
            dns_probe = Some(Arc::new(network_state::DnsProbe::production(Arc::new(
                network_state::SystemLookup,
            ))));
            service = service.with_time_status(Arc::new(openrc::NtpdTimeStatus::production()));
            service =
                service.with_failure_evidence(Arc::new(diagnostics::HostFailureEvidence::new(
                    Box::new(openrc::Logread::production()),
                    Box::new(openrc::InitFailedUnits::production()),
                )));
        } else {
            service = service
                .with_network_state(Arc::new(network_state::SystemdNetworkState::production()));
            dns_probe = Some(Arc::new(network_state::DnsProbe::production(Arc::new(
                network_state::ResolvedLookup,
            ))));
            service = service.with_time_status(Arc::new(time_status::SystemdTimesync));
            service = service
                .with_failure_evidence(Arc::new(diagnostics::HostFailureEvidence::production()));
        }
        if let Some(probe) = &dns_probe {
            service = service.with_dns_probe(Arc::clone(probe));
        }
        let engine: uplink::Shared = Arc::new(tokio::sync::Mutex::new(uplink::Engine::new(
            Arc::new(uplink::Kernel),
        )));
        service = service.with_uplinks(Arc::clone(&engine));
        uplinks = Some(engine);
        service = service.with_logs(Arc::new(logs::HostLogs::production(init)));
        if let Some(units) = units {
            make_upload_dirs(Path::new("/"));
            service = service.with_user_units(units);
        }
        service = service.with_storage_status(Arc::new(storage_status::HostStorage::production()));
        if media::board_takes_media(Path::new("/")) {
            service = service.with_media(Arc::new(media::HostMedia::production(init)));
        } else {
            service = service.with_media(Arc::new(media::NoMedia));
        }
        // The diagnostic observers, on the same rule: each reads the host
        // (sysfs, /etc, the journal), so a dry-run daemon is never given one.
        service = service.with_system_info(Arc::new(system_info::HostSystemInfo::production()));
        service = service.with_telemetry(Arc::new(telemetry::SysfsTelemetry::production()));
        service = service.with_device_root(std::path::PathBuf::from("/"));
        service = service.with_ap_key_dir(state_dir_for(&settings_path));
        service = service.with_proc_net(std::path::PathBuf::from("/proc/net"));
        printed_code = device_code::announce(
            std::path::Path::new("/"),
            std::path::Path::new(device_code::ISSUE_PATH),
        );
        // The first boot after a factory reset finishes it on SYSTEM, records
        // it once and discards the space the erase freed, in the background:
        // the boot does not wait for the discard.
        let factory_reset = Arc::new(factory_reset::FactoryReset::production());
        if let Err(error) = factory_reset.finish() {
            tracing::warn!(error = %format!("{error:#}"), "the factory reset could not be finished");
        }
        match factory_reset.first_boot() {
            Ok(Some(_)) => {
                let reset = Arc::clone(&factory_reset);
                tokio::task::spawn_blocking(move || reset.discard_free_space());
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "the factory reset could not be recorded")
            }
        }
        service = service.with_factory_reset(factory_reset);
        service =
            service.with_rollback_record(Arc::new(rollback_outcome::RollbackRecord::production()));
        service = service.with_drivers(Arc::new(drivers::Drivers::production()));
        // The adapter and the pairing agent. The agent's state is shared with
        // the `org.bluez.Agent1` object registered below: it blocks on a
        // decision the console makes through the bus.
        if features.has(micad_settings::Feature::Bluetooth) {
            let agent = Arc::new(bluetooth::Agent::default());
            pairing_agent = Some(Arc::clone(&agent));
            service = service.with_bluetooth(Arc::new(bluetooth::BlueZ), Arc::clone(&agent));
            let provisioning = Arc::new(ble_provisioning::Provisioning::new(
                ble_provisioning::store::Store::new(&state_dir_for(&settings_path)),
                Some(micad_settings::audit_ring_dir()),
            ));
            ble_provisioning = Some(Arc::clone(&provisioning));
            service = service.with_ble_provisioning(provisioning);
        }
        // Containers are the engine's the product carries, on either init:
        // mica-containerd's verbs and reads, its Compose check and podman for
        // the image list; or dockerd's API for the reads and verbs, with no
        // Compose check, since nothing is declared to it.
        service = match container_engine {
            micad_settings::ContainerEngine::Podman => service
                .with_containers(
                    Arc::new(containers::Podman::default()),
                    Arc::new(containerd::Client::production()),
                )
                .with_compose(Arc::new(compose::ContainerdCompose::production())),
            micad_settings::ContainerEngine::Docker => {
                let docker = Arc::new(docker::Docker::production());
                service.with_containers(Arc::clone(&docker) as _, docker as _)
            }
        }
        .with_container_engine(container_engine);
        // The board's declared ports, read once; a dry-run daemon declares
        // none.
        board::host().log_mismatches(std::path::Path::new("/"));
        service = service.with_board(Arc::new(board::host().clone()));
        // A BLE scan pauses the access point through its unit, so a dry-run
        // daemon is never given the pause either.
        if features.has(micad_settings::Feature::Wifi) {
            service = if openrc {
                service.with_ap_pause(Arc::new(reconciler::wifi_ap::UnitPause::openrc()))
            } else {
                service.with_ap_pause(Arc::new(reconciler::wifi_ap::UnitPause::systemd()))
            };
        }
        // Same reasoning again: the rotation writes a private key onto STATE
        // and, under networkd, deletes a kernel device, so a dry-run daemon is
        // never given one. On OpenRC the apply after it sets the new key in
        // place.
        service = if openrc {
            service.with_wireguard(Arc::new(reconciler::network::KeyRotation::openrc()))
        } else {
            service.with_wireguard(Arc::new(reconciler::network::KeyRotation::production()))
        };
        let policy_path = std::env::var("MICAD_UPDATE_POLICY_PATH").map_or_else(
            |_| PathBuf::from(update_policy::DEFAULT_POLICY_PATH),
            PathBuf::from,
        );
        service = service.with_update(
            Arc::new(update_lifecycle::SubprocessClient::new(PathBuf::from(
                update_lifecycle::DEFAULT_CLIENT_PATH,
            ))),
            update_policy::PolicyStore::at(policy_path).with_baked(meta.manifest.update.clone()),
        );
    }
    if let Some(registry) = &registry {
        service = service.with_service_registry(Arc::clone(registry));
    }
    // Taken before the service moves onto the bus: the automatic driver
    // shares the lifecycle with the manual check and fetch routes, so both
    // read one policy and record into one state entry.
    let update_handle = service.update_handle();
    // BEFORE the first reconcile, which is the point: a refused document must
    // not be applied from its schema default even once, so the refusals have
    // to be in place before `apply_startup` visits the reconcilers they gate.
    service.set_config_refusals(refusals).await;
    // Every reconciler but those waiting on another daemon: those run once
    // micad is ready, so its readiness never waits on them.
    let deferred = service.apply_startup().await;
    connection
        .object_server()
        .at(bus::OBJECT_PATH, service)
        .await
        .context("serve the micad interface")?;
    // The pairing agent, on the same connection. Served before it is
    // registered, so BlueZ never calls an object that is not there yet, and
    // registered whenever `org.bluez` is there to register with: a board with
    // no radio never has one, and that is not a reason for micad not to start.
    if !dry_run && let Some(agent) = pairing_agent.take() {
        let state = Arc::clone(&agent);
        if let Err(err) = connection
            .object_server()
            .at(bluetooth::AGENT_PATH, bluetooth::PairingAgent { state })
            .await
        {
            tracing::warn!(error = %err, "serving the Bluetooth pairing agent failed");
        } else {
            // Not once: bluetoothd starts when the settings turn Bluetooth on,
            // and forgets its agents whenever it restarts.
            tokio::spawn(bluetooth::keep_agent_registered(connection.clone(), agent));
        }
    }
    // BLE provisioning: its GATT objects on the same connection, and the
    // engine behind them, which reads and writes through the served service.
    if let Some(provisioning) = ble_provisioning {
        let service_ref = connection
            .object_server()
            .interface::<_, bus::MicadService>(bus::OBJECT_PATH)
            .await
            .context("look up served MicadService")?;
        let service_ref = Arc::new(service_ref);
        if let Err(err) = ble_provisioning::bluez::start(
            &connection,
            Arc::clone(&service_ref) as _,
            service_ref as _,
            provisioning,
        )
        .await
        {
            tracing::warn!(error = %err, "BLE provisioning could not start");
        }
    }
    // The service scan, started before micad reports ready so that its
    // NameOwnerChanged subscription is in place before anything ordered after
    // micad starts — a service that claims its name in that window is seen by
    // the signal rather than missed between the sweep and the subscription.
    if let Some(registry) = registry {
        let service_ref = connection
            .object_server()
            .interface::<_, bus::MicadService>(bus::OBJECT_PATH)
            .await
            .context("look up served MicadService")?;
        tokio::spawn(scan::run(connection.clone(), registry, service_ref));
    }
    // The automatic update driver: the check cadence under `policy = check`,
    // and under `auto` the whole check/fetch/re-check/install pass with its
    // reboot. Started here rather than beside the lifecycle because the
    // install and reboot routes it calls live on the service the object
    // server owns — the same reason the scan is started here. Never
    // under dry-run, whose lifecycle has no client to call anyway.
    if !dry_run {
        let service_ref = connection
            .object_server()
            .interface::<_, bus::MicadService>(bus::OBJECT_PATH)
            .await
            .context("look up served MicadService")?;
        tokio::spawn(update_auto::run(Arc::new(bus::BusRoutes::new(
            update_handle,
            service_ref,
        ))));
    }
    ready::notify();
    tracing::info!(bus = bus_kind, name = bus::BUS_NAME, "serving");
    tokio::spawn(deferred.run());
    // The mDNS upkeep and the login prompt's issue. Never under dry-run.
    if !dry_run {
        let service_ref = connection
            .object_server()
            .interface::<_, bus::MicadService>(bus::OBJECT_PATH)
            .await
            .context("look up served MicadService")?;
        tokio::spawn(bus::mdns_upkeep(service_ref.clone()));
        if let Some(engine) = uplinks {
            let dns: Arc<dyn uplink::dns::Follow> = if openrc {
                Arc::new(uplink::dns::ResolvOrder::production())
            } else {
                Arc::new(uplink::dns::Resolved::default())
            };
            tokio::spawn(bus::uplink_upkeep(service_ref.clone(), engine, dns));
        }
        tokio::spawn(bus::issue_upkeep(service_ref, printed_code));
    }
    if let Some(probe) = dns_probe {
        tokio::spawn(probe.run());
    }

    let mut sigterm = signal(SignalKind::terminate()).context("install SIGTERM handler")?;
    tokio::select! {
        _ = sigterm.recv() => tracing::info!("SIGTERM received, exiting"),
        _ = tokio::signal::ctrl_c() => tracing::info!("SIGINT received, exiting"),
    }
    Ok(())
}

/// Connect to the bus and own `com.mica.micad`, or fail.
///
/// No queueing and no replacement either way: a second micad is refused
/// rather than queued behind the first or handed its name. The object server
/// is started before the name is owned, so a call that arrives before the
/// interface is served is answered `UnknownObject` rather than left unanswered.
async fn claim_bus_name(bus_kind: &str) -> anyhow::Result<zbus::Connection> {
    let builder = match bus_kind {
        "system" => zbus::connection::Builder::system(),
        "session" => zbus::connection::Builder::session(),
        other => anyhow::bail!("MICAD_BUS must be `system` or `session`, got `{other}`"),
    };
    let connection = builder
        .build()
        .await
        .with_context(|| format!("connect to {bus_kind} bus"))?;
    connection.object_server();
    match connection
        .request_name_with_flags(bus::BUS_NAME, zbus::fdo::RequestNameFlags::DO_NOT_QUEUE)
        .await
    {
        Ok(_) => Ok(connection),
        Err(zbus::Error::NameTaken) => anyhow::bail!(
            "micad is already running: {} is owned on the {bus_kind} bus",
            bus::BUS_NAME
        ),
        Err(err) => Err(err).with_context(|| format!("request name {}", bus::BUS_NAME)),
    }
}

/// Directory holding STATE-backed data for a settings file at `settings_path`.
///
/// The secrets live beside the settings file, so tests that redirect
/// `MICAD_SETTINGS_PATH` into a temporary directory redirect the secrets with
/// it and never touch the host's `/var/lib/mica`.
fn state_dir_for(settings_path: &str) -> PathBuf {
    Path::new(settings_path)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(
            || PathBuf::from(identity::DEFAULT_STATE_DIR),
            Path::to_path_buf,
        )
}

/// Whether the service scan ([`scan`]) is constructed, from `dry_run` and the
/// raw value of `MICAD_SCAN` (`None` when it is unset).
///
/// One-way by construction. Production is unconditionally on; `MICAD_SCAN` is
/// read only to lift dry-run's suppression, so no value of it can take the
/// service registry away from a device that would otherwise have one.
fn service_scan_enabled(dry_run: bool, scan_override: Option<&str>) -> bool {
    !dry_run || scan_override == Some("1")
}

/// The features of the product file at `path`. A file that exists and cannot be
/// read is reported and treated as every feature: a daemon that cannot manage
/// the device at all is worse than one that serves more than the product
/// carries.
fn product_features(path: &std::path::Path) -> micad_settings::Features {
    micad_settings::Features::load(path).unwrap_or_else(|err| {
        tracing::error!(path = %path.display(), error = %err, "product features unreadable; serving every feature");
        micad_settings::Features::all()
    })
}

/// The directory apid takes uploads into, under `root`: update archives. apid's unit binds them writable at start
/// (`ReadWritePaths=` under `ProtectSystem=strict`) and cannot make them
/// itself, so they are made before the web reconciler starts apid. A failure
/// is logged; apid then refuses uploads.
fn make_upload_dirs(root: &Path) {
    let updates =
        Path::new(update_lifecycle::DEFAULT_WORKSPACE_ROOT).join(update_lifecycle::UPLOADS);
    let path = root.join(updates.strip_prefix("/").unwrap_or(&updates));
    if let Err(err) = std::fs::create_dir_all(&path) {
        tracing::warn!(dir = %path.display(), %err, "the upload directory could not be made");
    }
}

#[cfg(test)]
mod test_log;
#[cfg(test)]
mod tests;
