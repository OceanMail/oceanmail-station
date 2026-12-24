// OceanMail Station web UI, preview: operator overview, compact watch, the
// persistent status bar with its #status detail view (station #322), and
// the collapsible left navigation (SW-16), and the landing dashboard: a few
// key tiles, each opening the detail view behind it (owner 2026-12-11 17:43Z),
// and the read-only #radio view (station #323).
// Background refresh redraws the views in place without moving keyboard
// focus, scroll position or open sections (SW-13). When the Station stops
// answering, the last values stay on screen, marked offline and "as of"
// the last successful read (SW-15). Every string the operator reads goes
// through t() and the message catalogue in messages.js (SW-20).
// Read-only. Every value is written with textContent (never as HTML), so
// addresses and other strings from Postfix cannot inject markup.
"use strict";

const TOKEN_KEY = "oceanmail-station-token";
// Navigation collapse state. Session storage like the token, so it lasts
// for this tab only; longer persistence is SW-17's question.
const NAV_KEY = "oceanmail-station-nav-collapsed";
// Theme choice (SW-18), also for this tab only.
const THEME_KEY = "oceanmail-station-theme";
const THEMES = ["auto", "dark", "light"];
// Watch mode (SW-17), for this tab: reopening the page without a #view
// returns to Watch if that is where the operator left it. It is a setting
// of its own, separate from the navigation collapse (NAV_KEY).
const WATCH_KEY = "oceanmail-station-watch";
const REFRESH_MS = 10000;
// A read that has not answered by then counts as no answer, so a hung
// Station shows as offline instead of leaving the last poll pending.
const READ_TIMEOUT_MS = 8000;
const ROUTES = {
  health: "/api/v1/health",
  station: "/api/v1/station",
  link: "/api/v1/link",
  queue: "/api/v1/queues/outbound",
  history: "/api/v1/queues/outbound/history",
  observer: "/api/v1/queues/outbound/observer",
  storage: "/api/v1/security/storage",
  summary: "/api/v1/status/summary",
  // Read only when the "Last 7 days" table is opened (station #761).
  airtimeWeek: "/api/v1/link/airtime?days=7",
};

const VIEWS = ["dashboard", "overview", "watch", "radio", "status"];
const DEFAULT_VIEW = "dashboard";

// ------------------------------------------------------- languages (SW-20)

// The catalogue (messages.js) is keyed by the English text. A locale with
// no entry for a message falls back to English. The locale comes from the
// browser's languages; the Language menu changes it for this page only
// (nothing is stored: local storage waits on Q15).
const i18n = { locale: "en" };
// Pseudo-locale for checking the right-to-left layout (private-use tag).
const RTL_TEST_LOCALE = "qps-plocm";

function catalogue(code) {
  if (code === RTL_TEST_LOCALE) return { name: "Right-to-left test", dir: "rtl", test: true, strings: null };
  return LOCALES[code] || LOCALES.en;
}

// The first of the browser's languages the catalogue has, by full tag and
// then by language. The right-to-left test locale is never picked on its
// own; it is only in the menu.
function pickLocale(languages) {
  const codes = Object.keys(LOCALES);
  for (const lang of languages || []) {
    const want = String(lang).toLowerCase();
    const exact = codes.find((c) => c.toLowerCase() === want);
    if (exact) return exact;
    const base = codes.find((c) => c.toLowerCase() === want.split("-")[0]);
    if (base) return base;
  }
  return "en";
}

// msg() only marks a message for the catalogue, for tables translated
// where they are shown.
function msg(text) {
  return text;
}

// The text of message `text` in the current locale, with {0}, {1}, ...
// replaced by args. In a right-to-left locale each argument is isolated
// (U+2068 … U+2069), so a time, route or number keeps its own direction.
function t(text, ...args) {
  const c = catalogue(i18n.locale);
  let out;
  if (c.test) {
    // Test locale: the English text, each literal run reversed for display
    // (U+202E … U+202C) so any string that bypasses the catalogue stands out.
    out = text.split(/(\{\d+\})/).map((part) => (/^\{\d+\}$/.test(part) || !part ? part : "\u202e" + part + "\u202c")).join("");
  } else {
    out = (c.strings && c.strings[text]) || text;
  }
  const rtl = c.dir === "rtl";
  return out.replace(/\{(\d+)\}/g, (_, i) => (rtl ? "\u2068" + args[+i] + "\u2069" : String(args[+i])));
}

// Sets lang and dir on <html>, the Language menu, and every element of the
// page marked data-i18n (its English text, kept in data-i18n-source the
// first time) or data-i18n-attr (that attribute's English value).
function applyLocale(code) {
  const locale = code === RTL_TEST_LOCALE || LOCALES[code] ? code : "en";
  i18n.locale = locale;
  const root = document.documentElement;
  root.setAttribute("lang", locale === RTL_TEST_LOCALE ? "en" : locale);
  root.setAttribute("dir", catalogue(locale).dir);
  document.getElementById("language").value = locale;
  if (document.querySelectorAll) {
    for (const node of document.querySelectorAll("[data-i18n]")) {
      if (!node.hasAttribute("data-i18n-source")) node.setAttribute("data-i18n-source", node.textContent);
      node.textContent = t(node.getAttribute("data-i18n-source"));
    }
    for (const node of document.querySelectorAll("[data-i18n-attr]")) {
      const name = node.getAttribute("data-i18n-attr");
      const key = "data-i18n-source-" + name;
      if (!node.hasAttribute(key)) node.setAttribute(key, node.getAttribute(name));
      node.setAttribute(name, t(node.getAttribute(key)));
    }
  }
  return locale;
}

// The Language menu: each catalogue locale by its own name, then the
// right-to-left test locale.
function fillLanguageMenu() {
  const menu = document.getElementById("language");
  menu.replaceChildren(...Object.keys(LOCALES).concat([RTL_TEST_LOCALE]).map((code) =>
    el("option", { value: code }, catalogue(code).name)));
}

// Later matrix slices, shown so nothing is silently missing.
const NOT_YET = [
  [msg("Gateway and relay policy"), msg("No Station API yet (later slice).")],
  [msg("Queue actions (hold, retry, cancel)"), msg("No write path in the preview.")],
  [msg("Traffic by Band 0–3 and lease split"), msg("Scheduler state has no read API yet.")],
  [msg("Diagnostics detail"), msg("Later slice.")],
  [msg("Identity, users and devices"), msg("Device API exists; screens are a later slice.")],
];

