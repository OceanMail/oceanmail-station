// OceanMail Station: approve waiting devices (station #784, ADR-013 owner
// amendments, sections A and D). Served on the TLS LAN listener only, for a
// paired device that holds station_admin. It uses the session that the
// pairing page (/pair) keeps for this browser tab, and makes none itself.
// Every route checks the permission again: serving the page grants nothing.
// Needs codes.js. Every value is written with textContent, never as HTML.
"use strict";

// Written by pairing_ui/app.js after sign-in.
const TOKEN_KEY = "oceanmail-station-device-token";
const WAITING = "/api/v1/devices/waiting";
const decideRoute = (id, what) => "/api/v1/devices/" + encodeURIComponent(id) + "/" + what;
const WAITING_POLL_MS = 10000;
// The administrator PIN goes with the one request that needs it (station
// #876). It is never stored, and its field is emptied as it is sent.
const PIN_HEADER = "X-OceanMail-Admin-PIN";

// What a device may be given, with what each means. The Station names the
// defaults (default_permissions); they are ticked in advance, and nothing
// else is. What the device asked for is marked, never ticked.
const ACCESS = [
  ["personal_mail", "Mail of the accounts signed in on it"],
  ["own_dashboard", "Dashboard of the accounts signed in on it"],
  ["auth_context_read", "Read this device's own sign-in details"],
  ["station_status_read", "See the Station's status"],
  ["outbound_evidence_read", "See the Station's record of all outgoing mail"],
  ["station_admin", "Administer the Station: approve devices and change their access"],
];
// These exist only on a Station that names them as defaults.
const ONLY_IF_NAMED = ["personal_mail", "own_dashboard"];

const token = () => sessionStorage.getItem(TOKEN_KEY);
// device_id -> card, in the order the Station lists them.
const shown = new Map();
let codes = null;

const list = (value) => (Array.isArray(value) ? value.filter((v) => typeof v === "string") : []);

function accessText(permission) {
  const known = ACCESS.find((entry) => entry[0] === permission);
  return known ? known[1] : permission;
}

// Set by the first refusal, for good: only loading the page again asks anew.
// An answer that was still on its way must not bring the page back.
let over = false;

/** Names the refusal and leaves nothing on screen from the old session. */
function refused(status) {
  over = true;
  shown.clear();
  $("devices").replaceChildren();
  if (codes) codes.clear();
  $("admin").hidden = true;
  $("refused").hidden = false;
  say("devices-error", "");
  say("refused-reason", status === 403
    ? "This device is not a Station administrator. An administrator can give it that."
    : "This browser tab is not signed in to the Station. Sign in on the pairing page, then come back in the same tab.");
}

function choices(device) {
  const defaults = list(device.default_permissions);
  const asked = list(device.requested_permissions);
  const known = ACCESS.map((entry) => entry[0]);
  const offered = known.filter((p) => !ONLY_IF_NAMED.includes(p) || defaults.includes(p) || asked.includes(p))
    .concat(defaults.filter((p) => !known.includes(p)));
  return offered.map((permission) => {
    const label = el("label");
    const box = el("input");
    box.type = "checkbox";
    box.value = permission;
    // Never in advance, whatever the Station names (ADR-013 A.9).
    box.checked = defaults.includes(permission) && permission !== "station_admin";
    const mark = el("span", "asked");
    label.append(box, el("span", "", accessText(permission)), mark);
    return { permission, box, label, mark };
  });
}

/** The parts of a card that can change while it is on screen. */
function update(card, device) {
  const asked = list(device.requested_permissions);
  for (const choice of card.choices) choice.mark.textContent = asked.includes(choice.permission) ? "asked for" : "";
  card.asked.textContent = asked.length
    ? "It asks for: " + asked.map(accessText).join("; ") + "."
    : "It has not asked for any access yet.";
}

/** A PIN field, in the card only while "Administer the Station" is ticked. */
function pinField(card, name) {
  const slot = el("div");
  const label = el("label", "pin");
  card.pin = el("input");
  card.pin.type = "password";
  card.pin.inputMode = "numeric";
  card.pin.autocomplete = "off";
  card.pin.maxLength = 12;
  card.pin.setAttribute("aria-label", "Administrator PIN, to make " + name + " an administrator");
  label.append(el("span", "", "Administrator PIN"), card.pin);
  const admin = card.choices.find((c) => c.permission === "station_admin").box;
  admin.addEventListener("change", () => {
    card.pin.value = "";
    slot.replaceChildren(...(admin.checked ? [label] : []));
  });
  return slot;
}

/** What to tell the administrator when the PIN was the trouble, or null. */
function pinTrouble(data) {
  const wait = data && data.retry_after_seconds > 0 ? " Try again in " + timeLeft(data.retry_after_seconds) + " (minutes:seconds)." : "";
  switch (data && data.error) {
    case "pin_required":
      return "This needs the administrator PIN. If this Station has none yet, set it on the Station console: oceanmail-device-pairing set-pin.";
    case "pin_rejected":
      return "Wrong PIN." + wait;
    case "pin_locked":
      return "Too many wrong PINs." + wait;
    default:
      return null;
  }
}

