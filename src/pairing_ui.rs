//! Crew-device pairing screen (SW-01, ADR-013).
//!
//! Static assets compiled into the binary and served on the **TLS LAN
//! listener only**: never on the plain-HTTP loopback listener, so the page
//! (and the device key it makes) is only ever reached over TLS. This is the
//! first web page on the LAN listener, so it is kept narrow:
//!
//! - It offers pairing, device sign-in and the device's own mail-account
//!   grants (SW-02). It names no Station management route (device admin,
//!   pairing-code creation, account departure, loopback diagnostics). Its one
//!   link goes to the approval page ([`crate::pairing_screens`]) and shows on
//!   an administrator's device only.
//! - The page carries no Station data; every API route it calls keeps its own
//!   checks. Serving the page is not authorization.
//! - The Ed25519 device key is made with WebCrypto as non-extractable and
//!   kept in IndexedDB. Its private half never leaves the browser.
//! - Same Content Security Policy and headers as the M0 operator UI
//!   ([`crate::web_ui`]).

use axum::{
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};

use crate::web_ui::CONTENT_SECURITY_POLICY;

const INDEX_HTML: &str = include_str!("pairing_ui/index.html");
const APP_JS: &str = include_str!("pairing_ui/app.js");
const STYLE_CSS: &str = include_str!("pairing_ui/style.css");

/// Path of the pairing page on the TLS listener.
pub const PAIRING_PAGE: &str = "/pair";

/// Routes for the pairing screen. Mount on the TLS LAN app only.
pub fn build_pairing_ui_router() -> Router {
    Router::new()
        .route("/", get(root))
        .route(PAIRING_PAGE, get(index))
        .route("/pair/app.js", get(app_js))
        .route("/pair/style.css", get(style_css))
}