// ------------------------------------------------------------------ helpers

function el(tag, attrs, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (k === "class") node.className = v;
    else node.setAttribute(k, v);
  }
  for (const c of children) {
    if (c === null || c === undefined) continue;
    node.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return node;
}

function token() {
  return sessionStorage.getItem(TOKEN_KEY);
}

async function getJson(route, withToken) {
  const headers = { Accept: "application/json" };
  if (withToken && token()) headers.Authorization = "Bearer " + token();
  const abort = new AbortController();
  const timer = setTimeout(() => abort.abort(), READ_TIMEOUT_MS);
  try {
    const r = await fetch(route, { method: "GET", headers, cache: "no-store", credentials: "omit", signal: abort.signal });
    if (!r.ok) return { route, status: r.status, data: null };
    return { route, status: r.status, data: await r.json() };
  } catch (e) {
    return { route, status: 0, data: null };
  } finally {
    clearTimeout(timer);
  }
}

function age(unix, now) {
  if (unix === null || unix === undefined) return t("never");
  const s = Math.max(0, Math.round(now - unix));
  if (s < 90) return t("{0} s ago", s);
  if (s < 5400) return t("{0} min ago", Math.round(s / 60));
  if (s < 172800) return t("{0} h ago", Math.round(s / 3600));
  return t("{0} d ago", Math.round(s / 86400));
}

function freq(hz) {
  if (hz === null || hz === undefined) return "—";
  return t("{0} MHz", (hz / 1e6).toFixed(3));
}

function bytes(n) {
  if (n < 1024) return t("{0} B", n);
  if (n < 1048576) return t("{0} KiB", (n / 1024).toFixed(1));
  return t("{0} MiB", (n / 1048576).toFixed(1));
}

function tag(kind) {
  const text = { real: msg("REAL"), stale: msg("STALE"), empty: msg("EMPTY"), notyet: msg("NOT YET"), error: msg("UNAVAILABLE") }[kind];
  return el("span", { class: "tag tag-" + kind }, t(text));
}

function panel(title, kind, route, ...body) {
  return el(
    "article",
    { class: "panel", "data-key": "panel-" + title },
    el("h2", {}, title, " ", tag(kind)),
    ...body,
    route ? el("p", { class: "source" }, t("Source: {0}", route)) : null
  );
}

function rows(pairs) {
  const dl = el("dl", { class: "kv" });
  for (const [k, v] of pairs) dl.append(el("dt", {}, k), el("dd", {}, v));
  return dl;
}

function failed(title, res) {
  const why =
    res.status === 401 ? t("Credential missing or expired.")
    : res.status === 403 ? t("This credential lacks station_status_read.")
    : res.status === 0 ? t("Station not reachable.")
    : t("Station answered {0}.", res.status);
  return panel(title, "error", res.route, el("p", {}, why));
}

// --------------------------------------------------------------- summaries

// The radio reading every view shows. After a failed poll the cached
// reading is kind "stale" and says how old it is, so frequency and TX/RX
// are never presented as current (station #531); the next successful poll
// clears last_error and the reading is "real" again.
function radioState(link, now) {
  const radio = link && link.radio;
  if (!radio || !radio.rigctld_address) return { kind: "empty", text: t("Radio not configured") };
  if (radio.last_error && !radio.last_snapshot) return { kind: "error", text: t("Radio not answering") };
  const snap = radio.last_snapshot;
  // A stale observer (station #635) has stopped: no failure is recorded,
  // but it has not polled for over three intervals.
  if (!snap) return radio.stale ? { kind: "stale", text: t("Radio observer stopped: no poll result") } : { kind: "empty", text: t("Waiting for first radio poll") };
  const ptt = snap.ptt_active === true ? "TX" : snap.ptt_active === false ? "RX" : "PTT ?";
  const reading = freq(snap.frequency_hz) + " " + (snap.mode || "") + " · " + ptt;
  if (radio.last_error || radio.stale) return { kind: "stale", text: t("Last heard {0}: {1}", age(snap.observed_at_unix, now), reading) };
  return { kind: "real", text: reading };
}

function evidenceCounts(history) {
  const counts = new Map();
  for (const job of (history && history.jobs) || []) {
    counts.set(job.evidence_state, (counts.get(job.evidence_state) || 0) + 1);
  }
  return counts;
}

function historyJobs(history) {
  return (history && history.jobs) || [];
}

// Arrival time of the oldest queue entry, or null when no entry carries
// one (never NaN).
function oldestArrival(entries) {
  const times = entries.map((e) => e.arrival_time_unix).filter((t) => Number.isFinite(t));
  return times.length ? Math.min(...times) : null;
}

// Today's metered airtime from the link read (station #740, from #681's
// `airtime`): the day's totals, "not metered" when the link keeps no state
// database (`null`), or "unknown" when the ledger can't be read
// (`airtime_error`, shown beside the panel as text). Never 0 for `null`.
function airtimeText(link) {
  const a = link.airtime;
  if (link.airtime_error) return t("unknown");
  if (!a) return t("not metered (the link has no state database here)");
  return t("placed {0}, answered {1}", minSec(a.placed_s), minSec(a.answered_s));
}

// Station #761: the last 7 UTC days of airtime, read once per session when
// the operator opens the table (`/api/v1/link/airtime?days=7`, #750).
// `res` is that read's result, `null` until it has answered.
const airtimeWeek = { session: null, res: null };

function utcDate(day) {
  const n = Number(day);
  return Number.isFinite(n) ? new Date(n * 86400000).toISOString().slice(0, 10) : "—";
}

// What the table shows for a read result: loading before it answers, a
// fixed text for a failed read, a ledger that can't be read or a link
// without a state database, else one row per day, newest first. Values
// from the Station are set as text, and its error strings are never shown.
function airtimeWeekBody(res) {
  if (!res) return el("p", { "data-key": "airtime-week-state" }, t("Loading…"));
  if (res.status !== 200 || !res.data) {
    return el("p", { "data-key": "airtime-week-state" }, t("Could not read the last 7 days (HTTP {0}).", res.status));
  }
  if (res.data.airtime_error) return el("p", { "data-key": "airtime-week-state" }, t("unknown: the airtime ledger could not be read"));
  if (!Array.isArray(res.data.airtime)) return el("p", { "data-key": "airtime-week-state" }, t("not metered (the link has no state database here)"));
  const days = res.data.airtime.slice().sort((a, b) => Number(b.utc_day) - Number(a.utc_day));
  return el("table", { "data-key": "airtime-week-table" },
    el("caption", {}, t("Last {0} UTC days, newest first", days.length)),
    el("thead", {}, el("tr", {}, el("th", {}, t("UTC day")), el("th", {}, t("Placed")), el("th", {}, t("Answered")))),
    el("tbody", {}, ...days.map((d) => el("tr", {},
      el("td", {}, utcDate(d.utc_day)), el("td", {}, minSec(d.placed_s)), el("td", {}, minSec(d.answered_s))))));
}