function detail(name, value, mono) {
  return [el("dt", "", name), el("dd", mono ? "mono" : "", value)];
}

function add(device) {
  const name = "\u201c" + device.label + "\u201d";
  const card = { choices: choices(device), node: el("li", "device-card"), asked: el("p") };
  const facts = el("dl");
  const from = device.pairing && device.pairing.peer;
  facts.append(
    ...detail("Key fingerprint", device.key_fingerprint || "not readable", true),
    ...detail("Paired", new Date(device.paired_at_unix * 1000).toLocaleString() + (from ? " from " + from : "")),
    ...detail("Removed if not approved by", new Date(device.removed_at_unix * 1000).toLocaleString())
  );
  const boxes = el("fieldset");
  boxes.append(el("legend", "", "Give " + name), ...card.choices.map((c) => c.label), pinField(card, name));
  card.error = el("p", "error");
  card.error.setAttribute("role", "alert");
  card.approve = button("Approve", () => decide(device, card, "approve"));
  card.refuse = button("Refuse", () => decide(device, card, "refuse"));
  card.approve.setAttribute("aria-label", "Approve " + name);
  card.refuse.setAttribute("aria-label", "Refuse " + name);
  const actions = el("div", "actions");
  actions.append(card.approve, card.refuse);
  boxes.className = "choices";
  card.node.append(el("h3", "", device.label), card.asked, facts, boxes, actions, card.error);
  update(card, device);
  shown.set(device.device_id, card);
}

function draw() {
  $("devices").replaceChildren(...Array.from(shown.values(), (card) => card.node));
  $("devices-empty").hidden = shown.size > 0;
}

let reading = false;

/** Reads the list. A card already on screen stays, with the admin's ticks. */
async function readWaiting() {
  if (reading) return;
  reading = true;
  const used = token();
  const r = used ? await call("GET", WAITING, undefined, used) : { status: 401 };
  reading = false;
  if (over) return;
  if (r.status === 401 || r.status === 403) return refused(r.status);
  const devices = r.status === 200 && r.data && Array.isArray(r.data.devices) ? r.data.devices : null;
  if (!devices) {
    say("devices-error", "Could not read the waiting devices (" + (r.status || "no answer") + "). Trying again.");
    return;
  }
  say("devices-error", "");
  $("refused").hidden = true;
  $("admin").hidden = false;
  const ids = devices.map((d) => d.device_id);
  let changed = false;
  for (const [id, card] of shown) {
    if (!ids.includes(id) && !card.busy) {
      shown.delete(id);
      changed = true;
    }
  }
  for (const device of devices) {
    const card = shown.get(device.device_id);
    if (card) update(card, device);
    else if (!decided.has(device.device_id)) {
      add(device);
      changed = true;
    }
  }
  // Redrawn only when a card came or went, so focus stays where it is.
  if (changed || shown.size === 0) draw();
}

// Decided here: a list read that was already on its way must not bring the
// card back.
const decided = new Set();

async function decide(device, card, what) {
  const permissions = card.choices.filter((c) => c.box.checked).map((c) => c.permission);
  const name = "\u201c" + device.label + "\u201d";
  card.busy = true;
  card.approve.disabled = card.refuse.disabled = true;
  card.error.textContent = "";
  const pin = what === "approve" && permissions.includes("station_admin") ? card.pin.value.trim() : "";
  card.pin.value = "";
  const r = await call("POST", decideRoute(device.device_id, what), what === "approve" ? { permissions } : undefined, token(),
    pin ? { [PIN_HEADER]: pin } : undefined);
  card.busy = false;
  card.approve.disabled = card.refuse.disabled = false;
  if (over) return;
  const trouble = pinTrouble(r.data);
  if (trouble) {
    card.error.textContent = trouble;
    return;
  }
  if (r.status === 401 || r.status === 403) return refused(r.status);
  if (r.status !== 200 && r.status !== 404) {
    card.error.textContent = "The Station did not take this (" + (r.status || "no answer") + "). Nothing is confirmed; try again.";
    return;
  }
  decided.add(device.device_id);
  shown.delete(device.device_id);
  draw();
  say("devices-result", r.status === 404
    ? name + " is no longer waiting. It was approved, refused or withdrawn elsewhere."
    : what === "refuse"
      ? "Refused " + name + ". Its pairing is removed."
      : "Approved " + name + (permissions.length ? ": " + permissions.map(accessText).join("; ") + "." : " with no access."));
  $("devices-result").focus();
}

document.addEventListener("DOMContentLoaded", () => {
  codes = pairingCodes({ listId: "codes", errorId: "codes-error", token, onRefused: refused, onPaired: readWaiting });
  const pairButton = $("pair-device");
  pairButton.addEventListener("click", async () => {
    pairButton.disabled = true;
    await codes.create();
    pairButton.disabled = false;
  });
  setInterval(() => {
    if (!over) readWaiting();
  }, WAITING_POLL_MS);
  return readWaiting();
});
