//! The first-boot setup.

use crate::access_cache::ACCESS_PATH;
use crate::assets::mime::CacheClass;
use crate::audit::Source;
use crate::auth::{self};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, SET_COOKIE};
use axum::response::{IntoResponse, Response};
use micad_settings::{ClaimChannel, ClaimSettings, MIN_ADMIN_PASSWORD_LEN};
use serde_json::Value;

use super::local::LocalCredential;
use super::*;

/// `POST /api/v1/setup` request body.
///
/// No `confirm` member, unlike the form the wizard posts: that field exists so
/// a human who mistyped a password into a box they cannot read is told before
/// it becomes the only credential on the device. A client that built a JSON
/// body knows what it sent, and a second copy of the same string proves
/// nothing about it.
#[derive(serde::Deserialize, utoipa::ToSchema)]
pub(crate) struct SetupRequest {
    /// The admin password to set. At least 8 bytes, the floor the wizard and
    /// the change-password route enforce.
    pub(super) password: String,
    /// The hostname to apply. Absent leaves the stored one alone.
    ///
    /// Not trimmed, for the reason `PUT /api/v1/settings/hostname` gives: a
    /// client that built a JSON string chose its bytes, and silently writing
    /// something other than what it sent is the worse answer.
    #[serde(default)]
    pub(super) hostname: Option<String>,
    // Merged and not replacing: a route that replaced the map could unmake the
    // entry a factory-fresh device is reachable over.
    /// `network` entries to declare, merged into the stored map by name.
    ///
    /// An entry whose name is already declared is replaced whole; one that is
    /// not is added. Entries the body does not name are left alone.
    #[serde(default)]
    #[schema(value_type = Option<std::collections::BTreeMap<String, NetworkInterface>>)]
    pub(super) network: Option<NetworkEntries>,
    /// The device code from the device's label, as printed or without its
    /// dashes, in any case. Required over the network when the device has a
    /// code: it is the proof that whoever claims the device holds it, which
    /// reaching the console over a network the device joined by BLE is not.
    /// Root on the local socket already holds the device, and sends none.
    #[serde(default, rename = "deviceCode")]
    pub(super) device_code: Option<String>,
    /// The access point's key, the user's own (`wifi.ap.psk`), written with
    /// the claim. A claimed device runs its access point only on such a key,
    /// so without one the access point stops once the device is claimed; a
    /// caller that reached the console over the access point must send one.
    #[serde(default, rename = "apPsk")]
    pub(super) ap_psk: Option<String>,
}

/// `POST /api/v1/setup` response body.
///
/// **No API token.** The console authenticates with the password this route
/// sets, so setup mints no long-lived bearer credential nobody asked for. A
/// caller that wants one asks for it: `POST /api/v1/tokens`, authenticated by
/// the credential this route created.
#[derive(serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetupResult {
    /// CSRF token for the browser session created by setup.
    pub(super) csrf_token: String,
}