// The closed-by-default "Last 7 days" table. Opening it reads the route
// once for this session, then draws the overview again with the answer.
function airtimeWeekDetails() {
  const fresh = airtimeWeek.session === state.session;
  const details = el("details", { "data-key": "airtime-week" },
    el("summary", { "data-key": "airtime-week-summary" }, t("Last 7 days (UTC)")),
    airtimeWeekBody(fresh ? airtimeWeek.res : null));
  if (details.addEventListener) {
    details.addEventListener("toggle", () => {
      if (!details.open || airtimeWeek.session === state.session) return;
      const session = state.session;
      airtimeWeek.session = session;
      airtimeWeek.res = null;
      getJson(ROUTES.airtimeWeek, true).then((res) => {
        if (session !== state.session) return;
        airtimeWeek.res = res;
        // Offline, the redraw keeps the Station marked as not answering.
        const last = state.last;
        if (last) paint("overview", () => renderOverview(lastReads(last.d, state.offlineSince !== null), last.now));
      });
    });
  }
  return details;
}

// Whole seconds as "Xm Ys".
function minSec(s) {
  const n = Math.max(0, Math.floor(Number(s) || 0));
  return t("{0}m {1}s", Math.floor(n / 60), n % 60);
}

// -------------------------------------------------------------- overview

function renderOverview(d, now) {
  const out = [];

  if (d.station.data) {
    const s = d.station.data;
    out.push(panel(t("Station"), "real", ROUTES.station, rows([
      [t("Name"), s.station_name || "—"],
      [t("Station id"), s.station_id],
      [t("Service"), t("{0} (API {1})", s.service_version, s.api_version)],
      [t("Created"), new Date(s.created_at_unix * 1000).toISOString()],
      [t("Health"), d.health.data ? d.health.data.status : t("not answering")],
    ])));
  } else out.push(failed(t("Station"), d.station));

  if (d.link.data) {
    const l = d.link.data;
    const r = radioState(l, now);
    const radio = l.radio || {};
    const snap = radio.last_snapshot || {};
    out.push(panel(t("Radio"), r.kind, ROUTES.link, rows([
      [t("State"), r.text],
      ["rigctld", radio.rigctld_address || t("not configured")],
      [t("Last poll"), age(radio.last_success_at_unix, now)],
      [t("Passband"), snap.passband_hz ? t("{0} Hz", snap.passband_hz) : "—"],
      [t("Failures"), String(radio.consecutive_failures || 0)],
    ]), el("p", { class: "note" }, radio.note || "")));

    const spool = l.ocp_spool || {};
    const kinds = [[t("Custody received"), spool.custody_received], [t("Custody given"), spool.custody_given], [t("Handed to Postfix"), spool.handed_to_postfix]];
    const any = kinds.some(([, k]) => k && k.records > 0);
    out.push(panel(t("OCP link"), any ? "real" : "empty", ROUTES.link,
      rows(kinds.map(([name, k]) => [name, k && k.file_present ? t("{0} records, latest {1}", k.records, age(k.latest_record_at_unix, now)) : t("no file")])
        .concat([[t("Airtime today (UTC)"), airtimeText(l)]])),
      l.airtime_error ? el("p", { class: "note", "data-key": "airtime-error" }, l.airtime_error) : null,
      airtimeWeekDetails(),
      el("p", { class: "note" }, l.note),
      l.warnings && l.warnings.length ? el("ul", { class: "warn" }, ...l.warnings.map((w) => el("li", {}, w))) : null,
      el("details", { "data-key": "ocp-not-available" }, el("summary", { "data-key": "ocp-not-available-summary" }, t("Not available yet")), el("ul", {}, ...(l.not_available || []).map((g) => el("li", {}, g))))));
  } else out.push(failed(t("Radio and OCP link"), d.link));

  if (d.queue.data && d.history.data) {
    const entries = d.queue.data.entries || [];
    const jobs = historyJobs(d.history.data);
    const counts = evidenceCounts(d.history.data);
    // History is oldest first; show the newest 15, newest at the top.
    const latest = jobs.slice(-15).reverse();
    const table = el("table", {},
      el("caption", {}, t("Latest {0} of {1}, newest first", latest.length, jobs.length)),
      el("thead", {}, el("tr", {}, el("th", {}, t("Queue id")), el("th", {}, t("Arrived")), el("th", {}, t("Size")), el("th", {}, t("Recipients")), el("th", {}, t("Strongest evidence")))),
      el("tbody", {}, ...latest.map((j) => el("tr", {},
        el("td", {}, j.queue_id), el("td", {}, age(j.arrival_time_unix, now)), el("td", {}, bytes(j.message_size)),
        el("td", {}, String((j.recipients || []).length)), el("td", {}, j.evidence_state)))));
    out.push(panel(t("Outbound mail"), jobs.length ? "real" : "empty", ROUTES.queue + ", " + ROUTES.history,
      rows([
        [t("In Postfix queue now"), String(entries.length)],
        ...[...counts.entries()].map(([k, v]) => [t("Evidence: {0}", k), String(v)]),
      ]),
      jobs.length ? table : el("p", {}, t("No outbound mail observed yet.")),
      el("p", { class: "note" }, t("left_postfix_queue means only that Postfix no longer holds the message. It is not delivery."))));
  } else out.push(failed(t("Outbound mail"), d.queue.data ? d.history : d.queue));

  if (d.observer.data) {
    const o = d.observer.data;
    out.push(panel(t("Queue observer"), observerKind(o), ROUTES.observer, rows([
      [t("Mode"), o.mode],
      [t("Poll every"), t("{0} s", o.poll_interval_seconds)],
      [t("Last success"), age(o.last_success_at_unix, now)],
      [t("Stale"), o.stale ? t("yes") : t("no")],
      [t("Failures in a row"), String(o.consecutive_failures)],
      [t("Last error"), o.last_error || t("none")],
    ])));
  } else out.push(failed(t("Queue observer"), d.observer));

  if (d.storage.data) {
    const s = d.storage.data;
    const yn = (b) => (b ? t("yes") : t("no"));
    out.push(panel(t("Storage security"), "real", ROUTES.storage, rows([
      [t("Production storage ready"), yn(s.production_storage_ready)],
      [t("Application storage encryption"), yn(s.application_storage_encryption)],
      [t("Per-user key separation"), yn(s.per_user_key_separation)],
      [t("Host volume encryption verified"), yn(s.host_volume_encryption_verified)],
    ]), el("p", { class: "note" }, s.note)));
  } else out.push(failed(t("Storage security"), d.storage));

  out.push(panel(t("Later screens"), "notyet", null,
    el("ul", {}, ...NOT_YET.map(([what, why]) => el("li", {}, el("strong", {}, t(what)), " — ", t(why))))));

  return out;
}

