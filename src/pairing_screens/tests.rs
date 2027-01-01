use super::*;
use crate::web_ui::CONTENT_SECURITY_POLICY;
use serde_json::{json, Value};

const ASSETS: [(&str, &str); 6] = [
    ("codes.js", CODES_JS),
    ("display.js", DISPLAY_JS),
    ("display.html", DISPLAY_HTML),
    ("admin.js", ADMIN_JS),
    ("admin.html", ADMIN_HTML),
    ("style.css", STYLE_CSS),
];

/// Which listener serves which page is checked on a real Station
/// (`tests/lan_tls.rs`, `tests/station_lifecycle.rs`).
#[test]
fn the_admin_page_is_served_with_hsts_and_the_shared_headers() {
    let r = tls_asset(HTML, ADMIN_HTML);
    assert_eq!(
        r.headers()[header::STRICT_TRANSPORT_SECURITY],
        "max-age=31536000"
    );
    assert_eq!(
        r.headers()[header::CONTENT_SECURITY_POLICY],
        CONTENT_SECURITY_POLICY
    );
}

#[test]
fn assets_are_self_contained_and_never_write_html_from_data() {
    for (name, text) in ASSETS {
        for bad in [
            "http://",
            "https://",
            "//cdn",
            "@import",
            "url(",
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
            "new Function",
            "localStorage",
            "document.cookie",
            "<script>",
            "<style",
            " style=",
            " onclick",
        ] {
            assert!(!text.contains(bad), "{name} contains {bad}");
        }
    }
    assert_eq!(
        CODES_JS.matches("fetch(").count(),
        1,
        "one fetch helper only"
    );
    assert!(CODES_JS.contains(r#"credentials: "omit""#));
    assert!(CODES_JS.contains(r#"redirect: "error""#));
    for text in [DISPLAY_JS, ADMIN_JS] {
        assert!(!text.contains("fetch("));
    }
}

/// The display is not signed in, so it names no route that needs it and
/// reads no token.
#[test]
fn the_display_can_only_make_read_and_cancel_codes() {
    for text in [CODES_JS, DISPLAY_JS, DISPLAY_HTML] {
        for bad in [
            "/waiting",
            "approve\"",
            "refuse\"",
            "/revoke",
            "/permissions",
            "sessionStorage",
        ] {
            assert!(!text.contains(bad), "display names {bad}");
        }
    }
    assert_eq!(CODES_JS.matches("\"/api/").count(), 1);
    assert!(CODES_JS.contains(r#"const PAIRINGS = "/api/v1/devices/pairings";"#));
    assert!(DISPLAY_JS.contains("token: () => null"));
}

/// The approval page reads the session the pairing page made.
#[test]
fn the_admin_page_uses_the_pairing_pages_session() {
    let key = r#"const TOKEN_KEY = "oceanmail-station-device-token";"#;
    assert!(ADMIN_JS.contains(key));
    assert!(include_str!("../pairing_ui/app.js").contains(key));
}

/// Runs `scripts` and then `scenario` in Node with the DOM, timers and
/// fetch stubbed. `None` without node locally; in CI node is required.
fn run_in_node(scripts: &[&str], scenario: &str) -> Option<Value> {
    const HARNESS: &str = r##"
const vm = require("vm");
const nodes = {};
function make(tag) {
  return { tag, hidden: false, value: "", textContent: "", className: "", children: [], attrs: {}, listeners: {},
    disabled: false, checked: false, focused: 0,
    addEventListener(t, f) { this.listeners[t] = f; }, setAttribute(k, v) { this.attrs[k] = v; },
    append(...c) { this.children.push(...c); }, replaceChildren(...c) { this.children = c; }, focus() { this.focused++; } };
}
const $ = (id) => nodes[id] || (nodes[id] = make("#" + id));
// As fetch does it: an abort ends the wait, for the answer or for its body.
const unlessAborted = (signal, value) => Promise.race([value, new Promise((_, no) => signal.addEventListener("abort", () => no(signal.reason)))]);
const store = {}, calls = [], timers = [], ready = [];
let answers = [];
let nowMs = 1_000_000_000;
class FakeDate extends Date { constructor(...a) { super(...(a.length ? a : [nowMs])); } static now() { return nowMs; } }
const ctx = {
  document: { getElementById: $, createElement: make, addEventListener(t, f) { ready.push(f); } },
  sessionStorage: { getItem: (k) => (k in store ? store[k] : null) },
  setInterval: (fn, ms) => { timers.push({ fn, ms }); },
  setTimeout: (fn, ms) => { const t = { ms, fn: () => { ctx.clearTimeout(t); fn(); } }; timers.push(t); return t; },
  clearTimeout: (t) => { if (timers.includes(t)) timers.splice(timers.indexOf(t), 1); },
  AbortController,
  fetch: async (route, opts) => {
    calls.push({ route, method: opts.method, auth: opts.headers.Authorization || null, ...("X-OceanMail-Admin-PIN" in opts.headers ? { pin: opts.headers["X-OceanMail-Admin-PIN"] } : {}), body: opts.body ? JSON.parse(opts.body) : null });
    const next = await unlessAborted(opts.signal, answers.shift());
    if (!next) throw new Error("no answer");
    const [status, data, date] = next;
    return { status, headers: { get: () => date || null }, json: () => unlessAborted(opts.signal, data) };
  },
  Date: FakeDate, console, encodeURIComponent,
};
vm.createContext(ctx);
const settle = () => new Promise((r) => setImmediate(r));
const all = (n) => [n, ...n.children.flatMap(all)];
const find = (n, test) => all(n).filter((c) => !c.hidden && test(c));
// Text on screen: a hidden node and everything in it is left out.
const text = (n) => (n.hidden ? "" : [n.textContent, ...n.children.map(text)].filter(Boolean).join(" "));
const press = async (root, label) => { await find(root, (n) => n.tag === "button" && n.textContent === label)[0].listeners.click(); await settle(); };
const tick = async (ms) => { for (const t of [...timers]) if (t.ms === ms) t.fn(); await settle(); };
const start = async () => { for (const f of ready) await f(); await settle(); };
let source = "";
process.stdin.on("data", (d) => { source += d; }).on("end", async () => {
  const [page, scenario] = source.split("\n//SCENARIO\n");
  vm.runInContext(page, ctx);
  const run = eval("(async () => {" + scenario + "})");
  process.stdout.write(JSON.stringify(await run()));
});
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
            return None;
        }
    };
    let input = format!("{}\n//SCENARIO\n{scenario}", scripts.join("\n"));
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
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
fn the_display_shows_each_code_and_what_became_of_it() {
    let Some(out) = run_in_node(
        &[CODES_JS, DISPLAY_JS],
        r##"
const out = {};
const code = (id, c) => [201, { pairing_id: id, code: c, expires_at_unix: 1000300, ca_sha256: "ab".repeat(32) }];
await start();
out.idle = calls.length;
answers = [code("p1", "AAAAA-11111"), code("p2", "BBBBB-22222")];
await $("pair-device").listeners.click();
await $("pair-device").listeners.click();
out.made = calls.splice(0);
out.two = text($("codes"));
nowMs += 61_000;
await tick(1000);
out.left = text($("codes").children[0]);
answers = [[200, { state: "paired", device_label: "<b>Nav</b>" }], [200, { state: "waiting_for_device" }]];
await tick(3000);
out.polled = calls.splice(0);
out.paired = text($("codes").children[0]);
answers = [[200, { cancelled: true }]];
await press($("codes").children[1], "Cancel this code");
out.cancel = calls.splice(0);
out.cancelled = text($("codes").children[1]);
await tick(3000);
out.quiet = calls.length;
await press($("codes").children[0], "Close");
out.cards = $("codes").children.length;

// Runs out: the code is hidden at once, and the Station says it expired.
answers = [code("p3", "CCCCC-33333")];
await $("pair-device").listeners.click();
nowMs += 300_000;
await tick(1000);
out.over = text($("codes").children[1]);
answers = [[200, { state: "expired" }]];
await tick(3000);
out.expired = text($("codes").children[1]);

// Used while the user pressed Cancel: the poll says so.
nowMs = 1_000_000_000;
answers = [code("p4", "DDDDD-44444")];
await $("pair-device").listeners.click();
answers = [[404, {}], [200, { state: "paired", device_label: "Phone" }]];
await press($("codes").children[2], "Cancel this code");
out.crossed = text($("codes").children[2]);

out.errors = {};
for (const status of [429, 403, 503]) {
  answers = [[status, {}]];
  await $("pair-device").listeners.click();
  out.errors[status] = $("codes-error").textContent;
}
// The Station's clock counts, not this screen's.
answers = [[201, { pairing_id: "p5", code: "EEEEE-55555", expires_at_unix: 2000300 }, new Date(2000_000_000).toUTCString()]];
await $("pair-device").listeners.click();
out.skew = text($("codes").children[3]);
return out;
"##,
    ) else {
        return;
    };
    assert_eq!(out["idle"], 0);
    let post =
        json!({ "route": "/api/v1/devices/pairings", "method": "POST", "auth": null, "body": {} });
    assert_eq!(out["made"], json!([post, post]), "no sign-in is sent");
    let two = out["two"].as_str().unwrap();
    for part in ["AAAAA-11111", "BBBBB-22222", "Time left: 5:00", "abab abab"] {
        assert!(two.contains(part), "{part}: {two}");
    }
    assert!(
        out["left"].as_str().unwrap().contains("Time left: 3:59"),
        "{out}"
    );
    assert_eq!(out["polled"][0]["route"], "/api/v1/devices/pairings/p1");
    assert_eq!(out["polled"][1]["route"], "/api/v1/devices/pairings/p2");
    // The name is text, and the code is gone.
    assert_eq!(
        out["paired"],
        "\u{201c}<b>Nav</b>\u{201d} paired. It can do nothing until an administrator approves it. Close"
    );
    assert_eq!(out["cancel"][0]["method"], "DELETE");
    assert_eq!(out["cancel"][0]["route"], "/api/v1/devices/pairings/p2");
    assert_eq!(out["cancelled"], "This code was cancelled. Close");
    assert_eq!(out["quiet"], 0, "a finished code is not polled");
    assert_eq!(out["cards"], 1);
    assert!(!out["over"].as_str().unwrap().contains("CCCCC"), "{out}");
    assert_eq!(
        out["expired"],
        "This code expired. No device used it. Close"
    );
    assert!(
        out["crossed"]
            .as_str()
            .unwrap()
            .contains("\u{201c}Phone\u{201d} paired."),
        "{out}"
    );
    assert!(out["errors"]["429"]
        .as_str()
        .unwrap()
        .contains("Too many codes"));
    assert!(out["errors"]["403"]
        .as_str()
        .unwrap()
        .contains("on the Station itself"));
    assert!(out["errors"]["503"].as_str().unwrap().contains("(503)"));
    assert!(
        out["skew"].as_str().unwrap().contains("Time left: 5:00"),
        "{out}"
    );
}

#[test]
fn an_admin_approves_and_refuses_with_a_box_per_permission() {
    let Some(out) = run_in_node(
        &[CODES_JS, ADMIN_JS],
        r##"
const out = {};
const device = (id, label, extra) => ({ device_id: id, label, requested_permissions: ["station_status_read"],
  paired_at_unix: 1000000, removed_at_unix: 1604800, key_fingerprint: "6668 7aad", pairing: { peer: "192.168.4.20" }, ...extra });
const waiting = (...devices) => [200, { devices }];
const boxes = (card) => find(card, (n) => n.tag === "input").map((n) => [n.value, n.checked]);
const cards = () => $("devices").children;
const box = (card, value) => find(card, (n) => n.value === value)[0];
store["oceanmail-station-device-token"] = "tok";
$("refused").hidden = $("admin").hidden = true;
const defaults = { default_permissions: ["personal_mail", "own_dashboard", "station_admin"] };
answers = [waiting(device("d1", "<i>Nav</i>"), device("d2", "Phone", defaults))];
await start();
out.first = calls.splice(0);
out.shown = { admin: !$("admin").hidden, refused: !$("refused").hidden };
out.card = text(cards()[0]);
out.plain = boxes(cards()[0]);
out.defaults = boxes(cards()[1]);

// The list is read again: ticks and the card stay, the request is updated.
const before = cards()[0];
box(before, "auth_context_read").checked = true;
answers = [waiting(device("d1", "<i>Nav</i>", { requested_permissions: ["auth_context_read"] }), device("d2", "Phone", defaults), device("d3", "Third"))];
await tick(10000);
out.kept = cards()[0] === before && box(before, "auth_context_read").checked;
out.asks = text(cards()[0]).includes("It asks for: Read this device's own sign-in details.");
out.count = cards().length;
calls.length = 0;

answers = [[503, {}]];
await press(cards()[0], "Approve");
out.busy = text(cards()[0]).includes("Nothing is confirmed");
calls.length = 0;
answers = [[200, { approved: true }]];
await press(cards()[0], "Approve");
out.approve = calls.splice(0);
out.approved = $("devices-result").textContent;
answers = [[200, { refused: true }]];
await press(cards()[0], "Refuse");
out.refuse = calls.splice(0);
out.refusedText = $("devices-result").textContent;
answers = [[404, {}]];
await press(cards()[0], "Approve");
out.gone = $("devices-result").textContent;
out.empty = cards().length === 0 && !$("devices-empty").hidden;

// A read that was on its way does not bring a decided device back.
answers = [waiting(device("d1", "Nav"))];
await tick(10000);
out.stale = cards().length;

// Codes here carry the admin's token; a refusal clears the page.
calls.length = 0;
answers = [[201, { pairing_id: "p1", code: "AAAAA-11111", expires_at_unix: 1000300 }]];
await $("pair-device").listeners.click();
out.code = calls.splice(0);
answers = [[403, {}]];
await tick(3000);
out.forbidden = { admin: !$("admin").hidden, why: $("refused-reason").textContent, codes: $("codes").children.length };
calls.length = 0;
await tick(10000);
await tick(3000);
out.stopped = calls.length;
return out;
"##,
    ) else {
        return;
    };
    assert_eq!(
        out["first"],
        json!([{ "route": "/api/v1/devices/waiting", "method": "GET", "auth": "Bearer tok", "body": null }])
    );
    assert_eq!(out["shown"], json!({ "admin": true, "refused": false }));
    let card = out["card"].as_str().unwrap();
    for part in [
        "<i>Nav</i>",
        "6668 7aad",
        "from 192.168.4.20",
        "It asks for: See the Station's status.",
        "asked for",
    ] {
        assert!(card.contains(part), "{part}: {card}");
    }
    // Nothing is ticked without a default; what it asked for is only marked.
    assert_eq!(
        out["plain"],
        json!([
            ["auth_context_read", false],
            ["station_status_read", false],
            ["outbound_evidence_read", false],
            ["station_admin", false]
        ])
    );
    // The Station's defaults are ticked, but administration never is.
    assert_eq!(
        out["defaults"],
        json!([
            ["personal_mail", true],
            ["own_dashboard", true],
            ["auth_context_read", false],
            ["station_status_read", false],
            ["outbound_evidence_read", false],
            ["station_admin", false]
        ])
    );
    for key in ["kept", "asks", "busy", "empty"] {
        assert_eq!(out[key], true, "{key}: {out}");
    }
    assert_eq!(out["count"], 3);
    assert_eq!(
        out["approve"],
        json!([{ "route": "/api/v1/devices/d1/approve", "method": "POST", "auth": "Bearer tok",
            "body": { "permissions": ["auth_context_read"] } }])
    );
    assert_eq!(
        out["approved"],
        "Approved \u{201c}<i>Nav</i>\u{201d}: Read this device's own sign-in details."
    );
    assert_eq!(out["refuse"][0]["route"], "/api/v1/devices/d2/refuse");
    assert_eq!(out["refuse"][0]["body"], Value::Null);
    assert_eq!(
        out["refusedText"],
        "Refused \u{201c}Phone\u{201d}. Its pairing is removed."
    );
    assert!(out["gone"].as_str().unwrap().contains("no longer waiting"));
    assert_eq!(out["stale"], 0);
    assert_eq!(out["code"][0]["auth"], "Bearer tok");
    assert_eq!(out["forbidden"]["admin"], false);
    assert_eq!(out["forbidden"]["codes"], 0);
    assert!(out["forbidden"]["why"]
        .as_str()
        .unwrap()
        .contains("not a Station administrator"));
    assert_eq!(out["stopped"], 0);
}

#[test]
fn a_first_read_that_fails_is_said_outside_the_hidden_page() {
    // The error node must not be inside #admin, which is hidden until a read
    // succeeds.
    let error = ADMIN_HTML.find("id=\"devices-error\"").unwrap();
    assert!(error < ADMIN_HTML.find("id=\"admin\"").unwrap());
    let Some(out) = run_in_node(
        &[CODES_JS, ADMIN_JS],
        r##"
store["oceanmail-station-device-token"] = "tok";
$("refused").hidden = $("admin").hidden = true;
const seen = () => [$("devices-error").textContent, !$("admin").hidden, !$("refused").hidden];
await start();
const none = seen();
answers = [[503, {}]];
await tick(10000);
const busy = seen();
answers = [[200, { devices: [] }]];
await tick(10000);
const ok = seen();
answers = [[503, {}]];
await tick(10000);
answers = [[401, {}]];
await tick(10000);
return { none, busy, ok, refused: seen() };
"##,
    ) else {
        return;
    };
    let failed = |why: &str| format!("Could not read the waiting devices ({why}). Trying again.");
    assert_eq!(out["none"], json!([failed("no answer"), false, false]));
    assert_eq!(out["busy"], json!([failed("503"), false, false]));
    assert_eq!(out["ok"], json!(["", true, false]));
    assert_eq!(out["refused"], json!(["", false, true]));
}

#[test]
fn an_answer_that_comes_after_a_refusal_does_not_bring_the_page_back() {
    let Some(out) = run_in_node(
        &[CODES_JS, ADMIN_JS],
        r##"
store["oceanmail-station-device-token"] = "tok";
$("refused").hidden = $("admin").hidden = true;
const device = { device_id: "d1", label: "Nav", requested_permissions: [], paired_at_unix: 1000000, removed_at_unix: 1604800 };
const held = () => { let give; const answer = new Promise((r) => { give = r; }); return [answer, give]; };
answers = [[200, { devices: [device] }]];
await start();
const press = (n, label) => find(n, (c) => c.tag === "button" && c.textContent === label)[0].listeners.click();
answers = [[201, { pairing_id: "p1", code: "AAAAA-11111", expires_at_unix: 1000300 }]];
await $("pair-device").listeners.click();

// An approval, a new code and the list are on their way when a code's own
// poll is refused.
const [list, giveList] = held(), [approval, giveApproval] = held(), [code, giveCode] = held();
answers = [approval, code, list, [401, {}]];
press($("devices"), "Approve");
$("pair-device").listeners.click();
await tick(10000);
await tick(3000);
const seen = () => [!$("admin").hidden, !$("refused").hidden, $("devices").children.length, $("codes").children.length];
const refused = seen();
giveList([200, { devices: [device] }]);
giveApproval([200, { approved: true }]);
giveCode([201, { pairing_id: "p2", code: "BBBBB-22222", expires_at_unix: 1000300 }]);
await settle(); await settle();
calls.length = 0;
await tick(10000);
await tick(3000);
return { refused, late: seen(), result: $("devices-result").textContent, asked: calls.length };
"##,
    ) else {
        return;
    };
    assert_eq!(out["refused"], json!([false, true, 0, 0]));
    assert_eq!(out["late"], json!([false, true, 0, 0]), "{out}");
    assert_eq!(out["result"], "");
    assert_eq!(out["asked"], 0);
}

#[test]
fn without_a_session_the_admin_page_asks_for_nothing_and_points_to_sign_in() {
    let Some(out) = run_in_node(
        &[CODES_JS, ADMIN_JS],
        r##"
$("refused").hidden = $("admin").hidden = true;
await start();
return { calls: calls.length, admin: !$("admin").hidden, refused: !$("refused").hidden, why: $("refused-reason").textContent };
"##,
    ) else {
        return;
    };
    assert_eq!(out["calls"], 0);
    assert_eq!(out["admin"], false);
    assert_eq!(out["refused"], true);
    assert!(out["why"]
        .as_str()
        .unwrap()
        .contains("Sign in on the pairing page"));
}

/// A Station that takes a request and never finishes the answer counts as
/// no answer after 15 s: the page says so, tries again and frees its buttons.
#[test]
fn a_request_that_stalls_is_given_up() {
    let Some(out) = run_in_node(
        &[CODES_JS, ADMIN_JS],
        r##"
const out = {};
const never = new Promise(() => {});
const device = { device_id: "d1", label: "Nav", requested_permissions: [], paired_at_unix: 1000000,
  removed_at_unix: 1604800, key_fingerprint: "6668 7aad", pairing: { peer: "192.168.4.20" } };
store["oceanmail-station-device-token"] = "tok";
$("refused").hidden = $("admin").hidden = true;

// The first read stalls, before the answer and then within its body.
answers = [never];
for (const f of ready) f();
await settle();
await tick(10000);
out.waits = calls.length;
await tick(15000);
out.first = $("devices-error").textContent;
answers = [[200, never]];
await tick(10000);
$("devices-error").textContent = "";
await tick(15000);
out.body = $("devices-error").textContent;
answers = [[200, { devices: [device] }]];
await tick(10000);
out.back = { calls: calls.length, error: $("devices-error").textContent, admin: !$("admin").hidden };

// A new code, and an approval.
answers = [never];
$("pair-device").listeners.click();
await settle();
out.making = $("pair-device").disabled;
await tick(15000);
out.code = [$("pair-device").disabled, $("codes-error").textContent];
const card = $("devices").children[0];
const approve = find(card, (n) => n.textContent === "Approve")[0];
answers = [never];
approve.listeners.click();
await settle();
out.deciding = approve.disabled;
await tick(15000);
out.approve = [approve.disabled, text(card).includes("(no answer). Nothing is confirmed")];
out.left = timers.filter((t) => t.ms === 15000).length;
return out;
"##,
    ) else {
        return;
    };
    assert_eq!(out["waits"], 1, "one read at a time");
    for stage in ["first", "body"] {
        assert_eq!(
            out[stage], "Could not read the waiting devices (no answer). Trying again.",
            "{stage}"
        );
    }
    assert_eq!(
        out["back"],
        json!({ "calls": 3, "error": "", "admin": true })
    );
    assert_eq!(out["making"], true);
    assert_eq!(
        out["code"],
        json!([
            false,
            "The Station did not make a code (no answer). Try again."
        ])
    );
    assert_eq!(out["deciding"], true);
    assert_eq!(out["approve"], json!([false, true]));
    assert_eq!(out["left"], 0, "no timer is left behind");
}

/// Station #876: the PIN field is there only while "Administer the Station"
/// is ticked, and the PIN goes with that one approval and nowhere else.
#[test]
fn making_an_administrator_asks_for_the_pin_and_says_what_went_wrong() {
    let Some(out) = run_in_node(
        &[CODES_JS, ADMIN_JS],
        r##"
const out = {};
const device = (id) => ({ device_id: id, label: "Nav", requested_permissions: [], paired_at_unix: 1000000, removed_at_unix: 1604800 });
store["oceanmail-station-device-token"] = "tok";
$("refused").hidden = $("admin").hidden = true;
answers = [[200, { devices: [device("d1"), device("d2")] }]];
await start();
calls.length = 0;
const card = $("devices").children[0];
const pin = () => find(card, (n) => n.type === "password")[0];
const admin = find(card, (n) => n.value === "station_admin")[0];
const tick_admin = (on) => { admin.checked = on; admin.listeners.change(); };
out.before = !!pin();
tick_admin(true);
out.ticked = !!pin();
pin().value = "482915";
tick_admin(false);
out.unticked = !!pin();
tick_admin(true);
out.emptied = pin().value === "";

const attempt = async (typed, answer) => {
  pin().value = typed;
  answers = [answer];
  await press(card, "Approve");
  return [text(card).match(/(This needs|Wrong PIN|Too many wrong).*/)[0], pin().value, !$("admin").hidden];
};
out.missing = await attempt("", [403, { error: "pin_required" }]);
out.wrong = await attempt("111111", [403, { error: "pin_rejected", retry_after_seconds: 0 }]);
out.fifth = await attempt("111112", [403, { error: "pin_rejected", retry_after_seconds: 60 }]);
out.locked = await attempt("482915", [429, { error: "pin_locked", retry_after_seconds: 45 }]);
out.sent = calls.splice(0).map((c) => ("pin" in c ? c.pin : null));
pin().value = " 482915 ";
answers = [[200, { approved: true }]];
await press(card, "Approve");
out.right = calls.splice(0);
out.result = $("devices-result").textContent;

// Refusing a device, and approving one without administration, send none.
answers = [[200, { approved: true }]];
await press($("devices").children[0], "Approve");
out.plain = calls.splice(0);
return out;
"##,
    ) else {
        return;
    };
    assert_eq!(
        [
            &out["before"],
            &out["ticked"],
            &out["unticked"],
            &out["emptied"]
        ],
        [false, true, false, true]
    );
    let said = |key: &str, text: &str| {
        let got = &out[key];
        assert!(got[0].as_str().unwrap().contains(text), "{key}: {got}");
        assert_eq!(got[1], "", "{key}: the field is emptied");
        assert_eq!(got[2], true, "{key}: the page stays");
    };
    said("missing", "oceanmail-device-pairing set-pin");
    said("wrong", "Wrong PIN.");
    said("fifth", "Wrong PIN. Try again in 1:00");
    said("locked", "Too many wrong PINs. Try again in 0:45");
    assert_eq!(out["sent"], json!([null, "111111", "111112", "482915"]));
    assert_eq!(
        out["right"],
        json!([{ "route": "/api/v1/devices/d1/approve", "method": "POST", "auth": "Bearer tok",
            "pin": "482915", "body": { "permissions": ["station_admin"] } }])
    );
    assert!(out["result"].as_str().unwrap().starts_with("Approved"));
    assert_eq!(
        out["plain"],
        json!([{ "route": "/api/v1/devices/d2/approve", "method": "POST", "auth": "Bearer tok",
            "body": { "permissions": [] } }])
    );
}
