//! The default-route reads and the connection interval.

use super::super::bluez::*;

#[test]
fn a_default_route_is_read_from_either_table() {
    let v4 = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
              eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
              eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n";
    assert!(ipv4_default(v4));
    let ap_only = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                   wlan0\t0004A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n";
    assert!(!ipv4_default(ap_only));

    let v6 = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000001 00000000 00000003 eth0\n\
              00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200 lo\n";
    assert!(ipv6_default(v6));
    let unreachable_only = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200 lo\n";
    assert!(!ipv6_default(unreachable_only));
}

#[test]
fn the_connection_interval_moves_in_order_and_back() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| dir.path().join(name);
    std::fs::write(file("conn_min_interval"), "24\n").unwrap();
    std::fs::write(file("conn_max_interval"), "40\n").unwrap();
    let before = set_interval(dir.path(), (9, 12)).unwrap();
    assert_eq!(before, (24, 40));
    let read = |name: &str| std::fs::read_to_string(file(name)).unwrap();
    assert_eq!(
        (read("conn_min_interval"), read("conn_max_interval")),
        ("9\n".into(), "12\n".into())
    );
    assert_eq!(set_interval(dir.path(), before).unwrap(), (9, 12));
    assert_eq!(
        (read("conn_min_interval"), read("conn_max_interval")),
        ("24\n".into(), "40\n".into())
    );
    assert!(set_interval(&dir.path().join("hci9"), (9, 12)).is_err());
}

/// BlueZ as the radio task sees it: an adapter that can come and go, and
/// every call recorded.
#[derive(Default)]
struct FakeAir {
    adapter: std::sync::Mutex<Option<zbus::OwnedObjectPath>>,
    calls: std::sync::Mutex<Vec<String>>,
}

impl FakeAir {
    fn call(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Air for FakeAir {
    async fn adapter(&self) -> Option<zbus::OwnedObjectPath> {
        self.call("adapter".into());
        self.adapter.lock().unwrap().clone()
    }
    async fn hold(&self, on: bool) {
        self.call(format!("hold {on}"));
    }
    async fn register_application(&self, adapter: &zbus::OwnedObjectPath) {
        self.call(format!("register application {}", adapter.as_str()));
    }
    async fn unregister_application(&self, adapter: &zbus::OwnedObjectPath) {
        self.call(format!("unregister application {}", adapter.as_str()));
    }
    async fn register_advertisement(&self, adapter: &zbus::OwnedObjectPath, name: &str) {
        self.call(format!(
            "register advertisement {} {name}",
            adapter.as_str()
        ));
    }
    async fn unregister_advertisement(&self, adapter: &zbus::OwnedObjectPath) {
        self.call(format!("unregister advertisement {}", adapter.as_str()));
    }
    async fn fast_interval(
        &self,
        _adapter: &zbus::OwnedObjectPath,
    ) -> Option<(std::path::PathBuf, (u16, u16))> {
        None
    }
    async fn restore_interval(&self, _saved: (std::path::PathBuf, (u16, u16))) {}
}

/// Let the radio task run to its next wait.
async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

/// A bluetoothd without an adapter, restarted again and again, is said once:
/// the radio task looks for an adapter when BlueZ changes, never on a timer,
/// and logs only a change. When an adapter appears it says so once and
/// registers what is wanted on it; what is no longer wanted is taken down.
#[tokio::test]
async fn no_adapter_is_logged_once_and_an_adapter_that_appears_is_used() {
    let logs = crate::test_log::LogCapture::default();
    let _guard = logs.install();
    let air = std::sync::Arc::new(FakeAir::default());
    let (wants, wanted) = Wants::new();
    let (changes, changed) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(drive(air.clone(), wanted, changed));
    wants.hold(true);
    wants.advertise(Some("mica-a4e2e69e"));
    settle().await;
    for _ in 0..20 {
        changes.send(Change::Restarted).unwrap();
        settle().await;
    }
    let count = |text: &str| logs.text().matches(text).count();
    assert_eq!(count("no adapter to provision over"), 1, "{}", logs.text());
    let lookups = air.calls().iter().filter(|call| *call == "adapter").count();
    assert!(
        (20..=22).contains(&lookups),
        "one lookup per change: {lookups}"
    );
    assert!(!air.calls().iter().any(|call| call.starts_with("register")));

    *air.adapter.lock().unwrap() = Some("/org/bluez/hci0".try_into().unwrap());
    changes.send(Change::AdapterAdded).unwrap();
    settle().await;
    assert_eq!(count("an adapter to provision over appeared"), 1);
    assert_eq!(count("no adapter to provision over"), 1);
    let calls = air.calls();
    assert_eq!(calls.first().unwrap(), "hold true");
    assert_eq!(
        calls[calls.len() - 2..],
        [
            "register application /org/bluez/hci0".to_string(),
            "register advertisement /org/bluez/hci0 mica-a4e2e69e".to_string(),
        ]
    );

    wants.advertise(None);
    wants.hold(false);
    settle().await;
    let calls = air.calls();
    assert_eq!(
        calls[calls.len() - 3..],
        [
            "unregister advertisement /org/bluez/hci0".to_string(),
            "unregister application /org/bluez/hci0".to_string(),
            "hold false".to_string(),
        ]
    );
}

/// bluetoothd that comes back has forgotten the registrations: they are
/// made again; an adapter that goes takes its registrations with it.
#[tokio::test]
async fn registrations_are_made_again_after_bluetoothd_or_the_adapter_comes_back() {
    let air = std::sync::Arc::new(FakeAir::default());
    *air.adapter.lock().unwrap() = Some("/org/bluez/hci0".try_into().unwrap());
    let (wants, wanted) = Wants::new();
    let (changes, changed) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(drive(air.clone(), wanted, changed));
    wants.hold(true);
    settle().await;
    changes.send(Change::Restarted).unwrap();
    settle().await;
    changes
        .send(Change::AdapterRemoved("/org/bluez/hci1".into()))
        .unwrap();
    settle().await;
    changes
        .send(Change::AdapterRemoved("/org/bluez/hci0".into()))
        .unwrap();
    settle().await;
    let registered = air
        .calls()
        .iter()
        .filter(|call| *call == "register application /org/bluez/hci0")
        .count();
    assert_eq!(registered, 3, "{:?}", air.calls());
}