// ------------------------------------------------------------- dashboard

// One tile: a link to the detail view that explains it. The tile's
// accessible name is its title and value; colour is never the only signal.
function tile(title, value, kind, href, detail) {
  return el("a", { class: "tile tile-" + kind, href: href, "data-key": "tile-" + title },
    el("span", { class: "tile-title" }, title, " ", tag(kind)),
    el("span", { class: "tile-value" }, value),
    detail ? el("span", { class: "tile-detail" }, detail) : null);
}

// The queue observer's display kind. A failure wins; an observer that has
// neither succeeded nor failed for over three intervals is STALE, so a stuck
// one never shows its last count as current (station #627).
function observerKind(o) {
  return o.consecutive_failures ? "error" : o.stale ? "stale" : "real";
}

// What needs the operator, from the same reads as the detail views. Each
// item says where to look; an empty list says only that these checks found
// nothing, not that all is well.
function attention(d, summary) {
  // [text, where to look, stable key]. The key outlives a change of text
  // (a failure count going up), so focus stays on the item across refreshes.
  const items = [];
  if (!d.health.data) items.push([t("Station health route is not answering."), "#overview", "health"]);
  if (d.observer.data && d.observer.data.consecutive_failures) {
    items.push([t("Queue observer failing ({0} in a row).", d.observer.data.consecutive_failures), "#overview", "observer"]);
  } else if (d.observer.data && d.observer.data.stale) {
    items.push([t("Queue observer stale: no successful poll in over {0} s.", 3 * d.observer.data.poll_interval_seconds), "#overview", "observer"]);
  }
  const radio = d.link.data && d.link.data.radio;
  if (radio && radio.last_error) items.push([t("Radio poll error: {0}", radio.last_error), "#radio", "radio-error"]);
  else if (radio && radio.stale) items.push([t("Radio observer stale: no successful poll in over {0} s.", 3 * radio.poll_interval_seconds), "#radio", "radio-stale"]);
  // Keyed by text (not position), so focus follows the same warning when
  // another one clears; a repeated text gets a count suffix.
  const seen = new Map();
  for (const w of (d.link.data && d.link.data.warnings) || []) {
    const n = (seen.get(w) || 0) + 1;
    seen.set(w, n);
    items.push([w, "#overview", "link-warning-" + w + (n > 1 ? "#" + n : "")]);
  }
  if (d.storage.data && !d.storage.data.production_storage_ready) {
    items.push([t("Storage is not production-ready."), "#overview", "storage"]);
  }
  for (const [key, title] of INDICATORS) {
    if (summary && summary[key] && summary[key].state === "failing") items.push([t("{0} indicator is failing.", t(title)), "#status", "indicator-" + key]);
    if (summary && summary[key] && summary[key].state === "stale") items.push([t("{0} indicator is stale.", t(title)), "#status", "indicator-" + key]);
  }
  for (const res of [d.station, d.link, d.queue, d.observer, d.storage]) {
    if (!res.data) items.push([t("Could not read {0}.", res.route), "#overview", "read-" + res.route]);
  }
  return items;
}

function renderDashboard(d, summary, now) {
  const tiles = [];
  tiles.push(tile(t("Station"), d.health.data ? t("Answering") : t("Not answering"), d.health.data ? "real" : "error",
    "#overview", d.station.data ? d.station.data.service_version : null));

  const r = d.link.data ? radioState(d.link.data, now) : { kind: "error", text: t("Unavailable") };
  const radio = (d.link.data && d.link.data.radio) || {};
  tiles.push(tile(t("Radio"), r.text, r.kind, "#radio",
    radio.rigctld_address ? t("Last poll {0}", age(radio.last_success_at_unix, now)) : null));

  if (d.queue.data) {
    const entries = d.queue.data.entries || [];
    const oldest = oldestArrival(entries);
    const detail = !entries.length ? t("Postfix holds nothing") : oldest === null ? t("Oldest: arrival time unknown") : t("Oldest {0}", age(oldest, now));
    tiles.push(tile(t("Outbound queue"), entries.length === 1 ? t("{0} message", 1) : t("{0} messages", entries.length),
      entries.length ? "real" : "empty", "#overview", detail));
  } else tiles.push(tile(t("Outbound queue"), t("Unavailable"), "error", "#overview", null));

  const grid = summary && summary.grid;
  tiles.push(tile(t("Grid"), grid ? barText("grid", grid, now) : t("Unavailable"),
    grid ? STATE_KIND[grid.state] || "error" : "error", "#status", t("Not proof of contact")));

  const items = attention(d, summary);
  const list = items.length
    ? el("ul", { class: "attention-list" }, ...items.map(([text, href, key]) => el("li", {}, el("a", { href: href, "data-key": "attention-" + key }, text))))
    : el("p", {}, t("These checks found nothing to act on."));
  return [
    el("div", { class: "tiles" }, ...tiles),
    el("article", { class: "panel attention" },
      el("h2", {}, t("Needs attention ({0})", items.length)), list,
      el("p", { class: "note" }, t("Queue and radio state are not evidence that any message was sent, delivered or read."))),
  ];
}

// ------------------------------------------------------------ watch mode

function watchCell(label, value, kind) {
  return el("div", { class: "cell cell-" + kind }, el("span", { class: "label" }, label), el("span", { class: "value" }, value));
}

