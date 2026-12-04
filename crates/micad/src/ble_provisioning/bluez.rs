//! The provisioning service on BlueZ: the GATT application and the LE
//! advertisement micad serves on the system bus and registers with
//! `bluetoothd`, the links it watches, and the default route.
//!
//! The application is registered while a window is open or a phone is
//! connected, the advertisement while a window is open and no phone is. The
//! advertisement makes the LE advertising data discoverable; it never makes
//! the adapter discoverable or pairable.

use std::collections::HashMap;
use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use zbus::export::futures_core::Stream;
use zbus::{ObjectPath, OwnedObjectPath, OwnedVariant};

use super::engine::{Clock, Input, Notify, Radio, Refused, Written};
use super::{COMMAND_UUID, EVENT_UUID, INFO_UUID, SERVICE_UUID, SESSION_UUID};

/// The GATT application's root.
pub const APP_PATH: &str = "/com/mica/provisioning";
const SERVICE_PATH: &str = "/com/mica/provisioning/service0";
const INFO_PATH: &str = "/com/mica/provisioning/service0/char0";
const SESSION_PATH: &str = "/com/mica/provisioning/service0/char1";
const COMMAND_PATH: &str = "/com/mica/provisioning/service0/char2";
const EVENT_PATH: &str = "/com/mica/provisioning/service0/char3";
/// The advertisement, outside the application's tree.
pub const ADVERT_PATH: &str = "/com/mica/provisioning_advert";
const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
/// How long one registration may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the default route is looked at.
const ROUTE_POLL: Duration = Duration::from_secs(2);
/// Where the kernel keeps each controller's LE connection parameters.
const DEBUGFS: &str = "/sys/kernel/debug/bluetooth";
/// The connection interval, in 1.25 ms units, a phone is asked for while a
/// window is open: 11.25 to 15 ms. A phone connects at 30 to 50 ms, and the
/// kernel asks a connection outside this range to move into it.
const FAST_INTERVAL: (u16, u16) = (9, 12);

/// What a characteristic answers BlueZ with.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
pub enum GattError {
    #[zbus(error)]
    ZBus(zbus::Error),
    /// Another phone holds the session.
    InProgress(String),
    /// No window is open, or the characteristic does not do that.
    NotPermitted(String),
    Failed(String),
}

impl From<Refused> for GattError {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Busy => Self::InProgress("another phone is provisioning this device".into()),
            Refused::Closed => Self::NotPermitted("no provisioning window is open".into()),
        }
    }
}

/// The primary service.
pub struct Service;

#[zbus::interface(name = "org.bluez.GattService1")]
impl Service {
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        SERVICE_UUID.to_string()
    }

    #[zbus(property)]
    fn primary(&self) -> bool {
        true
    }
}

/// Which of the four a characteristic is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Info,
    Session,
    Command,
    Event,
}

/// One characteristic.
pub struct Characteristic {
    kind: Kind,
    engine: mpsc::UnboundedSender<Input>,
    value: Vec<u8>,
    notifying: bool,
}

/// The requesting device's object path, the ATT MTU and the read offset.
fn request(options: &HashMap<String, OwnedVariant>) -> (String, Option<u16>, usize) {
    let device = options
        .get("device")
        .and_then(|value| ObjectPath::try_from(value.clone()).ok())
        .map(|path| path.to_string())
        .unwrap_or_default();
    let number = |key: &str| {
        options
            .get(key)
            .and_then(|value| u16::try_from(value.clone()).ok())
    };
    (
        device,
        number("mtu"),
        number("offset").map_or(0, usize::from),
    )
}

#[zbus::interface(name = "org.bluez.GattCharacteristic1")]
impl Characteristic {
    async fn read_value(
        &self,
        options: HashMap<String, OwnedVariant>,
    ) -> Result<Vec<u8>, GattError> {
        if self.kind != Kind::Info {
            return Err(GattError::NotPermitted("not readable".into()));
        }
        let (device, mtu, offset) = request(&options);
        let (reply, answer) = oneshot::channel();
        self.engine
            .send(Input::Read { device, mtu, reply })
            .map_err(|_| GattError::Failed("provisioning is not running".into()))?;
        let info = answer
            .await
            .map_err(|_| GattError::Failed("provisioning is not running".into()))??;
        Ok(info.get(offset..).map(<[u8]>::to_vec).unwrap_or_default())
    }