// The write order fails safe: nothing before `access.webAdmin` takes the
// device out of setup mode, so a failure at any point leaves the wizard
// reachable. The browser wizard writes in a different order and is not changed
// here; closing that gap needs a transactional multi-path write on the bus.
/// First-run setup: set the admin password and, optionally, a hostname and
/// network entries.
///
/// **Unauthenticated**, because it creates the device's first credential.
/// Answers **409** once a password exists, which closes it permanently.
///
/// On a device with a device code a network caller's body carries it as
/// `deviceCode`, and a wrong one counts in the login backoff; a product with
/// `CLAIM_DEVICE_CODE=off` asks for none and ignores one sent
/// (`GET /api/v1/session` says which). Root on apid's local socket is asked
/// for no code on any product.
///
/// `apPsk` sets the access point's key with the claim. Without it the access
/// point stops once the device is claimed, since the key generated at first
/// boot is only for an unclaimed device (`docs/factory-ap-key.md`); a network
/// caller whose address is on the access point's subnet must send it, so the
/// claim never cuts its own connection.
///
/// Everything is validated before anything is written; a rejected request
/// leaves the device untouched and still in setup mode. On success the writes
/// run in the order hostname, network, then `access`.
///
/// Answers **201** with the browser session's CSRF token. It mints no API
/// token: see [`SetupResult`].
#[utoipa::path(
    post,
    path = V1_SETUP_PATH,
    context_path = API,
    tag = "actions",
    request_body = SetupRequest,
    responses(
        (status = 201, description = "The device is configured and a browser session was created; the body carries that session's CSRF token", body = SetupResult),
        (status = 400, description = "The body is not JSON (`request_invalid`)", body = ApiError),
        (status = 403, description = "`deviceCode` is not this device's code (`device_code_incorrect`)", body = ApiError),
        (status = 409, description = "The device already has an admin password, so it is not in setup mode (`already_configured`). Change the password with `POST /api/v1/actions/change-password`", body = ApiError),
        (status = 429, description = "Too many wrong device codes or logins; retry shortly (`login_throttled`)", body = ApiError),
        (status = 422, description = "`apPsk` is missing from a caller on the access point's subnet, whom the claim would otherwise cut off (`ap_key_required`); or the body is not this shape, `apPsk` is not a WPA key, `deviceCode` is missing from a network caller on a device whose claim asks for its code, the password is under 8 bytes, the hostname is not a hostname, a `network` key is not an interface name, a static address is not IPv4 CIDR notation, or a relational rule refuses the resulting map -- a VLAN parent or a bridge port that is not a declared entry, a bridge port carrying addressing, a port claimed twice (`validation_failed`); or micad rejected a write (`settings_rejected`). Nothing is written on any of them", body = ApiError),
        (status = 500, description = "Hashing the password failed (`hash_failed`), the stored `access` subtree could not be read (`settings_invalid`), or micad failed to write (`settings_io`, `micad_failed`)", body = ApiError),
        (status = 503, description = "The call to micad could not be made (`micad_unreachable`); carries `Retry-After`. Or the device's code, drawn on the device (`random`), cannot be read (`device_code_unavailable`): nothing claims it without the code", body = ApiError),
        (status = 504, description = "The bounded call to micad timed out (`micad_timeout`); the operation may still be running", body = ApiError),
        (status = 405, description = "A method this route does not serve (`method_not_allowed`); carries `Allow`", body = ApiError),
    ),
)]
pub(crate) async fn api_v1_setup(
    State(state): State<AppState>,
    Source(source): Source,
    local: Option<axum::Extension<LocalCredential>>,
    body: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    // No dot-path: this route writes three subtrees and a malformed body is
    // not about any one of them.
    let request: SetupRequest = match json_body(body, None) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    // THE CLAIM IS ONE STEP. From here to the `access` write below is a
    // check-then-act -- the read decides the device is unclaimed, the write is
    // what claims it -- and nothing underneath makes the pair atomic: micad
    // serialises each `SetSettings` under its own write lock but offers no
    // compare-and-set, so two requests that both read an unclaimed tree both
    // write one. It is not a race that is hard to win. The window is the
    // argon2id hash below plus two bus round trips, and it was measured on the
    // shipped path with no test seam in it: two concurrent requests against a
    // real micad over a real bus produced two 201s and two working
    // administrator sessions in 200 of 200 runs, on a device that kept the
    // last password written.
    let _claim_guard = state.claim.lock().await;
    // One read of `access`: whether the device is still in setup mode. The
    // condition is `password_hash(&access).is_some` and this is that condition
    // and not a rendering of it. The subtree is kept because the write below
    // replaces it whole and must not drop what it did not write.
    let access = match state.api.get_settings("access").await {
        Ok(value) => value,
        Err(err) => return bus_api_error(&err, Some("access")),
    };
    if password_hash(&access).is_some() {
        // A refused claim is audited, and it is the more interesting record of
        // the two: a claim can only ever succeed once, so every later attempt
        // is either an operator who lost track of a device or somebody probing
        // one. the line carries the peer address, which is the whole of what
        // makes the record useful.
        state.audit.record(CLAIM_EVENT, "refused", &source);
        return already_configured();
    }
    // The code proves possession of the device; root on it has that already.
    if local.is_none()
        && let Err(response) =
            check_device_code(&state, request.device_code.as_deref(), &source).await
    {
        return *response;
    }

    // Everything below this line validates. Nothing below it writes until the
    // last rule has passed and the password has been hashed. The divergence
    // from the wizard that this creates is asserted by
    // `the_api_setup_route_validates_before_writing_where_the_form_path_does_not`,
    // which drives the same invalid request through both surfaces.
    if password_under_floor(&request.password) {
        // The bound and never the password: the message names how long it must
        // be and interpolates nothing the caller sent.
        return api_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            ApiError::apid(
                "validation_failed",
                format!("the admin password must be at least {MIN_ADMIN_PASSWORD_LEN} bytes"),
            )
            .at("access.webAdmin"),
        );
    }
    if let Some(hostname) = request.hostname.as_deref()
        && !valid_hostname(hostname)
    {
        return api_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            ApiError::apid("validation_failed", HOSTNAME_RULES.to_string()).at("hostname"),
        );
    }
    // The message is the validator's, which names the rule and never the key.
    if let Some(psk) = request.ap_psk.as_deref()
        && let Err(message) = micad_settings::validate_wifi_psk(psk)
    {
        return api_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            ApiError::apid("validation_failed", message).at(AP_PSK_FIELD),
        );
    }
    if local.is_none()
        && request.ap_psk.is_none()
        && let Err(response) = refuse_cutting_off(&state, &source).await
    {
        return *response;
    }
    // The candidate tree and not the submitted entries, for the reason the
    // pane's comment gives and the network routes act on: every relational rule is
    // about two entries at once, so a submitted bridge port may legitimately
    // name an interface the device already declares. The validators are the
    // network routes' own, called and not copied.
    let candidate = match request.network.as_ref() {
        None => None,
        Some(submitted) => {
            for (iface, cfg) in submitted {
                if let Err(response) = check_iface_name(iface, NETWORK_SETTINGS_PATH) {
                    return *response;
                }
                // The rest of the wizard's entry validator, called and not
                // copied. Its name branch cannot fire here -- `check_iface_name`
                // above tests the same predicate -- so the only message it can
                // produce is the CIDR one, which is a rule that lives in a
                // function whose only two callers are HTML form handlers and is
                // therefore run by no route under `/api/v1/`. Called here
                // because a factory-fresh device configured with an address the
                // kernel cannot parse is exactly the unreachable box this
                // check exists to prevent. That the network routes do not
                // call it is a finding on its own, not something this route may
                // fix on their behalf.
                let address = cfg
                    .static_
                    .as_ref()
                    .map_or("", |static_| static_.address.as_str());
                if let Err(message) = validate_iface(iface, cfg.dhcp, address) {
                    return api_response(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        ApiError::apid("validation_failed", message.to_string())
                            .at(NETWORK_SETTINGS_PATH),
                    );
                }
            }
            let mut candidate = match api_network_entries(&state).await {
                Ok(entries) => entries,
                Err(response) => return *response,
            };
            for (iface, cfg) in submitted {
                let mut cfg = cfg.clone();
                micad_settings::store_probe_defaults(&mut cfg);
                candidate.insert(iface.clone(), cfg);
            }
            if let Err(response) = relational_refusal(&candidate, NETWORK_SETTINGS_PATH) {
                return *response;
            }
            Some(candidate)
        }
    };
    // Off the async workers for the same reason login verification and the
    // wizard's own hash are: argon2id costs real CPU per call, by design. It
    // is done here, before the first write, because it is the last step that
    // can fail without the caller having asked for anything impossible.
    let password = request.password.clone();
    let hash = match tokio::task::spawn_blocking(move || auth::hash_password(&password))
        .await
        .unwrap_or_else(|err| Err(anyhow::anyhow!("password hashing task: {err}")))
    {
        Ok(hash) => hash,
        Err(err) => {
            // Logged, not returned: the error carries argon2's own text and
            // the caller can do nothing with it.
            tracing::error!(error = %err, "password hashing failed");
            return api_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ApiError::apid(
                    "hash_failed",
                    "the admin password could not be hashed; nothing was written".to_string(),
                )
                .at("access.webAdmin"),
            );
        }
    };

    // The writes. `hostname` and `network` come first and are their own calls:
    // neither takes the device out of the unclaimed state, so a failure in
    // either leaves an unclaimed, still-claimable device and the caller may
    // simply post the same body again.
    if let Some(hostname) = request.hostname.as_deref()
        && let Err(err) = state
            .api
            .set_settings("hostname", &Value::String(hostname.to_string()))
            .await
    {
        return bus_api_error(&err, Some("hostname"));
    }
    if let Some(candidate) = candidate.as_ref()
        && let Err(response) = write_network_map(&state, candidate).await
    {
        // The whole map in one call and not one call per entry, so N submitted
        // interfaces are still one write and not N chances to half-apply.
        return *response;
    }

    // The claim itself, as ONE write of the whole `access` subtree. Any token
    // list already in that subtree is carried through untouched: this route
    // writes the password and the claim record, and nothing about tokens.
    let claim = ClaimSettings {
        via: ClaimChannel::Setup,
        at: device_clock_seconds(),
        // A password the caller chose at this moment and posted over the
        // management API is not a bootstrap secret: it was never written onto
        // a medium and never left with a device.
        rotation_required: false,
    };
    // A subtree that is not an object is a tree no `Settings` produced, so
    // there is nothing in it to preserve; an empty map is what this route
    // would have written into anyway.
    let mut subtree = match access {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    subtree.insert(
        "webAdmin".to_string(),
        serde_json::json!({ "password_hash": hash }),
    );
    let claim = match encode(claim) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    subtree.insert("claim".to_string(), claim);
    // One `Claim`, which micad refuses when the device gained an administrator
    // meanwhile -- by a provisioning document, which this route's lock does
    // not cover.
    let mut writes = vec![(ACCESS_PATH.to_string(), Value::Object(subtree))];
    if let Some(psk) = request.ap_psk.as_ref() {
        writes.push((AP_PSK_PATH.to_string(), Value::String(psk.clone())));
    }
    if let Err(err) = state.api.claim(&writes, &request.password).await {
        if is_already_claimed(&err) {
            state.audit.record(CLAIM_EVENT, "refused", &source);
            return already_configured();
        }
        return bus_api_error(&err, Some(ACCESS_PATH));
    }
    // The device just left setup mode, and the gate must not keep believing
    // otherwise from a cached pre-write snapshot.
    state.access_cache.invalidate();
    // Recorded once the credential exists, which is the moment the device is
    // claimed. The audit trail says what happened to the device, not which surface
    // asked, so the event names the transition and not the route.
    state.audit.record(CLAIM_EVENT, "completed", &source);
    let session = state.sessions.create();
    (
        StatusCode::CREATED,
        [
            (
                CACHE_CONTROL,
                CacheClass::NoStore.header_value().to_string(),
            ),
            (SET_COOKIE, state.session_cookie(&session.cookie)),
        ],
        Json(SetupResult {
            csrf_token: session.csrf_token,
        }),
    )
        .into_response()
}