function renderWatch(d, now) {
  const cells = [];
  cells.push(watchCell(t("Station"), d.health.data ? t("OK") : t("DOWN"), d.health.data ? "real" : "error"));
  const r = d.link.data ? radioState(d.link.data, now) : { kind: "error", text: t("Unavailable") };
  cells.push(watchCell(t("Radio"), r.text, r.kind));
  if (d.queue.data) {
    const entries = d.queue.data.entries || [];
    const oldest = oldestArrival(entries);
    cells.push(watchCell(t("Queued"), String(entries.length), entries.length ? "real" : "empty"));
    cells.push(watchCell(t("Oldest"), !entries.length ? "—" : oldest === null ? t("unknown") : age(oldest, now), entries.length ? "real" : "empty"));
  } else {
    cells.push(watchCell(t("Queued"), t("Unavailable"), "error"));
  }
  if (d.observer.data) {
    const o = d.observer.data;
    const kind = observerKind(o);
    const last = age(o.last_success_at_unix, now);
    cells.push(watchCell(t("Observer"), kind === "error" ? t("FAILING") : kind === "stale" ? t("STALE, last {0}", last) : last, kind));
  }
  if (d.link.data) {
    const given = (d.link.data.ocp_spool || {}).custody_given || {};
    cells.push(watchCell(t("Last custody given"), age(given.latest_record_at_unix, now), given.records ? "real" : "empty"));
  }
  return [el("div", { class: "watch-grid" }, ...cells)];
}

// ------------------------------------------------------ radio view (#323)

// The radio observer in full, read-only, from the same /api/v1/link read as
// the other views. Nothing here keys, tunes or sets the radio: the Station
// only sends Hamlib get_* commands, and the page sends no write at all.
// Unconfigured and not answering are said in words; a reading is radio
// state at poll time, never evidence about a message.
function pttText(snap) {
  return snap.ptt_active === true ? t("TX (transmitting)") : snap.ptt_active === false ? t("RX (not transmitting)") : t("unknown");
}

function renderRadio(d, now) {
  if (!d.link.data) return [failed(t("Radio"), d.link)];
  const l = d.link.data;
  const r = radioState(l, now);
  const radio = l.radio || {};
  const snap = radio.last_snapshot || null;
  const s = snap || {};
  const dash = "—";
  const readings = rows([
    [t("State"), r.text],
    [t("rigctld address"), radio.rigctld_address || t("not configured")],
    [t("Frequency"), snap ? freq(s.frequency_hz) : dash],
    [t("Mode"), snap && s.mode ? s.mode : dash],
    [t("Passband"), snap && s.passband_hz ? t("{0} Hz", s.passband_hz) : dash],
    [t("PTT"), snap ? pttText(s) : dash],
    [t("Reading taken"), snap ? age(s.observed_at_unix, now) : t("never")],
    [t("Last successful poll"), age(radio.last_success_at_unix, now)],
    [t("Last poll attempt"), age(radio.last_attempt_at_unix, now)],
    [t("Poll every"), radio.poll_interval_seconds ? t("{0} s", radio.poll_interval_seconds) : dash],
    [t("Failures in a row"), String(radio.consecutive_failures || 0)],
    [t("Last error"), radio.last_error || t("none")],
    [t("Hamlib command errors"), s.command_errors && s.command_errors.length ? s.command_errors.join("; ") : t("none")],
  ]);
  readings.setAttribute("aria-label", t("Radio readings"));
  // The Mercury modem has no Station read path yet: say so from the link
  // route's own gap list, never as an empty or idle reading.
  const gaps = (l.not_available || []).filter((g) => g.startsWith("mercury_modem_state"));
  return [
    panel(t("Radio"), r.kind, ROUTES.link, readings, el("p", { class: "note" }, radio.note || "")),
    panel(t("Mercury modem (TNC)"), "notyet", ROUTES.link,
      el("p", {}, t("No Station read path for the modem's state yet.")),
      gaps.length ? el("ul", {}, ...gaps.map((g) => el("li", {}, g))) : null),
    panel(t("Radio controls"), "notyet", null,
      el("p", {}, t("None. This page never keys, tunes or sets the radio; the Station only reads it through rigctld.")),
      el("p", { class: "note" }, t("Radio state is not evidence that any message was sent, delivered or read."))),
  ];
}

// What the polite live region says about the radio: the state and, while
// it is current, the reading. No ages, so a refresh alone announces
// nothing; a change of state, frequency, mode or PTT does.
function radioAnnouncement(link) {
  const radio = (link && link.radio) || {};
  const snap = radio.last_snapshot;
  if (!radio.rigctld_address) return t("Radio not configured");
  if (radio.last_error && !snap) return t("Radio not answering");
  if (!snap) return radio.stale ? t("Radio observer stopped: no poll result") : t("Waiting for first radio poll");
  const reading = t("{0}, {1}, PTT {2}", freq(snap.frequency_hz), snap.mode || "—", pttText(snap));
  if (radio.last_error) return t("Radio not answering; last reading {0} is stale", reading);
  if (radio.stale) return t("Radio observer stopped; last reading {0} is stale", reading);
  return t("Radio: {0}", reading);
}

// ------------------------------------------------------ status bar (#322)

// Indicator state from /api/v1/status/summary -> display kind. There is no
// live-link state: a reading is a reading at a time, never a link state.
const STATE_KIND = {
  observed: "real",
  no_record: "empty",
  not_configured: "empty",
  failing: "error",
  stale: "stale",
  not_yet: "notyet",
};

const STATE_TEXT = {
  observed: msg("Observed"),
  no_record: msg("No record yet"),
  not_configured: msg("Not configured"),
  failing: msg("Failing"),
  stale: msg("Stale"),
  not_yet: msg("NOT YET"),
};

const INDICATORS = [
  ["internet", msg("Internet"), msg("Whether this Station can reach the Internet.")],
  ["radio", msg("Radio"), msg("What the radio reported at the last read-only rigctld poll (frequency, mode, PTT).")],
  ["grid", msg("Grid"), msg("When the newest OCP custody record was written (UTC). A custody record is not proof of contact with the Grid, and its absence is not proof of no contact.")],
  ["queued", msg("Queued"), msg("Messages Postfix still holds, at the queue observer's last poll.")],
];