    async fn write_value(
        &self,
        value: Vec<u8>,
        options: HashMap<String, OwnedVariant>,
    ) -> Result<(), GattError> {
        let characteristic = match self.kind {
            Kind::Session => Written::Session,
            Kind::Command => Written::Command,
            Kind::Info | Kind::Event => {
                return Err(GattError::NotPermitted("not writable".into()));
            }
        };
        let (device, mtu, _) = request(&options);
        let (reply, answer) = oneshot::channel();
        self.engine
            .send(Input::Write {
                device,
                mtu,
                characteristic,
                value,
                reply,
            })
            .map_err(|_| GattError::Failed("provisioning is not running".into()))?;
        Ok(answer
            .await
            .map_err(|_| GattError::Failed("provisioning is not running".into()))??)
    }

    fn start_notify(&mut self) -> Result<(), GattError> {
        if !matches!(self.kind, Kind::Session | Kind::Event) {
            return Err(GattError::NotPermitted("no notifications".into()));
        }
        self.notifying = true;
        Ok(())
    }

    fn stop_notify(&mut self) {
        self.notifying = false;
    }

    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        match self.kind {
            Kind::Info => INFO_UUID,
            Kind::Session => SESSION_UUID,
            Kind::Command => COMMAND_UUID,
            Kind::Event => EVENT_UUID,
        }
        .to_string()
    }

    #[zbus(property)]
    fn service(&self) -> OwnedObjectPath {
        OwnedObjectPath::from(ObjectPath::from_static_str_unchecked(SERVICE_PATH))
    }

    #[zbus(property)]
    fn flags(&self) -> Vec<String> {
        let flags: &[&str] = match self.kind {
            Kind::Info => &["read"],
            Kind::Session => &["write", "notify"],
            Kind::Command => &["write"],
            Kind::Event => &["notify"],
        };
        flags.iter().map(|flag| (*flag).to_string()).collect()
    }

    #[zbus(property)]
    fn value(&self) -> Vec<u8> {
        self.value.clone()
    }

    #[zbus(property)]
    fn notifying(&self) -> bool {
        self.notifying
    }
}

/// The advertisement: the service UUID, and the hostname as the local name.
pub struct Advertisement {
    name: String,
}

#[zbus::interface(name = "org.bluez.LEAdvertisement1")]
impl Advertisement {
    fn release(&self) {
        tracing::info!("bluetooth: the provisioning advertisement was released");
    }

    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        "peripheral".to_string()
    }

    #[zbus(property, name = "ServiceUUIDs")]
    fn service_uuids(&self) -> Vec<String> {
        vec![SERVICE_UUID.to_string()]
    }

    #[zbus(property)]
    fn local_name(&self) -> String {
        self.name.clone()
    }

    #[zbus(property)]
    fn discoverable(&self) -> bool {
        true
    }
}

#[zbus::proxy(interface = "org.bluez.GattManager1", default_service = "org.bluez")]
trait GattManager1 {
    fn register_application(
        &self,
        application: &ObjectPath<'_>,
        options: HashMap<&str, OwnedVariant>,
    ) -> zbus::Result<()>;
    fn unregister_application(&self, application: &ObjectPath<'_>) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.bluez.LEAdvertisingManager1",
    default_service = "org.bluez"
)]
trait LEAdvertisingManager1 {
    fn register_advertisement(
        &self,
        advertisement: &ObjectPath<'_>,
        options: HashMap<&str, OwnedVariant>,
    ) -> zbus::Result<()>;
    fn unregister_advertisement(&self, advertisement: &ObjectPath<'_>) -> zbus::Result<()>;
}

#[zbus::proxy(interface = "org.bluez.Device1", default_service = "org.bluez")]
trait Device1 {
    fn disconnect(&self) -> zbus::Result<()>;
}

/// Re-runs the Bluetooth reconciler, which starts or stops the adapter.
#[async_trait::async_trait]
pub trait Reconcile: Send + Sync + 'static {
    async fn bluetooth(&self);
}