/// A phone opening the Station's address lands on the pairing page.
async fn root() -> Response {
    let mut response = StatusCode::SEE_OTHER.into_response();
    let headers = response.headers_mut();
    headers.insert(header::LOCATION, HeaderValue::from_static(PAIRING_PAGE));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn index() -> Response {
    asset("text/html; charset=utf-8", INDEX_HTML)
}

async fn app_js() -> Response {
    asset("text/javascript; charset=utf-8", APP_JS)
}

async fn style_css() -> Response {
    asset("text/css; charset=utf-8", STYLE_CSS)
}

fn asset(content_type: &'static str, body: &'static str) -> Response {
    let mut response = body.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    // Served over TLS only: tell the browser never to try plain HTTP here.
    headers.insert(
        header::STRICT_TRANSPORT_SECURITY,
        HeaderValue::from_static("max-age=31536000"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASSETS: [(&str, &str); 3] = [
        ("index.html", INDEX_HTML),
        ("app.js", APP_JS),
        ("style.css", STYLE_CSS),
    ];

    #[tokio::test]
    async fn serves_each_asset_with_type_and_security_headers() {
        for (name, r, ty) in [
            ("index", index().await, "text/html; charset=utf-8"),
            ("app.js", app_js().await, "text/javascript; charset=utf-8"),
            ("style.css", style_css().await, "text/css; charset=utf-8"),
        ] {
            assert_eq!(r.status(), StatusCode::OK, "{name}");
            let h = r.headers();
            assert_eq!(h[header::CONTENT_TYPE], ty, "{name}");
            assert_eq!(h[header::CONTENT_SECURITY_POLICY], CONTENT_SECURITY_POLICY);
            assert_eq!(h[header::CACHE_CONTROL], "no-store");
            assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
            assert_eq!(h[header::REFERRER_POLICY], "no-referrer");
            assert_eq!(h[header::X_FRAME_OPTIONS], "DENY");
            assert_eq!(h[header::STRICT_TRANSPORT_SECURITY], "max-age=31536000");
        }
    }

    #[tokio::test]
    async fn root_redirects_to_the_pairing_page_only() {
        let r = root().await;
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        assert_eq!(r.headers()[header::LOCATION], PAIRING_PAGE);
    }

    #[test]
    fn uses_the_operator_ui_csp() {
        assert!(CONTENT_SECURITY_POLICY.starts_with("default-src 'none'"));
        assert!(!CONTENT_SECURITY_POLICY.contains("unsafe-"));
    }

    #[test]
    fn assets_load_nothing_from_outside_the_station() {
        for (name, text) in ASSETS {
            for bad in ["http://", "https://", "//cdn", "@import", "url("] {
                assert!(!text.contains(bad), "{name} contains {bad}");
            }
        }
    }

    #[test]
    fn page_has_no_inline_script_style_or_handlers() {
        assert!(!INDEX_HTML.contains("<script>"));
        assert!(!INDEX_HTML.contains("<style"));
        assert!(!INDEX_HTML.contains(" style="));
        let lower = INDEX_HTML.to_ascii_lowercase();
        for (i, _) in lower.match_indices(" on") {
            let name: String = lower[i + 3..]
                .chars()
                .take_while(|c| c.is_ascii_alphabetic())
                .collect();
            assert!(
                !lower[i + 3 + name.len()..].starts_with('='),
                "inline handler on{name}= in index.html"
            );
        }
        assert!(INDEX_HTML.contains(r#"<script src="/pair/app.js" defer></script>"#));
        assert!(INDEX_HTML.contains(r#"<link rel="stylesheet" href="/pair/style.css">"#));
    }

    #[test]
    fn script_never_writes_html_from_data() {
        for bad in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
            "new Function",
        ] {
            assert!(!APP_JS.contains(bad), "app.js uses {bad}");
        }
        assert!(APP_JS.contains("textContent"));
    }

    #[test]
    fn device_key_is_non_extractable_ed25519_in_indexeddb() {
        // Every key generation passes extractable = false.
        let gens: Vec<_> = APP_JS.match_indices("generateKey(").collect();
        assert!(!gens.is_empty());
        for (i, _) in gens {
            let call = &APP_JS[i..i + 80];
            assert!(
                call.contains(r#"{ name: "Ed25519" }, false, ["sign", "verify"]"#),
                "generateKey not non-extractable Ed25519: {call}"
            );
        }
        // Only the public key is ever exported.
        for (i, _) in APP_JS.match_indices("exportKey(") {
            let call = &APP_JS[i..i + 40];
            assert!(
                call.contains("publicKey"),
                "exportKey on non-public key: {call}"
            );
            assert!(call.starts_with(r#"exportKey("raw""#), "{call}");
        }
        assert!(!APP_JS.contains("wrapKey"));
        assert!(!APP_JS.contains("\"jwk\"") && !APP_JS.contains("\"pkcs8\""));
        assert!(APP_JS.contains("indexedDB.open"));
        // The token stays in the tab; the key never goes to web storage.
        assert!(!APP_JS.contains("localStorage"));
        assert!(!APP_JS.contains("document.cookie"));
    }

    /// Codex P2 on #785: the page keeps a pending key as long as the
    /// longest code the Station may make, so a lost answer can be resumed.
    #[test]
    fn a_pending_key_outlives_the_longest_code() {
        let line = APP_JS
            .lines()
            .find(|l| l.starts_with("const PENDING_MS = "))
            .expect("PENDING_MS");
        let ms: i64 = line
            .trim_start_matches("const PENDING_MS = ")
            .trim_end_matches(';')
            .split('*')
            .map(|n| n.trim().parse::<i64>().unwrap())
            .product();
        assert_eq!(ms, crate::devices::PAIRING_CODE_SECONDS_MAX * 1000);
    }

    #[test]
    fn signed_message_domain_matches_the_station() {
        // devices.rs: TOKEN_DOMAIN = b"oceanmail-station-device-token-v1\0".
        assert!(APP_JS.contains(r#"const TOKEN_DOMAIN = "oceanmail-station-device-token-v1\0";"#));
        let msg = crate::devices::token_message("S", "D", &[7; 32]);
        assert!(msg.starts_with(b"oceanmail-station-device-token-v1\0S\0D\0"));
    }

    #[test]
    fn fetches_omit_credentials_and_follow_no_redirect() {
        assert!(APP_JS.contains(r#"credentials: "omit""#));
        assert!(APP_JS.contains(r#"redirect: "error""#));
        assert_eq!(APP_JS.matches("fetch(").count(), 1, "one fetch helper only");
    }

    #[test]
    fn script_calls_only_pairing_sign_in_and_own_account_routes() {
        for route in [
            "\"/api/v1/health\"",
            "\"/api/v1/devices/pair/browser\"",
            "\"/api/v1/auth/context\"",
            "\"/api/v1/devices/self/accounts\"",
            "\"/api/v1/pairing/request\"",
            "\"/challenge\"",
            "\"/token\"",
        ] {
            assert!(APP_JS.contains(route), "missing {route}");
        }
        // Every API path in the script is one of the above.
        for (i, _) in APP_JS.match_indices("\"/api/") {
            let path: String = APP_JS[i + 1..].chars().take_while(|c| *c != '"').collect();
            assert!(
                [
                    "/api/v1/health",
                    "/api/v1/devices/pair/browser",
                    "/api/v1/auth/context",
                    "/api/v1/devices/self/accounts",
                    "/api/v1/pairing/request",
                    "/api/v1/devices/"
                ]
                .contains(&path.as_str()),
                "unexpected route {path}"
            );
        }
        // GET and POST; DELETE only for this device's own grant of one
        // account (SW-02) and its own waiting pairing; PUT only for its own
        // access request (#769).
        assert!(!APP_JS.contains("\"PATCH\""), "app.js sends PATCH");
        assert_eq!(APP_JS.matches("\"DELETE\"").count(), 2);
        assert!(APP_JS.contains(r#"call("DELETE", accountRoute(account), undefined, token)"#));
        assert!(APP_JS.contains(r#"call("DELETE", ROUTES.request, undefined, token)"#));
        assert_eq!(APP_JS.matches("\"PUT\"").count(), 1);
        assert!(APP_JS.contains(r#"call("PUT", ROUTES.request, { permissions }, token)"#));
    }

    #[test]
    fn no_station_management_routes_or_links() {
        for (name, text) in ASSETS {
            for bad in [
                "/pairings",
                "/permissions",
                "/revoke",
                "/departure",
                "/api/v1/station",
                "/api/v1/queues",
                "/api/v1/security",
                "/api/v1/link",
                // The account holder's view of every device on an account
                // (password-checked) is not offered here.
                "/grants",
                "/ui/",
                "/approve",
                "/refuse",
            ] {
                assert!(!text.contains(bad), "{name} names {bad}");
            }
        }
        // One link, to the approval page (#784). It starts hidden and shows
        // only when the Station says the device is an administrator's.
        assert_eq!(INDEX_HTML.matches("<a ").count(), 1);
        assert!(INDEX_HTML.contains(r#"<p id="admin-link" hidden><a href="/pair/admin">"#));
        assert_eq!(APP_JS.matches("station_admin").count(), 1);
        assert!(APP_JS.contains(
            r#"!(ctx.status === 200 && Array.isArray(permissions) && permissions.includes("station_admin"))"#
        ));
        assert!(!INDEX_HTML.contains("<form id=\"pair-form\" action"));
    }

    /// SW-02: runs the account flow in Node with fetch and the DOM stubbed.
    /// Signed out, the account section is hidden and empty (locked).
    /// Signed in with no grant, it says account screens stay locked. The
    /// request names this device and the account before anything is sent;
    /// a 201 result names both again, the password is cleared and never
    /// kept, and the list shows each grant with a remove button that sends
    /// DELETE to that account only. Station refusals get plain messages.
    #[test]
    fn account_grant_names_device_and_account_and_stays_locked() {
        const HARNESS: &str = r##"
const vm = require("vm");
const fs = require("fs");
const nodes = {};
function make(tag) {
  const n = { tag, hidden: false, value: "", textContent: "", children: [], listeners: {}, disabled: false,
    addEventListener(t, f) { this.listeners[t] = f; }, append(...c) { this.children.push(...c); },
    replaceChildren(...c) { this.children = c; }, reset() { for (const id of ["account", "account-password"]) nodes[id].value = ""; } };
  return n;
}
const $ = (id) => nodes[id] || (nodes[id] = make(id));
for (const id of ["accounts", "pair", "paired", "unsupported"]) $(id).hidden = true;
const calls = [];
let answers = [];
const store = {};
const ctx = {
  document: { getElementById: $, createElement: make, addEventListener() {} },
  sessionStorage: { getItem: (k) => (k in store ? store[k] : null), setItem: (k, v) => { store[k] = v; }, removeItem: (k) => { delete store[k]; } },
  fetch: async (route, opts) => {
    calls.push({ route, method: opts.method, body: opts.body ? JSON.parse(opts.body) : null });
    const [status, data] = answers.shift() || [200, {}];
    return { status, json: async () => data };
  },
  window: {}, console, Date, encodeURIComponent,
};
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
const text = (n) => (n.children.length ? n.children.map((c) => c.textContent).join(" ") : n.textContent);
(async () => {
  const out = {};
  ctx.showPaired({ label: "Bridge tablet", deviceId: "dev-1" }, "ab");
  await ctx.showSession();
  out.signedOut = { hidden: $("accounts").hidden, items: $("accounts-list").children.length, calls: calls.length };
  store["oceanmail-station-device-token"] = "tok";
  answers = [[200, {}], [200, { account_grants: [] }]];
  await ctx.showSession();
  out.empty = { hidden: $("accounts").hidden, emptyShown: !$("accounts-empty").hidden, empty: $("accounts-empty").textContent };
  out.requestBlank = ctx.requestText("Bridge tablet", "");
  out.request = ctx.requestText("Bridge tablet", "alice");
  $("account").value = "alice"; $("account-password").value = "s3cret";
  answers = [[201, { account_id: "alice", permissions: ["context_read", "sent_evidence_read"] }],
    [200, { account_grants: [{ account_id: "alice", permissions: ["context_read", "sent_evidence_read"] }] }]];
  calls.length = 0;
  await ctx.addAccount({ preventDefault() {} });
  out.post = calls[0];
  out.password = $("account-password").value;
  out.result = $("account-result").textContent;
  out.items = $("accounts-list").children.map((li) => li.children.map((c) => c.textContent));
  out.emptyHidden = $("accounts-empty").hidden;
  calls.length = 0;
  answers = [[200, { account_id: "alice", removed: true }], [200, { account_grants: [] }]];
  await $("accounts-list").children[0].children[1].listeners.click();
  out.del = calls[0];
  out.removed = $("account-result").textContent;
  // #438 review N2, N3: already gone (removed: false), and a 503.
  answers = [[200, { account_id: "alice", removed: false }], [200, { account_grants: [] }]];
  await ctx.removeAccount("alice");
  out.notRemoved = $("account-result").textContent;
  answers = [[503, { error: "service_unavailable" }], [200, { account_grants: [] }]];
  await ctx.removeAccount("alice");
  out.removeBusy = $("account-error").textContent;
  const errors = {};
  for (const [status, data] of [[403, { error: "account_credential_rejected" }], [429, {}], [409, {}],
    [503, { error: "account_verification_not_configured" }], [503, { error: "service_unavailable" }]]) {
    $("account").value = "alice"; $("account-password").value = "x";
    answers = [[status, data]];
    await ctx.addAccount({ preventDefault() {} });
    errors[status + (data.error || "")] = $("account-error").textContent;
  }
  out.errors = errors;
  calls.length = 0;
  $("account").value = "bad name"; $("account-password").value = "x";
  await ctx.addAccount({ preventDefault() {} });
  out.invalid = { error: $("account-error").textContent, calls: calls.length, password: $("account-password").value };
  delete store["oceanmail-station-device-token"];
  await ctx.showSession();
  out.locked = { hidden: $("accounts").hidden, items: $("accounts-list").children.length };
  // #438 review N1: Forget while signed in with a grant shown locks the
  // section; the pair screen does not hide it on its own.
  store["oceanmail-station-device-token"] = "tok";
  answers = [[200, {}], [200, { account_grants: [{ account_id: "alice", permissions: ["context_read"] }] }]];
  await ctx.showSession();
  out.beforeForget = { hidden: $("accounts").hidden, items: $("accounts-list").children.length };
  let forgotten = false;
  await ctx.forget(async () => { forgotten = true; });
  out.forgot = { hidden: $("accounts").hidden, items: $("accounts-list").children.length,
    token: "oceanmail-station-device-token" in store, forgotten, pairShown: !$("pair").hidden };
  process.stdout.write(JSON.stringify(out));
})();
"##;
        use std::io::Write;
        use std::process::{Command, Stdio};
        let child = Command::new("node")
            .args(["-e", HARNESS])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(err) => {
                assert!(
                    std::env::var_os("CI").is_none(),
                    "node is required in CI: {err}"
                );
                eprintln!("skipping: node not available ({err})");
                return;
            }
        };
        child
            .stdin
            .take()
            .unwrap()
            .write_all(APP_JS.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let out: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            out["signedOut"],
            serde_json::json!({ "hidden": true, "items": 0, "calls": 0 })
        );
        assert_eq!(out["empty"]["hidden"], false);
        assert_eq!(out["empty"]["emptyShown"], true);
        assert!(out["empty"]["empty"]
            .as_str()
            .unwrap()
            .contains("Account screens stay locked until you add one."));
        let request = out["request"].as_str().unwrap();
        assert!(
            request.contains("\u{201c}Bridge tablet\u{201d}")
                && request.contains("\u{201c}alice\u{201d}"),
            "{request}"
        );
        assert!(!out["requestBlank"].as_str().unwrap().contains("Bridge"));
        assert_eq!(
            out["post"],
            serde_json::json!({ "route": "/api/v1/devices/self/accounts", "method": "POST",
                "body": { "account": "alice", "password": "s3cret" } })
        );
        assert_eq!(out["password"], "");
        assert_eq!(
            out["result"],
            "Added: the device \u{201c}Bridge tablet\u{201d} can now read \u{201c}alice\u{201d}."
        );
        assert_eq!(
            out["items"],
            serde_json::json!([[
                "\u{201c}Bridge tablet\u{201d} can use \u{201c}alice\u{201d}: account details, sent-message evidence.",
                "Remove alice"
            ]])
        );
        assert_eq!(out["emptyHidden"], true);
        assert_eq!(
            out["del"],
            serde_json::json!({ "route": "/api/v1/devices/self/accounts/alice", "method": "DELETE", "body": null })
        );
        assert!(out["removed"]
            .as_str()
            .unwrap()
            .contains("no longer reads \u{201c}alice\u{201d}"));
        let errors = &out["errors"];
        assert_eq!(
            errors["403account_credential_rejected"],
            "The Station did not accept that account and password."
        );
        assert!(errors["429"]
            .as_str()
            .unwrap()
            .starts_with("Too many wrong passwords"));
        assert_eq!(errors["409"], "That account has left this Station.");
        assert!(errors["503account_verification_not_configured"]
            .as_str()
            .unwrap()
            .contains("can't check mail passwords"));
        assert_eq!(
            errors["503service_unavailable"],
            "The Station can't check passwords right now. Try again in a few minutes."
        );
        assert_eq!(
            out["notRemoved"],
            "Nothing to remove: the device \u{201c}Bridge tablet\u{201d} had no grant for \u{201c}alice\u{201d}."
        );
        assert_eq!(
            out["removeBusy"],
            "The Station could not remove alice right now. Try again in a few minutes."
        );
        assert_eq!(out["invalid"]["calls"], 0);
        assert_eq!(out["invalid"]["password"], "");
        assert_eq!(
            out["locked"],
            serde_json::json!({ "hidden": true, "items": 0 })
        );
        assert_eq!(
            out["beforeForget"],
            serde_json::json!({ "hidden": false, "items": 1 })
        );
        assert_eq!(
            out["forgot"],
            serde_json::json!({ "hidden": true, "items": 0, "token": false, "forgotten": true, "pairShown": true })
        );
    }

    /// Station #129: "Signed in" only when the Station confirms the session
    /// (200, or 403 with no Station permissions yet). No answer (status 0),
    /// a 5xx or any other status shows an unconfirmed state, keeps the
    /// token, keeps sign-out, and leaves the account screens locked without
    /// asking for them. A 401 still drops the token. Runs `showSession` in
    /// Node with fetch and the DOM stubbed, as the test above.
    #[test]
    fn session_shows_signed_in_only_when_the_station_confirms_it() {
        const HARNESS: &str = r##"
const vm = require("vm");
const fs = require("fs");
const nodes = {};
function make(tag) {
  return { tag, hidden: false, value: "", textContent: "", children: [], listeners: {},
    addEventListener(t, f) { this.listeners[t] = f; }, append(...c) { this.children.push(...c); },
    replaceChildren(...c) { this.children = c; } };
}
const $ = (id) => nodes[id] || (nodes[id] = make(id));
const calls = [];
let answers = [];
const store = {};
const ctx = {
  document: { getElementById: $, createElement: make, addEventListener() {} },
  sessionStorage: { getItem: (k) => (k in store ? store[k] : null), setItem: (k, v) => { store[k] = v; }, removeItem: (k) => { delete store[k]; } },
  fetch: async (route, opts) => {
    calls.push(route);
    const [status, data] = answers.shift() || [200, {}];
    if (status === 0) throw new TypeError("Failed to fetch");
    return { status, json: async () => data };
  },
  window: {}, console, Date, encodeURIComponent,
};
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
(async () => {
  const out = {};
  ctx.showPaired({ label: "Bridge tablet", deviceId: "dev-1" }, "ab");
  for (const status of [200, 403, 0, 500, 503, 404, 401]) {
    store["oceanmail-station-device-token"] = "tok";
    $("accounts").hidden = true;
    calls.length = 0;
    answers = [[status, {}], [200, { account_grants: [] }]];
    await ctx.showSession(1700000000);
    out[status] = {
      text: $("session-state").textContent,
      token: "oceanmail-station-device-token" in store,
      signOut: !$("sign-out").hidden,
      accountsShown: !$("accounts").hidden,
      calls: calls.length,
    };
  }
  process.stdout.write(JSON.stringify(out));
})();
"##;
        use std::io::Write;
        use std::process::{Command, Stdio};
        let child = Command::new("node")
            .args(["-e", HARNESS])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(err) => {
                assert!(
                    std::env::var_os("CI").is_none(),
                    "node is required in CI: {err}"
                );
                eprintln!("skipping: node not available ({err})");
                return;
            }
        };
        child
            .stdin
            .take()
            .unwrap()
            .write_all(APP_JS.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let out: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        // Confirmed: signed in, and the accounts are read (a second call).
        for status in ["200", "403"] {
            let s = &out[status];
            assert!(
                s["text"].as_str().unwrap().starts_with("Signed in until "),
                "{status}: {s}"
            );
            assert_eq!(
                (&s["token"], &s["signOut"], &s["accountsShown"], &s["calls"]),
                (
                    &serde_json::json!(true),
                    &serde_json::json!(true),
                    &serde_json::json!(true),
                    &serde_json::json!(2)
                ),
                "{status}: {s}"
            );
        }
        assert!(out["403"]["text"]
            .as_str()
            .unwrap()
            .ends_with("No Station permissions yet."));
        // Unconfirmed: never "Signed in", token and sign-out kept, accounts
        // locked and not even asked for.
        for (status, text) in [
            ("0", "Station not reachable; session not confirmed."),
            ("500", "Station answered 500; session not confirmed."),
            ("503", "Station answered 503; session not confirmed."),
            ("404", "Station answered 404; session not confirmed."),
        ] {
            assert_eq!(
                out[status],
                serde_json::json!({
                    "text": text, "token": true, "signOut": true,
                    "accountsShown": false, "calls": 1,
                }),
                "{status}"
            );
        }
        // 401, and not a waiting device (#769: it asks once): the token is
        // dropped and the page is signed out.
        assert_eq!(
            out["401"],
            serde_json::json!({
                "text": "Not signed in", "token": false, "signOut": false,
                "accountsShown": false, "calls": 2,
            })
        );
    }

    /// Station #769: a waiting device's session answers 401 on the context
    /// route; the page then reads its own request and shows that it waits,
    /// with the access it asked for ticked, never "Signed in" to accounts.
    /// Changing the request sends PUT with the ticked access only; Withdraw
    /// sends DELETE and forgets the key. Station administration is never
    /// offered. Runs in Node with fetch and the DOM stubbed.
    #[test]
    fn a_waiting_device_shows_its_request_and_can_withdraw() {
        const HARNESS: &str = r##"
const vm = require("vm");
const fs = require("fs");
const nodes = {};
function make(tag) {
  return { tag, hidden: false, value: "", textContent: "", checked: false, children: [], listeners: {},
    addEventListener(t, f) { this.listeners[t] = f; }, append(...c) { this.children.push(...c); },
    replaceChildren(...c) { this.children = c; } };
}
const $ = (id) => nodes[id] || (nodes[id] = make(id));
const calls = [];
let answers = [];
const store = {};
const ctx = {
  document: { getElementById: $, createElement: make, addEventListener() {} },
  sessionStorage: { getItem: (k) => (k in store ? store[k] : null), setItem: (k, v) => { store[k] = v; }, removeItem: (k) => { delete store[k]; } },
  fetch: async (route, opts) => {
    calls.push({ route, method: opts.method, body: opts.body === undefined ? null : JSON.parse(opts.body) });
    const [status, data] = answers.shift() || [200, {}];
    return { status, json: async () => data };
  },
  window: {}, console, Date, encodeURIComponent, Array, Number,
};
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
const view = () => ({
  waiting: !$("waiting").hidden, accounts: !$("accounts").hidden, session: $("session-state").textContent,
  signOut: !$("sign-out").hidden, token: "oceanmail-station-device-token" in store,
  boxes: $("waiting-access").children.map((l) => [l.children[0].value, l.children[0].checked, l.children[1].textContent]),
  state: $("waiting-state").textContent, until: $("waiting-until").textContent !== "",
});
const waiting = (asked) => ({ state: "waiting_for_approval", requested_permissions: asked, removed_at_unix: 1700600000 });
(async () => {
  const out = {};
  ctx.showPaired({ label: "Bridge tablet", deviceId: "dev-1" }, "ab");
  store["oceanmail-station-device-token"] = "tok";
  answers = [[401, {}], [200, waiting(["station_status_read"])]];
  await ctx.showSession(1700000000);
  out.shown = view();
  out.shownCalls = calls.map((c) => c.route + " " + c.method);

  calls.length = 0;
  $("waiting-access").children[0].children[0].checked = true;
  answers = [[200, waiting(["auth_context_read", "station_status_read"])]];
  await ctx.changeRequest({ preventDefault() {} });
  out.put = calls.slice();
  out.changed = view();

  calls.length = 0;
  answers = [[500, {}]];
  await ctx.changeRequest({ preventDefault() {} });
  out.refused = $("waiting-error").textContent;

  // 401 with an answer that is not a waiting state: signed out, as before.
  calls.length = 0;
  answers = [[401, {}], [200, { state: "approved" }]];
  await ctx.showSession();
  out.notWaiting = view();

  store["oceanmail-station-device-token"] = "tok";
  answers = [[401, {}], [200, waiting([])]];
  await ctx.showSession();
  calls.length = 0;
  let forgot = false;
  answers = [[200, { withdrawn: true }]];
  await ctx.withdraw(async () => { forgot = true; });
  out.withdraw = { calls: calls.slice(), forgot, token: "oceanmail-station-device-token" in store,
    pairShown: !$("pair").hidden, waiting: !$("waiting").hidden, said: $("pair-error").textContent };
  process.stdout.write(JSON.stringify(out));
})();
"##;
        use std::io::Write;
        use std::process::{Command, Stdio};
        let child = Command::new("node")
            .args(["-e", HARNESS])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(err) => {
                assert!(
                    std::env::var_os("CI").is_none(),
                    "node is required in CI: {err}"
                );
                eprintln!("skipping: node not available ({err})");
                return;
            }
        };
        child
            .stdin
            .take()
            .unwrap()
            .write_all(APP_JS.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let out: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let shown = &out["shown"];
        assert_eq!(shown["waiting"], true, "{out}");
        assert_eq!(shown["accounts"], false);
        assert_eq!(shown["session"], "Signed in, waiting for approval.");
        assert_eq!(shown["signOut"], true);
        assert_eq!(shown["token"], true);
        assert_eq!(shown["until"], true);
        assert_eq!(
            out["shownCalls"],
            serde_json::json!(["/api/v1/auth/context GET", "/api/v1/pairing/request GET"])
        );
        let boxes = shown["boxes"].as_array().unwrap();
        let offered: Vec<&str> = boxes.iter().map(|b| b[0].as_str().unwrap()).collect();
        assert_eq!(
            offered,
            [
                "auth_context_read",
                "station_status_read",
                "outbound_evidence_read"
            ],
            "administration is never offered"
        );
        let ticked: Vec<bool> = boxes.iter().map(|b| b[1].as_bool().unwrap()).collect();
        assert_eq!(ticked, [false, true, false]);
        assert_eq!(
            shown["state"],
            "Asked for: See the Station's status. An administrator decides what this device gets."
        );

        assert_eq!(
            out["put"],
            serde_json::json!([{ "route": "/api/v1/pairing/request", "method": "PUT",
                "body": { "permissions": ["auth_context_read", "station_status_read"] } }])
        );
        assert_eq!(out["changed"]["boxes"][0][1], true);
        assert_eq!(
            out["refused"],
            "The Station did not take the request (500)."
        );

        assert_eq!(out["notWaiting"]["waiting"], false);
        assert_eq!(out["notWaiting"]["token"], false);
        assert_eq!(out["notWaiting"]["session"], "Not signed in");

        let w = &out["withdraw"];
        assert_eq!(
            w["calls"],
            serde_json::json!([{ "route": "/api/v1/pairing/request", "method": "DELETE", "body": null }])
        );
        assert_eq!(
            (&w["forgot"], &w["token"], &w["pairShown"], &w["waiting"]),
            (
                &serde_json::json!(true),
                &serde_json::json!(false),
                &serde_json::json!(true),
                &serde_json::json!(false)
            )
        );
        assert_eq!(
            w["said"],
            "This device withdrew its pairing and forgot its key."
        );
    }

    /// Station #718: an answer that comes back after the session is gone
    /// is dropped. The accounts answer is held while the user signs out
    /// (and, separately, presses Forget); when it arrives the account
    /// section stays hidden and empty. The same for the context answer of
    /// `showSession`: after sign-out it neither says "Signed in" nor asks
    /// for the accounts. A new sign-in meanwhile does not take the old
    /// session's answer either. Runs in Node with fetch and the DOM stubbed,
    /// as the tests above, with each answer held until the test releases it.
    #[test]
    fn a_late_answer_after_sign_out_or_forget_is_dropped() {
        const HARNESS: &str = r##"
const vm = require("vm");
const fs = require("fs");
const nodes = {};
function make(tag) {
  return { tag, hidden: false, value: "", textContent: "", children: [], listeners: {},
    addEventListener(t, f) { this.listeners[t] = f; }, append(...c) { this.children.push(...c); },
    replaceChildren(...c) { this.children = c; } };
}
const $ = (id) => nodes[id] || (nodes[id] = make(id));
const calls = [];
const held = [];
const store = {};
const ctx = {
  document: { getElementById: $, createElement: make, addEventListener() {} },
  sessionStorage: { getItem: (k) => (k in store ? store[k] : null), setItem: (k, v) => { store[k] = v; }, removeItem: (k) => { delete store[k]; } },
  // Every answer waits until the test calls release(status, data).
  fetch: (route) => {
    calls.push(route);
    return new Promise((resolve) => held.push(resolve));
  },
  window: {}, console, Date, encodeURIComponent,
};
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
const KEY = "oceanmail-station-device-token";
const GRANTS = { account_grants: [{ account_id: "alice", permissions: ["context_read"] }] };
const tick = () => new Promise((r) => setImmediate(r));
async function release(status, data) {
  while (!held.length) await tick();
  held.shift()({ status, json: async () => data });
  for (let i = 0; i < 5; i++) await tick();
}
// What the sign-out button does (app.js wires it on DOMContentLoaded,
// which this stub never fires).
function signOut() {
  delete store[KEY];
  ctx.showSession();
}
const section = () => ({ hidden: $("accounts").hidden, items: $("accounts-list").children.length });
function reset() {
  $("accounts").hidden = true;
  $("accounts-list").replaceChildren();
  calls.length = 0;
}
(async () => {
  const out = {};
  ctx.showPaired({ label: "Bridge tablet", deviceId: "dev-1" }, "ab");

  // 1. Sign out while the accounts answer is in flight.
  reset();
  store[KEY] = "tok";
  const a = ctx.showAccounts();
  while (!held.length) await tick();
  signOut();
  await release(200, GRANTS);
  await a;
  out.signOut = { ...section(), state: $("session-state").textContent };

  // 2. Forget while the accounts answer is in flight.
  reset();
  store[KEY] = "tok";
  const b = ctx.showAccounts();
  while (!held.length) await tick();
  await ctx.forget(async () => {});
  await release(200, GRANTS);
  await b;
  out.forget = section();

  // 3. Sign out while the context answer of showSession is in flight.
  reset();
  store[KEY] = "tok";
  const c = ctx.showSession();
  while (!held.length) await tick();
  signOut();
  await release(200, {});
  await c;
  out.session = { ...section(), state: $("session-state").textContent,
    signOut: !$("sign-out").hidden, calls: calls.slice() };

  // 4. A new sign-in while the old session's accounts answer is in flight:
  //    the old answer (a 401) does not drop the new token.
  reset();
  store[KEY] = "old";
  const d = ctx.showAccounts();
  while (!held.length) await tick();
  store[KEY] = "new";
  await release(401, {});
  await d;
  out.newSession = { ...section(), token: store[KEY] };

  // 5. Still signed in when the answer comes: shown as before.
  reset();
  store[KEY] = "tok";
  const e = ctx.showAccounts();
  await release(200, GRANTS);
  await e;
  out.current = section();
  process.stdout.write(JSON.stringify(out));
})();
"##;
        use std::io::Write;
        use std::process::{Command, Stdio};
        let child = Command::new("node")
            .args(["-e", HARNESS])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(err) => {
                assert!(
                    std::env::var_os("CI").is_none(),
                    "node is required in CI: {err}"
                );
                eprintln!("skipping: node not available ({err})");
                return;
            }
        };
        child
            .stdin
            .take()
            .unwrap()
            .write_all(APP_JS.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let out: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            out["signOut"],
            serde_json::json!({ "hidden": true, "items": 0, "state": "Not signed in" })
        );
        assert_eq!(
            out["forget"],
            serde_json::json!({ "hidden": true, "items": 0 })
        );
        assert_eq!(
            out["session"],
            serde_json::json!({ "hidden": true, "items": 0, "state": "Not signed in",
                "signOut": false, "calls": ["/api/v1/auth/context"] })
        );
        assert_eq!(
            out["newSession"],
            serde_json::json!({ "hidden": true, "items": 0, "token": "new" })
        );
        assert_eq!(
            out["current"],
            serde_json::json!({ "hidden": false, "items": 1 })
        );
    }

    /// Station #146: the browser saves its key before it sends the code.
    /// A browser that cannot save one never sends the code. A pairing whose
    /// device record could not be saved finishes on the next try with the
    /// same code and the same saved key, and the pending key is then gone.
    /// Pending keys are per code, so another tab's stays; a refused code's
    /// key is dropped, and one older than the code's 5 minutes is replaced.
    /// Runs `pair` in Node with a stub IndexedDB whose writes can fail, real
    /// WebCrypto, and fetch stubbed.
    #[test]
    fn pairing_saves_the_key_first_and_resumes_with_it() {
        const HARNESS: &str = r##"
const vm = require("vm");
const fs = require("fs");
const nodes = {};
function make(tag) {
  return { tag, hidden: false, disabled: false, value: "", textContent: "", children: [], listeners: {},
    addEventListener(t, f) { this.listeners[t] = f; }, append(...c) { this.children.push(...c); },
    replaceChildren(...c) { this.children = c; }, reset() { nodes.code.value = ""; nodes.label.value = ""; } };
}
const $ = (id) => nodes[id] || (nodes[id] = make(id));
// IndexedDB stub: one object store; a transaction applies its writes only
// when it completes, and aborts as a whole when `failWrite(key)` says so.
const data = new Map();
let failWrite = () => false;
let turn = Promise.resolve();
const indexedDB = {
  open() {
    const req = {};
    const db = {
      close() {},
      // Transactions run one at a time, as IndexedDB runs overlapping
      // read-write transactions on one store: each sees the last one's
      // commit. Requests run in order when the transaction gets its turn,
      // each onsuccess before the next request.
      transaction() {
        let staged = null;
        const writes = [];
        const ops = [];
        const tx = {};
        const request = (fn) => {
          const req = {};
          ops.push(() => {
            req.result = fn();
            if (req.onsuccess) req.onsuccess();
          });
          return req;
        };
        tx.objectStore = () => ({
          get: (k) => request(() => staged.get(k)),
          getAll: () => request(() => [...staged.values()]),
          put: (v, k) => request(() => { writes.push(k); staged.set(k, v); return k; }),
          delete: (k) => request(() => { writes.push(k); staged.delete(k); }),
        });
        turn = turn.then(() => new Promise((done) => setTimeout(() => {
          staged = new Map(data);
          while (ops.length) ops.shift()();
          if (writes.some((k) => failWrite(k))) {
            tx.error = { name: "QuotaExceededError" };
            tx.onabort();
          } else {
            data.clear();
            for (const [k, v] of staged) data.set(k, v);
            tx.oncomplete();
          }
          done();
        }, 0)));
        return tx;
      },
    };
    setTimeout(() => { req.result = db; req.onsuccess(); }, 0);
    return req;
  },
};
const calls = [];
let answers = [];
const ctx = {
  document: { getElementById: $, createElement: make, addEventListener() {} },
  sessionStorage: { getItem: () => null, setItem() {}, removeItem() {} },
  fetch: async (route, opts) => {
    calls.push({ route, body: opts.body ? JSON.parse(opts.body) : null });
    const [status, d] = answers.shift() || [0, null];
    if (status === 0) throw new TypeError("Failed to fetch");
    return { status, json: async () => d };
  },
  indexedDB, crypto: require("crypto").webcrypto, TextEncoder,
  window: {}, console, Date, encodeURIComponent, setTimeout,
};
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
vm.runInContext('stationId = "station-a";', ctx);
const pairCalls = () => calls.filter((c) => c.route === "/api/v1/devices/pair/browser");
async function submit() {
  $("code").value = "abcde-12345";
  $("label").value = "Bridge tablet";
  calls.length = 0;
  await ctx.pair({ preventDefault() {} });
  return { error: $("pair-error").textContent, posts: pairCalls().map((c) => c.body.public_key) };
}
(async () => {
  const out = {};
  // 1. Nothing can be saved: the code is never sent.
  failWrite = () => true;
  out.noStorage = await submit();
  out.noStorage.stored = [...data.keys()];
  // 2. The key saves, the device record does not: paired on the Station,
  //    the key kept as pending for this code.
  failWrite = (k) => k === "current";
  answers = [[201, { device_id: "dev-1", station_id: "station-a" }]];
  out.recordLost = await submit();
  out.recordLost.stored = [...data.keys()];
  // Another tab saved a key for another code meanwhile (#518 review).
  const otherTab = { pending: true, stationId: "station-a", code: "FGHJK67890", label: "Phone", savedAt: Date.now() };
  data.set("pending:FGHJK67890", otherTab);
  // 3. Same code again, storage back, another name typed: the same key is
  //    sent, and the device is saved under that key with the Station's
  //    name; this code's pending entry is gone, the other tab's stays.
  failWrite = () => false;
  answers = [[201, { device_id: "dev-1", station_id: "station-a", label: "Bridge tablet" }]];
  $("code").value = "abcde-12345";
  $("label").value = "Renamed";
  calls.length = 0;
  await ctx.pair({ preventDefault() {} });
  out.resumed = { error: $("pair-error").textContent, posts: pairCalls().map((c) => c.body.public_key) };
  out.resumed.label = data.get("current") && data.get("current").label;
  out.resumed.shownLabel = $("paired-label").textContent;
  const rec = data.get("current");
  out.resumed.stored = [...data.keys()].sort();
  out.resumed.deviceId = rec && rec.deviceId;
  out.resumed.savedKey = rec ? Buffer.from(await ctx.crypto.subtle.exportKey("raw", rec.publicKey)).toString("hex") : null;
  out.resumed.paired = $("paired-device").textContent;
  out.resumed.button = $("pair-submit").disabled;
  out.resumed.otherTabKept = data.get("pending:FGHJK67890") === otherTab;
  data.delete("pending:FGHJK67890");
  // 4. A different code makes a new key, never touches the saved device,
  //    and a refusal (403) drops that code's pending key.
  answers = [[403, {}]];
  const before = data.get("current");
  calls.length = 0;
  $("code").value = "abcde-67890";
  $("label").value = "Bridge tablet";
  await ctx.pair({ preventDefault() {} });
  out.otherCode = {
    posts: pairCalls().map((c) => c.body.public_key),
    currentKept: data.get("current") === before,
    stored: [...data.keys()].sort(),
  };
  // 5. A pending key older than the longest code (an hour, #785) is not
  // used again; at 59 minutes it still is.
  answers = [[500, {}]];
  calls.length = 0;
  $("code").value = "abcde-12345";
  await ctx.pair({ preventDefault() {} });
  const kept = data.get("pending:ABCDE12345");
  kept.savedAt -= 59 * 60 * 1000;
  const keptKey = pairCalls()[0].body.public_key;
  answers = [[500, {}]];
  calls.length = 0;
  await ctx.pair({ preventDefault() {} });
  out.notStale = { first: keptKey, second: pairCalls()[0].body.public_key };
  data.get("pending:ABCDE12345").savedAt -= 2 * 60 * 1000;
  const staleKey = pairCalls()[0].body.public_key;
  answers = [[500, {}]];
  calls.length = 0;
  await ctx.pair({ preventDefault() {} });
  out.stale = { first: staleKey, second: pairCalls()[0].body.public_key,
                fresh: Date.now() - data.get("pending:ABCDE12345").savedAt < 60000 };
  // 6. Two submissions of one code at once (two tabs): one key for both.
  data.clear();
  answers = [[500, {}], [500, {}]];
  calls.length = 0;
  $("code").value = "hjkmn-12345";
  $("label").value = "Tab";
  await Promise.all([ctx.pair({ preventDefault() {} }), ctx.pair({ preventDefault() {} })]);
  out.sameCode = { keys: [...new Set(pairCalls().map((c) => c.body.public_key))].length,
                   posts: pairCalls().length, stored: [...data.keys()] };
  process.stdout.write(JSON.stringify(out));
})().catch((e) => { console.error(e); process.exit(1); });
"##;
        use std::io::Write;
        use std::process::{Command, Stdio};
        let child = Command::new("node")
            .args(["-e", HARNESS])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(err) => {
                assert!(
                    std::env::var_os("CI").is_none(),
                    "node is required in CI: {err}"
                );
                eprintln!("skipping: node not available ({err})");
                return;
            }
        };
        child
            .stdin
            .take()
            .unwrap()
            .write_all(APP_JS.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let out: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();

        // No storage: nothing sent, nothing kept, and the page says the code
        // is still good.
        assert_eq!(out["noStorage"]["posts"], serde_json::json!([]), "{out}");
        assert_eq!(out["noStorage"]["stored"], serde_json::json!([]));
        assert!(out["noStorage"]["error"]
            .as_str()
            .unwrap()
            .contains("the code was not used"));

        // Paired, record not saved: one request, key kept as pending.
        let posts = out["recordLost"]["posts"].as_array().unwrap();
        assert_eq!(posts.len(), 1, "{out}");
        let key = posts[0].as_str().unwrap();
        assert_eq!(key.len(), 64);
        assert_eq!(
            out["recordLost"]["stored"],
            serde_json::json!(["pending:ABCDE12345"])
        );
        assert!(out["recordLost"]["error"]
            .as_str()
            .unwrap()
            .contains("Press Pair again with the same code"));

        // Same code again: the same key, the device saved under it, this
        // code's pending key gone and another tab's kept.
        let r = &out["resumed"];
        assert_eq!(r["posts"], serde_json::json!([key]), "{out}");
        assert_eq!(
            r["stored"],
            serde_json::json!(["current", "pending:FGHJK67890"])
        );
        assert_eq!(r["otherTabKept"], true);
        assert_eq!(r["deviceId"], "dev-1");
        assert_eq!(r["savedKey"], key);
        assert_eq!(r["paired"], "dev-1");
        assert_eq!(r["label"], "Bridge tablet", "the Station's name wins");
        assert_eq!(r["shownLabel"], "Bridge tablet");
        assert_eq!(r["error"], "");
        assert_eq!(r["button"], false);

        // Another code: a new key; the saved device stays; refused, so its
        // pending key is dropped.
        let o = &out["otherCode"];
        let other = o["posts"].as_array().unwrap();
        assert_eq!(other.len(), 1, "{out}");
        assert_ne!(other[0].as_str().unwrap(), key);
        assert_eq!(o["currentKept"], true);
        assert_eq!(o["stored"], serde_json::json!(["current"]));

        // Two submissions of one code at once share one saved key.
        assert_eq!(
            out["sameCode"],
            serde_json::json!({"keys": 1, "posts": 2, "stored": ["pending:HJKMN12345"]}),
            "{out}"
        );

        // A pending key within the longest code's lifetime is reused.
        let kept = &out["notStale"];
        assert_eq!(kept["first"], kept["second"], "{out}");
        // A pending key past it is replaced, not reused.
        let st = &out["stale"];
        assert_ne!(st["first"], st["second"], "{out}");
        assert_eq!(st["fresh"], true);
    }
}
