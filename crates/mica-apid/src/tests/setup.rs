//! The first-boot setup route.

use crate::routes::{AppState, app};
use crate::settings_api::{FakeSettings, SettingsApi};
use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, LOCATION};
use axum::http::{Request, StatusCode};
use serde_json::json;
use std::sync::Arc;
use tempfile::TempDir;

use super::*;

pub(super) const SETUP_PATH: &str = "/api/v1/setup";
// A body that configures everything the route accepts.
pub(super) fn full_setup_body() -> String {
    json!({
        "deviceCode": "DFN4-L34C-T8N",
        "password": "first-boot-pw",
        "hostname": "appliance",
        "network": { "eth0": { "kind": "physical", "dhcp": true } },
    })
    .to_string()
}

// The happy path: one unauthenticated call configures the device and hands
// back a credential that works.

// The write order, asserted as an order and not as a set.

// **One partial failure**, driven through both
// surfaces, with opposite outcomes.

// The setup acceptance criterion, on the rule the
// route cannot reach any other way.

// A relational rule that is legal only because of an entry the device already
// has: the candidate tree is the stored map plus the submission, not the
// submission alone.
#[tokio::test]
pub(super) async fn the_setup_network_tree_is_merged_with_the_stored_one_before_it_is_judged() {
    let (router, fake) = test_app(json!({
        "hostname": "mica",
        "network": { "eth1": { "kind": "physical", "dhcp": false } },
        "access": {},
    }));

    let body = json!({
        "deviceCode": "DFN4-L34C-T8N",
        "password": "first-boot-pw",
        "network": { "br0": { "kind": "bridge", "dhcp": false, "bridge": { "ports": ["eth1"] } } },
    })
    .to_string();
    let response = post_json(&router, SETUP_PATH, &body, None).await;
    assert_eq!(response.status(), StatusCode::CREATED);

    // Both entries are there: the submitted one was added and the stored one
    // was not dropped by the whole-map write.
    let network = fake.get_settings("network").await.unwrap();
    let mut names: Vec<&str> = network
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    names.sort_unstable();
    assert_eq!(names, vec!["br0", "eth1"], "{network}");
}

// 409 on the form path's own condition, and both surfaces are asserted on one
// tree so neither can drift into answering about a different one.

// Every validation failure, each with nothing written.

