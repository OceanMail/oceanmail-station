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
const MESSAGES_JS: &str = include_str!("web_ui/messages.js");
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
        .route("/ui/messages.js", get(messages_js))
        .route("/ui/style.css", get(style_css))
}

async fn index() -> Response {
    asset("text/html; charset=utf-8", INDEX_HTML)
}

async fn app_js() -> Response {
    asset("text/javascript; charset=utf-8", APP_JS)
}

async fn messages_js() -> Response {
    asset("text/javascript; charset=utf-8", MESSAGES_JS)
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
            (
                "messages.js",
                messages_js().await,
                "text/javascript; charset=utf-8",
            ),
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
            ("messages.js", MESSAGES_JS),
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
        // The catalogue loads first: deferred scripts run in document order.
        assert!(
            INDEX_HTML
                .find(r#"<script src="/ui/messages.js" defer></script>"#)
                .unwrap()
                < INDEX_HTML.find(r#"<script src="/ui/app.js""#).unwrap()
        );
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
    fn status_bar_grid_names_its_source_and_never_says_connected() {
        // Primary's ruling on #361 (Desktop's wording): "last custody
        // record HH:MMZ", or "not reported" with no record. Never "last
        // contact" or "no contact": a custody record is not proof of contact.
        assert!(APP_JS.contains("t(\"last custody record {0}\""));
        assert!(APP_JS.contains("t(\"not reported\")"));
        for (name, text) in [("app.js", APP_JS), ("messages.js", MESSAGES_JS)] {
            let lower = text.to_ascii_lowercase();
            for bad in ["connected", "online", "last contact", "no contact recorded"] {
                assert!(!lower.contains(bad), "{name} says {bad}");
            }
        }
    }

    #[test]
    fn status_bar_has_no_fixed_accessible_name() {
        // A static aria-label would replace the live values for screen
        // readers; renderStatusBar sets it from the values instead.
        let start = INDEX_HTML.find(r#"id="status-bar""#).unwrap();
        let tag = &INDEX_HTML[start..start + INDEX_HTML[start..].find('>').unwrap()];
        assert!(!tag.contains("aria-label"), "{tag}");
    }

    /// Runs app.js in Node against a minimal DOM stub and checks that the
    /// bar's accessible name follows the live values (F2 on #361). Needs
    /// `node`: skipped locally without it, a failure in CI (`CI` set).
    #[test]
    fn status_bar_accessible_name_follows_the_values() {
        const HARNESS: &str = r#"
const vm = require("vm");
const fs = require("fs");
const nodes = {};
function node(id) {
  if (!nodes[id]) {
    const attrs = {};
    const value = { textContent: "" };
    nodes[id] = {
      id, className: "", hidden: false, textContent: "", attrs, value,
      setAttribute(k, v) { attrs[k] = String(v); },
      getAttribute(k) { return k in attrs ? attrs[k] : null; },
      removeAttribute(k) { delete attrs[k]; },
      querySelector() { return value; },
    };
  }
  return nodes[id];
}
const ctx = {
  document: { getElementById: node, addEventListener() {}, createElement() { return node("x"); },
    createTextNode(t) { return { t }; }, body: { classList: { toggle() {} } } },
  sessionStorage: { getItem() { return null; }, setItem() {}, removeItem() {} },
  location: { hash: "" }, window: { addEventListener() {} }, Node: function () {},
  setInterval() {}, fetch() { return new Promise(() => {}); }, console,
};
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
const ind = (state, extra) => Object.assign({ state, source: "s", observed_at_unix: null,
  age_seconds: null, value: null, note: "n" }, extra);
const base = {
  internet: ind("not_yet"), radio: ind("not_configured"),
  grid: ind("no_record"), queued: ind("observed", { count: 0, value: "0", observed_at_unix: 1 }),
};
const later = Object.assign({}, base, {
  grid: ind("observed", { observed_at_unix: 1700000580 }),
  queued: ind("observed", { count: 3, value: "3", observed_at_unix: 1 }),
});
const bar = node("status-bar");
const out = {};
ctx.renderStatusBar(base, 1700000600);
out.first = bar.getAttribute("aria-label"); out.firstTitle = bar.getAttribute("title");
ctx.renderStatusBar(later, 1700000600);
out.second = bar.getAttribute("aria-label"); out.gridText = node("sb-grid").value.textContent;
ctx.renderStatusBar(null, 0);
out.failed = bar.getAttribute("aria-label"); out.failedTitle = bar.getAttribute("title");
process.stdout.write(JSON.stringify(out));
"#;
        let Some(out) = run_app_js_in_node(HARNESS) else {
            return;
        };
        let first = out["first"].as_str().unwrap();
        let second = out["second"].as_str().unwrap();
        assert_eq!(
            first,
            "Status. Internet: NOT YET. Radio: not configured. Grid: not reported. \
             Queued: 0. Open status detail."
        );
        assert_ne!(first, second, "accessible name did not change");
        assert!(
            second.contains("Grid: last custody record 22:23Z"),
            "{second}"
        );
        assert!(second.contains("Queued: 3"), "{second}");
        assert_eq!(out["gridText"], "last custody record 22:23Z");
        assert_eq!(out["firstTitle"], serde_json::Value::Null);
        assert_eq!(out["failed"], "Status not available. Open status detail.");
        assert_eq!(out["failedTitle"], "Status not available");
    }

    /// Station #531: after a failed poll the cached radio reading is
    /// STALE with its age, never REAL, and a good poll makes it REAL again.
    /// Dashboard, Details and Watch all take the radio from `radioState`.
    /// Runs app.js in Node (`radioState` itself), as the test above.
    #[test]
    fn a_cached_radio_reading_is_stale_after_a_failed_poll() {
        assert_eq!(APP_JS.matches("radioState(d.link.data, now)").count(), 2);
        // Details and the Radio view (#323) take the link read as `l`.
        assert_eq!(APP_JS.matches("radioState(l, now)").count(), 2);
        assert_eq!(APP_JS.matches("radioState(").count(), 5);
        const HARNESS: &str = r#"
const vm = require("vm");
const fs = require("fs");
const stub = () => ({ setAttribute() {}, getAttribute() { return null; }, removeAttribute() {},
  querySelector() { return {}; }, classList: { toggle() {} } });
const ctx = {
  document: { getElementById: stub, addEventListener() {}, createElement: stub,
    createTextNode(t) { return { t }; }, body: { classList: { toggle() {} } } },
  sessionStorage: { getItem() { return null; }, setItem() {}, removeItem() {} },
  location: { hash: "" }, window: { addEventListener() {} }, Node: function () {},
  setInterval() {}, fetch() { return new Promise(() => {}); }, console,
};
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
const snap = { frequency_hz: 14105000, mode: "USB", ptt_active: false, observed_at_unix: 1000 };
const link = (radio) => ({ radio: Object.assign({ rigctld_address: "127.0.0.1:4532" }, radio) });
const now = 1000 + 7 * 60;
process.stdout.write(JSON.stringify({
  real: ctx.radioState(link({ last_snapshot: snap }), now),
  stale: ctx.radioState(link({ last_snapshot: snap, last_error: "timeout" }), now),
  recovered: ctx.radioState(link({ last_snapshot: Object.assign({}, snap, { observed_at_unix: now }) }), now),
  never: ctx.radioState(link({ last_error: "refused" }), now),
  waiting: ctx.radioState(link({}), now),
  unconfigured: ctx.radioState({ radio: { rigctld_address: null } }, now),
  stopped: ctx.radioState(link({ last_snapshot: snap, stale: true }), now),
  stoppedNever: ctx.radioState(link({ stale: true }), now),
  sayStopped: ctx.radioAnnouncement(link({ last_snapshot: snap, stale: true })),
  sayStoppedNever: ctx.radioAnnouncement(link({ stale: true })),
  bar: ctx.barText("radio", { state: "stale", value: "14.105 MHz USB RX" }, now),
}));
"#;
        let Some(out) = run_app_js_in_node(HARNESS) else {
            return;
        };
        let state = |k: &str| {
            (
                out[k]["kind"].as_str().unwrap().to_string(),
                out[k]["text"].as_str().unwrap().to_string(),
            )
        };
        let reading = "14.105 MHz USB · RX";
        assert_eq!(state("real"), ("real".into(), reading.into()));
        assert_eq!(
            state("stale"),
            ("stale".into(), format!("Last heard 7 min ago: {reading}"))
        );
        assert_eq!(state("recovered"), ("real".into(), reading.into()));
        assert_eq!(
            state("never"),
            ("error".into(), "Radio not answering".into())
        );
        assert_eq!(
            state("waiting"),
            ("empty".into(), "Waiting for first radio poll".into())
        );
        assert_eq!(
            state("unconfigured"),
            ("empty".into(), "Radio not configured".into())
        );
        // Station #635: a stopped observer (stale, no failure) is STALE too.
        assert_eq!(
            state("stopped"),
            ("stale".into(), format!("Last heard 7 min ago: {reading}"))
        );
        assert_eq!(
            state("stoppedNever"),
            (
                "stale".into(),
                "Radio observer stopped: no poll result".into()
            )
        );
        assert_eq!(
            out["sayStopped"],
            "Radio observer stopped; last reading 14.105 MHz, USB, PTT RX (not transmitting) is stale"
        );
        assert_eq!(
            out["sayStoppedNever"],
            "Radio observer stopped: no poll result"
        );
        assert_eq!(out["bar"], "14.105 MHz USB RX (observer stale)");
        // The STALE tag and its styles exist for every place the kind lands.
        assert!(APP_JS.contains(r#"stale: msg("STALE")"#));
        for class in [".tag-stale", ".tile-stale", ".cell-stale"] {
            assert!(STYLE_CSS.contains(class), "{class}");
        }
    }

    /// Station #323: the read-only Radio view. It shows the observer in
    /// full (address, frequency, mode, passband, PTT, poll ages, failures,
    /// Hamlib command errors) in a labelled list, says "not configured" and
    /// "not answering" in words, lists the Mercury modem as NOT YET from
    /// the link route's own gaps, and offers no control. The polite live
    /// region is announced only on a change of state or reading, never
    /// because time passed.
    #[test]
    fn radio_view_is_read_only_and_says_what_it_knows() {
        // Page: a nav link, a hidden view, and one live region that only
        // shows with the view.
        assert!(INDEX_HTML.contains(r##"<a href="#radio" id="nav-radio">"##));
        assert!(INDEX_HTML.contains(
            r#"<section id="view-radio" class="view" aria-labelledby="nav-radio" hidden></section>"#
        ));
        assert!(INDEX_HTML
            .contains(r#"<p id="radio-live" class="sr-only" aria-live="polite" hidden></p>"#));
        assert!(APP_JS.contains(r#"document.getElementById("radio-live").hidden = v !== "radio";"#));
        assert!(STYLE_CSS.contains(".sr-only {"));
        // A failed link read replaces the last reading in the live region
        // (Codex P2 on #570), never leaves it as current.
        assert!(APP_JS.contains(
            r#"setText("radio-live", link.data ? radioAnnouncement(link.data) : t("Radio status unavailable"));"#
        ));
        // No control is drawn: no button, form, input or select.
        let view = &APP_JS[APP_JS.find("function renderRadio(").unwrap()..];
        let view = &view[..view.find("\n}\n").unwrap()];
        for control in [
            r#"el("button""#,
            r#"el("form""#,
            r#"el("input""#,
            r#"el("select""#,
        ] {
            assert!(!view.contains(control), "radio view draws {control}");
        }
        const HARNESS: &str = r#"
const vm = require("vm");
const fs = require("fs");
function DomNode() {}
function make(tag) {
  return Object.assign(Object.create(DomNode.prototype), { tag, attrs: {}, children: [], className: "",
    setAttribute(k, v) { this.attrs[k] = String(v); }, append(...c) { this.children.push(...c); } });
}
function text(n) { return n.t !== undefined ? n.t : n.children.map(text).join(""); }
function find(n, pred, out) { if (n.tag && pred(n)) out.push(n); (n.children || []).forEach((c) => find(c, pred, out)); return out; }
const ctx = {
  document: { getElementById() { return make("x"); }, addEventListener() {}, createElement: make,
    createTextNode(t) { return { t }; }, body: { classList: { toggle() {} } } },
  sessionStorage: { getItem() { return null; }, setItem() {}, removeItem() {} },
  location: { hash: "" }, window: { addEventListener() {} }, setInterval() {},
  fetch() { return new Promise(() => {}); }, console,
};
ctx.Node = DomNode;
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
const now = 1700000600;
const snap = { observed_at_unix: now - 20, frequency_hz: 14105000, mode: "PKTUSB", passband_hz: 2400, ptt_active: false, command_errors: ["get_ptt: RPRT -11"] };
const radio = { observer: "rigctld_read_only", rigctld_address: "127.0.0.1:4532", poll_interval_seconds: 5,
  last_attempt_at_unix: now - 5, last_success_at_unix: now - 20, consecutive_failures: 0, last_error: null, last_snapshot: snap, note: "NOTE" };
const link = (r) => ({ route: "/api/v1/link", status: 200, data: { radio: r, not_available: ["ocp_session_records: x", "mercury_modem_state: no read path"] } });
const view = (d) => ctx.renderRadio({ link: d }, now).map((p) => {
  const dl = find(p, (n) => n.tag === "dl", [])[0];
  return {
    title: text(p.children[0]), label: dl ? dl.attrs["aria-label"] : null,
    rows: dl ? Object.fromEntries(dl.children.reduce((a, n, i) => (i % 2 ? a[a.length - 1].push(text(n)) : a.push([text(n)]), a), [])) : null,
    items: find(p, (n) => n.tag === "li", []).map(text),
  };
});
const changed = Object.assign({}, radio, { last_snapshot: Object.assign({}, snap, { ptt_active: true }) });
const later = Object.assign({}, radio, { last_snapshot: Object.assign({}, snap, { observed_at_unix: now }), last_success_at_unix: now });
process.stdout.write(JSON.stringify({
  real: view(link(radio)),
  stale: view(link(Object.assign({}, radio, { last_error: "timeout", consecutive_failures: 2 })))[0],
  unconfigured: view(link({ observer: "not_configured", rigctld_address: null, consecutive_failures: 0, last_snapshot: null, note: "N" }))[0],
  never: view(link(Object.assign({}, radio, { last_snapshot: null, last_success_at_unix: null, last_error: "refused" })))[0],
  unavailable: view({ route: "/api/v1/link", status: 403, data: null }),
  say: {
    real: ctx.radioAnnouncement(link(radio).data), later: ctx.radioAnnouncement(link(later).data),
    tx: ctx.radioAnnouncement(link(changed).data),
    stale: ctx.radioAnnouncement(link(Object.assign({}, radio, { last_error: "timeout" })).data),
    unconfigured: ctx.radioAnnouncement({ radio: {} }),
    never: ctx.radioAnnouncement(link(Object.assign({}, radio, { last_snapshot: null, last_error: "refused" })).data),
  },
}));
"#;
        let Some(out) = run_app_js_in_node(HARNESS) else {
            return;
        };
        let real = &out["real"];
        assert_eq!(real[0]["title"], "Radio REAL");
        assert_eq!(real[0]["label"], "Radio readings");
        assert_eq!(
            real[0]["rows"],
            serde_json::json!({
                "State": "14.105 MHz PKTUSB · RX",
                "rigctld address": "127.0.0.1:4532",
                "Frequency": "14.105 MHz",
                "Mode": "PKTUSB",
                "Passband": "2400 Hz",
                "PTT": "RX (not transmitting)",
                "Reading taken": "20 s ago",
                "Last successful poll": "20 s ago",
                "Last poll attempt": "5 s ago",
                "Poll every": "5 s",
                "Failures in a row": "0",
                "Last error": "none",
                "Hamlib command errors": "get_ptt: RPRT -11",
            })
        );
        // The modem is NOT YET, from the route's own gap; no controls.
        assert_eq!(real[1]["title"], "Mercury modem (TNC) NOT YET");
        assert_eq!(
            real[1]["items"],
            serde_json::json!(["mercury_modem_state: no read path"])
        );
        assert_eq!(real[2]["title"], "Radio controls NOT YET");
        assert_eq!(real.as_array().unwrap().len(), 3);
        // A failed poll keeps the reading, marked STALE, with the error.
        let stale = &out["stale"];
        assert_eq!(stale["title"], "Radio STALE");
        assert_eq!(
            stale["rows"]["State"],
            "Last heard 20 s ago: 14.105 MHz PKTUSB · RX"
        );
        assert_eq!(stale["rows"]["Last error"], "timeout");
        assert_eq!(stale["rows"]["Failures in a row"], "2");
        // Unconfigured and never answered say so; no reading is invented.
        let unconfigured = &out["unconfigured"];
        assert_eq!(unconfigured["title"], "Radio EMPTY");
        assert_eq!(unconfigured["rows"]["State"], "Radio not configured");
        assert_eq!(unconfigured["rows"]["rigctld address"], "not configured");
        for row in ["Frequency", "Mode", "Passband", "PTT", "Poll every"] {
            assert_eq!(unconfigured["rows"][row], "—", "{row}");
        }
        assert_eq!(unconfigured["rows"]["Reading taken"], "never");
        let never = &out["never"];
        assert_eq!(never["title"], "Radio UNAVAILABLE");
        assert_eq!(never["rows"]["State"], "Radio not answering");
        assert_eq!(never["rows"]["Frequency"], "—");
        // A refused read is one UNAVAILABLE panel that says why.
        assert_eq!(out["unavailable"].as_array().unwrap().len(), 1);
        assert_eq!(out["unavailable"][0]["title"], "Radio UNAVAILABLE");
        // The live region: time passing alone changes nothing; a PTT change
        // and a failed poll do.
        let say = &out["say"];
        assert_eq!(
            say["real"],
            "Radio: 14.105 MHz, PKTUSB, PTT RX (not transmitting)"
        );
        assert_eq!(say["later"], say["real"]);
        assert_eq!(
            say["tx"],
            "Radio: 14.105 MHz, PKTUSB, PTT TX (transmitting)"
        );
        assert_eq!(
            say["stale"],
            "Radio not answering; last reading 14.105 MHz, PKTUSB, PTT RX (not transmitting) is stale"
        );
        assert_eq!(say["unconfigured"], "Radio not configured");
        assert_eq!(say["never"], "Radio not answering");
    }

    /// Runs `harness` in Node with messages.js and app.js on its stdin
    /// (one script) and returns the JSON
    /// it prints. `None` when `node` is missing locally; in CI (`CI` set) a
    /// missing `node` fails the test instead.
    fn run_app_js_in_node(harness: &str) -> Option<serde_json::Value> {
        run_node_with_stdin(harness, &format!("{MESSAGES_JS}\n{APP_JS}"))
    }

    /// Runs `harness` in Node with `stdin` on its stdin; as
    /// `run_app_js_in_node` otherwise.
    fn run_node_with_stdin(harness: &str, stdin: &str) -> Option<serde_json::Value> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let child = Command::new("node")
            .args(["-e", harness])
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
                return None;
            }
        };
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Some(serde_json::from_slice(&output.stdout).unwrap())
    }

    #[test]
    fn left_nav_is_collapsible_and_keyboard_operable() {
        // SW-16: a left navigation with a native toggle button (Enter and
        // Space work without script), its state in aria-expanded, and each
        // link an icon plus a text label. The label stays in the markup when
        // collapsed, so every link keeps its accessible name.
        let start = INDEX_HTML.find(r#"<nav id="side-nav""#).expect("side nav");
        let nav = &INDEX_HTML[start..start + INDEX_HTML[start..].find("</nav>").unwrap()];
        assert!(nav.contains(r#"aria-label="Views" data-i18n-attr="aria-label""#));
        assert!(nav.contains(
            r#"<button type="button" id="nav-toggle" class="nav-toggle" aria-controls="side-nav" aria-expanded="true">"#
        ));
        // Fixed name: the state is only in aria-expanded (Baltar N2 on #394).
        assert!(nav.contains(r#"<span class="nav-label" data-i18n>Menu</span>"#));
        for (id, label) in [
            ("nav-dashboard", "Dashboard"),
            ("nav-overview", "Details"),
            ("nav-watch", "Watch"),
            ("nav-radio", "Radio"),
            ("nav-status", "Status"),
        ] {
            let at = nav
                .find(&format!(r#"id="{id}""#))
                .unwrap_or_else(|| panic!("{id}"));
            let link = &nav[at..at + nav[at..].find("</a>").unwrap()];
            assert!(
                link.contains(r#"<span class="nav-icon" aria-hidden="true">"#),
                "{id}"
            );
            assert!(
                link.contains(&format!(
                    r#"<span class="nav-label" data-i18n>{label}</span>"#
                )),
                "{id}"
            );
        }
        assert!(!nav.contains("tabindex"), "nav changes tab order: {nav}");
        // Collapsed labels are hidden visually only, never removed from the
        // accessibility tree.
        let collapsed = &STYLE_CSS[STYLE_CSS
            .find("body.nav-collapsed .side-nav .nav-label")
            .unwrap()..];
        let rule = &collapsed[..collapsed.find('}').unwrap()];
        assert!(!rule.contains("display: none"), "{rule}");
        assert!(!rule.contains("visibility: hidden"), "{rule}");
        assert!(STYLE_CSS.contains("body.nav-collapsed .side-nav a:focus-visible .nav-label"));
        // Esc dismisses the tooltip, and touch screens keep labels (Baltar
        // N3 on #394).
        assert!(STYLE_CSS.contains("body.nav-collapsed.nav-tips-off .side-nav .nav-label"));
        assert!(STYLE_CSS.contains("@media (hover: none)"));
    }

    /// Runs app.js in Node and checks that the toggle collapses and expands
    /// the navigation, updates aria-expanded and its arrow (never its name),
    /// that the state survives a reload of the tab (session storage), and
    /// that Esc dismisses tooltips until focus moves.
    #[test]
    fn left_nav_toggle_updates_state_not_name() {
        const HARNESS: &str = r#"
const vm = require("vm");
const fs = require("fs");
const nodes = {};
function node(id) {
  if (!nodes[id]) {
    const attrs = {};
    nodes[id] = {
      id, textContent: "", attrs,
      setAttribute(k, v) { attrs[k] = String(v); },
      getAttribute(k) { return k in attrs ? attrs[k] : null; },
    };
  }
  return nodes[id];
}
const classes = new Set();
const store = {};
const ctx = {
  document: { getElementById: node, addEventListener() {},
    body: { classList: { toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
      add(c) { classes.add(c); }, remove(c) { classes.delete(c); } } } },
  sessionStorage: { getItem(k) { return k in store ? store[k] : null; },
    setItem(k, v) { store[k] = String(v); }, removeItem(k) { delete store[k]; } },
  location: { hash: "" }, window: { addEventListener() {} }, Node: function () {},
  setInterval() {}, fetch() { return new Promise(() => {}); }, console,
};
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
const toggle = node("nav-toggle");
const icon = node("nav-toggle-icon");
const snap = () => ({ expanded: toggle.getAttribute("aria-expanded"), icon: icon.textContent,
  collapsed: classes.has("nav-collapsed"), restored: ctx.navCollapsedAtStart() });
const out = {};
ctx.setNavCollapsed(ctx.navCollapsedAtStart());
out.start = snap();
ctx.toggleNav();
out.collapsed = snap();
ctx.navKeydown({ key: "Tab" });
out.tipsAfterTab = !classes.has("nav-tips-off");
ctx.navKeydown({ key: "Escape" });
out.tipsAfterEsc = !classes.has("nav-tips-off");
ctx.navFocusMoved();
out.tipsAfterMove = !classes.has("nav-tips-off");
ctx.toggleNav();
out.expanded = snap();
process.stdout.write(JSON.stringify(out));
"#;
        let Some(out) = run_app_js_in_node(HARNESS) else {
            return;
        };
        let expect = |expanded: &str, icon: &str, collapsed: bool| {
            serde_json::json!({
                "expanded": expanded, "icon": icon,
                "collapsed": collapsed, "restored": collapsed,
            })
        };
        assert_eq!(out["start"], expect("true", "\u{ab}", false));
        assert_eq!(out["collapsed"], expect("false", "\u{bb}", true));
        assert_eq!(out["expanded"], expect("true", "\u{ab}", false));
        assert_eq!(out["tipsAfterTab"], true);
        assert_eq!(out["tipsAfterEsc"], false);
        assert_eq!(out["tipsAfterMove"], true);
    }

    #[test]
    fn dashboard_is_the_landing_view() {
        // Owner 2026-12-11 17:43Z: a landing dashboard with the key items,
        // drilling down into the detail views.
        assert!(APP_JS.contains(r#"const DEFAULT_VIEW = "dashboard";"#));
        let nav = &INDEX_HTML[INDEX_HTML.find(r#"<nav id="side-nav""#).unwrap()..];
        let first_link = &nav[nav.find("<a ").unwrap()..];
        assert!(first_link.starts_with(r##"<a href="#dashboard" id="nav-dashboard">"##));
        assert!(INDEX_HTML.contains(
            r#"<section id="view-dashboard" class="view dashboard" aria-labelledby="nav-dashboard"></section>"#
        ));
        // Only the landing view is shown before the script runs.
        for view in ["overview", "watch", "radio", "status"] {
            let tag = format!(r#"<section id="view-{view}""#);
            let at = INDEX_HTML.find(&tag).unwrap();
            let open = &INDEX_HTML[at..at + INDEX_HTML[at..].find('>').unwrap()];
            assert!(open.ends_with(" hidden"), "{open}");
        }
    }

    /// Runs renderDashboard in Node against a small DOM stub: four tiles,
    /// each a link to its detail view, and a "Needs attention" list built
    /// from the same reads, with nothing claimed as delivered or connected.
    #[test]
    fn dashboard_tiles_drill_down_and_list_what_needs_attention() {
        const HARNESS: &str = r#"
const vm = require("vm");
const fs = require("fs");
// Elements are instances of the context's Node, as app.js's el() expects.
function DomNode() {}
function make(tag) {
  return Object.assign(Object.create(DomNode.prototype), { tag, attrs: {}, children: [], className: "",
    setAttribute(k, v) { this.attrs[k] = String(v); },
    append(...c) { this.children.push(...c); } });
}
function text(n) { return n.t !== undefined ? n.t : n.children.map(text).join(""); }
function find(n, pred, out) { if (n.tag && pred(n)) out.push(n); (n.children || []).forEach((c) => find(c, pred, out)); return out; }
const ctx = {
  document: { getElementById() { return make("x"); }, addEventListener() {}, createElement: make,
    createTextNode(t) { return { t }; }, body: { classList: { toggle() {} } } },
  sessionStorage: { getItem() { return null; }, setItem() {}, removeItem() {} },
  location: { hash: "" }, window: { addEventListener() {} }, setInterval() {},
  fetch() { return new Promise(() => {}); }, console,
};
ctx.Node = DomNode;
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
const ok = (route, data) => ({ route, status: 200, data });
const now = 1700000600;
const d = {
  health: ok("/api/v1/health", { status: "ok" }),
  station: ok("/api/v1/station", { service_version: "0.2.0" }),
  link: ok("/api/v1/link", { radio: { rigctld_address: "127.0.0.1:4532", last_error: "timeout",
    last_snapshot: { frequency_hz: 14105000, mode: "PKTUSB", ptt_active: false, observed_at_unix: now - 30 }, last_success_at_unix: now - 30 },
    warnings: ["custody-given.jsonl has 1 unreadable line"] }),
  queue: ok("/api/v1/queues/outbound", { entries: [{ arrival_time_unix: now - 600 }, { arrival_time_unix: now - 60 }] }),
  history: ok("/api/v1/queues/outbound/history", { jobs: [] }),
  observer: ok("/api/v1/queues/outbound/observer", { consecutive_failures: 2 }),
  storage: { route: "/api/v1/security/storage", status: 503, data: null },
};
const ind = (state, extra) => Object.assign({ state, source: "s", observed_at_unix: null, value: null, note: "n" }, extra);
const summary = { internet: ind("not_yet"), radio: ind("observed"), queued: ind("failing", { count: 2 }),
  grid: ind("observed", { observed_at_unix: 1700000580 }) };
const out = {};
const [tiles, attn] = ctx.renderDashboard(d, summary, now);
out.tiles = find(tiles, (n) => n.tag === "a", []).map((a) => ({ href: a.attrs.href, cls: a.attrs.class, text: text(a) }));
out.attention = find(attn, (n) => n.tag === "a", []).map((a) => [a.attrs.href, text(a)]);
const [, empty] = ctx.renderDashboard(Object.assign({}, d, {
  link: ok("/api/v1/link", { radio: {} }), observer: ok("/api/v1/queues/outbound/observer", { consecutive_failures: 0 }),
  storage: ok("/api/v1/security/storage", { production_storage_ready: true }) }), { grid: ind("no_record") }, now);
out.empty = text(empty);
out.all = text(tiles) + text(attn) + out.empty;
process.stdout.write(JSON.stringify(out));
"#;
        let Some(out) = run_app_js_in_node(HARNESS) else {
            return;
        };
        let tiles = out["tiles"].as_array().unwrap();
        let tile = |i: usize| {
            (
                tiles[i]["href"].as_str().unwrap(),
                tiles[i]["text"].as_str().unwrap(),
            )
        };
        assert_eq!(tiles.len(), 4, "{tiles:?}");
        assert_eq!(tile(0), ("#overview", "Station REALAnswering0.2.0"));
        assert_eq!(tile(1).0, "#radio");
        assert!(
            // A failed poll (last_error) marks the cached reading STALE (#531).
            tile(1)
                .1
                .starts_with("Radio STALELast heard 30 s ago: 14.105 MHz PKTUSB · RX"),
            "{}",
            tile(1).1
        );
        assert_eq!(
            tile(2),
            (
                "#overview",
                "Outbound queue REAL2 messagesOldest 10 min ago"
            )
        );
        assert_eq!(
            tile(3),
            (
                "#status",
                "Grid REALlast custody record 22:23ZNot proof of contact"
            )
        );
        let attention: Vec<(String, String)> =
            serde_json::from_value(out["attention"].clone()).unwrap();
        let want = [
            ("#overview", "Queue observer failing (2 in a row)."),
            ("#radio", "Radio poll error: timeout"),
            ("#overview", "custody-given.jsonl has 1 unreadable line"),
            ("#status", "Queued indicator is failing."),
            ("#overview", "Could not read /api/v1/security/storage."),
        ];
        assert_eq!(
            attention,
            want.map(|(h, t)| (h.to_string(), t.to_string())).to_vec()
        );
        assert!(
            out["empty"]
                .as_str()
                .unwrap()
                .contains("These checks found nothing to act on."),
            "{}",
            out["empty"]
        );
        let all = out["all"].as_str().unwrap().to_ascii_lowercase();
        for bad in [
            "connected",
            "online",
            "delivered to",
            "all good",
            "no contact",
        ] {
            assert!(!all.contains(bad), "dashboard says {bad}");
        }
    }

    /// Station #627: a queue observer that has neither succeeded nor failed
    /// for over three intervals shows as STALE in words and in kind on the
    /// Overview panel, the Watch cell, the status bar's Queued value and
    /// the attention list; a failure still reads as FAILING.
    #[test]
    fn a_stale_queue_observer_shows_as_stale() {
        const HARNESS: &str = r#"
const vm = require("vm");
const fs = require("fs");
function DomNode() {}
function make(tag) {
  return Object.assign(Object.create(DomNode.prototype), { tag, attrs: {}, children: [], className: "",
    setAttribute(k, v) { this.attrs[k] = String(v); },
    append(...c) { this.children.push(...c); } });
}
function text(n) { return n.t !== undefined ? n.t : n.children.map(text).join(""); }
function find(n, pred, out) { if (n.tag && pred(n)) out.push(n); (n.children || []).forEach((c) => find(c, pred, out)); return out; }
const ctx = {
  document: { getElementById() { return make("x"); }, addEventListener() {}, createElement: make,
    createTextNode(t) { return { t }; }, body: { classList: { toggle() {} } } },
  sessionStorage: { getItem() { return null; }, setItem() {}, removeItem() {} },
  location: { hash: "" }, window: { addEventListener() {} }, setInterval() {},
  fetch() { return new Promise(() => {}); }, console,
};
ctx.Node = DomNode;
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
const ok = (route, data) => ({ route, status: 200, data });
const no = (route) => ({ route, status: 503, data: null });
const now = 1700000600;
const observer = (extra) => ok("/api/v1/queues/outbound/observer", Object.assign({ mode: "autonomous_postfix_polling",
  poll_interval_seconds: 5, last_success_at_unix: now - 120, consecutive_failures: 0, last_error: null, stale: true }, extra));
const reads = (obs) => ({ health: ok("/api/v1/health", { status: "ok" }), station: ok("/api/v1/station", { created_at_unix: now - 86400 }),
  link: ok("/api/v1/link", { radio: {} }), queue: ok("/api/v1/queues/outbound", { entries: [] }),
  history: ok("/api/v1/queues/outbound/history", { jobs: [] }), observer: obs,
  storage: ok("/api/v1/security/storage", { production_storage_ready: true }) });
const ind = (state, extra) => Object.assign({ state, source: "s", observed_at_unix: null, value: null, note: "n" }, extra);
const panelOf = (nodes) => {
  const p = nodes.find((n) => n.attrs && n.attrs["data-key"] === "panel-Queue observer");
  return { tag: find(p, (n) => /\btag-/.test(n.className), [])[0].className, text: text(p) };
};
const cellOf = (nodes) => {
  const c = [].concat(nodes).flatMap((n) => find(n, (x) => /\bcell-/.test(x.className) && text(x).startsWith("Observer"), []))[0];
  return { cls: c.className, text: text(c) };
};
const out = {};
for (const [name, obs] of [["stale", observer({})], ["failing", observer({ consecutive_failures: 2 })],
    ["fresh", observer({ stale: false, last_success_at_unix: now - 3 })]]) {
  const d = reads(obs);
  const [, attn] = ctx.renderDashboard(d, { queued: ind(name === "fresh" ? "observed" : name, { count: 4 }) }, now);
  out[name] = { panel: panelOf(ctx.renderOverview(d, now)), cell: cellOf(ctx.renderWatch(d, now)),
    bar: ctx.barText("queued", ind(name === "fresh" ? "observed" : name, { count: 4 }), now),
    attention: find(attn, (n) => n.tag === "a", []).map((a) => [a.attrs.href, text(a)]) };
}
process.stdout.write(JSON.stringify(out));
"#;
        let Some(out) = run_app_js_in_node(HARNESS) else {
            return;
        };
        let s = &out["stale"];
        assert_eq!(s["panel"]["tag"], "tag tag-stale", "{s}");
        let panel = s["panel"]["text"].as_str().unwrap();
        assert!(panel.starts_with("Queue observer STALE"), "{panel}");
        assert!(panel.contains("Last success2 min agoStaleyes"), "{panel}");
        assert_eq!(s["cell"]["cls"], "cell cell-stale");
        assert_eq!(s["cell"]["text"], "ObserverSTALE, last 2 min ago");
        assert_eq!(s["bar"], "4 (observer stale)");
        assert_eq!(
            s["attention"],
            serde_json::json!([
                [
                    "#overview",
                    "Queue observer stale: no successful poll in over 15 s."
                ],
                ["#status", "Queued indicator is stale."]
            ])
        );

        let f = &out["failing"];
        assert_eq!(f["panel"]["tag"], "tag tag-error", "{f}");
        assert_eq!(f["cell"]["text"], "ObserverFAILING");
        assert_eq!(f["bar"], "4 (observer failing)");
        assert_eq!(
            f["attention"],
            serde_json::json!([
                ["#overview", "Queue observer failing (2 in a row)."],
                ["#status", "Queued indicator is failing."]
            ])
        );

        let ok = &out["fresh"];
        assert_eq!(ok["panel"]["tag"], "tag tag-real", "{ok}");
        assert_eq!(ok["cell"]["cls"], "cell cell-real");
        assert_eq!(ok["bar"], "4");
        assert_eq!(ok["attention"], serde_json::json!([]));
    }

    /// Station #740: the OCP link panel shows today's airtime from the link
    /// read: the totals as "Xm Ys", "not metered" for `null` (never 0), and
    /// "unknown" with the error text when the ledger can't be read. Each
    /// value is a text node, never HTML.
    #[test]
    fn the_link_panel_shows_todays_airtime() {
        const HARNESS: &str = r#"
const vm = require("vm");
const fs = require("fs");
function DomNode() {}
function make(tag) {
  return Object.assign(Object.create(DomNode.prototype), { tag, attrs: {}, children: [], className: "",
    setAttribute(k, v) { this.attrs[k] = String(v); },
    append(...c) { this.children.push(...c); } });
}
function text(n) { return n.t !== undefined ? n.t : n.children.map(text).join(""); }
function rowsOf(p) {
  const dl = p.children.find((c) => c.tag === "dl");
  const out = {};
  for (let i = 0; i < dl.children.length; i += 2) out[text(dl.children[i])] = dl.children[i + 1].children;
  return out;
}
const ctx = {
  document: { getElementById() { return make("x"); }, addEventListener() {}, createElement: make,
    createTextNode(t) { return { t }; }, body: { classList: { toggle() {} } } },
  sessionStorage: { getItem() { return null; }, setItem() {}, removeItem() {} },
  location: { hash: "" }, window: { addEventListener() {} }, setInterval() {},
  fetch() { return new Promise(() => {}); }, console,
};
ctx.Node = DomNode;
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
const ok = (route, data) => ({ route, status: 200, data });
const now = 1700000600;
const reads = (link) => ({ health: ok("/api/v1/health", { status: "ok" }), station: ok("/api/v1/station", { created_at_unix: now - 86400 }),
  link: ok("/api/v1/link", Object.assign({ radio: {}, note: "n" }, link)), queue: ok("/api/v1/queues/outbound", { entries: [] }),
  history: ok("/api/v1/queues/outbound/history", { jobs: [] }), observer: ok("/api/v1/queues/outbound/observer", null),
  storage: ok("/api/v1/security/storage", { production_storage_ready: true }) });
const out = {};
for (const [name, link] of [
  ["metered", { airtime: { utc_day: 19675, placed_s: 125, answered_s: 59 } }],
  ["zero", { airtime: { utc_day: 19675, placed_s: 0, answered_s: 3600 } }],
  ["off", { airtime: null }],
  ["absent", {}],
  ["error", { airtime: null, airtime_error: "unknown: <b>ledger</b> could not be read" }],
]) {
  const p = ctx.renderOverview(reads(link), now).find((n) => n.attrs && n.attrs["data-key"] === "panel-OCP link");
  const value = rowsOf(p)["Airtime today (UTC)"];
  const note = p.children.find((c) => c && c.attrs && c.attrs["data-key"] === "airtime-error");
  out[name] = { value: value.map(text).join(""), textOnly: value.every((c) => c.t !== undefined),
    note: note ? { text: text(note), textOnly: note.children.every((c) => c.t !== undefined) } : null };
}
process.stdout.write(JSON.stringify(out));
"#;
        let Some(out) = run_app_js_in_node(HARNESS) else {
            return;
        };
        let value = |k: &str| out[k]["value"].as_str().unwrap().to_string();
        assert_eq!(value("metered"), "placed 2m 5s, answered 0m 59s");
        assert_eq!(value("zero"), "placed 0m 0s, answered 60m 0s");
        let off = "not metered (the link has no state database here)";
        assert_eq!(value("off"), off);
        assert_eq!(value("absent"), off);
        assert_eq!(value("error"), "unknown");
        for k in ["metered", "zero", "off", "absent", "error"] {
            assert_eq!(out[k]["textOnly"], true, "{k}");
        }
        for k in ["metered", "zero", "off", "absent"] {
            assert!(out[k]["note"].is_null(), "{k}");
        }
        assert_eq!(
            out["error"]["note"],
            serde_json::json!({ "text": "unknown: <b>ledger</b> could not be read", "textOnly": true })
        );
    }

    /// Station #761: the link panel's "Last 7 days", closed by default. It
    /// reads /api/v1/link/airtime?days=7 once, however often it is opened
    /// or a refresh reopens it; a failed read is tried again on the next
    /// opening. Rows are newest day first in the "Xm Ys" format; no ledger
    /// says "not metered" and an unreadable one a fixed text, never the
    /// error string. Each value is a text node.
    #[test]
    fn the_link_panel_shows_the_last_7_days_of_airtime() {
        const HARNESS: &str = r#"
const vm = require("vm");
const fs = require("fs");
function DomNode() {}
function make(tag) {
  return Object.assign(Object.create(DomNode.prototype), { tag, attrs: {}, children: [], className: "",
    setAttribute(k, v) { this.attrs[k] = String(v); },
    append(...c) { this.children.push(...c); } });
}
function text(n) { return n.t !== undefined ? n.t : n.children.map(text).join(""); }
function find(n, key) {
  if (!n || !n.children) return null;
  if (n.attrs && n.attrs["data-key"] === key) return n;
  for (const c of n.children) { const f = find(c, key); if (f) return f; }
  return null;
}
function all(n, tag) { return !n || !n.children ? [] : (n.tag === tag ? [n] : []).concat(...n.children.map((c) => all(c, tag))); }
function textOnly(n) { return n.t !== undefined || (n.children.length > 0 && n.children.every(textOnly)); }
const fetched = [];
let answer = null;
const ctx = {
  document: { getElementById() { return make("x"); }, addEventListener() {}, createElement: make,
    createTextNode(t) { return { t }; }, body: { classList: { toggle() {} } } },
  sessionStorage: { getItem() { return "tok"; }, setItem() {}, removeItem() {} },
  location: { hash: "" }, window: { addEventListener() {} }, setInterval() {},
  setTimeout() { return 0; }, clearTimeout() {}, AbortController: class { constructor() { this.signal = {}; } abort() {} },
  fetch(route, opts) { fetched.push([route, opts.headers.Authorization]); return answer(); }, console,
};
ctx.Node = DomNode;
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
const ok = (route, data) => ({ route, status: 200, data });
const now = 1700000600;
const reads = { health: ok("/api/v1/health", { status: "ok" }), station: ok("/api/v1/station", { created_at_unix: now - 86400 }),
  link: ok("/api/v1/link", { radio: {}, note: "n", airtime: null }), queue: ok("/api/v1/queues/outbound", { entries: [] }),
  history: ok("/api/v1/queues/outbound/history", { jobs: [] }), observer: ok("/api/v1/queues/outbound/observer", null),
  storage: ok("/api/v1/security/storage", { production_storage_ready: true }) };
const week = () => find(ctx.renderOverview(reads, now).find((n) => n.attrs && n.attrs["data-key"] === "panel-OCP link"), "airtime-week");
const body = (d) => d.children[1];
const show = (d) => {
  const b = body(d);
  return { key: b.attrs["data-key"], text: text(b), textOnly: textOnly(b),
    rows: all(b, "tr").slice(1).map((r) => r.children.map(text)), head: all(b, "th").map(text) };
};
const reply = (status, data) => () => Promise.resolve({ ok: status === 200, status, json: () => Promise.resolve(data) });
(async () => {
  const out = {};
  const d0 = week();
  out.closed = { open: d0.open === true, summary: text(d0.children[0]), body: show(d0), fetched: fetched.length };
  // A failed read: says so, and the next opening reads again.
  answer = reply(503, null);
  d0.open = true; d0.ontoggle();
  await new Promise((r) => setImmediate(r));
  out.failed = show(week());
  // A refresh reopens it (replaceView restores open, which fires toggle):
  // no read on its own, or a lasting failure would read in a loop.
  const dr = week(); dr.open = true; dr.ontoggle(); dr.ontoggle();
  await new Promise((r) => setImmediate(r));
  out.afterRefresh = { fetched: fetched.length, body: show(week()) };
  // The operator closes it; the next opening reads again.
  dr.open = false; dr.ontoggle();
  // The ledger, out of order on purpose; opened twice and reopened by a
  // refresh: one more read only.
  answer = reply(200, { days: 7, airtime: [
    { utc_day: 19674, placed_s: 0, answered_s: 0 },
    { utc_day: 19675, placed_s: 125, answered_s: 59 },
    { utc_day: 19673, placed_s: 3600, answered_s: 1 } ] });
  const d1 = week(); d1.open = true; d1.ontoggle(); d1.ontoggle();
  await new Promise((r) => setImmediate(r));
  const d2 = week(); d2.open = true; d2.ontoggle();
  await new Promise((r) => setImmediate(r));
  out.fetched = fetched;
  out.table = show(week());
  // The other ledger states, as the read gives them.
  for (const [name, data] of [["off", { days: 7, airtime: null }],
      ["error", { days: 7, airtime: null, airtime_error: "unknown: <b>ledger</b> at /var/lib/x" }]]) {
    vm.runInContext("airtimeWeek.res = " + JSON.stringify({ route: "r", status: 200, data }), ctx);
    out[name] = show(week());
  }
  process.stdout.write(JSON.stringify(out));
})();
"#;
        let Some(out) = run_app_js_in_node(HARNESS) else {
            return;
        };
        assert_eq!(out["closed"]["open"], false, "{out}");
        assert_eq!(out["closed"]["summary"], "Last 7 days");
        assert_eq!(out["closed"]["body"]["text"], "Loading…");
        assert_eq!(out["closed"]["fetched"], 0, "nothing read while closed");
        assert_eq!(
            out["failed"]["text"],
            "Could not read the last 7 days; open again to retry."
        );
        assert_eq!(
            out["afterRefresh"]["fetched"], 1,
            "a refresh reopen reads nothing"
        );
        assert_eq!(out["afterRefresh"]["body"]["key"], "airtime-week-failed");
        // One failed read, then one good read for three openings.
        assert_eq!(
            out["fetched"],
            serde_json::json!([
                ["/api/v1/link/airtime?days=7", "Bearer tok"],
                ["/api/v1/link/airtime?days=7", "Bearer tok"]
            ])
        );
        let table = &out["table"];
        assert_eq!(table["key"], "airtime-week-table");
        assert_eq!(
            table["head"],
            serde_json::json!(["UTC day", "Placed", "Answered"])
        );
        assert_eq!(
            table["rows"],
            serde_json::json!([
                ["2023-11-14", "2m 5s", "0m 59s"],
                ["2023-11-13", "0m 0s", "0m 0s"],
                ["2023-11-12", "60m 0s", "0m 1s"]
            ])
        );
        assert_eq!(
            out["off"]["text"],
            "not metered (the link has no state database here)"
        );
        assert_eq!(
            out["error"]["text"],
            "Unknown: the airtime ledger could not be read."
        );
        for k in ["closed", "failed", "table", "off", "error"] {
            let v = if k == "closed" {
                &out[k]["body"]
            } else {
                &out[k]
            };
            assert_eq!(v["textOnly"], true, "{k}");
        }
    }

    /// SW-13: runs replaceView and paint in Node against a small DOM stub.
    /// A refresh puts focus back on the element with the same data-key
    /// (the new node, with preventScroll), keeps open <details>, panel
    /// scroll offsets and the window scroll; a vanished element hands focus
    /// to the view, never to the page top; a renderer that throws marks its
    /// own view and leaves the others to refresh. Also covers the #396 N3
    /// "Oldest" NaN fix.
    #[test]
    fn refresh_keeps_focus_scroll_and_open_sections() {
        const HARNESS: &str = r#"
const vm = require("vm");
const fs = require("fs");
function DomNode() {}
const doc = { activeElement: null };
function make(tag) {
  return Object.assign(Object.create(DomNode.prototype), {
    tagName: tag.toUpperCase(), attrs: {}, children: [], parent: null, className: "",
    open: false, scrollLeft: 0, scrollTop: 0, focusedWith: null,
    setAttribute(k, v) { this.attrs[k] = String(v); },
    getAttribute(k) { return k in this.attrs ? this.attrs[k] : null; },
    append(...c) { for (const n of c) { if (n instanceof DomNode) n.parent = this; this.children.push(n); } },
    replaceChildren(...c) { this.children = []; this.append(...c); },
    contains(n) { for (; n; n = n.parent) if (n === this) return true; return false; },
    querySelectorAll(sel) {
      const out = [];
      const walk = (n) => { for (const c of n.children) if (c instanceof DomNode) { if ("data-key" in c.attrs) out.push(c); walk(c); } };
      walk(this); return out;
    },
    focus(opts) { doc.activeElement = this; this.focusedWith = opts; },
  });
}
const views = {};
for (const v of ["dashboard", "overview", "watch", "status"]) views["view-" + v] = make("section");
const scrolls = [];
Object.assign(doc, { getElementById(id) { return views[id] || make("x"); }, addEventListener() {},
  createElement: make, createTextNode(t) { return { t }; }, body: { classList: { toggle() {}, add() {}, remove() {} } } });
const ctx = {
  document: doc, Node: DomNode,
  sessionStorage: { getItem() { return null; }, setItem() {}, removeItem() {} },
  location: { hash: "" }, setInterval() {}, fetch() { return new Promise(() => {}); }, console,
  window: { addEventListener() {}, scrollX: 0, scrollY: 300, scrollTo(x, y) { scrolls.push([x, y]); } },
};
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
const keyed = (tag, key) => { const n = make(tag); n.setAttribute("data-key", key); return n; };
function render(observerText) {
  const panel = keyed("article", "panel-Outbound mail");
  const details = keyed("details", "ocp-not-available");
  const link = keyed("a", "attention-observer");
  link.append(observerText);
  panel.append(details, link);
  return [keyed("a", "tile-Station"), panel];
}
const view = views["view-dashboard"];
const out = {};
ctx.replaceView(view, render("failing (2 in a row)"));
const [, oldPanel] = view.children;
oldPanel.scrollLeft = 40;
oldPanel.children[0].open = true;
oldPanel.children[1].focus();
ctx.replaceView(view, render("failing (3 in a row)"));
const [, newPanel] = view.children;
out.newNode = newPanel !== oldPanel;
out.focusKey = doc.activeElement.getAttribute("data-key");
out.focusIsNew = doc.activeElement === newPanel.children[1];
out.preventScroll = doc.activeElement.focusedWith && doc.activeElement.focusedWith.preventScroll === true;
out.detailsOpen = newPanel.children[0].open;
out.scrollLeft = newPanel.scrollLeft;
out.windowScroll = scrolls[scrolls.length - 1];
ctx.replaceView(view, [keyed("a", "tile-Station")]);
out.vanishedFocus = doc.activeElement === view;
out.viewTabindex = view.getAttribute("tabindex");
doc.activeElement = null;
ctx.paint("overview", () => { throw new Error("boom"); });
ctx.paint("watch", () => [keyed("div", "watch-ok")]);
const txt = (n) => n.t !== undefined ? n.t : (n.children || []).map(txt).join("");
out.failedView = txt(views["view-overview"]);
out.otherView = views["view-watch"].children.length;
out.oldest = [ctx.oldestArrival([{}, { arrival_time_unix: 5 }, { arrival_time_unix: 9 }]), ctx.oldestArrival([{}])];
process.stdout.write(JSON.stringify(out));
"#;
        let Some(out) = run_app_js_in_node(HARNESS) else {
            return;
        };
        assert_eq!(out["newNode"], true);
        assert_eq!(out["focusKey"], "attention-observer");
        assert_eq!(out["focusIsNew"], true);
        assert_eq!(out["preventScroll"], true);
        assert_eq!(out["detailsOpen"], true);
        assert_eq!(out["scrollLeft"], 40);
        assert_eq!(out["windowScroll"], serde_json::json!([0, 300]));
        assert_eq!(out["vanishedFocus"], true);
        assert_eq!(out["viewTabindex"], "-1");
        let failed = out["failedView"].as_str().unwrap();
        assert!(
            failed.contains("Could not draw this view (boom)"),
            "{failed}"
        );
        assert_eq!(out["otherView"], 1);
        assert_eq!(out["oldest"], serde_json::json!([5, null]));
    }

    #[test]
    fn refresh_redraws_views_through_replace_view() {
        // SW-13: no view is redrawn with a bare replaceChildren in load(),
        // which would drop focus to the top of the page.
        let load = &APP_JS[APP_JS.find("async function load()").unwrap()..];
        let load = &load[..load.find("\n}\n").unwrap()];
        assert!(!load.contains("replaceChildren"), "{load}");
        for view in ["dashboard", "overview", "watch", "radio", "status"] {
            assert!(load.contains(&format!(r#"paint("{view}""#)), "{view}");
        }
        // Every link and open/close control a view draws carries a key.
        assert!(APP_JS.contains(r#""data-key": "tile-" + title"#));
        assert!(APP_JS.contains(r#""data-key": "attention-" + key"#));
        assert!(APP_JS.contains(r#"el("details", { "data-key": "#));
    }

    /// SW-15: runs load() in Node with a fetch stub. After a good read the
    /// Station stops answering: the views keep their last values, redrawn
    /// once so the Station reads "Not answering", the page is marked offline, the banner and the bar say "as of" the last
    /// good read, and nothing claims the link is up. When the Station
    /// answers again the mark goes away and the views refresh.
    #[test]
    fn offline_keeps_last_values_as_of_the_last_read() {
        const HARNESS: &str = r#"
const vm = require("vm");
const fs = require("fs");
function DomNode() {}
const doc = { activeElement: null };
function make(tag) {
  const value = { textContent: "" };
  return Object.assign(Object.create(DomNode.prototype), {
    tagName: tag.toUpperCase(), attrs: {}, children: [], parent: null, className: "",
    textContent: "", hidden: false, open: false, value,
    setAttribute(k, v) { this.attrs[k] = String(v); },
    getAttribute(k) { return k in this.attrs ? this.attrs[k] : null; },
    removeAttribute(k) { delete this.attrs[k]; },
    append(...c) { for (const n of c) { if (n instanceof DomNode) n.parent = this; this.children.push(n); } },
    replaceChildren(...c) { this.children = []; this.append(...c); },
    contains(n) { for (; n; n = n.parent) if (n === this) return true; return false; },
    querySelectorAll() { return []; },
    querySelector() { return value; },
    focus() { doc.activeElement = this; },
  });
}
const nodes = {};
const classes = new Set();
Object.assign(doc, {
  getElementById(id) { return nodes[id] || (nodes[id] = make("x")); }, addEventListener() {},
  createElement: make, createTextNode(t) { return { t }; }, documentElement: make("html"),
  body: { classList: { toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
    add(c) { classes.add(c); }, remove(c) { classes.delete(c); } } },
});
const t0 = 1700000000;
let clock = t0;
let mode = "ok";
const ind = (state, extra) => Object.assign({ state, source: "s", observed_at_unix: null, value: null, note: "n" }, extra);
const DATA = {
  "/api/v1/health": { status: "ok", station_id: "stn" },
  "/api/v1/station": { station_name: "Lab", station_id: "stn", service_version: "0.2.0", api_version: "1", created_at_unix: t0 },
  "/api/v1/link": { radio: {}, ocp_spool: {}, note: "n", warnings: [], not_available: [] },
  "/api/v1/queues/outbound": { entries: [] },
  "/api/v1/queues/outbound/history": { jobs: [] },
  "/api/v1/queues/outbound/observer": { mode: "poll", poll_interval_seconds: 30, last_success_at_unix: t0, consecutive_failures: 0, last_error: null },
  "/api/v1/security/storage": { production_storage_ready: true, note: "n" },
  "/api/v1/status/summary": { note: "n", internet: ind("not_yet"), radio: ind("not_configured"), grid: ind("no_record"),
    queued: ind("observed", { count: 0, value: "0", observed_at_unix: t0 }) },
};
const ctx = {
  document: doc, Node: DomNode, console,
  Date: class extends Date { static now() { return clock * 1000; } },
  sessionStorage: { getItem() { return "a".repeat(64); }, setItem() {}, removeItem() {} },
  location: { hash: "" }, setInterval() {},
  window: { addEventListener() {}, scrollX: 0, scrollY: 0, scrollTo() {} },
  // "hang": reads never answer until the read timeout aborts them, which
  // the stub fires at once. Otherwise the timeout never fires.
  setTimeout(fn) { if (mode === "hang") setImmediate(fn); return 1; }, clearTimeout() {},
  AbortController,
  fetch(route, opts) {
    if (mode === "down") return Promise.reject(new TypeError("Failed to fetch"));
    if (mode === "hang") return new Promise((_, reject) => opts.signal.addEventListener("abort", () => reject(new Error("aborted"))));
    if (mode === "reads" && route !== "/api/v1/health") return Promise.reject(new TypeError("Failed to fetch"));
    if (mode === "401" && route !== "/api/v1/health") return Promise.resolve({ ok: false, status: 401 });
    return Promise.resolve({ ok: true, status: 200, json: async () => DATA[route] });
  },
};
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
// As in index.html: the banner and the sign-in form start hidden.
doc.getElementById("offline-banner").hidden = true;
doc.getElementById("signin").hidden = true;
const view = () => doc.getElementById("view-dashboard");
const bar = () => doc.getElementById("status-bar");
const snap = () => ({ offline: classes.has("offline"), banner: doc.getElementById("offline-banner").textContent,
  bannerHidden: doc.getElementById("offline-banner").hidden, refreshed: doc.getElementById("refreshed").textContent,
  bar: bar().getAttribute("aria-label") });
(async () => {
  const out = {};
  await ctx.load();
  out.first = snap();
  const kept = view().children[0];
  clock = t0 + 120; mode = "down";
  await ctx.load();
  out.down = snap();
  const txt = (n) => n.t !== undefined ? n.t : (n.children || []).map(txt).join("");
  out.downView = txt(view());
  clock = t0 + 180;
  await ctx.load();
  out.stillDown = snap();
  // #430 review: a language change while offline redraws the kept views,
  // the bar and the banner at once, in the new language.
  const relocalized = ctx.changeLanguage("qps-plocm");
  out.rtl = Object.assign(snap(), { view: txt(view()) });
  await relocalized;
  await ctx.changeLanguage("en");
  out.ltr = Object.assign(snap(), { view: txt(view()) });
  clock = t0 + 240; mode = "ok";
  await ctx.load();
  out.back = snap();
  out.viewRefreshed = view().children[0] !== kept;
  // #405 B1: back, but the token is refused: no offline mark over sign-in.
  clock = t0 + 300; mode = "down";
  await ctx.load();
  clock = t0 + 360; mode = "401";
  await ctx.load();
  out.refused = snap();
  out.signinShown = doc.getElementById("signin").hidden === false;
  // N1: a hung Station counts as offline after the read timeout.
  clock = t0 + 420; mode = "hang";
  await ctx.load();
  out.hung = snap();
  // N2: health answers, every status read is lost.
  clock = t0 + 480; mode = "ok";
  await ctx.load();
  clock = t0 + 540; mode = "reads";
  await ctx.load();
  out.reads = snap();
  process.stdout.write(JSON.stringify(out));
})();
"#;
        let Some(out) = run_app_js_in_node(HARNESS) else {
            return;
        };
        assert_eq!(out["first"]["offline"], false);
        assert_eq!(out["first"]["bannerHidden"], true);
        let down = &out["down"];
        assert_eq!(down["offline"], true);
        assert_eq!(down["bannerHidden"], false);
        assert_eq!(
            down["banner"],
            "Offline: the Station has not answered since 22:15Z. The values below are as of \
             22:13Z, the last successful read, and may be out of date."
        );
        assert_eq!(down["refreshed"], "Offline · as of 22:13Z");
        let bar = down["bar"].as_str().unwrap();
        assert!(
            bar.starts_with("Offline. Last known status as of 22:13Z. Internet: NOT YET."),
            "{bar}"
        );
        // The last values stay, but nothing says the Station is answering.
        let down_view = out["downView"].as_str().unwrap();
        assert!(down_view.contains("Not answering"), "{down_view}");
        assert!(!down_view.contains("Answering0.2.0"), "{down_view}");
        assert!(down_view.contains("0 messages"), "{down_view}");
        assert!(
            down_view.contains("Station health route is not answering."),
            "{down_view}"
        );
        // "Since" stays at the first failure while it lasts.
        assert_eq!(out["stillDown"]["banner"], down["banner"]);
        // A language change while offline: the kept views, the bar and the
        // banner switch at once (the RTL test locale wraps every string in
        // U+202E), and switch back the same way.
        let rtl = &out["rtl"];
        for key in ["view", "banner", "bar", "refreshed"] {
            let text = rtl[key].as_str().unwrap();
            assert!(text.contains('\u{202e}'), "{key}: {text}");
        }
        assert_eq!(rtl["offline"], true);
        // The bar's last-known status inside the label is redrawn too, not
        // only the "Offline" wording around it.
        let spoken = rtl["bar"].as_str().unwrap();
        assert!(spoken.contains("\u{202e}Internet\u{202c}"), "{spoken:?}");
        let ltr = &out["ltr"];
        assert_eq!(ltr["banner"], down["banner"]);
        assert_eq!(ltr["bar"], down["bar"]);
        assert_eq!(ltr["view"], out["downView"]);
        let back = &out["back"];
        assert_eq!(back["offline"], false);
        assert_eq!(back["bannerHidden"], true);
        assert!(back["bar"].as_str().unwrap().starts_with("Status. "));
        assert_eq!(out["viewRefreshed"], true);
        let refused = &out["refused"];
        assert_eq!(refused["offline"], false, "{refused}");
        assert_eq!(refused["bannerHidden"], true, "{refused}");
        assert_eq!(out["signinShown"], true);
        assert_eq!(out["refused"]["refreshed"], "Not loaded");
        assert_eq!(out["hung"]["offline"], true, "{}", out["hung"]);
        assert!(
            out["hung"]["banner"]
                .as_str()
                .unwrap()
                .starts_with("Offline: the Station has not answered since 22:20Z."),
            "{}",
            out["hung"]
        );
        assert_eq!(
            out["reads"]["banner"],
            "Offline: the Station answers its health check, but no status read has arrived \
             since 22:22Z. The values below are as of 22:21Z, the last successful read, and \
             may be out of date."
        );
    }

    #[test]
    fn offline_banner_is_a_status_region_in_main() {
        let main = &INDEX_HTML[INDEX_HTML.find("<main>").unwrap()..];
        assert!(main.contains(
            r#"<p id="offline-banner" class="offline-banner" role="status" hidden></p>"#
        ));
    }

    /// SW-19: the accessibility baseline, checked on every test run (so in
    /// CI) with no new dependency. One rule set, written once in the
    /// harness below, runs over the page (`index.html`, parsed into the
    /// same node shape) and over every view as app.js draws it, for a good,
    /// an empty, a failing and an unreachable Station:
    /// - the page has `lang`, a title, one `h1`, one `main`, a named `nav`;
    ///   ids are unique and every id reference (`for`, `aria-labelledby`,
    ///   `aria-controls`, `aria-describedby`) points at an element;
    /// - every link, button and summary has a name, every form control a
    ///   label, every image `alt`, every table a caption and header cells;
    ///   headings never skip a level and are never empty; no positive
    ///   `tabindex`; only known `role` values;
    /// - no colour-only state: every element coloured by state (tile, watch
    ///   cell, tag, status bar indicator) carries text, and the same text
    ///   never appears in two states, so the state survives without colour;
    /// - progress exposes numbers: a `progress` or `meter` element, or a
    ///   `progressbar` or `meter` role, needs a numeric value and digits in
    ///   its text.
    ///
    /// Text contrast in both themes is `both_themes_keep_text_contrast`.
    #[test]
    fn page_and_views_meet_the_accessibility_baseline() {
        const HARNESS: &str = r##"
const vm = require("vm");
const fs = require("fs");
function DomNode() {}
function make(tag) {
  return Object.assign(Object.create(DomNode.prototype), { tag, attrs: {}, children: [], className: "",
    setAttribute(k, v) { this.attrs[k] = String(v); },
    removeAttribute(k) { delete this.attrs[k]; },
    append(...c) { this.children.push(...c); } });
}
// index.html into the same shape. The page is small and well formed.
const VOID = new Set(["meta", "link", "input", "br", "img", "hr"]);
function decode(t) {
  return t.replace(/&#x([0-9a-f]+);/gi, (_, h) => String.fromCodePoint(parseInt(h, 16)))
    .replace(/&#([0-9]+);/g, (_, d) => String.fromCodePoint(+d))
    .replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&quot;/g, "\"").replace(/&amp;/g, "&");
}
function parse(html) {
  const root = make("#document");
  const stack = [root];
  const re = /<!--[\s\S]*?-->|<!DOCTYPE[^>]*>|<(\/?)([a-zA-Z0-9]+)((?:\s+[^\s=>]+(?:="[^"]*")?)*)\s*>|([^<]+)/g;
  let m;
  while ((m = re.exec(html))) {
    const top = stack[stack.length - 1];
    if (m[4] !== undefined) { top.children.push({ t: decode(m[4]) }); continue; }
    if (!m[2]) continue;
    const tag = m[2].toLowerCase();
    if (m[1]) {
      if (stack.length < 2 || top.tag !== tag) throw new Error("index.html: unexpected </" + tag + "> inside <" + top.tag + ">");
      stack.pop();
      continue;
    }
    const n = make(tag);
    for (const a of m[3].matchAll(/([^\s=>]+)(?:="([^"]*)")?/g)) {
      if (a[1] === "class") n.className = a[2]; else n.attrs[a[1]] = a[2] === undefined ? "" : decode(a[2]);
    }
    top.children.push(n);
    if (!VOID.has(tag)) stack.push(n);
  }
  if (stack.length !== 1) throw new Error("index.html: <" + stack[stack.length - 1].tag + "> not closed");
  return root;
}
function walk(n, f) { if (n && n.tag) { f(n); n.children.forEach((c) => walk(c, f)); } }
// Accessible name, simplified: aria-label wins, aria-hidden text is skipped.
function name(n) {
  if (n.t !== undefined) return n.t;
  if (n.attrs["aria-hidden"] === "true") return "";
  if (n.attrs["aria-label"]) return n.attrs["aria-label"];
  return n.children.map(name).join("");
}
const ROLES = new Set(["status", "alert", "region", "group", "list", "listitem", "note", "progressbar", "meter"]);
const problems = [];
const states = new Map(); // family -> text -> kind
function noteState(where, family, kind, text) {
  text = text.replace(/\s+/g, " ").trim();
  if (!text) { problems.push(where + ": " + family + "-" + kind + " has no text, only colour"); return; }
  const seen = states.get(family) || new Map();
  states.set(family, seen);
  const was = seen.get(text);
  if (was && was !== kind) problems.push(where + ": \"" + text + "\" shown as both " + was + " and " + kind + " (colour only)");
  seen.set(text, kind);
}
function check(where, roots, level) {
  let last = level;
  for (const root of roots) walk(root, (n) => {
    const at = where + " <" + n.tag + (n.className ? "." + n.className.split(" ").join(".") : "") + ">";
    const nm = name(n).trim();
    const h = /^h([1-6])$/.exec(n.tag);
    if (h) {
      if (+h[1] > last + 1) problems.push(at + ": skips from h" + last + " to h" + h[1]);
      if (!nm) problems.push(at + ": empty heading");
      last = +h[1];
    }
    if (["a", "button", "summary"].includes(n.tag) && !nm) problems.push(at + ": no accessible name");
    if (n.tag === "a" && !n.attrs.href) problems.push(at + ": link without href");
    if (n.tag === "img" && !("alt" in n.attrs)) problems.push(at + ": image without alt");
    if ("tabindex" in n.attrs && +n.attrs.tabindex > 0) problems.push(at + ": positive tabindex");
    if ("role" in n.attrs && !ROLES.has(n.attrs.role)) problems.push(at + ": unexpected role " + n.attrs.role);
    if (n.tag === "table") {
      if (!n.children.some((c) => c.tag === "caption")) problems.push(at + ": table without caption");
      let th = 0; walk(n, (c) => { if (c.tag === "th") th++; });
      if (!th) problems.push(at + ": table without header cells");
    }
    if (["progress", "meter"].includes(n.tag) || ["progressbar", "meter"].includes(n.attrs.role)) {
      const v = n.attrs["aria-valuenow"] !== undefined ? n.attrs["aria-valuenow"] : n.attrs.value;
      if (v === undefined || !isFinite(+v)) problems.push(at + ": progress without a numeric value");
      if (!/[0-9]/.test(nm)) problems.push(at + ": progress without a number in its text");
    }
    const st = /\b(tile|cell|tag|si)-(real|empty|notyet|error)\b/.exec(n.className);
    if (st) noteState(at, st[1], st[2], st[1] === "si" ? n.children.filter((c) => c.tag).map(name).join(" ") : nm);
  });
}
// ---- the page
const [APP, PAGE] = fs.readFileSync(0, "utf8").split("\u0000");
const page = parse(PAGE);
const all = [];
walk(page, (n) => all.push(n));
const byTag = (t) => all.filter((n) => n.tag === t);
const ids = new Map();
for (const n of all) if (n.attrs.id !== undefined) {
  if (ids.has(n.attrs.id)) problems.push("page: duplicate id " + n.attrs.id);
  ids.set(n.attrs.id, n);
}
if (!(byTag("html")[0] || { attrs: {} }).attrs.lang) problems.push("page: <html> without lang");
if (!byTag("title").length || !name(byTag("title")[0]).trim()) problems.push("page: no title");
if (byTag("h1").length !== 1) problems.push("page: " + byTag("h1").length + " h1 elements, want 1");
if (byTag("main").length !== 1) problems.push("page: " + byTag("main").length + " main elements, want 1");
for (const nav of byTag("nav")) if (!nav.attrs["aria-label"] && !nav.attrs["aria-labelledby"]) problems.push("page: nav without a name");
for (const n of all) for (const a of ["for", "aria-labelledby", "aria-controls", "aria-describedby"]) {
  if (n.attrs[a] === undefined) continue;
  for (const ref of n.attrs[a].split(/\s+/)) if (!ids.has(ref)) problems.push("page: " + a + "=\"" + ref + "\" points at nothing");
}
const labelled = new Set(byTag("label").map((l) => l.attrs.for).filter(Boolean));
for (const l of byTag("label")) walk(l, (c) => { if (c !== l && c.attrs.id) labelled.add(c.attrs.id); });
for (const n of all) if (["input", "select", "textarea"].includes(n.tag) && n.attrs.type !== "hidden"
  && !labelled.has(n.attrs.id) && !n.attrs["aria-label"] && !n.attrs["aria-labelledby"]) problems.push("page: <" + n.tag + "#" + n.attrs.id + "> without a label");
// The page as served, before app.js fills anything in.
check("page", [page], 0);
// ---- the views, as app.js draws them
const statusNodes = {};
const ctx = {
  document: {
    getElementById(id) {
      if (!id.startsWith("sb-")) return make("x");
      if (!statusNodes[id]) {
        const label = make("span"); label.className = "si-label"; label.children.push({ t: id.slice(3) });
        const value = make("span"); value.className = "si-value";
        Object.defineProperty(value, "textContent", { set(t) { value.children = [{ t }]; } });
        const n = make("span"); n.children.push(label, value);
        n.querySelector = () => value;
        statusNodes[id] = n;
      }
      return statusNodes[id];
    },
    addEventListener() {}, createElement: make, createTextNode(t) { return { t }; },
    body: { classList: { toggle() {} } },
  },
  sessionStorage: { getItem() { return null; }, setItem() {}, removeItem() {} },
  location: { hash: "" }, window: { addEventListener() {} }, setInterval() {},
  fetch() { return new Promise(() => {}); }, console,
};
ctx.Node = DomNode;
vm.createContext(ctx);
vm.runInContext(APP, ctx);
const now = 1700000600;
const ok = (route, data) => ({ route, status: 200, data });
const no = (route, status) => ({ route, status, data: null });
const ind = (state, extra) => Object.assign({ state, source: "s", observed_at_unix: null, value: null, note: "n" }, extra);
const spool = (records) => ({ file_present: true, records, latest_record_at_unix: records ? now - 300 : null });
const good = {
  health: ok("/api/v1/health", { status: "ok" }),
  station: ok("/api/v1/station", { station_name: "Lab", station_id: "stn-1", service_version: "0.2.0", api_version: "1", created_at_unix: now - 86400 }),
  link: ok("/api/v1/link", { radio: { rigctld_address: "127.0.0.1:4532", last_snapshot: { frequency_hz: 14105000, mode: "PKTUSB", ptt_active: true, passband_hz: 2400 }, last_success_at_unix: now - 20, consecutive_failures: 0, note: "n" },
    ocp_spool: { custody_received: spool(3), custody_given: spool(2), handed_to_postfix: spool(1) }, note: "n", warnings: [], not_available: ["Band split"] }),
  queue: ok("/api/v1/queues/outbound", { entries: [{ arrival_time_unix: now - 600 }, { arrival_time_unix: null }] }),
  history: ok("/api/v1/queues/outbound/history", { jobs: [{ queue_id: "A1", arrival_time_unix: now - 900, message_size: 2048, recipients: ["a@b"], evidence_state: "left_postfix_queue" }] }),
  observer: ok("/api/v1/queues/outbound/observer", { mode: "poll", poll_interval_seconds: 30, last_success_at_unix: now - 10, consecutive_failures: 0, last_error: null }),
  storage: ok("/api/v1/security/storage", { production_storage_ready: true, note: "n" }),
};
const empty = Object.assign({}, good, {
  link: ok("/api/v1/link", { radio: { rigctld_address: "127.0.0.1:4532" }, ocp_spool: {}, note: "n", warnings: [], not_available: [] }),
  queue: ok("/api/v1/queues/outbound", { entries: [] }),
  history: ok("/api/v1/queues/outbound/history", { jobs: [] }),
});
const failing = Object.assign({}, good, {
  link: ok("/api/v1/link", { radio: { rigctld_address: "127.0.0.1:4532", last_error: "timeout" }, ocp_spool: {}, note: "n", warnings: ["1 unreadable line"], not_available: [] }),
  observer: ok("/api/v1/queues/outbound/observer", { mode: "poll", poll_interval_seconds: 30, last_success_at_unix: now - 900, consecutive_failures: 3, last_error: "boom" }),
  storage: no("/api/v1/security/storage", 503),
  history: no("/api/v1/queues/outbound/history", 403),
});
const unreachable = Object.fromEntries(Object.entries(good).map(([k, v]) => [k, no(v.route, 0)]));
const summaries = {
  good: { internet: ind("not_yet"), radio: ind("observed", { value: "14.105 MHz", observed_at_unix: now - 20 }), grid: ind("observed", { observed_at_unix: now - 300 }), queued: ind("observed", { count: 2, value: "2", observed_at_unix: now - 10 }) },
  empty: { internet: ind("not_yet"), radio: ind("not_configured"), grid: ind("no_record"), queued: ind("observed", { count: 0, value: "0", observed_at_unix: now - 10 }) },
  failing: { internet: ind("not_yet"), radio: ind("failing"), grid: ind("failing"), queued: ind("failing", { count: 2 }) },
};
for (const [label, d, s] of [["good", good, summaries.good], ["empty", empty, summaries.empty], ["failing", failing, summaries.failing], ["unreachable", unreachable, null]]) {
  check(label + " dashboard", ctx.renderDashboard(d, s, now), 1);
  check(label + " overview", ctx.renderOverview(d, now), 1);
  check(label + " watch", ctx.renderWatch(d, now), 1);
  check(label + " radio", ctx.renderRadio(d, now), 1);
  check(label + " status", ctx.renderStatus(s ? ok("/api/v1/status/summary", Object.assign({ note: "n" }, s)) : no("/api/v1/status/summary", 0), now), 1);
  ctx.renderStatusBar(s, now);
  check(label + " status bar", Object.values(statusNodes), 1);
}
process.stdout.write(JSON.stringify({ problems, families: [...states.keys()].sort(), stateTexts: [...states.values()].reduce((a, m) => a + m.size, 0) }));
"##;
        // messages.js and app.js, a NUL, then index.html, on the harness's
        // stdin.
        let Some(out) = run_node_with_stdin(
            HARNESS,
            &format!("{MESSAGES_JS}\n{APP_JS}\u{0}{INDEX_HTML}"),
        ) else {
            return;
        };
        let problems: Vec<String> = serde_json::from_value(out["problems"].clone()).unwrap();
        assert!(
            problems.is_empty(),
            "accessibility baseline:\n{}",
            problems.join("\n")
        );
        // The colour-only rule saw every family, so it ran on real output.
        assert_eq!(
            out["families"],
            serde_json::json!(["cell", "si", "tag", "tile"])
        );
        assert!(out["stateTexts"].as_u64().unwrap() > 20, "{out}");
        // Text is never dimmed with opacity, which would undercut the
        // contrast test (the offline view did, at 0.6). Only 0 and 1, the
        // visually hidden label pattern, are allowed.
        // Any spacing before the colon counts too (Gaeta N1 on #424).
        for (i, _) in STYLE_CSS.match_indices("opacity") {
            let rest = STYLE_CSS[i + 7..].trim_start();
            let Some(rest) = rest.strip_prefix(':') else {
                continue;
            };
            let value = rest.trim_start();
            let value = value.split([';', ' ', '}']).next().unwrap();
            assert!(
                value == "0" || value == "1",
                "style.css sets opacity: {value}"
            );
        }
    }

    /// The custom properties declared in the CSS block that starts at
    /// `selector`, as (name, value) pairs.
    fn css_vars(selector: &str) -> Vec<(String, String)> {
        let start = STYLE_CSS
            .find(selector)
            .unwrap_or_else(|| panic!("{selector}"));
        let body = &STYLE_CSS[start..];
        let body = &body[body.find('{').unwrap() + 1..body.find('}').unwrap()];
        body.split(';')
            .filter_map(|decl| {
                let (k, v) = decl.split_once(':')?;
                let k = k.trim();
                k.starts_with("--")
                    .then(|| (k.to_string(), v.trim().to_string()))
            })
            .collect()
    }

    fn relative_luminance(hex: &str) -> f64 {
        let hex = hex.trim_start_matches('#');
        let channel = |i: usize| {
            let c = f64::from(u8::from_str_radix(&hex[i..i + 2], 16).unwrap()) / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(0) + 0.7152 * channel(2) + 0.0722 * channel(4)
    }

    fn contrast(a: &str, b: &str) -> f64 {
        let (x, y) = (relative_luminance(a), relative_luminance(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    #[test]
    fn both_themes_keep_text_contrast() {
        // SW-18: dark (default) and light, each checked to WCAG AA 4.5:1 for
        // every colour used as text, on both the page and panel backgrounds.
        let dark = css_vars(":root {");
        let light = css_vars(r#":root[data-theme="light"] {"#);
        // The system-light copy must match the chosen-light copy.
        assert_eq!(css_vars(r#":root:not([data-theme="dark"]) {"#), light);
        for (name, vars) in [("dark", &dark), ("light", &light)] {
            let get = |k: &str| {
                vars.iter()
                    .find(|(n, _)| n == k)
                    .map(|(_, v)| v.as_str())
                    .unwrap_or_else(|| panic!("{name} lacks {k}"))
            };
            for fg in [
                "--text", "--muted", "--real", "--empty", "--notyet", "--error", "--accent",
            ] {
                for bg in ["--bg", "--panel"] {
                    let ratio = contrast(get(fg), get(bg));
                    assert!(ratio >= 4.5, "{name}: {fg} on {bg} is {ratio:.2}:1");
                }
            }
            // The current-page nav item puts text on --line.
            assert!(contrast(get("--text"), get("--line")) >= 4.5, "{name}");
        }
        assert!(STYLE_CSS.contains("@media (prefers-color-scheme: light)"));
    }

    #[test]
    fn theme_picker_is_a_labelled_native_select() {
        let header =
            &INDEX_HTML[INDEX_HTML.find("<header").unwrap()..INDEX_HTML.find("</header>").unwrap()];
        assert!(header
            .contains(r#"<label class="theme-pick" for="theme"><span data-i18n>Theme</span>"#));
        for opt in [
            r#"<option value="auto" data-i18n>Match system</option>"#,
            r#"<option value="dark" data-i18n>Dark</option>"#,
            r#"<option value="light" data-i18n>Light</option>"#,
        ] {
            assert!(header.contains(opt), "{opt}");
        }
    }

    /// Runs applyTheme in Node: "dark" and "light" set data-theme and are
    /// kept for the tab; "auto" (or anything unknown) removes both, so the
    /// system preference applies.
    #[test]
    fn theme_choice_sets_data_theme_and_follows_system_on_auto() {
        const HARNESS: &str = r#"
const vm = require("vm");
const fs = require("fs");
const attrs = {};
const store = {};
const select = { value: "" };
const ctx = {
  document: { getElementById(id) { return id === "theme" ? select : {}; }, addEventListener() {},
    documentElement: { setAttribute(k, v) { attrs[k] = v; }, removeAttribute(k) { delete attrs[k]; } },
    body: { classList: { toggle() {} } } },
  sessionStorage: { getItem(k) { return k in store ? store[k] : null; },
    setItem(k, v) { store[k] = String(v); }, removeItem(k) { delete store[k]; } },
  location: { hash: "" }, window: { addEventListener() {} }, Node: function () {},
  setInterval() {}, fetch() { return new Promise(() => {}); }, console,
};
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
const snap = () => ({ attr: attrs["data-theme"] || null, select: select.value, start: ctx.themeAtStart() });
const out = {};
ctx.applyTheme(ctx.themeAtStart()); out.start = snap();
ctx.applyTheme("light"); out.light = snap();
ctx.applyTheme("dark"); out.dark = snap();
ctx.applyTheme("auto"); out.auto = snap();
ctx.applyTheme("neon"); out.unknown = snap();
process.stdout.write(JSON.stringify(out));
"#;
        let Some(out) = run_app_js_in_node(HARNESS) else {
            return;
        };
        let expect = |attr: Option<&str>, select: &str| serde_json::json!({ "attr": attr, "select": select, "start": select });
        assert_eq!(out["start"], expect(None, "auto"));
        assert_eq!(out["light"], expect(Some("light"), "light"));
        assert_eq!(out["dark"], expect(Some("dark"), "dark"));
        assert_eq!(out["auto"], expect(None, "auto"));
        assert_eq!(out["unknown"], expect(None, "auto"));
    }

    /// SW-17: runs showView, startView, setNavCollapsed and the page's
    /// DOMContentLoaded startup in Node. Watch
    /// and the navigation collapse are separate settings: entering or
    /// leaving Watch leaves the collapse alone, collapsing or expanding the
    /// navigation leaves Watch on, and both are kept for the tab, so a
    /// reload without a #view returns to Watch with the navigation as it was.
    #[test]
    fn watch_mode_and_nav_collapse_are_independent_and_kept() {
        const HARNESS: &str = r##"
const vm = require("vm");
const fs = require("fs");
const nodes = {};
function node(id) {
  if (!nodes[id]) {
    const attrs = {};
    nodes[id] = { id, hidden: false, textContent: "", value: "", attrs,
      setAttribute(k, v) { attrs[k] = String(v); }, getAttribute(k) { return k in attrs ? attrs[k] : null; },
      removeAttribute(k) { delete attrs[k]; }, addEventListener() {}, replaceChildren() {} };
  }
  return nodes[id];
}
const classes = new Set();
const store = {};
const loc = { hash: "" };
let ready = null;
let pushed = 0;
function makeCtx() {
  const ctx = {
    document: { getElementById: node, documentElement: node("html"),
      // The SW-20 startup fills the Language menu.
      createElement() { return { setAttribute() {}, append() {} }; }, createTextNode(t) { return { t }; },
      addEventListener(type, fn) { if (type === "DOMContentLoaded") ready = fn; },
      body: { classList: { toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
        add(c) { classes.add(c); }, remove(c) { classes.delete(c); } } } },
    sessionStorage: { getItem(k) { return k in store ? store[k] : null; },
      setItem(k, v) { store[k] = String(v); }, removeItem(k) { delete store[k]; } },
    location: loc, window: { addEventListener() {} }, Node: function () {},
    history: { replaceState(_s, _t, url) { loc.hash = url; }, pushState() { pushed++; } },
    navigator: { languages: ["en"] },
    AbortController, setTimeout() {}, clearTimeout() {},
    setInterval() {}, fetch() { return new Promise(() => {}); }, console,
  };
  vm.createContext(ctx);
  vm.runInContext(src, ctx);
  return ctx;
}
const src = fs.readFileSync(0, "utf8");
let ctx = makeCtx();
const snap = () => ({ watching: classes.has("watching"), collapsed: classes.has("nav-collapsed"),
  watchHidden: node("view-watch").hidden });
const out = {};
ctx.setNavCollapsed(true);
loc.hash = "#watch"; ctx.showView();
out.enterWatch = snap();
ctx.toggleNav();
out.expandInWatch = snap();
ctx.toggleNav();
out.collapseInWatch = snap();
// Reload the tab at the bare URL and run the page's own startup:
// Watch and the collapse both come back, with no new history entry.
classes.clear(); loc.hash = "";
ctx = makeCtx();
out.startView = ctx.startView();
ready();
out.afterReload = snap();
out.hashAfterReload = loc.hash;
out.pushed = pushed;
// Leaving Watch keeps the collapse and forgets Watch.
loc.hash = "#overview"; ctx.showView();
out.leaveWatch = snap();
loc.hash = "";
out.startAfterLeave = ctx.startView();
loc.hash = "#status";
out.urlWins = ctx.startView();
process.stdout.write(JSON.stringify(out));
"##;
        let Some(out) = run_app_js_in_node(HARNESS) else {
            return;
        };
        let state = |watching: bool, collapsed: bool| {
            serde_json::json!({
                "watching": watching, "collapsed": collapsed, "watchHidden": !watching,
            })
        };
        assert_eq!(out["enterWatch"], state(true, true));
        assert_eq!(out["expandInWatch"], state(true, false));
        assert_eq!(out["collapseInWatch"], state(true, true));
        assert_eq!(out["startView"], "watch");
        assert_eq!(out["afterReload"], state(true, true));
        assert_eq!(out["hashAfterReload"], "#watch");
        assert_eq!(out["pushed"], 0);
        assert_eq!(out["leaveWatch"], state(false, true));
        assert_eq!(out["startAfterLeave"], "dashboard");
        assert_eq!(out["urlWins"], "status");
    }

    /// SW-20: the message catalogue is complete and exact. Every string
    /// app.js shows (`t("…")`, or `msg("…")` for a table translated where
    /// it is shown) and every `data-i18n` text or `data-i18n-attr` value in
    /// index.html is in MESSAGES, MESSAGES has nothing else and no
    /// duplicates, every other `t(` takes a known variable (never a string
    /// built on the spot), and each locale's translations use known keys
    /// with the same placeholders.
    #[test]
    fn message_catalogue_matches_the_strings_in_use() {
        let harness = format!(
            "const PAGE = {};\n{}",
            serde_json::to_string(INDEX_HTML).unwrap(),
            r##"
const vm = require("vm");
const fs = require("fs");
const src = fs.readFileSync(0, "utf8");
const ctx = { console, document: { addEventListener() {} } };
vm.createContext(ctx);
vm.runInContext(src + "\n;globalThis.__m = { MESSAGES, LOCALES };", ctx);
const { MESSAGES, LOCALES } = ctx.__m;
const app = src.slice(src.indexOf("// OceanMail Station web UI, preview"));
const used = new Set();
for (const m of app.matchAll(/\b(?:t|msg)\("((?:[^"\\]|\\.)*)"/g)) used.add(JSON.parse('"' + m[1] + '"'));
for (const m of PAGE.matchAll(/<\w+[^>]*\sdata-i18n(?=[\s>])[^>]*>([^<]*)</g)) used.add(m[1]);
for (const m of PAGE.matchAll(/<[^>]*\sdata-i18n-attr="([a-z-]+)"[^>]*>/g)) {
  const value = new RegExp("\\s" + m[1] + '="([^"]*)"').exec(m[0]);
  used.add(value ? value[1] : "(" + m[1] + " missing)");
}
const listed = new Set(MESSAGES);
const dynamic = [...app.matchAll(/\bt\((?!")([^,)]+)/g)].map((m) => m[1]).sort();
const ph = (s) => [...s.matchAll(/\{\d+\}/g)].map((m) => m[0]).sort().join();
const badLocales = [];
for (const [code, l] of Object.entries(LOCALES)) {
  if (!["ltr", "rtl"].includes(l.dir) || !l.name) badLocales.push(code + ": name or dir");
  for (const [k, v] of Object.entries(l.strings || {})) {
    if (!listed.has(k)) badLocales.push(code + ": unknown key " + k);
    if (ph(k) !== ph(v)) badLocales.push(code + ": placeholders differ in " + k);
  }
}
process.stdout.write(JSON.stringify({
  missing: [...used].filter((k) => !listed.has(k)),
  unused: MESSAGES.filter((k) => !used.has(k)),
  duplicates: MESSAGES.filter((k, i) => MESSAGES.indexOf(k) !== i),
  dynamic: [...new Set(dynamic)], badLocales, count: MESSAGES.length,
}));
"##
        );
        let Some(out) = run_app_js_in_node(&harness) else {
            return;
        };
        for key in ["missing", "unused", "duplicates", "badLocales"] {
            assert_eq!(out[key], serde_json::json!([]), "{key}: {out}");
        }
        // The only keys not written out where they are shown: table entries
        // marked with msg(), and the page's own English text.
        assert_eq!(
            out["dynamic"],
            serde_json::json!([
                "STATE_TEXT[ind.state]",
                "node.getAttribute(\"data-i18n-source\"",
                "node.getAttribute(key",
                "text",
                "title",
                "what",
                "why",
            ]),
            "{out}"
        );
        assert!(out["count"].as_u64().unwrap() > 150, "{out}");
    }

    /// SW-20: renders every view in the right-to-left test locale, whose
    /// strings are the English text reversed for display (U+202E). Any text
    /// the operator would read that is not from the catalogue shows up
    /// here, apart from Station data and numbers. Also: the locale sets
    /// `dir="rtl"` and `lang` on <html>, isolates each argument (U+2068 …
    /// U+2069) so times and routes keep their direction, and English comes
    /// back unchanged.
    #[test]
    fn rtl_test_locale_covers_every_view_and_sets_dir() {
        const HARNESS: &str = r##"
const vm = require("vm");
const fs = require("fs");
function DomNode() {}
function make(tag) {
  return Object.assign(Object.create(DomNode.prototype), { tag, attrs: {}, children: [], className: "",
    setAttribute(k, v) { this.attrs[k] = String(v); }, getAttribute(k) { return k in this.attrs ? this.attrs[k] : null; },
    removeAttribute(k) { delete this.attrs[k]; }, append(...c) { this.children.push(...c); } });
}
const ids = {};
const byId = (id) => ids[id] || (ids[id] = Object.assign(make("x"), { querySelector() { return make("x"); } }));
const html = make("html");
const stored = [];
const ctx = {
  document: { getElementById: byId, documentElement: html, addEventListener() {}, createElement: make,
    createTextNode(t) { return { t }; }, body: { classList: { toggle() {} } } },
  sessionStorage: { getItem() { return null; }, setItem(k) { stored.push(k); }, removeItem() {} },
  location: { hash: "" }, window: { addEventListener() {} }, setInterval() {},
  fetch() { return new Promise(() => {}); }, console,
};
ctx.Node = DomNode;
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(0, "utf8"), ctx);
function texts(n, out) { if (n.t !== undefined) out.push(n.t); else (n.children || []).forEach((c) => texts(c, out)); return out; }
const now = 1700000600;
const ok = (route, data) => ({ route, status: 200, data });
const no = (route, status) => ({ route, status, data: null });
const ind = (state, extra) => Object.assign({ state, source: "SRC", observed_at_unix: null, value: null, note: "NOTE" }, extra);
const spool = (records) => ({ file_present: true, records, latest_record_at_unix: now - 300 });
const good = {
  health: ok("/api/v1/health", { status: "ok" }),
  station: ok("/api/v1/station", { station_name: "Lab", station_id: "stn-1", service_version: "0.2.0", api_version: "1", created_at_unix: now - 86400 }),
  link: ok("/api/v1/link", { radio: { rigctld_address: "127.0.0.1:4532", last_error: "timeout", last_snapshot: { frequency_hz: 14105000, mode: "PKTUSB", ptt_active: true, passband_hz: 2400 }, last_success_at_unix: now - 20, consecutive_failures: 1, note: "NOTE" },
    ocp_spool: { custody_received: spool(3), custody_given: spool(2) }, note: "NOTE", warnings: ["WARN"], not_available: ["GAP"] }),
  queue: ok("/api/v1/queues/outbound", { entries: [{ arrival_time_unix: now - 600 }] }),
  history: ok("/api/v1/queues/outbound/history", { jobs: [{ queue_id: "A1", arrival_time_unix: now - 900, message_size: 2048, recipients: ["a@b"], evidence_state: "left_postfix_queue" }] }),
  observer: ok("/api/v1/queues/outbound/observer", { mode: "poll", poll_interval_seconds: 30, last_success_at_unix: now - 10, consecutive_failures: 2, last_error: "boom" }),
  storage: ok("/api/v1/security/storage", { production_storage_ready: false, note: "NOTE" }),
};
const failing = Object.fromEntries(Object.entries(good).map(([k, v]) => [k, no(v.route, k === "station" ? 401 : 503)]));
const empty = Object.assign({}, good, {
  link: ok("/api/v1/link", { radio: {}, ocp_spool: {}, note: "NOTE", warnings: [], not_available: [] }),
  queue: ok("/api/v1/queues/outbound", { entries: [] }),
  history: ok("/api/v1/queues/outbound/history", { jobs: [] }),
  observer: ok("/api/v1/queues/outbound/observer", { mode: "poll", poll_interval_seconds: 30, last_success_at_unix: null, consecutive_failures: 0, last_error: null }),
  storage: ok("/api/v1/security/storage", { production_storage_ready: true, note: "NOTE" }),
});
const summary = { note: "NOTE", internet: ind("not_yet"), radio: ind("observed", { value: "14.105 MHz", observed_at_unix: now - 20 }),
  grid: ind("observed", { observed_at_unix: now - 300 }), queued: ind("failing", { count: 2 }) };
const data = new Set(["Lab", "stn-1", "0.2.0", "ok", "127.0.0.1:4532", "timeout", "PKTUSB", "NOTE", "WARN", "GAP", "A1",
  "left_postfix_queue", "poll", "boom", "SRC", "rigctld", "TX", "14.105 MHz", "1970-01-01T00:00:00.000Z"]);
const out = { english: ctx.t("Oldest {0}", "5 min ago"), lang: null, dir: null, leaks: [] };
out.picked = [ctx.pickLocale(["fr-CA", "en-GB"]), ctx.pickLocale(["ar"]), ctx.pickLocale([])];
ctx.applyLocale("qps-plocm");
out.lang = html.attrs.lang; out.dir = html.attrs.dir;
out.arg = ctx.t("Oldest {0}", "5 min ago");
const all = [];
for (const d of [good, empty, failing]) {
  for (const nodes of [ctx.renderDashboard(d, summary, now), ctx.renderOverview(d, now), ctx.renderWatch(d, now), ctx.renderRadio(d, now),
    ctx.renderStatus(ok("/api/v1/status/summary", summary), now), ctx.renderStatus(no("/api/v1/status/summary", 0), now)]) {
    for (const n of nodes) texts(n, all);
  }
}
ctx.renderStatusBar(summary, now);
all.push(byId("status-bar").attrs["aria-label"]);
for (const s of all) {
  const plain = String(s).replace(/\u2068[^\u2069]*\u2069/g, "");
  if (plain.includes("\u202e")) continue;
  if (/^[\s\d.:·—?()\/,-]*$/.test(plain) || data.has(plain.trim()) || /^\/api\/v1\//.test(plain.trim())
    || /^\d{4}-\d\d-\d\dT[\d:.]+Z$/.test(plain)) continue;
  out.leaks.push(s);
}
ctx.applyLocale("en");
out.back = [html.attrs.lang, html.attrs.dir, ctx.t("Oldest {0}", "5 min ago")];
out.stored = stored;
process.stdout.write(JSON.stringify(out));
"##;
        let Some(out) = run_app_js_in_node(HARNESS) else {
            return;
        };
        assert_eq!(out["leaks"], serde_json::json!([]), "{out}");
        assert_eq!(out["english"], "Oldest 5 min ago");
        // Only the browser's languages pick a locale; the test locale is
        // never picked on its own, and nothing about the choice is stored.
        assert_eq!(out["picked"], serde_json::json!(["en", "en", "en"]));
        assert_eq!(out["dir"], "rtl");
        assert_eq!(out["lang"], "en");
        assert_eq!(
            out["arg"],
            "\u{202e}Oldest \u{202c}\u{2068}5 min ago\u{2069}"
        );
        assert_eq!(
            out["back"],
            serde_json::json!(["en", "ltr", "Oldest 5 min ago"])
        );
        assert_eq!(out["stored"], serde_json::json!([]));
    }

    /// SW-20: the layout mirrors under `dir="rtl"` because the style sheet
    /// uses logical properties only (inline start and end), never a
    /// physical left or right; the page declares its direction and UTF-8.
    #[test]
    fn layout_uses_logical_properties_and_utf8() {
        let mut css = STYLE_CSS.to_string();
        while let Some(start) = css.find("/*") {
            let end = start + css[start..].find("*/").unwrap() + 2;
            css.replace_range(start..end, "");
        }
        for word in css.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')) {
            for side in ["left", "right"] {
                assert!(
                    word != side
                        && !word.starts_with(&format!("{side}-"))
                        && !word.ends_with(&format!("-{side}"))
                        && !word.contains(&format!("-{side}-")),
                    "style.css uses a physical side: {word}"
                );
            }
        }
        assert!(INDEX_HTML.contains(r#"<html lang="en" dir="ltr">"#));
        assert!(INDEX_HTML.contains(r#"<meta charset="utf-8">"#));
        assert!(INDEX_HTML.contains(r#"<label class="theme-pick" for="language">"#));
        assert!(STYLE_CSS.contains(r#"[dir="rtl"] .nav-toggle-icon"#));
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