/// Set the LE connection interval range in a controller's debugfs `dir`;
/// the range it had.
///
/// # Errors
/// The files could not be read or written.
pub fn set_interval(dir: &Path, (min, max): (u16, u16)) -> std::io::Result<(u16, u16)> {
    let read = |name: &str| -> std::io::Result<u16> {
        std::fs::read_to_string(dir.join(name))?
            .trim()
            .parse()
            .map_err(std::io::Error::other)
    };
    let write = |name: &str, value: u16| std::fs::write(dir.join(name), format!("{value}\n"));
    let before = (read("conn_min_interval")?, read("conn_max_interval")?);
    // The kernel refuses a minimum over the maximum: the bound that keeps
    // them in order moves first.
    if min <= before.1 {
        write("conn_min_interval", min)?;
        write("conn_max_interval", max)?;
    } else {
        write("conn_max_interval", max)?;
        write("conn_min_interval", min)?;
    }
    Ok(before)
}

/// What the engine wants of the radio: the application registered (a window
/// is open or a phone is connected) and the advertisement under a name (a
/// window is open and no phone is).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Want {
    pub hold: bool,
    pub advertise: Option<String>,
}

/// The engine's side of the radio: it states what it wants and goes on.
/// The radio task ([`drive`]) does the BlueZ calls, so a bluetoothd that is
/// slow, gone or without an adapter never holds up the engine.
#[derive(Clone)]
pub struct Wants(watch::Sender<Want>);

impl Wants {
    /// A new handle, and the receiver [`drive`] takes.
    #[must_use]
    pub fn new() -> (Self, watch::Receiver<Want>) {
        let (sender, receiver) = watch::channel(Want::default());
        (Self(sender), receiver)
    }

    /// Advertise under `name`, or stop.
    pub fn advertise(&self, name: Option<&str>) {
        self.0
            .send_if_modified(|want| replace(&mut want.advertise, name.map(str::to_string)));
    }

    /// Hold the radio for a window or a connection, or give it back.
    pub fn hold(&self, on: bool) {
        self.0.send_if_modified(|want| replace(&mut want.hold, on));
    }
}

/// Set `slot` to `value`; whether that changed it.
fn replace<T: PartialEq>(slot: &mut T, value: T) -> bool {
    if *slot == value {
        return false;
    }
    *slot = value;
    true
}

/// A change on BlueZ that the radio task acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// bluetoothd came or went: what it had registered is gone.
    Restarted,
    /// An adapter appeared.
    AdapterAdded,
    /// The adapter at this path went away, with what was registered on it.
    AdapterRemoved(String),
}

/// The BlueZ calls the radio task makes, each bounded in time.
#[async_trait::async_trait]
pub trait Air: Send + Sync + 'static {
    /// The adapter to provision over, looked up once; `None` when there is
    /// none (or no bluetoothd).
    async fn adapter(&self) -> Option<OwnedObjectPath>;
    /// Mark the radio held, or not, and run the Bluetooth reconciler, which
    /// starts the adapter for a window or gives it back to its setting.
    async fn hold(&self, on: bool);
    async fn register_application(&self, adapter: &OwnedObjectPath);
    async fn unregister_application(&self, adapter: &OwnedObjectPath);
    async fn register_advertisement(&self, adapter: &OwnedObjectPath, name: &str);
    async fn unregister_advertisement(&self, adapter: &OwnedObjectPath);
    /// Ask the adapter's controller for the fast connection interval: the
    /// range to put back, when it was moved.
    async fn fast_interval(&self, adapter: &OwnedObjectPath) -> Option<(PathBuf, (u16, u16))>;
    async fn restore_interval(&self, saved: (PathBuf, (u16, u16)));
}

/// How often a radio that still finds no adapter says so again.
pub const NO_ADAPTER_REPEAT: Duration = Duration::from_secs(600);

/// Whether there is an adapter, logged when that changes: one WARN when there
/// is none, one INFO when one appears after that. The same answer again is
/// logged at most every [`NO_ADAPTER_REPEAT`].
#[derive(Default)]
struct Presence {
    last: Option<(bool, tokio::time::Instant)>,
}

impl Presence {
    fn observe(&mut self, adapter: Option<&OwnedObjectPath>) {
        let now = tokio::time::Instant::now();
        match (adapter, self.last) {
            (None, Some((false, at))) if now.duration_since(at) < NO_ADAPTER_REPEAT => {}
            (None, _) => {
                tracing::warn!("bluetooth: no adapter to provision over");
                self.last = Some((false, now));
            }
            (Some(adapter), Some((false, _))) => {
                tracing::info!(
                    adapter = adapter.as_str(),
                    "bluetooth: an adapter to provision over appeared"
                );
                self.last = Some((true, now));
            }
            (Some(_), _) => self.last = Some((true, now)),
        }
    }
}