// "14:03Z": hour and minute of a Unix time, in UTC.
function hhmmZ(unix) {
  return new Date(unix * 1000).toISOString().slice(11, 16) + "Z";
}

function barText(key, ind, now) {
  if (!ind) return "—";
  if (key === "grid") {
    // Name the source and claim nothing more (Primary's ruling on #361,
    // same wording as Desktop): no record is "not reported", never "no
    // contact". A failing read says so in words too, not only in colour
    // (SW-19), as the queued indicator does.
    const at = ind.observed_at_unix;
    const text = at === null || at === undefined ? t("not reported") : t("last custody record {0}", hhmmZ(at));
    return ind.state === "failing" ? t("{0} (read failing)", text) : text;
  }
  if (ind.state === "not_yet") return t("NOT YET");
  if (ind.state === "not_configured") return t("not configured");
  if (key === "queued") {
    const n = ind.count === null || ind.count === undefined ? "?" : String(ind.count);
    if (ind.state === "failing") return t("{0} (observer failing)", n);
    return ind.state === "stale" ? t("{0} (observer stale)", n) : n;
  }
  if (ind.state === "failing") return t("not answering");
  if (ind.state === "stale") return t("{0} (observer stale)", ind.value || "—");
  return ind.value || (STATE_TEXT[ind.state] ? t(STATE_TEXT[ind.state]) : "—");
}

// The bar's accessible name carries the same live values as its visible
// text, so a screen reader hears them too.
function renderStatusBar(summary, now) {
  const spoken = [];
  for (const [key, title] of INDICATORS) {
    const node = document.getElementById("sb-" + key);
    const ind = summary ? summary[key] : null;
    const kind = ind ? STATE_KIND[ind.state] || "error" : "error";
    const text = summary ? barText(key, ind, now) : "—";
    node.className = "si si-" + (summary ? kind : "notyet");
    node.querySelector(".si-value").textContent = text;
    spoken.push(t("{0}: {1}", t(title), text));
  }
  const bar = document.getElementById("status-bar");
  if (summary) {
    state.barSpoken = spoken.join(". ");
    bar.setAttribute("aria-label", t("Status. {0}. Open status detail.", state.barSpoken));
    bar.removeAttribute("title");
  } else {
    bar.setAttribute("aria-label", t("Status not available. Open status detail."));
    bar.setAttribute("title", t("Status not available"));
  }
}

function renderStatus(res, now) {
  if (!res.data) return [failed(t("Status summary"), res)];
  const s = res.data;
  const out = INDICATORS.map(([key, title, what]) => {
    const ind = s[key];
    const kind = STATE_KIND[ind.state] || "error";
    return panel(t(title), kind, ROUTES.summary + " · " + key, el("p", {}, t(what)), rows([
      [t("Shown as"), barText(key, ind, now)],
      [t("State"), STATE_TEXT[ind.state] ? t(STATE_TEXT[ind.state]) : ind.state],
      [t("Source"), ind.source],
      [t("Last observed"), ind.observed_at_unix === null ? t("never") : age(ind.observed_at_unix, now)],
    ]), el("p", { class: "note" }, ind.note));
  });
  out.push(panel(t("About these values"), "real", ROUTES.summary, el("p", {}, s.note),
    el("p", { class: "note" }, t("NOT YET means the Station has no source for that value. It is unknown, not off or offline."))));
  return out;
}

// ------------------------------------------------- left navigation (SW-16)

// Expanded: icons and labels. Collapsed: icons only; each label stays in
// the page as the link's accessible name and shows as a tooltip on hover
// or keyboard focus (style.css), which Esc dismisses. The toggle is a
// native button named "Menu", so Enter and Space work; its state is only in
// aria-expanded (a changing name too would be announced twice), and its
// arrow points the way it will move.
function setNavCollapsed(collapsed) {
  document.body.classList.toggle("nav-collapsed", collapsed);
  const toggle = document.getElementById("nav-toggle");
  toggle.setAttribute("aria-expanded", collapsed ? "false" : "true");
  document.getElementById("nav-toggle-icon").textContent = collapsed ? "\u00bb" : "\u00ab";
  try {
    if (collapsed) sessionStorage.setItem(NAV_KEY, "1");
    else sessionStorage.removeItem(NAV_KEY);
  } catch (e) {
    // Storage refused (private mode): the state lasts until reload.
  }
}

function navCollapsedAtStart() {
  try {
    return sessionStorage.getItem(NAV_KEY) === "1";
  } catch (e) {
    return false;
  }
}

// Esc, pressed anywhere, hides a collapsed-nav tooltip shown by focus or
// by hover (WCAG 1.4.13) until focus moves or the pointer leaves the nav.
function navKeydown(ev) {
  if (ev.key === "Escape") document.body.classList.add("nav-tips-off");
}

function navFocusMoved() {
  document.body.classList.remove("nav-tips-off");
}

function toggleNav() {
  setNavCollapsed(document.getElementById("nav-toggle").getAttribute("aria-expanded") === "true");
}

// ------------------------------------------------ in-place refresh (SW-13)

function keyOf(node) {
  return node && node.getAttribute ? node.getAttribute("data-key") : null;
}

// Swap a view's content for a fresh render without moving the operator:
// keyboard focus returns to the element with the same data-key (or to the
// view itself if that element is gone, never to the top of the page), open
// <details> stay open, scrolled panels keep their offset, and the window
// keeps its scroll position.
function replaceView(container, nodes) {
  const kept = new Map();
  for (const n of container.querySelectorAll("[data-key]")) {
    kept.set(keyOf(n), { open: n.open === true, left: n.scrollLeft || 0, top: n.scrollTop || 0 });
  }
  const active = document.activeElement;
  const hadFocus = active && active !== container && container.contains(active);
  const focusKey = hadFocus ? keyOf(active) : null;
  const x = window.scrollX;
  const y = window.scrollY;
  container.replaceChildren(...nodes);
  let target = null;
  for (const n of container.querySelectorAll("[data-key]")) {
    const key = keyOf(n);
    const k = kept.get(key);
    if (k) {
      if (k.open) n.open = true;
      if (k.left) n.scrollLeft = k.left;
      if (k.top) n.scrollTop = k.top;
    }
    if (focusKey !== null && key === focusKey) target = n;
  }
  if (hadFocus) {
    if (!target) {
      container.setAttribute("tabindex", "-1");
      target = container;
    }
    target.focus({ preventScroll: true });
  }
  window.scrollTo(x, y);
}