// A rejected password is never echoed, in the body or the headers.
//
// The same property the transient-password route has, and for the same
// reason: a refusal that repeats the secret puts it in every proxy log
// between the caller and the device.
#[tokio::test]
pub(super) async fn a_rejected_setup_password_is_never_echoed() {
    let (router, _) = test_app(unconfigured_tree());
    let response = post_json(
        &router,
        SETUP_PATH,
        &json!({ "deviceCode": "DFN4-L34C-T8N", "password": "sh0rt!" }).to_string(),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let headers = format!("{:?}", response.headers());
    let body = body_string(response).await;
    for haystack in [&headers, &body] {
        assert!(!haystack.contains("sh0rt!"), "{haystack}");
        // Not a fragment of it either.
        assert!(!haystack.contains("sh0rt"), "{haystack}");
    }
}

// A body that is not JSON at all is 400, and it names no dot-path.
//
// The `path` is the settings dot-path at fault. This route writes three
// subtrees, and a body that never parsed is not about any of them, so the
// member is absent rather than naming one arbitrarily.

// The route takes no credential, and it is the only one under the prefix that
// does not.
#[tokio::test]
pub(super) async fn the_setup_route_is_the_one_api_route_that_takes_no_credential() {
    let (router, _) = test_app(unconfigured_tree());

    // Every other write route under the prefix, unauthenticated, in setup
    // mode: the 401 envelope and never a redirect.
    for (method, path, body) in [
        ("PUT", "/api/v1/settings/hostname", "\"appliance\""),
        ("POST", "/api/v1/actions/reboot", ""),
        ("POST", "/api/v1/tokens", "{\"name\":\"x\"}"),
        ("PUT", "/api/v1/network", "{}"),
        ("PUT", "/api/v1/mqtt", "{}"),
        ("POST", "/api/v1/ssh/authorized-keys", "{}"),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = send(&router, request).await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
        assert_eq!(
            response.headers().get(LOCATION),
            None,
            "{method} {path} answered a redirect, which a script reads as success"
        );
        assert_eq!(
            envelope(response).await["code"],
            "not_authenticated",
            "{method} {path}"
        );
    }

    // And the setup route, with nothing at all: no cookie, no bearer.
    let response = post_json(&router, SETUP_PATH, &full_setup_body(), None).await;
    assert_eq!(response.status(), StatusCode::CREATED);
}

// The route records the CLAIM, and neither the password nor the access
// point's key reaches a line of the trail.
#[tokio::test]
pub(super) async fn the_api_setup_route_records_the_claim_and_no_credential() {
    let dir = TempDir::new().unwrap();
    let fake = Arc::new(FakeSettings::new(unconfigured_tree()));
    let router = app(AppState::new(fake, SIGNING_KEY).with_persistence(dir.path()));

    let mut body: serde_json::Value = serde_json::from_str(&full_setup_body()).unwrap();
    body["apPsk"] = json!("audit-ap-key-77");
    let response = post_json(&router, SETUP_PATH, &body.to_string(), None).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let cookie = session_cookie_value(&response);
    // The body carries the session's CSRF token and no credential of any
    // other kind: setup mints no API token.
    let body: serde_json::Value =
        serde_json::from_str(&body_string(response).await).expect("setup JSON");
    assert!(body["csrfToken"].as_str().is_some(), "{body}");
    assert!(body.get("token").is_none(), "{body}");

    assert_eq!(
        audit_events(&audit_lines(dir.path())),
        [("claim".to_string(), "completed".to_string())]
    );
    let raw = std::fs::read_to_string(dir.path().join("audit.log")).unwrap();
    for secret in ["first-boot-pw", "audit-ap-key-77", cookie.as_str()] {
        assert!(!raw.contains(secret), "the trail must not carry {secret}");
    }
}

/// A setup request from the network peer `peer`.
async fn post_setup_from(router: &Router, peer: &str, body: &str) -> Response<Body> {
    let peer: std::net::SocketAddr = peer.parse().unwrap();
    let request = Request::builder()
        .method("POST")
        .uri(SETUP_PATH)
        .header(CONTENT_TYPE, "application/json")
        .extension(axum::extract::connect_info::ConnectInfo(peer))
        .body(Body::from(body.to_string()))
        .unwrap();
    send(router, request).await
}

/// An unclaimed device whose access point is on at 192.168.4.1/24.
fn tree_with_access_point() -> serde_json::Value {
    let mut tree = unconfigured_tree();
    tree["wifi"] = json!({ "ap": { "mode": "always", "address": "192.168.4.1/24" } });
    tree
}

// `apPsk` is the user's own access-point key, written with the claim; a key
// that is not a WPA key is refused before anything is written, and the
// refusal names the rule, never the key.
#[tokio::test]
pub(super) async fn the_claim_writes_the_access_point_key_it_is_given() {
    let (router, fake) = test_app(unconfigured_tree());
    let body = json!({ "deviceCode": "DFN4-L34C-T8N", "password": "first-boot-pw", "apPsk": "typed-key-1" });
    let response = post_json(&router, SETUP_PATH, &body.to_string(), None).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let answer: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert!(answer.get("apPsk").is_none(), "{answer}");
    assert_eq!(
        fake.get_settings("wifi.ap.psk").await.unwrap(),
        json!("typed-key-1")
    );

    let (router, fake) = test_app(unconfigured_tree());
    let body =
        json!({ "deviceCode": "DFN4-L34C-T8N", "password": "first-boot-pw", "apPsk": "short" });
    let response = post_json(&router, SETUP_PATH, &body.to_string(), None).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let refusal = body_string(response).await;
    assert!(refusal.contains("\"apPsk\""), "{refusal}");
    assert!(!refusal.contains("short"), "{refusal}");
    assert!(fake.set_paths().is_empty());
}

// The access point stops at the claim unless the user gave it a key, so a
// caller on its subnet must send one: the claim never cuts its own link. A
// caller elsewhere may leave it out.
#[tokio::test]
pub(super) async fn a_claim_over_the_access_point_must_carry_its_key() {
    let bare = json!({ "deviceCode": "DFN4-L34C-T8N", "password": "first-boot-pw" }).to_string();

    let (router, fake) = test_app(tree_with_access_point());
    let response = post_setup_from(&router, "192.168.4.23:50123", &bare).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(envelope(response).await["code"], "ap_key_required");
    assert!(fake.set_paths().is_empty());

    let with_key = json!({ "deviceCode": "DFN4-L34C-T8N", "password": "first-boot-pw", "apPsk": "typed-key-1" });
    let response = post_setup_from(&router, "192.168.4.23:50123", &with_key.to_string()).await;
    assert_eq!(response.status(), StatusCode::CREATED);

    let (router, _) = test_app(tree_with_access_point());
    let response = post_setup_from(&router, "192.168.1.40:50123", &bare).await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "a wired caller needs no key"
    );

    let mut off = tree_with_access_point();
    off["wifi"]["ap"]["mode"] = json!("off");
    let (router, _) = test_app(off);
    let response = post_setup_from(&router, "192.168.4.23:50123", &bare).await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "no access point, no cut"
    );
}