/// What the radio task has done on BlueZ.
#[derive(Default)]
struct Applied {
    held: bool,
    /// The adapter the registrations below are on.
    adapter: Option<OwnedObjectPath>,
    application: bool,
    advertisement: Option<String>,
    /// The controller's connection interval range before the window, to put
    /// back.
    interval: Option<(PathBuf, (u16, u16))>,
    presence: Presence,
}

impl Applied {
    /// What bluetoothd or the adapter took with it.
    fn forget(&mut self) {
        self.adapter = None;
        self.application = false;
        self.advertisement = None;
    }

    /// Bring BlueZ to `want`: take down what is no longer wanted on the
    /// adapter it was made on, then make what is missing on the adapter
    /// there is now. Without one, nothing is made until BlueZ reports a
    /// change; nothing polls.
    async fn apply(&mut self, air: &dyn Air, want: &Want) {
        if want.hold && !self.held {
            air.hold(true).await;
            self.held = true;
        }
        if let Some(adapter) = self.adapter.clone() {
            if self.advertisement.is_some() && self.advertisement != want.advertise {
                air.unregister_advertisement(&adapter).await;
                self.advertisement = None;
            }
            if self.application && !want.hold {
                air.unregister_application(&adapter).await;
                self.application = false;
            }
        }
        if !want.hold
            && let Some(saved) = self.interval.take()
        {
            air.restore_interval(saved).await;
        }
        let missing = (want.hold && !self.application)
            || (want.advertise.is_some() && self.advertisement.is_none());
        if missing {
            let adapter = air.adapter().await;
            self.presence.observe(adapter.as_ref());
            if let Some(adapter) = adapter {
                if self.adapter.as_ref() != Some(&adapter) {
                    self.forget();
                    self.adapter = Some(adapter.clone());
                }
                if want.hold && !self.application {
                    air.register_application(&adapter).await;
                    self.application = true;
                    if self.interval.is_none() {
                        self.interval = air.fast_interval(&adapter).await;
                    }
                }
                if let Some(name) = &want.advertise
                    && self.advertisement.is_none()
                {
                    air.register_advertisement(&adapter, name).await;
                    self.advertisement = Some(name.clone());
                }
            }
        }
        if !want.hold && self.held {
            air.hold(false).await;
            self.held = false;
        }
    }
}

/// The radio task: bring BlueZ to the engine's latest [`Want`] whenever it
/// changes and whenever BlueZ reports a [`Change`]. Ends when either side
/// is gone.
pub async fn drive(
    air: Arc<dyn Air>,
    mut wants: watch::Receiver<Want>,
    mut changes: mpsc::UnboundedReceiver<Change>,
) {
    let mut applied = Applied::default();
    loop {
        let want = wants.borrow_and_update().clone();
        applied.apply(air.as_ref(), &want).await;
        tokio::select! {
            changed = wants.changed() => if changed.is_err() {
                return;
            },
            change = changes.recv() => match change {
                None => return,
                Some(Change::Restarted) => applied.forget(),
                Some(Change::AdapterRemoved(path)) => {
                    if applied.adapter.as_ref().is_some_and(|adapter| adapter.as_str() == path) {
                        applied.forget();
                    }
                }
                Some(Change::AdapterAdded) => {}
            },
        }
    }
}

/// [`Air`] on bluetoothd over the system bus.
pub struct BluezAir {
    connection: zbus::Connection,
    reconcile: Arc<dyn Reconcile>,
}

impl BluezAir {
    #[must_use]
    pub fn new(connection: zbus::Connection, reconcile: Arc<dyn Reconcile>) -> Self {
        Self {
            connection,
            reconcile,
        }
    }

    async fn advertising_manager(
        &self,
        adapter: &OwnedObjectPath,
    ) -> zbus::Result<LEAdvertisingManager1Proxy<'static>> {
        LEAdvertisingManager1Proxy::builder(&self.connection)
            .path(adapter.clone())
            .build()
            .await
    }
}

