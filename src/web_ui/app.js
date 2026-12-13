// OceanMail Station web UI, preview: operator overview, compact watch, the
// persistent status bar with its #status detail view (station #322), and
// the collapsible left navigation (SW-16), and the landing dashboard: a few
// key tiles, each opening the detail view behind it (owner 2026-12-11 17:43Z).
// Read-only. Every value is written with textContent (never as HTML), so
// addresses and other strings from Postfix cannot inject markup.
"use strict";

const TOKEN_KEY = "oceanmail-station-token";
// Navigation collapse state. Session storage like the token, so it lasts
// for this tab only; longer persistence is SW-17's question.
const NAV_KEY = "oceanmail-station-nav-collapsed";
const REFRESH_MS = 10000;
const ROUTES = {
  health: "/api/v1/health",
  station: "/api/v1/station",
  link: "/api/v1/link",
  queue: "/api/v1/queues/outbound",
  history: "/api/v1/queues/outbound/history",
  observer: "/api/v1/queues/outbound/observer",
  storage: "/api/v1/security/storage",
  summary: "/api/v1/status/summary",
};

const VIEWS = ["dashboard", "overview", "watch", "status"];
const DEFAULT_VIEW = "dashboard";

// Later matrix slices, shown so nothing is silently missing.
const NOT_YET = [
  ["Gateway and relay policy", "No Station API yet (later slice)."],
  ["Queue actions (hold, retry, cancel)", "No write path in the preview."],
  ["Traffic by Band 0–3 and lease split", "Scheduler state has no read API yet."],
  ["Diagnostics detail", "Later slice."],
  ["Identity, users and devices", "Device API exists; screens are a later slice."],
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
  try {
    const r = await fetch(route, { method: "GET", headers, cache: "no-store", credentials: "omit" });
    if (!r.ok) return { route, status: r.status, data: null };
    return { route, status: r.status, data: await r.json() };
  } catch (e) {
    return { route, status: 0, data: null };
  }
}

function age(unix, now) {
  if (unix === null || unix === undefined) return "never";
  const s = Math.max(0, Math.round(now - unix));
  if (s < 90) return s + " s ago";
  if (s < 5400) return Math.round(s / 60) + " min ago";
  if (s < 172800) return Math.round(s / 3600) + " h ago";
  return Math.round(s / 86400) + " d ago";
}

function freq(hz) {
  if (hz === null || hz === undefined) return "—";
  return (hz / 1e6).toFixed(3) + " MHz";
}

function bytes(n) {
  if (n < 1024) return n + " B";
  if (n < 1048576) return (n / 1024).toFixed(1) + " KiB";
  return (n / 1048576).toFixed(1) + " MiB";
}

function tag(kind) {
  const text = { real: "REAL", empty: "EMPTY", notyet: "NOT YET", error: "UNAVAILABLE" }[kind];
  return el("span", { class: "tag tag-" + kind }, text);
}

function panel(title, kind, route, ...body) {
  return el(
    "article",
    { class: "panel" },
    el("h2", {}, title, " ", tag(kind)),
    ...body,
    route ? el("p", { class: "source" }, "Source: " + route) : null
  );
}

function rows(pairs) {
  const dl = el("dl", { class: "kv" });
  for (const [k, v] of pairs) dl.append(el("dt", {}, k), el("dd", {}, v));
  return dl;
}

function failed(title, res) {
  const why =
    res.status === 401 ? "Credential missing or expired."
    : res.status === 403 ? "This credential lacks station_status_read."
    : res.status === 0 ? "Station not reachable."
    : "Station answered " + res.status + ".";
  return panel(title, "error", res.route, el("p", {}, why));
}

// --------------------------------------------------------------- summaries