// The claim proves possession with the device code from the label: missing
// or wrong, nothing is written, and a wrong one counts in the login backoff.
// A device without a code has nothing to prove it with and is not asked.
#[tokio::test]
pub(super) async fn the_claim_asks_for_the_device_code_when_the_device_has_one() {
    let (router, fake) = test_app(unconfigured_tree());
    let session = get(&router, "/api/v1/session", None).await;
    let session: serde_json::Value =
        serde_json::from_str(&body_string(session).await).expect("session JSON");
    assert_eq!(
        session,
        json!({ "state": "setup", "deviceCode": "required" })
    );
    let missing = post_json(
        &router,
        SETUP_PATH,
        &json!({ "password": "first-boot-pw" }).to_string(),
        None,
    )
    .await;
    assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(envelope(missing).await["path"], "deviceCode");
    let wrong = post_json(
        &router,
        SETUP_PATH,
        &json!({ "deviceCode": "DFN4-L34C-T8P", "password": "first-boot-pw" }).to_string(),
        None,
    )
    .await;
    assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
    assert_eq!(envelope(wrong).await["code"], "device_code_incorrect");
    assert!(fake.set_paths().is_empty());
    let throttled = post_json(
        &router,
        SETUP_PATH,
        &json!({ "deviceCode": "dfn4l34ct8n", "password": "first-boot-pw" }).to_string(),
        None,
    )
    .await;
    assert_eq!(
        throttled.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "a wrong code backs off the next attempt"
    );

    let (router, _) = test_app(unconfigured_tree());
    let typed = post_json(
        &router,
        SETUP_PATH,
        &json!({ "deviceCode": "dfn4 l34c t8n", "password": "first-boot-pw" }).to_string(),
        None,
    )
    .await;
    assert_eq!(typed.status(), StatusCode::CREATED, "any case, any spacing");

    let (router, fake) = test_app(unconfigured_tree());
    fake.set_device_code(json!({ "code": null, "reason": "no source" }));
    let response = post_json(
        &router,
        SETUP_PATH,
        &json!({ "password": "first-boot-pw" }).to_string(),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
}

// A product that turns the gate off is claimed without the code: the setup
// session says so, and a code sent anyway is not read. A micad that names
// no gate keeps it for a device with a code.
#[tokio::test]
pub(super) async fn a_product_with_the_gate_off_is_claimed_without_the_code() {
    let (router, fake) = test_app(unconfigured_tree());
    fake.set_device_code(json!({ "code": "DFN4-L34C-T8N", "source": "emmc-cid", "gate": "off" }));
    let session = get(&router, "/api/v1/session", None).await;
    let session: serde_json::Value =
        serde_json::from_str(&body_string(session).await).expect("session JSON");
    assert_eq!(session, json!({ "state": "setup", "deviceCode": "off" }));
    let response = post_json(
        &router,
        SETUP_PATH,
        &json!({ "deviceCode": "DFN4-L34C-T8P", "password": "first-boot-pw" }).to_string(),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);

    let (router, fake) = test_app(unconfigured_tree());
    fake.set_device_code(json!({ "code": "DFN4-L34C-T8N", "source": "emmc-cid" }));
    let missing = post_json(
        &router,
        SETUP_PATH,
        &json!({ "password": "first-boot-pw" }).to_string(),
        None,
    )
    .await;
    assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

// A code drawn on the device that cannot be read keeps the claim closed: no
// claim without it, with or without a code typed, and the setup session
// still asks for one.
#[tokio::test]
pub(super) async fn an_unreadable_random_code_keeps_the_claim_closed() {
    let (router, fake) = test_app(unconfigured_tree());
    fake.set_device_code(json!({ "code": null, "reason": "no seed", "gate": "unavailable" }));
    let session = get(&router, "/api/v1/session", None).await;
    let session: serde_json::Value =
        serde_json::from_str(&body_string(session).await).expect("session JSON");
    assert_eq!(
        session,
        json!({ "state": "setup", "deviceCode": "required" })
    );
    for body in [
        json!({ "password": "first-boot-pw" }),
        json!({ "deviceCode": "DFN4-L34C-T8N", "password": "first-boot-pw" }),
    ] {
        let response = post_json(&router, SETUP_PATH, &body.to_string(), None).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(envelope(response).await["code"], "device_code_unavailable");
    }
}

/// What apid logs while a device is claimed and signed in to.
#[derive(Clone, Default)]
struct LogCapture(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl tracing_subscriber::fmt::MakeWriter<'_> for LogCapture {
    type Writer = Self;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

// Passwords, the access point's key and the device code, right and wrong,
// never reach apid's log: a
// log may be kept on DATA or forwarded off the device.
#[tokio::test]
pub(super) async fn a_claim_and_a_sign_in_log_no_secret() {
    let logs = LogCapture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);

    let (router, _) = test_app(unconfigured_tree());
    for (code, password) in [
        ("DFN4-L34C-T8X", "marker-wrong-code-pw"),
        ("DFN4-L34C-T8N", "mk-sh0"),
        ("DFN4-L34C-T8N", "marker-admin-pw-6e2a"),
    ] {
        let body =
            json!({ "deviceCode": code, "password": password, "apPsk": "marker-ap-key-91c" })
                .to_string();
        post_json(&router, SETUP_PATH, &body, None).await;
    }
    for password in ["marker-bad-login-4d1", "marker-admin-pw-6e2a"] {
        let body = json!({ "password": password }).to_string();
        post_json(&router, "/api/v1/session", &body, None).await;
    }
    drop(guard);

    let captured = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    assert!(
        captured.contains("audit event"),
        "the capture saw nothing: {captured}"
    );
    for marker in [
        "marker-wrong-code-pw",
        "mk-sh0",
        "marker-admin-pw-6e2a",
        "marker-bad-login-4d1",
        "marker-ap-key-91c",
        "DFN4",
    ] {
        assert!(
            !captured.contains(marker),
            "{marker} reached the log:\n{captured}"
        );
    }
}

// The setup page learns from the session whether to ask for the access
// point's key: `required` over the access point, `optional` elsewhere while
// it is on, nothing while it is off.
#[tokio::test]
pub(super) async fn the_session_says_whether_the_claim_asks_for_the_access_point_key() {
    let session_from = |router: Router, peer: &'static str| async move {
        let peer: std::net::SocketAddr = peer.parse().unwrap();
        let request = Request::builder()
            .uri("/api/v1/session")
            .extension(axum::extract::connect_info::ConnectInfo(peer))
            .body(Body::empty())
            .unwrap();
        let response = send(&router, request).await;
        serde_json::from_str::<serde_json::Value>(&body_string(response).await).unwrap()
    };
    let (router, _) = test_app(tree_with_access_point());
    assert_eq!(
        session_from(router.clone(), "192.168.4.23:50123").await["apPsk"],
        "required"
    );
    assert_eq!(
        session_from(router, "192.168.1.40:50123").await["apPsk"],
        "optional"
    );
    let mut off = tree_with_access_point();
    off["wifi"]["ap"]["mode"] = json!("off");
    let (router, _) = test_app(off);
    assert!(
        session_from(router, "192.168.4.23:50123")
            .await
            .get("apPsk")
            .is_none()
    );
}