#[async_trait::async_trait]
impl Air for BluezAir {
    async fn adapter(&self) -> Option<OwnedObjectPath> {
        let path = crate::bluetooth::BlueZ::adapter_path(&self.connection);
        tokio::time::timeout(CALL_TIMEOUT, path).await.ok()?.ok()
    }

    async fn hold(&self, on: bool) {
        super::set_radio_held(on);
        self.reconcile.bluetooth().await;
    }

    async fn register_application(&self, adapter: &OwnedObjectPath) {
        let registered = async {
            let manager = GattManager1Proxy::builder(&self.connection)
                .path(adapter.clone())
                .build()
                .await?;
            manager
                .register_application(
                    &ObjectPath::from_static_str_unchecked(APP_PATH),
                    HashMap::new(),
                )
                .await
        };
        match tokio::time::timeout(CALL_TIMEOUT, registered).await {
            Ok(Ok(())) => tracing::info!("bluetooth: the provisioning service is registered"),
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "bluetooth: registering the provisioning service failed")
            }
            Err(_) => tracing::warn!("bluetooth: registering the provisioning service timed out"),
        }
    }

    async fn unregister_application(&self, adapter: &OwnedObjectPath) {
        let gone = async {
            GattManager1Proxy::builder(&self.connection)
                .path(adapter.clone())
                .build()
                .await?
                .unregister_application(&ObjectPath::from_static_str_unchecked(APP_PATH))
                .await
        };
        if let Ok(Err(err)) = tokio::time::timeout(CALL_TIMEOUT, gone).await {
            tracing::debug!(error = %err, "bluetooth: unregistering the provisioning service");
        }
    }

    async fn register_advertisement(&self, adapter: &OwnedObjectPath, name: &str) {
        if let Ok(advert) = self
            .connection
            .object_server()
            .interface::<_, Advertisement>(ADVERT_PATH)
            .await
        {
            advert.get_mut().await.name = name.to_string();
        }
        let registered = async {
            self.advertising_manager(adapter)
                .await?
                .register_advertisement(
                    &ObjectPath::from_static_str_unchecked(ADVERT_PATH),
                    HashMap::new(),
                )
                .await
        };
        match tokio::time::timeout(CALL_TIMEOUT, registered).await {
            Ok(Ok(())) => tracing::info!(name, "bluetooth: advertising for provisioning"),
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "bluetooth: advertising for provisioning failed")
            }
            Err(_) => tracing::warn!("bluetooth: advertising for provisioning timed out"),
        }
    }

    async fn unregister_advertisement(&self, adapter: &OwnedObjectPath) {
        let gone = async {
            self.advertising_manager(adapter)
                .await?
                .unregister_advertisement(&ObjectPath::from_static_str_unchecked(ADVERT_PATH))
                .await
        };
        if let Ok(Err(err)) = tokio::time::timeout(CALL_TIMEOUT, gone).await {
            tracing::debug!(error = %err, "bluetooth: unregistering the advertisement");
        }
    }

    async fn fast_interval(&self, adapter: &OwnedObjectPath) -> Option<(PathBuf, (u16, u16))> {
        let hci = adapter.as_str().rsplit('/').next()?;
        let dir = Path::new(DEBUGFS).join(hci);
        match set_interval(&dir, FAST_INTERVAL) {
            Ok(before) => {
                let (min, max) = FAST_INTERVAL;
                tracing::info!(
                    interval = %format!("{}-{}ms", f64::from(min) * 1.25, f64::from(max) * 1.25),
                    "ble"
                );
                Some((dir, before))
            }
            Err(err) => {
                tracing::info!(
                    error = %err,
                    "bluetooth: the connection interval stays the kernel's"
                );
                None
            }
        }
    }

    async fn restore_interval(&self, (dir, before): (PathBuf, (u16, u16))) {
        if let Err(err) = set_interval(&dir, before) {
            tracing::warn!(error = %err, "bluetooth: the connection interval could not be put back");
        }
    }
}

/// [`Radio`] on BlueZ: what it wants goes to the radio task, notifications
/// and disconnects go to BlueZ directly.
pub struct BluezRadio {
    connection: zbus::Connection,
    wants: Wants,
}

#[async_trait::async_trait]
impl Radio for BluezRadio {
    async fn advertise(&self, name: Option<&str>) {
        self.wants.advertise(name);
    }