function radioState(link) {
  const radio = link && link.radio;
  if (!radio || !radio.rigctld_address) return { kind: "empty", text: "Radio not configured" };
  if (radio.last_error && !radio.last_snapshot) return { kind: "error", text: "Radio not answering" };
  const snap = radio.last_snapshot;
  if (!snap) return { kind: "empty", text: "Waiting for first radio poll" };
  const ptt = snap.ptt_active === true ? "TX" : snap.ptt_active === false ? "RX" : "PTT ?";
  return { kind: "real", text: freq(snap.frequency_hz) + " " + (snap.mode || "") + " · " + ptt };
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

// -------------------------------------------------------------- overview

function renderOverview(d, now) {
  const out = [];

  if (d.station.data) {
    const s = d.station.data;
    out.push(panel("Station", "real", ROUTES.station, rows([
      ["Name", s.station_name || "—"],
      ["Station id", s.station_id],
      ["Service", s.service_version + " (API " + s.api_version + ")"],
      ["Created", new Date(s.created_at_unix * 1000).toISOString()],
      ["Health", d.health.data ? d.health.data.status : "not answering"],
    ])));
  } else out.push(failed("Station", d.station));

  if (d.link.data) {
    const l = d.link.data;
    const r = radioState(l);
    const radio = l.radio || {};
    const snap = radio.last_snapshot || {};
    out.push(panel("Radio", r.kind, ROUTES.link, rows([
      ["State", r.text],
      ["rigctld", radio.rigctld_address || "not configured"],
      ["Last poll", age(radio.last_success_at_unix, now)],
      ["Passband", snap.passband_hz ? snap.passband_hz + " Hz" : "—"],
      ["Failures", String(radio.consecutive_failures || 0)],
    ]), el("p", { class: "note" }, radio.note || "")));

    const spool = l.ocp_spool || {};
    const kinds = [["Custody received", spool.custody_received], ["Custody given", spool.custody_given], ["Handed to Postfix", spool.handed_to_postfix]];
    const any = kinds.some(([, k]) => k && k.records > 0);
    out.push(panel("OCP link", any ? "real" : "empty", ROUTES.link,
      rows(kinds.map(([name, k]) => [name, k && k.file_present ? k.records + " records, latest " + age(k.latest_record_at_unix, now) : "no file"])),
      el("p", { class: "note" }, l.note),
      l.warnings && l.warnings.length ? el("ul", { class: "warn" }, ...l.warnings.map((w) => el("li", {}, w))) : null,
      el("details", {}, el("summary", {}, "Not available yet"), el("ul", {}, ...(l.not_available || []).map((g) => el("li", {}, g))))));
  } else out.push(failed("Radio and OCP link", d.link));

  if (d.queue.data && d.history.data) {
    const entries = d.queue.data.entries || [];
    const jobs = historyJobs(d.history.data);
    const counts = evidenceCounts(d.history.data);
    // History is oldest first; show the newest 15, newest at the top.
    const latest = jobs.slice(-15).reverse();
    const table = el("table", {},
      el("caption", {}, "Latest " + latest.length + " of " + jobs.length + ", newest first"),
      el("thead", {}, el("tr", {}, el("th", {}, "Queue id"), el("th", {}, "Arrived"), el("th", {}, "Size"), el("th", {}, "Recipients"), el("th", {}, "Strongest evidence"))),
      el("tbody", {}, ...latest.map((j) => el("tr", {},
        el("td", {}, j.queue_id), el("td", {}, age(j.arrival_time_unix, now)), el("td", {}, bytes(j.message_size)),
        el("td", {}, String((j.recipients || []).length)), el("td", {}, j.evidence_state)))));
    out.push(panel("Outbound mail", jobs.length ? "real" : "empty", ROUTES.queue + ", " + ROUTES.history,
      rows([
        ["In Postfix queue now", String(entries.length)],
        ...[...counts.entries()].map(([k, v]) => ["Evidence: " + k, String(v)]),
      ]),
      jobs.length ? table : el("p", {}, "No outbound mail observed yet."),
      el("p", { class: "note" }, "left_postfix_queue means only that Postfix no longer holds the message. It is not delivery.")));
  } else out.push(failed("Outbound mail", d.queue.data ? d.history : d.queue));

  if (d.observer.data) {
    const o = d.observer.data;
    out.push(panel("Queue observer", o.consecutive_failures ? "error" : "real", ROUTES.observer, rows([
      ["Mode", o.mode],
      ["Poll every", o.poll_interval_seconds + " s"],
      ["Last success", age(o.last_success_at_unix, now)],
      ["Failures in a row", String(o.consecutive_failures)],
      ["Last error", o.last_error || "none"],
    ])));
  } else out.push(failed("Queue observer", d.observer));

  if (d.storage.data) {
    const s = d.storage.data;
    const yn = (b) => (b ? "yes" : "no");
    out.push(panel("Storage security", "real", ROUTES.storage, rows([
      ["Production storage ready", yn(s.production_storage_ready)],
      ["Application storage encryption", yn(s.application_storage_encryption)],
      ["Per-user key separation", yn(s.per_user_key_separation)],
      ["Host volume encryption verified", yn(s.host_volume_encryption_verified)],
    ]), el("p", { class: "note" }, s.note)));
  } else out.push(failed("Storage security", d.storage));

  out.push(panel("Later screens", "notyet", null,
    el("ul", {}, ...NOT_YET.map(([t, why]) => el("li", {}, el("strong", {}, t), " — ", why)))));

  return out;
}

// ------------------------------------------------------------- dashboard

// One tile: a link to the detail view that explains it. The tile's
// accessible name is its title and value; colour is never the only signal.
function tile(title, value, kind, href, detail) {
  return el("a", { class: "tile tile-" + kind, href: href },
    el("span", { class: "tile-title" }, title, " ", tag(kind)),
    el("span", { class: "tile-value" }, value),
    detail ? el("span", { class: "tile-detail" }, detail) : null);
}

// What needs the operator, from the same reads as the detail views. Each
// item says where to look; an empty list says only that these checks found
// nothing, not that all is well.
function attention(d, summary) {
  const items = [];
  if (!d.health.data) items.push(["Station health route is not answering.", "#overview"]);
  if (d.observer.data && d.observer.data.consecutive_failures) {
    items.push(["Queue observer failing (" + d.observer.data.consecutive_failures + " in a row).", "#overview"]);
  }
  const radio = d.link.data && d.link.data.radio;
  if (radio && radio.last_error) items.push(["Radio poll error: " + radio.last_error, "#overview"]);
  for (const w of (d.link.data && d.link.data.warnings) || []) items.push([w, "#overview"]);
  if (d.storage.data && !d.storage.data.production_storage_ready) {
    items.push(["Storage is not production-ready.", "#overview"]);
  }
  for (const [key, title] of INDICATORS) {
    if (summary && summary[key] && summary[key].state === "failing") items.push([title + " indicator is failing.", "#status"]);
  }
  for (const res of [d.station, d.link, d.queue, d.observer, d.storage]) {
    if (!res.data) items.push(["Could not read " + res.route + ".", "#overview"]);
  }
  return items;
}

function renderDashboard(d, summary, now) {
  const tiles = [];
  tiles.push(tile("Station", d.health.data ? "Answering" : "Not answering", d.health.data ? "real" : "error",
    "#overview", d.station.data ? d.station.data.service_version : null));

  const r = d.link.data ? radioState(d.link.data) : { kind: "error", text: "Unavailable" };
  const radio = (d.link.data && d.link.data.radio) || {};
  tiles.push(tile("Radio", r.text, r.kind, "#overview",
    radio.rigctld_address ? "Last poll " + age(radio.last_success_at_unix, now) : null));

  if (d.queue.data) {
    const entries = d.queue.data.entries || [];
    const oldest = entries.reduce((m, e) => Math.min(m, e.arrival_time_unix), Infinity);
    tiles.push(tile("Outbound queue", entries.length + (entries.length === 1 ? " message" : " messages"),
      entries.length ? "real" : "empty", "#overview", entries.length ? "Oldest " + age(oldest, now) : "Postfix holds nothing"));
  } else tiles.push(tile("Outbound queue", "Unavailable", "error", "#overview", null));

  const grid = summary && summary.grid;
  tiles.push(tile("Grid", grid ? barText("grid", grid, now) : "Unavailable",
    grid ? STATE_KIND[grid.state] || "error" : "error", "#status", "Not proof of contact"));

  const items = attention(d, summary);
  const list = items.length
    ? el("ul", { class: "attention-list" }, ...items.map(([text, href]) => el("li", {}, el("a", { href: href }, text))))
    : el("p", {}, "These checks found nothing to act on.");
  return [
    el("div", { class: "tiles" }, ...tiles),
    el("article", { class: "panel attention" },
      el("h2", {}, "Needs attention (" + items.length + ")"), list,
      el("p", { class: "note" }, "Queue and radio state are not evidence that any message was sent, delivered or read.")),
  ];
}

// ------------------------------------------------------------ watch mode

function watchCell(label, value, kind) {
  return el("div", { class: "cell cell-" + kind }, el("span", { class: "label" }, label), el("span", { class: "value" }, value));
}

function renderWatch(d, now) {
  const cells = [];
  cells.push(watchCell("Station", d.health.data ? "OK" : "DOWN", d.health.data ? "real" : "error"));
  const r = d.link.data ? radioState(d.link.data) : { kind: "error", text: "Unavailable" };
  cells.push(watchCell("Radio", r.text, r.kind));
  if (d.queue.data) {
    const entries = d.queue.data.entries || [];
    const oldest = entries.reduce((m, e) => Math.min(m, e.arrival_time_unix), Infinity);
    cells.push(watchCell("Queued", String(entries.length), entries.length ? "real" : "empty"));
    cells.push(watchCell("Oldest", entries.length ? age(oldest, now) : "—", entries.length ? "real" : "empty"));
  } else {
    cells.push(watchCell("Queued", "Unavailable", "error"));
  }
  if (d.observer.data) {
    const o = d.observer.data;
    cells.push(watchCell("Observer", o.consecutive_failures ? "FAILING" : age(o.last_success_at_unix, now), o.consecutive_failures ? "error" : "real"));
  }
  if (d.link.data) {
    const given = (d.link.data.ocp_spool || {}).custody_given || {};
    cells.push(watchCell("Last custody given", age(given.latest_record_at_unix, now), given.records ? "real" : "empty"));
  }
  return [el("div", { class: "watch-grid" }, ...cells)];
}

// ------------------------------------------------------ status bar (#322)

// Indicator state from /api/v1/status/summary -> display kind. There is no
// live-link state: a reading is a reading at a time, never a link state.
const STATE_KIND = {
  observed: "real",
  no_record: "empty",
  not_configured: "empty",
  failing: "error",
  not_yet: "notyet",
};

const STATE_TEXT = {
  observed: "Observed",
  no_record: "No record yet",
  not_configured: "Not configured",
  failing: "Failing",
  not_yet: "NOT YET",
};

const INDICATORS = [
  ["internet", "Internet", "Whether this Station can reach the Internet."],
  ["radio", "Radio", "What the radio reported at the last read-only rigctld poll (frequency, mode, PTT)."],
  ["grid", "Grid", "When the newest OCP custody record was written (UTC). A custody record is not proof of contact with the Grid, and its absence is not proof of no contact."],
  ["queued", "Queued", "Messages Postfix still holds, at the queue observer's last poll."],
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
    // contact".
    const at = ind.observed_at_unix;
    return at === null || at === undefined ? "not reported" : "last custody record " + hhmmZ(at);
  }
  if (ind.state === "not_yet") return "NOT YET";
  if (ind.state === "not_configured") return "not configured";
  if (key === "queued") {
    const n = ind.count === null || ind.count === undefined ? "?" : String(ind.count);
    return ind.state === "failing" ? n + " (observer failing)" : n;
  }
  if (ind.state === "failing") return "not answering";
  return ind.value || STATE_TEXT[ind.state] || "—";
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
    spoken.push(title + ": " + text);
  }
  const bar = document.getElementById("status-bar");
  if (summary) {
    bar.setAttribute("aria-label", "Status. " + spoken.join(". ") + ". Open status detail.");
    bar.removeAttribute("title");
  } else {
    bar.setAttribute("aria-label", "Status not available. Open status detail.");
    bar.setAttribute("title", "Status not available");
  }
}