// Render one view; if its renderer throws, that view says so and the other
// views still refresh.
function paint(name, render) {
  let nodes;
  try {
    nodes = render();
  } catch (e) {
    nodes = [panel(t("This view"), "error", null, el("p", {}, t("Could not draw this view ({0}). The other views are unaffected.", e.message)))];
  }
  replaceView(document.getElementById("view-" + name), nodes);
}

// ---------------------------------------------- offline and unreachable (SW-15)

// The Station is unreachable when the unauthenticated health read gets no
// answer at all (a network error, including the browser having no
// network). A route that answers with an error is not "offline"; its panel
// says UNAVAILABLE instead.
function unreachable(health) {
  return health.status === 0;
}

function setText(id, text) {
  // Only on change, so a status region is not re-announced every poll.
  const node = document.getElementById(id);
  if (node.textContent !== text) node.textContent = text;
}

// Keep whatever the views show, mark it offline and say when it was read.
// Nothing claims the link is up: the bar's name starts with "Offline".
// reason "health": the Station did not answer at all. "reads": it answered
// the health check, but none of the authenticated status reads arrived.
function showOffline(now, reason) {
  state.offlineReason = reason;
  if (state.offlineSince === null) {
    state.offlineSince = now;
    paintLastOffline();
  }
  document.body.classList.add("offline");
  const banner = document.getElementById("offline-banner");
  banner.hidden = false;
  const since = hhmmZ(state.offlineSince);
  const what = reason === "reads"
    ? t("Offline: the Station answers its health check, but no status read has arrived since {0}.", since)
    : t("Offline: the Station has not answered since {0}.", since);
  if (state.lastGoodAt === null) {
    setText("offline-banner", what + " " + t("Nothing has been read from it yet."));
  } else {
    setText("offline-banner", what + " " + t("The values below are as of {0}, the last successful read, and may be out of date.", hhmmZ(state.lastGoodAt)));
  }
  setText("refreshed", state.lastGoodAt === null ? t("Offline") : t("Offline · as of {0}", hhmmZ(state.lastGoodAt)));
  const bar = document.getElementById("status-bar");
  bar.setAttribute("aria-label", state.barSpoken && state.lastGoodAt !== null
    ? t("Offline. Last known status as of {0}. {1}. Open status detail.", hhmmZ(state.lastGoodAt), state.barSpoken)
    : t("Offline. Status not available. Open status detail."));
  bar.setAttribute("title", t("Offline: last known status"));
}

// Redraw the last values, with the health read failed, so no view still
// says the Station is answering. Ages stay relative to the last read, which
// the banner names.
// The last reads to draw from: offline, with the health read marked as
// failed, so a redraw never shows the Station as answering (Codex P2 on
// #778).
function lastReads(d, offline) {
  return offline ? Object.assign({}, d, { health: { route: ROUTES.health, status: 0, data: null } }) : d;
}

function paintLastOffline() {
  if (!state.last) return;
  const d = lastReads(state.last.d, true);
  const at = state.last.now;
  paint("dashboard", () => renderDashboard(d, state.last.summary.data, at));
  paint("overview", () => renderOverview(d, at));
  paint("watch", () => renderWatch(d, at));
  paint("radio", () => renderRadio(d, at));
  paint("status", () => renderStatus(state.last.summary, at));
}

// The Language menu. While the Station answers, load() redraws everything in
// the new language. Offline it keeps the views as they are, so the kept
// values, the bar and the banner are redrawn here first (#430 review).
function changeLanguage(code) {
  applyLocale(code);
  if (state.offlineSince !== null) {
    paintLastOffline();
    if (state.last) {
      try {
        renderStatusBar(state.last.summary.data, state.last.now);
      } catch (e) {
        renderStatusBar(null, 0);
      }
    }
    showOffline(state.offlineSince, state.offlineReason);
  }
  return load();
}

// The Station answered: drop the offline mark at once, before any sign-in
// or token check, so it never sits over the sign-in form.
function clearOffline() {
  if (state.offlineSince === null) return;
  state.offlineSince = null;
  document.body.classList.remove("offline");
  document.getElementById("offline-banner").hidden = true;
  setText("offline-banner", "");
  // Nothing has been read since the Station came back; a successful read
  // sets "Updated …" (Baltar's note on #405).
  setText("refreshed", t("Not loaded"));
  const bar = document.getElementById("status-bar");
  if (state.barSpoken) {
    bar.setAttribute("aria-label", t("Status. {0}. Open status detail.", state.barSpoken));
    bar.removeAttribute("title");
  } else {
    bar.setAttribute("aria-label", t("Status not available. Open status detail."));
    bar.setAttribute("title", t("Status not available"));
  }
}

function showReachable(now) {
  clearOffline();
  state.lastGoodAt = now;
}

// ------------------------------------------------- dark / night mode (SW-18)

// "auto" follows the system (prefers-color-scheme); "dark" and "light" set
// data-theme on <html>, which style.css reads. Unknown values mean "auto".
function applyTheme(choice) {
  const theme = THEMES.includes(choice) ? choice : "auto";
  if (theme === "auto") document.documentElement.removeAttribute("data-theme");
  else document.documentElement.setAttribute("data-theme", theme);
  document.getElementById("theme").value = theme;
  try {
    if (theme === "auto") sessionStorage.removeItem(THEME_KEY);
    else sessionStorage.setItem(THEME_KEY, theme);
  } catch (e) {
    // Storage refused: the choice lasts until reload.
  }
  return theme;
}

function themeAtStart() {
  try {
    return sessionStorage.getItem(THEME_KEY) || "auto";
  } catch (e) {
    return "auto";
  }
}

// ------------------------------------------------------------------ main

// lastGoodAt: Unix time of the last read that reached the Station.
// offlineSince: Unix time it first failed after that; null while the Station answers.
// last: the reads and time of the last successful refresh, redrawn as
// "Station not answering" when it goes offline.
// session counts sign-ins and sign-outs. A refresh started under one session
// draws nothing once the token is cleared or replaced, so a read that was in
// flight at "Forget token" cannot refill the views. loading holds the session
// of the refresh in flight (null: none).
const state = { loading: null, session: 0, lastGoodAt: null, offlineSince: null, offlineReason: null, barSpoken: null, last: null };