    async fn hold(&self, on: bool) {
        self.wants.hold(on);
    }

    async fn notify(&self, characteristic: Notify, fragment: Vec<u8>) {
        let path = match characteristic {
            Notify::Session => SESSION_PATH,
            Notify::Event => EVENT_PATH,
        };
        let Ok(object) = self
            .connection
            .object_server()
            .interface::<_, Characteristic>(path)
            .await
        else {
            return;
        };
        object.get_mut().await.value = fragment;
        if let Err(err) = object
            .get()
            .await
            .value_changed(object.signal_emitter())
            .await
        {
            tracing::warn!(error = %err, "bluetooth: a provisioning notification failed");
        }
    }

    async fn disconnect(&self, device: &str) {
        let Ok(path) = ObjectPath::try_from(device) else {
            return;
        };
        let disconnected = async {
            Device1Proxy::builder(&self.connection)
                .path(path)
                .build()
                .await?
                .disconnect()
                .await
        };
        if let Ok(Err(err)) = tokio::time::timeout(CALL_TIMEOUT, disconnected).await {
            tracing::warn!(error = %err, device, "bluetooth: disconnecting the phone failed");
        }
    }
}

/// The clock of this boot.
pub struct SystemClock;

impl Clock for SystemClock {
    fn uptime(&self) -> u64 {
        std::fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|text| text.split('.').next()?.parse().ok())
            .unwrap_or_default()
    }

    fn unix(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs())
    }
}

/// Serve the application and the advertisement on `connection`, and the
/// radio the engine states its wants to.
///
/// # Errors
/// An object could not be served.
pub async fn serve(
    connection: &zbus::Connection,
    engine: &mpsc::UnboundedSender<Input>,
    wants: Wants,
) -> zbus::Result<Arc<BluezRadio>> {
    let server = connection.object_server();
    server.at(APP_PATH, zbus::fdo::ObjectManager).await?;
    server.at(SERVICE_PATH, Service).await?;
    for (path, kind) in [
        (INFO_PATH, Kind::Info),
        (SESSION_PATH, Kind::Session),
        (COMMAND_PATH, Kind::Command),
        (EVENT_PATH, Kind::Event),
    ] {
        server
            .at(
                path,
                Characteristic {
                    kind,
                    engine: engine.clone(),
                    value: Vec::new(),
                    notifying: false,
                },
            )
            .await?;
    }
    server
        .at(
            ADVERT_PATH,
            Advertisement {
                name: String::new(),
            },
        )
        .await?;
    Ok(Arc::new(BluezRadio {
        connection: connection.clone(),
        wants,
    }))
}

async fn signals(
    connection: &zbus::Connection,
    rule: zbus::Result<zbus::MatchRule<'static>>,
) -> Option<zbus::MessageStream> {
    let stream = async { zbus::MessageStream::for_match_rule(rule?, connection, None).await };
    match stream.await {
        Ok(stream) => Some(stream),
        Err(err) => {
            tracing::warn!(error = %err, "bluetooth: a provisioning watch could not subscribe");
            None
        }
    }
}

/// Tell the engine when a phone's link drops.
pub async fn watch_links(connection: zbus::Connection, engine: mpsc::UnboundedSender<Input>) {
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(BLUEZ)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .arg(0, "org.bluez.Device1")
        .build();
    let Some(stream) = signals(&connection, rule).await else {
        return;
    };
    let mut stream = pin!(stream);
    while let Some(message) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        let Ok(message) = message else {
            continue;
        };
        let Ok((_, changed, _)) =
            message
                .body()
                .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
        else {
            continue;
        };
        let disconnected = changed
            .get("Connected")
            .and_then(|value| bool::try_from(value).ok())
            == Some(false);
        if let (true, Some(path)) = (disconnected, message.header().path()) {
            let _ = engine.send(Input::Disconnected {
                device: path.to_string(),
            });
        }
    }
}

