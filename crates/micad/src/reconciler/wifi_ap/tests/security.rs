//! `wpa2-wpa3`, the default: WPA3 beside WPA2 where the radio runs SAE as an
//! access point, WPA2 alone otherwise, so a WPA2-only client always joins.

use super::*;
use crate::openrc::FakeCommands;

/// `iw phy phy0 info` of a radio that runs SAE as an access point and has
/// the management-frame cipher.
const SAE_RADIO: &str = "Wiphy phy0
\tSupported Ciphers:
\t\t* CCMP-128 (00-0f-ac:4)
\t\t* CMAC (00-0f-ac:6)
\tSupported interface modes:
\t\t * managed
\t\t * AP
\tDevice supports SAE with AUTHENTICATE command
";

/// A reconciler whose radio, `wlan0` on `phy0`, answers `iw` with `info`;
/// `None` gives it no radio to ask.
fn with_radio(
    dir: &Path,
    info: Option<&str>,
) -> (WifiApReconciler<MockUnitControl, MockReload>, Paths) {
    let (reconciler, paths) = fixture(dir, "inactive", "disabled");
    let Some(info) = info else {
        return (reconciler, paths);
    };
    let root = dir.join("root");
    let phy = root.join("sys/class/net/wlan0/phy80211");
    std::fs::create_dir_all(&phy).unwrap();
    std::fs::write(phy.join("name"), "phy0\n").unwrap();
    let commands = Arc::new(FakeCommands::default());
    commands.answer("iw phy phy0 info", 0, info);
    (reconciler.with_radio(root, commands), paths)
}

fn default_security() -> WifiApSettings {
    WifiApSettings {
        security: ApSecurity::default(),
        ..lab_ap()
    }
}

#[test]
pub(super) fn the_default_is_wpa2_and_wpa3_side_by_side() {
    assert_eq!(ApSecurity::default(), ApSecurity::Wpa2Wpa3);
}

/// Mixed mode keeps WPA-PSK beside SAE, with management-frame protection
/// optional, so a WPA2-only client joins as before.
#[tokio::test]
pub(super) async fn a_radio_with_sae_runs_wpa3_beside_wpa2() {
    let dir = tempfile::tempdir().unwrap();
    let (reconciler, paths) = with_radio(dir.path(), Some(SAE_RADIO));

    let state = reconciler
        .apply(&settings_with(default_security()))
        .await
        .unwrap();

    assert_eq!(state["security"], json!("wpa2-wpa3"));
    assert_eq!(state["securityReason"], json!(null));
    let rendered = std::fs::read_to_string(&paths.config).unwrap();
    assert!(
        rendered.contains("wpa_key_mgmt=WPA-PSK SAE\nieee80211w=1\n"),
        "{rendered}"
    );
}

/// A radio that cannot run SAE, one that cannot be asked, and a raw PMK all
/// run WPA2 alone, and the state says why.
#[tokio::test]
pub(super) async fn without_sae_the_access_point_runs_wpa2_and_says_why() {
    let no_sae = SAE_RADIO.replace("\tDevice supports SAE with AUTHENTICATE command\n", "");
    for (info, psk, reason) in [
        (Some(no_sae.as_str()), "labsecret1", "no_sae"),
        (None, "labsecret1", "sae_unknown"),
        (Some(SAE_RADIO), &*"a".repeat(64), "raw_pmk"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (reconciler, paths) = with_radio(dir.path(), info);

        let state = reconciler
            .apply(&settings_with(WifiApSettings {
                psk: Some(psk.to_string()),
                ..default_security()
            }))
            .await
            .unwrap();

        assert_eq!(state["security"], json!("wpa2-psk"), "{reason}");
        assert_eq!(state["securityReason"], json!(reason));
        let rendered = std::fs::read_to_string(&paths.config).unwrap();
        assert!(rendered.contains("wpa_key_mgmt=WPA-PSK\n"), "{rendered}");
        assert!(!rendered.contains("SAE"), "{rendered}");
    }
}

/// An explicit `wpa2-psk` is not asked about.
#[tokio::test]
pub(super) async fn an_explicit_wpa2_is_kept_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let (reconciler, _paths) = with_radio(dir.path(), Some(SAE_RADIO));

    let state = reconciler
        .apply(&settings_with(WifiApSettings {
            security: ApSecurity::Wpa2Psk,
            ..lab_ap()
        }))
        .await
        .unwrap();

    assert_eq!(state["security"], json!("wpa2-psk"));
    assert_eq!(state["securityReason"], json!(null));
}