/// The setup body's member carrying the access point's key, and the setting
/// it is written to.
const AP_PSK_FIELD: &str = "apPsk";
const AP_PSK_PATH: &str = "wifi.ap.psk";

/// The IPv4 address of the network peer `source` names; `None` for the local
/// socket or a peer that is not IPv4.
pub(super) fn peer_ipv4(source: &str) -> Option<std::net::Ipv4Addr> {
    match source.parse::<std::net::SocketAddr>().ok()?.ip() {
        std::net::IpAddr::V4(ip) => Some(ip),
        std::net::IpAddr::V6(ip) => ip.to_ipv4_mapped(),
    }
}

/// Whether the claim from `peer` asks for `apPsk`: `required` when the peer
/// is on the access point's subnet while the access point is on, since the
/// claim would stop the access point under it; `optional` for another peer
/// while the access point is on; `None` while it is off.
pub(super) async fn ap_psk_gate(
    state: &AppState,
    peer: Option<std::net::Ipv4Addr>,
) -> anyhow::Result<Option<&'static str>> {
    let ap = state.api.get_settings("wifi.ap").await?;
    if ap
        .get("mode")
        .and_then(Value::as_str)
        .is_none_or(|mode| mode == "off")
    {
        return Ok(None);
    }
    let on_subnet = peer.is_some_and(|peer| {
        ap.get("address")
            .and_then(Value::as_str)
            .and_then(super::wifi_ap::subnet_of)
            .is_some_and(|(_, subnet, broadcast)| (subnet..=broadcast).contains(&u32::from(peer)))
    });
    Ok(Some(if on_subnet { "required" } else { "optional" }))
}

