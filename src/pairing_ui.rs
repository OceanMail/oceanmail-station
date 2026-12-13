//! Crew-device pairing screen (SW-01, ADR-013).
//!
//! Static assets compiled into the binary and served on the **TLS LAN
//! listener only**: never on the plain-HTTP loopback listener, so the page
//! (and the device key it makes) is only ever reached over TLS. This is the
//! first web page on the LAN listener, so it is kept narrow:
//!
//! - It offers pairing and device sign-in only. It names no Station
//!   management route (device admin, pairing-code creation, account
//!   departure, loopback diagnostics) and links nowhere else.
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
    fn script_calls_only_pairing_and_sign_in_routes() {
        for route in [
            "\"/api/v1/health\"",
            "\"/api/v1/devices/pair\"",
            "\"/api/v1/auth/context\"",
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
                    "/api/v1/devices/pair",
                    "/api/v1/auth/context",
                    "/api/v1/devices/"
                ]
                .contains(&path.as_str()),
                "unexpected route {path}"
            );
        }
        // Only GET and POST.
        for method in ["\"PUT\"", "\"DELETE\"", "\"PATCH\""] {
            assert!(!APP_JS.contains(method), "app.js sends {method}");
        }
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
                "/self/accounts",
                "/ui/",
                "station_admin",
            ] {
                assert!(!text.contains(bad), "{name} names {bad}");
            }
        }
        // The page has no links at all.
        assert!(!INDEX_HTML.contains("<a "));
        assert!(!INDEX_HTML.contains("<form id=\"pair-form\" action"));
    }
}
