//! Built-in Station web UI, first preview (M0): operator overview and
//! compact watch.
//!
//! Static assets compiled into the binary and served on the **loopback
//! listener only** (never on the ADR-013 TLS LAN listener). The page itself
//! carries no Station data: it reads the existing JSON routes with the
//! operator's bearer credential, so every data route keeps its own
//! authentication and permission check. Serving the page is not
//! authorization.
//!
//! No external resources: no CDN, fonts, maps or analytics. The Content
//! Security Policy allows same-origin script, style and fetch only.

use axum::{
    http::{header, HeaderValue},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};

const INDEX_HTML: &str = include_str!("web_ui/index.html");
const APP_JS: &str = include_str!("web_ui/app.js");
const STYLE_CSS: &str = include_str!("web_ui/style.css");

/// Same-origin only. `connect-src 'self'` limits the page's fetches to this
/// Station; `frame-ancestors 'none'` stops another site from framing it.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; \
style-src 'self'; connect-src 'self'; img-src 'self'; base-uri 'none'; \
form-action 'none'; frame-ancestors 'none'";

/// Routes for the web UI. Mount on the loopback app only.
pub fn build_web_ui_router() -> Router {
    Router::new()
        .route("/", get(index))
        .route("/ui/app.js", get(app_js))
        .route("/ui/style.css", get(style_css))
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
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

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
        }
    }

    #[test]
    fn csp_allows_no_inline_script_and_no_other_origin() {
        assert!(!CONTENT_SECURITY_POLICY.contains("unsafe-inline"));
        assert!(!CONTENT_SECURITY_POLICY.contains("unsafe-eval"));
        assert!(!CONTENT_SECURITY_POLICY.contains("http"));
        assert!(CONTENT_SECURITY_POLICY.starts_with("default-src 'none'"));
    }

    #[test]
    fn assets_load_nothing_from_outside_the_station() {
        for (name, text) in [
            ("index.html", INDEX_HTML),
            ("app.js", APP_JS),
            ("style.css", STYLE_CSS),
        ] {
            for bad in ["http://", "https://", "//cdn", "@import", "url("] {
                assert!(!text.contains(bad), "{name} contains {bad}");
            }
        }
    }

    #[test]
    fn page_has_no_inline_script_or_style() {
        assert!(!INDEX_HTML.contains("<script>"));
        assert!(!INDEX_HTML.contains("<style"));
        assert!(!INDEX_HTML.contains(" style="));
        // No inline event handler attributes (`onclick=` and the like).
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
        assert!(INDEX_HTML.contains(r#"<script src="/ui/app.js" defer></script>"#));
    }

    #[test]
    fn script_never_writes_html_from_data() {
        // Sender and recipient addresses come from Postfix; rendering uses
        // textContent only, so a crafted address cannot inject markup.
        for bad in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
        ] {
            assert!(!APP_JS.contains(bad), "app.js uses {bad}");
        }
    }

    #[test]
    fn status_bar_is_one_focusable_control_in_the_header() {
        // Station #322: in the header (so on every view), a link (so
        // keyboard-focusable) that opens the #status detail view.
        let header =
            &INDEX_HTML[INDEX_HTML.find("<header").unwrap()..INDEX_HTML.find("</header>").unwrap()];
        assert!(header.contains(r##"<a href="#status" id="status-bar""##));
        for id in ["sb-internet", "sb-radio", "sb-grid", "sb-queued"] {
            assert!(header.contains(&format!(r#"id="{id}""#)), "missing {id}");
        }
        assert!(INDEX_HTML.contains(r#"<section id="view-status""#));
        assert!(!header.contains("tabindex=\"-1\""));
    }

    #[test]
    fn status_bar_never_says_connected() {
        // Grid is shown as freshness ("last contact"), and no indicator
        // text claims a live link.
        assert!(APP_JS.contains("\"last contact \""));
        let lower = APP_JS.to_ascii_lowercase();
        for bad in ["connected", "online"] {
            assert!(!lower.contains(bad), "app.js says {bad}");
        }
    }

    #[test]
    fn token_stays_in_session_storage_only() {
        assert!(APP_JS.contains("sessionStorage"));
        assert!(!APP_JS.contains("localStorage"));
        assert!(!APP_JS.contains("document.cookie"));
    }

    #[test]
    fn script_reads_only_existing_station_routes() {
        for route in [
            "/api/v1/health",
            "/api/v1/station",
            "/api/v1/link",
            "/api/v1/queues/outbound",
            "/api/v1/queues/outbound/history",
            "/api/v1/queues/outbound/observer",
            "/api/v1/security/storage",
            "/api/v1/status/summary",
        ] {
            assert!(APP_JS.contains(&format!("\"{route}\"")), "missing {route}");
        }
        // Read-only: the preview never sends a write method.
        for method in ["\"POST\"", "\"PUT\"", "\"DELETE\"", "\"PATCH\""] {
            assert!(!APP_JS.contains(method), "app.js sends {method}");
        }
    }
}