/// Tell the radio task when bluetoothd comes or goes and when an adapter
/// appears or goes.
pub async fn watch_bluez(connection: zbus::Connection, changes: mpsc::UnboundedSender<Change>) {
    let owner = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .arg(0, BLUEZ)
        .build();
    let objects = |member| {
        zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(BLUEZ)
            .interface("org.freedesktop.DBus.ObjectManager")
            .member(member)
            .build()
    };
    let owners = async {
        let Some(stream) = signals(&connection, owner).await else {
            return;
        };
        let mut stream = pin!(stream);
        while let Some(message) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            if message.is_ok() && changes.send(Change::Restarted).is_err() {
                return;
            }
        }
    };
    let added = async {
        let Some(stream) = signals(&connection, objects("InterfacesAdded")).await else {
            return;
        };
        let mut stream = pin!(stream);
        while let Some(message) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            let Ok(message) = message else {
                continue;
            };
            let adapter = message
                .body()
                .deserialize::<(
                    OwnedObjectPath,
                    HashMap<String, HashMap<String, OwnedVariant>>,
                )>()
                .is_ok_and(|(_, interfaces)| interfaces.contains_key(ADAPTER));
            if adapter && changes.send(Change::AdapterAdded).is_err() {
                return;
            }
        }
    };
    let removed = async {
        let Some(stream) = signals(&connection, objects("InterfacesRemoved")).await else {
            return;
        };
        let mut stream = pin!(stream);
        while let Some(message) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            let Ok(message) = message else {
                continue;
            };
            let Ok((path, interfaces)) = message
                .body()
                .deserialize::<(OwnedObjectPath, Vec<String>)>()
            else {
                continue;
            };
            if interfaces.iter().any(|interface| interface == ADAPTER)
                && changes
                    .send(Change::AdapterRemoved(path.as_str().to_string()))
                    .is_err()
            {
                return;
            }
        }
    };
    tokio::join!(owners, added, removed);
}

/// Whether `/proc/net/route` (IPv4) names a default route.
#[must_use]
pub fn ipv4_default(table: &str) -> bool {
    table.lines().skip(1).any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.len() > 7 && fields[1] == "00000000" && fields[7] == "00000000"
    })
}

/// Whether `/proc/net/ipv6_route` names a default route.
#[must_use]
pub fn ipv6_default(table: &str) -> bool {
    table.lines().any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.len() > 9
            && fields[0] == "00000000000000000000000000000000"
            && fields[1] == "00"
            && fields[9] != "lo"
    })
}

/// Tell the engine whenever a default route comes or goes.
pub async fn watch_route(engine: mpsc::UnboundedSender<Input>) {
    let mut last = None;
    loop {
        let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
        let present =
            ipv4_default(&read("/proc/net/route")) || ipv6_default(&read("/proc/net/ipv6_route"));
        if last != Some(present) {
            if engine.send(Input::Route(present)).is_err() {
                return;
            }
            last = Some(present);
        }
        tokio::time::sleep(ROUTE_POLL).await;
    }
}

/// Run BLE provisioning on `connection`: serve the objects, start the engine
/// with what the device is now, and watch the links, bluetoothd and the
/// default route.
///
/// # Errors
/// An object could not be served.
pub async fn start(
    connection: &zbus::Connection,
    device: Arc<dyn super::engine::Device>,
    reconcile: Arc<dyn Reconcile>,
    provisioning: Arc<super::Provisioning>,
) -> zbus::Result<()> {
    let Some(store) = provisioning.store().cloned() else {
        return Ok(());
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let (wants, wanted) = Wants::new();
    let radio = serve(connection, &tx, wants).await?;
    let (changes, changed) = mpsc::unbounded_channel();
    let air = Arc::new(BluezAir::new(connection.clone(), reconcile));
    tokio::spawn(drive(air, wanted, changed));
    tokio::spawn(watch_bluez(connection.clone(), changes));
    let facts = device.facts().await;
    let audit = Arc::clone(&provisioning);
    let engine = super::engine::Engine::new(
        super::engine::Parts {
            device,
            radio: Arc::clone(&radio) as Arc<dyn Radio>,
            clock: Arc::new(SystemClock),
            store,
            audit: Arc::new(move |event: &str, outcome: &str| audit.audit(event, outcome)),
            wifi_locked: provisioning.wifi_lock(),
        },
        facts,
        tx.clone(),
    );
    provisioning.attach(tx.clone());
    tokio::spawn(super::engine::run(engine, rx));
    tokio::spawn(watch_links(connection.clone(), tx.clone()));
    tokio::spawn(watch_route(tx));
    Ok(())
}