function renderStatus(res, now) {
  if (!res.data) return [failed("Status summary", res)];
  const s = res.data;
  const out = INDICATORS.map(([key, title, what]) => {
    const ind = s[key];
    const kind = STATE_KIND[ind.state] || "error";
    return panel(title, kind, ROUTES.summary + " · " + key, el("p", {}, what), rows([
      ["Shown as", barText(key, ind, now)],
      ["State", STATE_TEXT[ind.state] || ind.state],
      ["Source", ind.source],
      ["Last observed", ind.observed_at_unix === null ? "never" : age(ind.observed_at_unix, now)],
    ]), el("p", { class: "note" }, ind.note));
  });
  out.push(panel("About these values", "real", ROUTES.summary, el("p", {}, s.note),
    el("p", { class: "note" }, "NOT YET means the Station has no source for that value. It is unknown, not off or offline.")));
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

// Esc hides the tooltip of the focused entry (WCAG 1.4.13) until focus
// moves to another element.
function navKeydown(ev) {
  if (ev.key === "Escape") document.body.classList.add("nav-tips-off");
}

function navFocusMoved() {
  document.body.classList.remove("nav-tips-off");
}

function toggleNav() {
  setNavCollapsed(document.getElementById("nav-toggle").getAttribute("aria-expanded") === "true");
}

// ------------------------------------------------------------------ main

const state = { loading: false };

function currentView() {
  const v = location.hash.slice(1);
  return VIEWS.includes(v) ? v : DEFAULT_VIEW;
}

function showView() {
  const v = currentView();
  for (const name of VIEWS) {
    document.getElementById("view-" + name).hidden = v !== name;
    document.getElementById("nav-" + name).setAttribute("aria-current", v === name ? "page" : "false");
  }
  document.getElementById("status-bar").setAttribute("aria-current", v === "status" ? "page" : "false");
  document.body.classList.toggle("watching", v === "watch");
}

function showSignin(message) {
  document.getElementById("signin").hidden = false;
  document.getElementById("sign-out").hidden = true;
  document.getElementById("signin-error").textContent = message || "";
}

async function load() {
  if (state.loading) return;
  state.loading = true;
  try {
    const health = await getJson(ROUTES.health, false);
    if (health.data) document.getElementById("station-name").textContent = health.data.station_id;
    if (!token()) {
      showSignin("");
      return;
    }
    const [station, link, queue, history, observer, storage, summary] = await Promise.all([
      getJson(ROUTES.station, true), getJson(ROUTES.link, true), getJson(ROUTES.queue, true),
      getJson(ROUTES.history, true), getJson(ROUTES.observer, true), getJson(ROUTES.storage, true),
      getJson(ROUTES.summary, true),
    ]);
    if (station.status === 401) {
      sessionStorage.removeItem(TOKEN_KEY);
      renderStatusBar(null, 0);
      showSignin("The Station refused that token (unknown or expired).");
      return;
    }
    document.getElementById("signin").hidden = true;
    document.getElementById("sign-out").hidden = false;
    if (station.data && station.data.station_name) {
      document.getElementById("station-name").textContent = station.data.station_name;
    }
    const d = { health, station, link, queue, history, observer, storage };
    const now = Date.now() / 1000;
    document.getElementById("view-dashboard").replaceChildren(...renderDashboard(d, summary.data, now));
    document.getElementById("view-overview").replaceChildren(...renderOverview(d, now));
    document.getElementById("view-watch").replaceChildren(...renderWatch(d, now));
    document.getElementById("view-status").replaceChildren(...renderStatus(summary, now));
    renderStatusBar(summary.data, now);
    document.getElementById("refreshed").textContent = "Updated " + new Date().toLocaleTimeString();
  } finally {
    state.loading = false;
  }
}

document.addEventListener("DOMContentLoaded", () => {
  document.getElementById("token-form").addEventListener("submit", (ev) => {
    ev.preventDefault();
    const input = document.getElementById("token");
    const value = input.value.trim();
    input.value = "";
    if (!/^[0-9a-f]{64}$/.test(value)) {
      showSignin("A Station token is 64 lowercase hex characters.");
      return;
    }
    sessionStorage.setItem(TOKEN_KEY, value);
    load();
  });
  document.getElementById("sign-out").addEventListener("click", () => {
    sessionStorage.removeItem(TOKEN_KEY);
    document.getElementById("view-dashboard").replaceChildren();
    document.getElementById("view-overview").replaceChildren();
    document.getElementById("view-watch").replaceChildren();
    document.getElementById("view-status").replaceChildren();
    renderStatusBar(null, 0);
    showSignin("");
  });
  document.getElementById("nav-toggle").addEventListener("click", toggleNav);
  document.getElementById("side-nav").addEventListener("keydown", navKeydown);
  document.getElementById("side-nav").addEventListener("focusin", navFocusMoved);
  setNavCollapsed(navCollapsedAtStart());
  document.getElementById("refresh").addEventListener("click", load);
  window.addEventListener("hashchange", showView);
  showView();
  load();
  setInterval(load, REFRESH_MS);
});