/// Refuse a claim without `apPsk` from `source` when [`ap_psk_gate`] says
/// it is required.
async fn refuse_cutting_off(state: &AppState, source: &str) -> Result<(), Box<Response>> {
    let Some(peer) = peer_ipv4(source) else {
        return Ok(());
    };
    let gate = match ap_psk_gate(state, Some(peer)).await {
        Ok(gate) => gate,
        Err(err) => return Err(Box::new(bus_api_error(&err, Some("wifi.ap")))),
    };
    if gate == Some("required") {
        return Err(Box::new(api_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            ApiError::apid(
                "ap_key_required",
                "this connection is over the access point, which stops at the claim unless it has a key of yours: send `apPsk`".to_string(),
            )
            .at(AP_PSK_FIELD),
        )));
    }
    Ok(())
}

/// The possession check: `typed` must be the device's code when it has one.
async fn check_device_code(
    state: &AppState,
    typed: Option<&str>,
    source: &str,
) -> Result<(), Box<Response>> {
    let known = match state.api.get_device_code().await {
        Ok(value) if value["gate"] == "unavailable" => {
            return Err(Box::new(api_response(
                StatusCode::SERVICE_UNAVAILABLE,
                ApiError::apid(
                    "device_code_unavailable",
                    "this device's code cannot be read, so it cannot be claimed".to_string(),
                ),
            )));
        }
        Ok(value) => required_code(&value),
        Err(err) => return Err(Box::new(bus_api_error(&err, None))),
    };
    let Some(known) = known else {
        return Ok(());
    };
    let Some(typed) = typed else {
        return Err(Box::new(api_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            ApiError::apid(
                "validation_failed",
                "this device has a device code: send it as `deviceCode`".to_string(),
            )
            .at("deviceCode"),
        )));
    };
    if !state.guard.begin_attempt() {
        state.audit.record(CLAIM_EVENT, "throttled", source);
        return Err(Box::new(api_response(
            StatusCode::TOO_MANY_REQUESTS,
            ApiError::apid(
                "login_throttled",
                "too many failed attempts; retry shortly".to_string(),
            ),
        )));
    }
    let typed = canonical_code(typed);
    if aws_lc_rs::constant_time::verify_slices_are_equal(typed.as_bytes(), known.as_bytes())
        .is_err()
    {
        state.guard.confirm_failure();
        state.audit.record(CLAIM_EVENT, "wrong-device-code", source);
        return Err(Box::new(api_response(
            StatusCode::FORBIDDEN,
            ApiError::apid(
                "device_code_incorrect",
                "that is not this device's code; it is on the device's label".to_string(),
            )
            .at("deviceCode"),
        )));
    }
    state.guard.record_success();
    Ok(())
}

