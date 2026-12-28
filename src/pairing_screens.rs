//! Screens for code-first pairing (station #784, ADR-013 owner amendments
//! 2026-12-22/23, sections A and D).
//!
//! Two pages that share one script for codes ([`CODES_JS`]):
//!
//! - **The Station's display**, `/pair-device` on the loopback listener
//!   only: "Pair device" makes a code and shows it with the time left, then
//!   the name of the device that used it. No sign-in: a loopback request
//!   without credentials counts as the display, and can only make, read and
//!   cancel codes.
//! - **The administrator's page**, `/pair/admin` on the TLS LAN listener
//!   only: lists the waiting devices, with a tick box per permission, and
//!   approves or refuses each one. It also makes codes, for a Station
//!   without a screen. It uses the device session of the pairing page
//!   ([`crate::pairing_ui`]) in the same browser tab.
//!
//! They are apart from the operator UI ([`crate::web_ui`]), which stays
//! read-only. The pages carry no Station data, and serving them is not
//! authorization: every route they call keeps its own checks.

use crate::web_ui::asset;
use axum::{
    http::{header, HeaderValue},
    response::Response,
    routing::get,
    Router,
};

const CODES_JS: &str = include_str!("pairing_screens/codes.js");
const DISPLAY_JS: &str = include_str!("pairing_screens/display.js");
const DISPLAY_HTML: &str = include_str!("pairing_screens/display.html");
const ADMIN_JS: &str = include_str!("pairing_screens/admin.js");
const ADMIN_HTML: &str = include_str!("pairing_screens/admin.html");
const STYLE_CSS: &str = include_str!("pairing_screens/style.css");

/// The Station display's page, on the loopback listener.
pub const DISPLAY_PAGE: &str = "/pair-device";
/// The administrator's page, on the TLS LAN listener.
pub const ADMIN_PAGE: &str = "/pair/admin";

const HTML: &str = "text/html; charset=utf-8";
const JS: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";

/// The Station display. Mount on the loopback app only.
pub fn build_display_router() -> Router {
    Router::new()
        .route(DISPLAY_PAGE, get(|| async { asset(HTML, DISPLAY_HTML) }))
        .route(
            "/pair-device/codes.js",
            get(|| async { asset(JS, CODES_JS) }),
        )
        .route(
            "/pair-device/display.js",
            get(|| async { asset(JS, DISPLAY_JS) }),
        )
        .route(
            "/pair-device/style.css",
            get(|| async { asset(CSS, STYLE_CSS) }),
        )
}

/// The administrator's page. Mount on the TLS LAN app only.
pub fn build_admin_router() -> Router {
    Router::new()
        .route(ADMIN_PAGE, get(|| async { tls_asset(HTML, ADMIN_HTML) }))
        .route(
            "/pair/admin/codes.js",
            get(|| async { tls_asset(JS, CODES_JS) }),
        )
        .route(
            "/pair/admin/admin.js",
            get(|| async { tls_asset(JS, ADMIN_JS) }),
        )
        .route(
            "/pair/admin/style.css",
            get(|| async { tls_asset(CSS, STYLE_CSS) }),
        )
}

/// Served over TLS only: tell the browser never to try plain HTTP here.
fn tls_asset(content_type: &'static str, body: &'static str) -> Response {
    let mut response = asset(content_type, body);
    response.headers_mut().insert(
        header::STRICT_TRANSPORT_SECURITY,
        HeaderValue::from_static("max-age=31536000"),
    );
    response
}

#[cfg(test)]
mod tests;
