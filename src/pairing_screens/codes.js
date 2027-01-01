// OceanMail Station: pairing codes on a screen (station #784, ADR-013 owner
// amendments 2026-12-22/23). Shared by the Station display (display.js,
// loopback, no sign-in) and the administrator's page (admin.js, TLS LAN
// listener, device token). Each press makes one code. Its card shows the
// code large with the time left, then the name of the device that used it,
// or that it expired or was cancelled. Every value is written with
// textContent, never as HTML: a device chooses its own name.
"use strict";

const PAIRINGS = "/api/v1/devices/pairings";
const pairingRoute = (id) => PAIRINGS + "/" + encodeURIComponent(id);
const POLL_MS = 3000;
const TICK_MS = 1000;
// A Station that takes the connection and then says nothing is no answer.
const ANSWER_MS = 15000;

function $(id) {
  return document.getElementById(id);
}

function say(id, text) {
  $(id).textContent = text || "";
}

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function button(text, onClick) {
  const node = el("button", "", text);
  node.type = "button";
  node.addEventListener("click", onClick);
  return node;
}

// Station clock minus this browser's clock, from the last answer's Date
// header, so a tablet with a wrong clock still shows the right time left.
let clockOffsetMs = 0;
const stationNow = () => Math.floor((Date.now() + clockOffsetMs) / 1000);

/**
 * One request. `token` is sent only when there is one, `extra` are further
 * headers. Status 0: no answer, or not all of it within ANSWER_MS.
 */
async function call(method, route, body, token, extra) {
  const headers = { Accept: "application/json", ...extra };
  if (body !== undefined) headers["Content-Type"] = "application/json";
  if (token) headers.Authorization = "Bearer " + token;
  const stop = new AbortController();
  const timer = setTimeout(() => stop.abort(), ANSWER_MS);
  try {
    const r = await fetch(route, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      cache: "no-store",
      credentials: "omit",
      redirect: "error",
      referrerPolicy: "no-referrer",
      signal: stop.signal,
    });
    const date = Date.parse((r.headers && r.headers.get("Date")) || "");
    if (Number.isFinite(date)) clockOffsetMs = date - Date.now();
    let data = null;
    try {
      data = await r.json();
    } catch (e) {
      if (stop.signal.aborted) throw e;
      data = null;
    }
    return { status: r.status, data };
  } catch (e) {
    return { status: 0, data: null };
  } finally {
    clearTimeout(timer);
  }
}

function timeLeft(seconds) {
  const s = Math.max(0, seconds);
  return Math.floor(s / 60) + ":" + String(s % 60).padStart(2, "0");
}

/** 64 hex as 16 groups of four, the way the Station prints fingerprints. */
function grouped(hex) {
  return String(hex).match(/.{1,4}/g).join(" ");
}

/**
 * Pairing codes in the list `listId`, with messages in `errorId`. `token`
 * returns the bearer token, or null on the Station's own display.
 * `onRefused(status)` runs when the Station refuses the caller (401, 403).
 */
function pairingCodes({ listId, errorId, token, onRefused = () => {}, onPaired = () => {} }) {
  const cards = new Set();

  function refused(status) {
    if (status !== 401 && status !== 403) return false;
    onRefused(status);
    return true;
  }

  function finish(card, text) {
    if (card.done) return;
    card.done = true;
    // The code goes away as soon as it is of no more use.
    card.code.textContent = "";
    card.code.hidden = true;
    card.ca.hidden = true;
    card.left.textContent = "";
    card.state.textContent = text;
    card.cancel.hidden = true;
    card.close.hidden = false;
  }

  function drop(card) {
    card.done = true;
    cards.delete(card);
    $(listId).replaceChildren(...Array.from(cards, (c) => c.node));
  }

  function showLeft(card) {
    const left = card.expiresAt - stationNow();
    card.left.textContent = left > 0 ? "Time left: " + timeLeft(left) : "";
    // The device may have used the code in its last second, so the Station
    // is asked before the card says that it expired.
    if (left <= 0) card.code.hidden = true;
    return left;
  }

  async function poll(card) {
    if (card.done || card.polling) return;
    card.polling = true;
    const r = await call("GET", pairingRoute(card.id), undefined, token());
    card.polling = false;
    if (card.done || refused(r.status)) return;
    const state = r.status === 200 && r.data ? r.data.state : null;
    if (state === "paired") {
      finish(card, "\u201c" + r.data.device_label + "\u201d paired. It can do nothing until an administrator approves it.");
      onPaired();
    } else if (state === "expired" || r.status === 404) {
      finish(card, "This code expired. No device used it.");
    } else if (state === "cancelled") {
      finish(card, "This code was cancelled.");
    } else if (state === "waiting_for_device") {
      card.state.textContent = "Waiting for a device to use this code.";
    } else {
      card.state.textContent = "The Station is not answering. Trying again.";
    }
  }

  async function cancel(card) {
    card.cancel.disabled = true;
    const r = await call("DELETE", pairingRoute(card.id), undefined, token());
    card.cancel.disabled = false;
    if (card.done || refused(r.status)) return;
    if (r.status === 200) finish(card, "This code was cancelled.");
    // 404: used, expired or cancelled in the meantime. The poll says which.
    else if (r.status === 404) await poll(card);
    else card.state.textContent = "Could not cancel this code (" + (r.status || "no answer") + "). It still works.";
  }

  function add(data) {
    const card = { id: data.pairing_id, expiresAt: Number(data.expires_at_unix), done: false, polling: false };
    card.node = el("li", "code-card");
    card.code = el("p", "code mono", data.code);
    card.left = el("p", "left");
    card.ca = el("p", "hint");
    if (typeof data.ca_sha256 === "string") {
      card.ca.append(el("span", "", "Certificate fingerprint: "), el("span", "mono", grouped(data.ca_sha256)));
    }
    card.state = el("p", "state", "Waiting for a device to use this code.");
    card.state.setAttribute("role", "status");
    card.cancel = button("Cancel this code", () => cancel(card));
    card.close = button("Close", () => drop(card));
    card.close.hidden = true;
    const actions = el("div", "actions");
    actions.append(card.cancel, card.close);
    card.node.append(card.code, card.left, card.ca, card.state, actions);
    cards.add(card);
    $(listId).append(card.node);
    showLeft(card);
    return card;
  }

  async function create() {
    say(errorId, "");
    const mine = round;
    const r = await call("POST", PAIRINGS, {}, token());
    if (mine !== round) return;
    if (refused(r.status)) return;
    if (r.status === 201 && r.data && r.data.code && r.data.pairing_id) {
      add(r.data);
      return;
    }
    say(errorId, r.status === 429
      ? "Too many codes are waiting. Use or cancel one of them first."
      : "The Station did not make a code (" + (r.status || "no answer") + "). Try again.");
  }

  // Counts the clears, so that a code still being made then is not shown.
  let round = 0;

  function clear() {
    round++;
    for (const card of cards) card.done = true;
    cards.clear();
    $(listId).replaceChildren();
  }

  const each = (act) => Promise.all(Array.from(cards, (card) => (card.done ? undefined : act(card))));
  setInterval(() => each(showLeft), TICK_MS);
  setInterval(() => each(poll), POLL_MS);
  return { create, clear, poll: () => each(poll) };
}