/// The code the claim must carry, canonical, from micad's `GetDeviceCode`
/// answer: none on a device without a code, or whose product turns the gate
/// off (`gate: "off"`). A micad that names no gate keeps it.
pub(super) fn required_code(answer: &Value) -> Option<String> {
    if answer["gate"] == "off" {
        return None;
    }
    answer["code"].as_str().map(canonical_code)
}

/// A device code as typed, compared without dashes and spaces and in upper
/// case, as the label prints it.
fn canonical_code(code: &str) -> String {
    code.chars()
        .filter(|c| !matches!(c, '-' | ' '))
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// 409 `already_configured`: the device has an administrator.
fn already_configured() -> Response {
    api_response(
        StatusCode::CONFLICT,
        ApiError::apid(
            "already_configured",
            "this device already has an admin password, so it is not in setup mode; \
             change the password with `POST /api/v1/actions/change-password`"
                .to_string(),
        )
        .at("access.webAdmin"),
    )
}

/// Whether micad refused a claim because the device is claimed.
fn is_already_claimed(err: &anyhow::Error) -> bool {
    err.downcast_ref::<zbus::Error>()
        .and_then(error_reply)
        .is_some_and(|(name, _)| name == MICAD_ALREADY_CLAIMED)
}

// The claim lifecycle