// Forget everything read under the old token: later refreshes start clean,
// and the offline repaint has no old values to redraw.
function endSession() {
  state.session += 1;
  state.last = null;
  state.barSpoken = null;
}

function currentView() {
  const v = location.hash.slice(1);
  return VIEWS.includes(v) ? v : DEFAULT_VIEW;
}

// The view to open at start: the one in the URL, else Watch if the tab was
// last in Watch, else the dashboard.
function startView() {
  if (VIEWS.includes(location.hash.slice(1))) return location.hash.slice(1);
  try {
    if (sessionStorage.getItem(WATCH_KEY) === "1") return "watch";
  } catch (e) {
    // Storage refused: fall through.
  }
  return DEFAULT_VIEW;
}

// Showing a view never touches the navigation collapse, and collapsing the
// navigation never leaves Watch (SW-17): the two are separate settings.
function showView() {
  const v = currentView();
  for (const name of VIEWS) {
    document.getElementById("view-" + name).hidden = v !== name;
    document.getElementById("nav-" + name).setAttribute("aria-current", v === name ? "page" : "false");
  }
  document.getElementById("status-bar").setAttribute("aria-current", v === "status" ? "page" : "false");
  document.body.classList.toggle("watching", v === "watch");
  // The radio live region speaks only while its view is shown.
  document.getElementById("radio-live").hidden = v !== "radio";
  try {
    if (v === "watch") sessionStorage.setItem(WATCH_KEY, "1");
    else sessionStorage.removeItem(WATCH_KEY);
  } catch (e) {
    // Storage refused: Watch lasts until reload.
  }
}

function showSignin(message) {
  document.getElementById("signin").hidden = false;
  document.getElementById("sign-out").hidden = true;
  document.getElementById("signin-error").textContent = message || "";
}

async function load() {
  if (state.loading === state.session) return;
  const session = state.session;
  const stale = () => session !== state.session;
  state.loading = session;
  try {
    const health = await getJson(ROUTES.health, false);
    if (stale()) return;
    if (unreachable(health)) {
      // Leave the views as they are (the last values), marked offline.
      showOffline(Date.now() / 1000, "health");
      return;
    }
    if (health.data) document.getElementById("station-name").textContent = health.data.station_id;
    if (!token()) {
      clearOffline();
      showSignin("");
      return;
    }
    const [station, link, queue, history, observer, storage, summary] = await Promise.all([
      getJson(ROUTES.station, true), getJson(ROUTES.link, true), getJson(ROUTES.queue, true),
      getJson(ROUTES.history, true), getJson(ROUTES.observer, true), getJson(ROUTES.storage, true),
      getJson(ROUTES.summary, true),
    ]);
    if (stale()) return;
    if ([station, link, queue, history, observer, storage, summary].every((r) => r.status === 0)) {
      // Health answered but every authenticated read was lost on the way:
      // keep the last values rather than replace them with failures.
      showOffline(Date.now() / 1000, "reads");
      return;
    }
    // From here the Station has answered: no offline mark, even over the
    // sign-in form after a refused token.
    clearOffline();
    if (station.status === 401) {
      sessionStorage.removeItem(TOKEN_KEY);
      renderStatusBar(null, 0);
      showSignin(t("The Station refused that token (unknown or expired)."));
      return;
    }
    document.getElementById("signin").hidden = true;
    document.getElementById("sign-out").hidden = false;
    if (station.data && station.data.station_name) {
      document.getElementById("station-name").textContent = station.data.station_name;
    }
    const d = { health, station, link, queue, history, observer, storage };
    const now = Date.now() / 1000;
    showReachable(now);
    state.last = { d, summary, now };
    paint("dashboard", () => renderDashboard(d, summary.data, now));
    paint("overview", () => renderOverview(d, now));
    paint("watch", () => renderWatch(d, now));
    paint("radio", () => renderRadio(d, now));
    paint("status", () => renderStatus(summary, now));
    // A failed link read says so, so the region never keeps an old
    // reading as current (Codex P2 on #570).
    setText("radio-live", link.data ? radioAnnouncement(link.data) : t("Radio status unavailable"));
    try {
      renderStatusBar(summary.data, now);
    } catch (e) {
      renderStatusBar(null, 0);
    }
    setText("refreshed", t("Updated {0}", new Date().toLocaleTimeString()));
  } finally {
    if (state.loading === session) state.loading = null;
  }
}

document.addEventListener("DOMContentLoaded", () => {
  document.getElementById("token-form").addEventListener("submit", (ev) => {
    ev.preventDefault();
    const input = document.getElementById("token");
    const value = input.value.trim();
    input.value = "";
    if (!/^[0-9a-f]{64}$/.test(value)) {
      showSignin(t("A Station token is 64 lowercase hex characters."));
      return;
    }
    endSession();
    sessionStorage.setItem(TOKEN_KEY, value);
    load();
  });
  document.getElementById("sign-out").addEventListener("click", () => {
    sessionStorage.removeItem(TOKEN_KEY);
    endSession();
    document.getElementById("view-dashboard").replaceChildren();
    document.getElementById("view-overview").replaceChildren();
    document.getElementById("view-watch").replaceChildren();
    document.getElementById("view-radio").replaceChildren();
    document.getElementById("view-status").replaceChildren();
    setText("radio-live", "");
    renderStatusBar(null, 0);
    showSignin("");
  });
  document.getElementById("nav-toggle").addEventListener("click", toggleNav);
  document.addEventListener("keydown", navKeydown);
  document.getElementById("side-nav").addEventListener("focusin", navFocusMoved);
  document.getElementById("side-nav").addEventListener("pointerleave", navFocusMoved);
  fillLanguageMenu();
  applyLocale(pickLocale(navigator.languages));
  setText("refreshed", t("Not loaded"));
  document.getElementById("language").addEventListener("change", (ev) => changeLanguage(ev.target.value));
  setNavCollapsed(navCollapsedAtStart());
  applyTheme(themeAtStart());
  document.getElementById("theme").addEventListener("change", (ev) => applyTheme(ev.target.value));
  document.getElementById("refresh").addEventListener("click", load);
  window.addEventListener("hashchange", showView);
  // Replace the history entry rather than add one (and fire hashchange),
  // the same in every browser; showView then draws the view once.
  const first = startView();
  if (first !== currentView()) history.replaceState(null, "", "#" + first);
  showView();
  load();
  setInterval(load, REFRESH_MS);
});
