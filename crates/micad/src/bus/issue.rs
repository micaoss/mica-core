//! The login prompt's lines, kept up to date: the device code, the access
//! point's SSID and generated key while the device is unclaimed, and the
//! console at each address the device holds now.

use std::path::Path;
use std::time::Duration;

use zbus::object_server::InterfaceRef;

use super::MicadService;
use crate::device_code::{ISSUE_PATH, console_lines, issue_text, put_issue};

/// How often the addresses are read again: a lease or a link-local address
/// reaches the prompt within this.
const EVERY: Duration = Duration::from_secs(5);

/// Rewrite the login prompt whenever its text changes. `code` is the device
/// code as printed, `None` on a device without one. The Wi-Fi lines go with
/// the claim, at the next read.
pub async fn issue_upkeep(service: InterfaceRef<MicadService>, code: Option<String>) {
    let (inner, key_dir) = {
        let service = service.get().await;
        (
            std::sync::Arc::clone(&service.inner),
            service.ap_key_dir.clone(),
        )
    };
    let mut shown = issue_text(code.as_deref(), None, &[]);
    loop {
        tokio::time::sleep(EVERY).await;
        let addresses = match tokio::task::spawn_blocking(crate::netlink::ipv4_address_list).await {
            Ok(Ok(addresses)) => addresses,
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "the addresses for the login prompt could not be read");
                continue;
            }
            Err(_) => continue,
        };
        let (web, hostname, wifi) = {
            let state = inner.read().await;
            let wifi = first_contact(
                state.settings.access.web_admin.is_some(),
                state.state.get("wifiAp"),
                key_dir.as_deref(),
            );
            (
                state.settings.access.web,
                state.settings.hostname.clone(),
                wifi,
            )
        };
        let text = issue_text(
            code.as_deref(),
            wifi.as_ref()
                .map(|(ssid, key)| (ssid.as_str(), key.as_str())),
            &console_lines(&web, &hostname, &addresses),
        );
        if text == shown {
            continue;
        }
        match put_issue(Path::new(ISSUE_PATH), text.as_deref()) {
            Ok(()) => shown = text,
            Err(err) => {
                tracing::warn!(path = ISSUE_PATH, error = %err, "the login prompt could not be written")
            }
        }
    }
}

/// The SSID and the generated key whoever has the device in hand needs to
/// join its access point: only while the device is unclaimed and the access
/// point runs on the key generated at first boot (`pskSource` `generated`).
pub(crate) fn first_contact(
    claimed: bool,
    state: Option<&serde_json::Value>,
    key_dir: Option<&Path>,
) -> Option<(String, String)> {
    let state = state?;
    let running = matches!(state["accessPoint"].as_str(), Some("applied" | "unchanged"));
    if claimed || !running || state["pskSource"] != "generated" {
        return None;
    }
    let ssid = state["ssid"].as_str()?.to_string();
    let key = crate::identity::read_ap_psk(key_dir?).ok().flatten()?;
    Some((ssid, key))
}

#[cfg(test)]
mod tests {
    use super::first_contact;
    use serde_json::json;

    /// The prompt shows the access point only to an unclaimed device's
    /// first contact: running, on the generated key. The claim takes the lines
    /// away, and a key the user set is never shown.
    #[test]
    fn the_prompt_shows_the_generated_key_only_while_unclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = micad_settings::Settings::default();
        crate::identity::ensure_identity(dir.path(), &mut settings).unwrap();
        let key = crate::identity::read_ap_psk(dir.path()).unwrap().unwrap();
        let running =
            json!({ "accessPoint": "unchanged", "ssid": "mica-789Z", "pskSource": "generated" });

        assert_eq!(
            first_contact(false, Some(&running), Some(dir.path())),
            Some(("mica-789Z".to_string(), key))
        );
        assert_eq!(first_contact(true, Some(&running), Some(dir.path())), None);
        let own = json!({ "accessPoint": "applied", "ssid": "Harbour", "pskSource": "settings" });
        assert_eq!(first_contact(false, Some(&own), Some(dir.path())), None);
        let stopped = json!({ "accessPoint": "stopped", "ssid": "mica-789Z", "pskSource": null });
        assert_eq!(first_contact(false, Some(&stopped), Some(dir.path())), None);
        assert_eq!(first_contact(false, None, Some(dir.path())), None);
        assert_eq!(first_contact(false, Some(&running), None), None);
    }
}
