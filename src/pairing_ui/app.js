// OceanMail Station pairing screen (SW-01, ADR-013). Served on the TLS LAN
// listener only. A crew device enters the pairing code, makes an Ed25519 key
// with WebCrypto as non-extractable, keeps it in IndexedDB before it pairs
// (so a browser that cannot keep a key never spends the code), pairs, then signs
// a Station challenge to get a short-lived device token
// (docs/DEVICE_PAIRING.md). Signed in, the device can add a mail account
// with that account's own credential (SW-02): the request and its result
// both name this device and the account, and account views stay locked
// until a grant exists. Every value is written with textContent, never as
// HTML. The page names no Station-management route; its one link, to the
// approval page (#784), shows on an administrator's device only.
// Station #769: a new device waits for an administrator's approval. While it
// waits, it shows that, lets the user choose the access to ask for (never
// Station administration, which only an administrator gives), and can
// withdraw the pairing.
"use strict";

const ROUTES = {
  health: "/api/v1/health",
  pair: "/api/v1/devices/pair/browser",
  context: "/api/v1/auth/context",
  accounts: "/api/v1/devices/self/accounts",
  request: "/api/v1/pairing/request",
};
// Station access a device may ask for here, with what each means. The
// administrator decides what it gets.
const REQUESTABLE = [
  ["auth_context_read", "Read this device's own sign-in details"],
  ["station_status_read", "See the Station's status"],
  ["outbound_evidence_read", "See the Station's record of all outgoing mail"],
];
const accountRoute = (account) => ROUTES.accounts + "/" + encodeURIComponent(account);
const challengeRoute = (id) => "/api/v1/devices/" + encodeURIComponent(id) + "/challenge";
const tokenRoute = (id) => "/api/v1/devices/" + encodeURIComponent(id) + "/token";

const TOKEN_KEY = "oceanmail-station-device-token";
const DB_NAME = "oceanmail-station-pairing";
const DB_STORE = "device";
const DB_RECORD = "current";
// A key saved for a pairing that has not finished yet (station #146), one
// entry per code ("pending:" + code), so the same code with the same key can
// finish it, and two tabs pairing with two codes never touch each other's key.
const DB_PENDING = "pending:";
// A pending key is only good while its code is. A code lives 5 minutes by
// default and at most PAIRING_CODE_SECONDS_MAX (src/devices.rs), so the key
// is kept that long (Codex P2 on #785).
const PENDING_MS = 60 * 60 * 1000;
// Must match TOKEN_DOMAIN in src/devices.rs.
const TOKEN_DOMAIN = "oceanmail-station-device-token-v1\0";
// Crockford base32 without I, L, O, U; ten symbols (src/devices.rs).
const CODE_RE = /^[0-9ABCDEFGHJKMNPQRSTVWXYZ]{10}$/;

let stationId = null;
// The paired device's name, shown in every account request and result.
let deviceLabel = "";

// ------------------------------------------------------------------ helpers

function $(id) {
  return document.getElementById(id);
}

function say(id, text) {
  $(id).textContent = text || "";
}

/** Same rule as the Station (valid_account_id): 1 to 128 of A-Z a-z 0-9 . _ + @ - */
function validAccount(value) {
  return /^[A-Za-z0-9._+@-]{1,128}$/.test(value);
}

/** What adding `account` grants, naming this device and the account. */
function requestText(label, account) {
  if (!account) return "Enter a mail account to see what this device will be allowed to do.";
  return "This asks the Station to let the device \u201c" + label + "\u201d use the mail account \u201c" +
    account + "\u201d: read its account details and sent-message evidence, and approve or reject its incoming mail " +
    "before it crosses the radio. The Station checks the password once and does not keep it.";
}

const PERMISSION_TEXT = {
  context_read: "account details",
  sent_evidence_read: "sent-message evidence",
  available_read: "available mail",
  retrieval_plan_read: "mail awaiting approval",
  retrieval_plan_write: "approving or rejecting mail",
  accounting_read: "accounting",
};

function show(id) {
  for (const s of ["unsupported", "pair", "paired"]) $(s).hidden = s !== id;
  if (id !== "paired") $("waiting").hidden = $("admin-link").hidden = true;
}

function hex(bytes) {
  return Array.from(new Uint8Array(bytes), (b) => b.toString(16).padStart(2, "0")).join("");
}

function unhex(text) {
  if (typeof text !== "string" || !/^([0-9a-f]{2})*$/i.test(text)) return null;
  const out = new Uint8Array(text.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(text.substr(i * 2, 2), 16);
  return out;
}

/** Uppercase and drop separators, as the Station does; null if invalid. */
function normalizeCode(value) {
  const code = String(value).replace(/[-\s]/g, "").toUpperCase();
  return CODE_RE.test(code) ? code : null;
}

/** Same format as `oceanmail-device-pairing list`: 16 groups of 4 hex. */
async function fingerprint(rawPublicKey) {
  const digest = hex(await crypto.subtle.digest("SHA-256", rawPublicKey));
  return digest.match(/.{4}/g).join(" ");
}

/** The signed message: domain || station_id || 0 || device_id || 0 || challenge. */
function tokenMessage(station, device, challenge) {
  const head = new TextEncoder().encode(TOKEN_DOMAIN + station + "\0" + device + "\0");
  const out = new Uint8Array(head.length + challenge.length);
  out.set(head, 0);
  out.set(challenge, head.length);
  return out;
}

async function call(method, route, body, token) {
  const headers = { Accept: "application/json" };
  if (body !== undefined) headers["Content-Type"] = "application/json";
  if (token) headers.Authorization = "Bearer " + token;
  try {
    const r = await fetch(route, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      cache: "no-store",
      credentials: "omit",
      redirect: "error",
      referrerPolicy: "no-referrer",
    });
    let data = null;
    try {
      data = await r.json();
    } catch (e) {
      data = null;
    }
    return { status: r.status, data };
  } catch (e) {
    return { status: 0, data: null };
  }
}

// --------------------------------------------------------------- key store

function openDb() {
  return new Promise((resolve, reject) => {
    const req = indexedDB.open(DB_NAME, 1);
    req.onupgradeneeded = () => req.result.createObjectStore(DB_STORE);
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error);
  });
}

async function store(mode, action) {
  const db = await openDb();
  try {
    return await new Promise((resolve, reject) => {
      const tx = db.transaction(DB_STORE, mode);
      const req = action(tx.objectStore(DB_STORE));
      tx.oncomplete = () => resolve(req.result);
      tx.onerror = () => reject(tx.error);
      tx.onabort = () => reject(tx.error);
    });
  } finally {
    db.close();
  }
}

const loadDevice = () => store("readonly", (s) => s.get(DB_RECORD));
const saveDevice = (record) => store("readwrite", (s) => s.put(record, DB_RECORD));
const forgetDevice = () => store("readwrite", (s) => s.delete(DB_RECORD));
// The fresh pending key already saved for this code, or else `candidate`,
// saved now. One read-write transaction, so two tabs pairing with the same
// code at once end up with one key (#518 review).
const claimPending = (candidate) =>
  store("readwrite", (s) => {
    const out = { result: candidate };
    const get = s.get(DB_PENDING + candidate.code);
    get.onsuccess = () => {
      const p = get.result;
      if (p && p.pending === true && p.stationId === candidate.stationId && p.privateKey && freshPending(p)) {
        out.result = p;
      } else {
        s.put(candidate, DB_PENDING + candidate.code);
      }
    };
    return out;
  });
const dropPending = (code) => store("readwrite", (s) => s.delete(DB_PENDING + code));
// Every pending entry (the device record has no `pending` mark).
const allPending = () =>
  store("readonly", (s) => s.getAll()).then((all) => (all || []).filter((v) => v && v.pending === true));
const freshPending = (p) => typeof p.savedAt === "number" && Date.now() - p.savedAt < PENDING_MS;
// The device record replaces this code's pending key in one transaction;
// any other code's pending key stays.
const finishDevice = (record, code) =>
  store("readwrite", (s) => {
    s.put(record, DB_RECORD);
    return s.delete(DB_PENDING + code);
  });

/** Ed25519 key pair; the private key is non-extractable (no export path). */
async function newKeyPair() {
  const pair = await crypto.subtle.generateKey({ name: "Ed25519" }, false, ["sign", "verify"]);
  if (pair.privateKey.extractable) throw new Error("private key is extractable");
  return pair;
}

// ------------------------------------------------------------------- flows

async function signIn(record) {
  say("paired-error", "");
  say("session-state", "Signing in…");
  const ch = await call("POST", challengeRoute(record.deviceId));
  const challenge = ch.status === 200 && ch.data ? unhex(ch.data.challenge) : null;
  if (!challenge || challenge.length !== 32) {
    say("session-state", "Not signed in");
    say(
      "paired-error",
      ch.status === 401
        ? "The Station no longer accepts this device. It may have been revoked: ask the operator."
        : "Could not reach the Station (" + (ch.status || "no answer") + ")."
    );
    return;
  }
  const signature = await crypto.subtle.sign(
    { name: "Ed25519" },
    record.privateKey,
    tokenMessage(record.stationId, record.deviceId, challenge)
  );
  const tok = await call("POST", tokenRoute(record.deviceId), {
    challenge: ch.data.challenge,
    signature: hex(signature),
  });
  if (tok.status !== 200 || !tok.data || typeof tok.data.access_token !== "string") {
    say("session-state", "Not signed in");
    say("paired-error", "The Station refused the signature (" + (tok.status || "no answer") + ").");
    return;
  }
  sessionStorage.setItem(TOKEN_KEY, tok.data.access_token);
  await showSession(tok.data.expires_at_unix);
}

// #718: an answer that arrives after sign-out, Forget or a new sign-in
// belongs to a session that is gone. Each await below checks this and
// drops the answer, so a late reply can't put the old device's accounts
// back on screen.
const stale = (token) => sessionStorage.getItem(TOKEN_KEY) !== token;

async function showSession(expiresAt) {
  const token = sessionStorage.getItem(TOKEN_KEY);
  $("admin-link").hidden = true;
  if (!token) {
    lockAccounts();
    $("waiting").hidden = true;
    say("session-state", "Not signed in");
    $("sign-in").hidden = false;
    $("sign-out").hidden = true;
    return;
  }
  const ctx = await call("GET", ROUTES.context, undefined, token);
  if (stale(token)) return;
  if (ctx.status === 401) {
    // #769: a device waiting for approval is refused everywhere but its own
    // request, so a 401 here may mean "waiting", not "signed out".
    const waiting = await call("GET", ROUTES.request, undefined, token);
    if (stale(token)) return;
    if (waiting.status === 200 && waiting.data && waiting.data.state === "waiting_for_approval") {
      return showWaiting(waiting.data);
    }
    sessionStorage.removeItem(TOKEN_KEY);
    return showSession();
  }
  $("waiting").hidden = true;
  $("sign-in").hidden = true;
  $("sign-out").hidden = false;
  // #129: only a 200 or 403 confirms the session. No answer, a 5xx or any
  // other status confirms nothing: the token is kept, since it may still be
  // valid, and account screens stay locked.
  if (ctx.status !== 200 && ctx.status !== 403) {
    lockAccounts();
    say("session-state", ctx.status === 0
      ? "Station not reachable; session not confirmed."
      : "Station answered " + ctx.status + "; session not confirmed.");
    return;
  }
  let text = "Signed in";
  if (expiresAt) text += " until " + new Date(expiresAt * 1000).toLocaleTimeString();
  // 403: signed in, but the device has no auth_context_read yet.
  text += ".";
  if (ctx.status === 403) text += " No Station permissions yet.";
  // #784: the approval page, for an administrator's device only. Showing
  // the link grants nothing: that page's routes check the permission.
  const permissions = ctx.data && ctx.data.permissions;
  $("admin-link").hidden = !(ctx.status === 200 && Array.isArray(permissions) && permissions.includes("station_admin"));
  say("session-state", text);
  await showAccounts();
}

// ------------------------------------------------- waiting for approval (#769)

function accessText(permission) {
  const known = REQUESTABLE.find((entry) => entry[0] === permission);
  return known ? known[1] : String(permission);
}

/** Signed in, but the device waits for an administrator's approval. */
function showWaiting(data) {
  lockAccounts();
  $("sign-in").hidden = true;
  $("sign-out").hidden = false;
  say("session-state", "Signed in, waiting for approval.");
  $("waiting").hidden = false;
  const asked = Array.isArray(data.requested_permissions) ? data.requested_permissions : [];
  $("waiting-access").replaceChildren(...REQUESTABLE.map(([value, text]) => {
    const label = document.createElement("label");
    const box = document.createElement("input");
    box.type = "checkbox";
    box.value = value;
    box.checked = asked.includes(value);
    const span = document.createElement("span");
    span.textContent = text;
    label.append(box, span);
    return label;
  }));
  say("waiting-state", asked.length
    ? "Asked for: " + asked.map(accessText).join(", ") + ". An administrator decides what this device gets."
    : "No access asked for yet. An administrator decides what this device gets.");
  const until = Number(data.removed_at_unix);
  say("waiting-until", Number.isFinite(until) && until > 0
    ? "If nobody approves it by " + new Date(until * 1000).toLocaleString() + ", the Station removes this pairing."
    : "");
}

async function changeRequest(event) {
  event.preventDefault();
  say("waiting-error", "");
  const token = sessionStorage.getItem(TOKEN_KEY);
  if (!token) return showSession();
  const permissions = Array.from($("waiting-access").children)
    .map((label) => label.children[0])
    .filter((box) => box.checked)
    .map((box) => box.value);
  const r = await call("PUT", ROUTES.request, { permissions }, token);
  if (stale(token)) return;
  if (r.status === 200 && r.data) return showWaiting(r.data);
  if (r.status === 401) return showSession();
  say("waiting-error", "The Station did not take the request (" + (r.status || "no answer") + ").");
}

async function withdraw(remove = forgetDevice) {
  say("waiting-error", "");
  const token = sessionStorage.getItem(TOKEN_KEY);
  if (!token) return showSession();
  const r = await call("DELETE", ROUTES.request, undefined, token);
  if (stale(token)) return;
  if (r.status === 200) {
    await forget(remove);
    say("pair-error", "This device withdrew its pairing and forgot its key.");
    return;
  }
  if (r.status === 401) return showSession();
  say("waiting-error", "Could not withdraw the pairing (" + (r.status || "no answer") + ").");
}

// ---------------------------------------------------------- accounts (SW-02)

// Locked: no account section, no list, nothing account-related on screen.
function lockAccounts() {
  $("accounts").hidden = true;
  $("accounts-list").replaceChildren();
  say("account-error", "");
  say("account-result", "");
}

/** This device's grants, or null when they could not be read. */
async function showAccounts() {
  const token = sessionStorage.getItem(TOKEN_KEY);
  if (!token) return lockAccounts();
  const r = await call("GET", ROUTES.accounts, undefined, token);
  if (stale(token)) return;
  if (r.status === 401) {
    sessionStorage.removeItem(TOKEN_KEY);
    lockAccounts();
    return showSession();
  }
  $("accounts").hidden = false;
  say("account-request", requestText(deviceLabel, $("account").value.trim()));
  const grants = r.status === 200 && r.data && Array.isArray(r.data.account_grants) ? r.data.account_grants : null;
  const list = $("accounts-list");
  if (!grants) {
    list.replaceChildren();
    say("accounts-empty", "Could not read the accounts on this device (" + (r.status || "no answer") + ").");
    $("accounts-empty").hidden = false;
    return;
  }
  // Account views open only for a granted account; with none, they stay locked.
  $("accounts-empty").hidden = grants.length > 0;
  say("accounts-empty", "No mail account on this device yet. Account screens stay locked until you add one.");
  list.replaceChildren(...grants.map((g) => {
    const item = document.createElement("li");
    const what = document.createElement("span");
    what.textContent = "\u201c" + deviceLabel + "\u201d can use \u201c" + g.account_id + "\u201d: " +
      (g.permissions || []).map((p) => PERMISSION_TEXT[p] || p).join(", ") + ".";
    const remove = document.createElement("button");
    remove.type = "button";
    remove.textContent = "Remove " + g.account_id;
    remove.addEventListener("click", () => removeAccount(g.account_id));
    item.append(what, remove);
    return item;
  }));
}

async function addAccount(event) {
  event.preventDefault();
  say("account-error", "");
  say("account-result", "");
  const token = sessionStorage.getItem(TOKEN_KEY);
  const account = $("account").value.trim();
  const password = $("account-password").value;
  // The password is sent once and never kept, not even in the form.
  $("account-password").value = "";
  if (!token) return showSession();
  if (!validAccount(account)) {
    say("account-error", "A mail account is 1 to 128 letters, digits and . _ + @ -");
    return;
  }
  if (!password) {
    say("account-error", "Enter the mail password for " + account + ".");
    return;
  }
  const button = $("account-submit");
  button.disabled = true;
  try {
    const r = await call("POST", ROUTES.accounts, { account, password }, token);
    if (r.status === 201) {
      $("account-form").reset();
      say("account-result", "Added: the device \u201c" + deviceLabel + "\u201d can now read \u201c" + account + "\u201d.");
      await showAccounts();
      return;
    }
    if (r.status === 401) {
      sessionStorage.removeItem(TOKEN_KEY);
      lockAccounts();
      return showSession();
    }
    const code = r.data && r.data.error;
    say("account-error",
      r.status === 403 ? "The Station did not accept that account and password."
      : r.status === 429 ? "Too many wrong passwords from this device. Wait 10 minutes and try again."
      : r.status === 409 ? "That account has left this Station."
      : code === "account_verification_not_configured" ? "This Station can't check mail passwords yet. Ask the operator."
      : r.status === 503 ? "The Station can't check passwords right now. Try again in a few minutes."
      : r.status === 400 ? "The Station did not accept that account name."
      : "Could not add the account (" + (r.status || "no answer") + ").");
  } finally {
    button.disabled = false;
  }
}

async function removeAccount(account) {
  say("account-error", "");
  say("account-result", "");
  const token = sessionStorage.getItem(TOKEN_KEY);
  if (!token) return showSession();
  const r = await call("DELETE", accountRoute(account), undefined, token);
  if (r.status === 200 && r.data && r.data.removed === false) {
    // Already gone (removed in another tab, for example): nothing changed.
    say("account-result", "Nothing to remove: the device \u201c" + deviceLabel + "\u201d had no grant for \u201c" + account + "\u201d.");
  } else if (r.status === 200) {
    say("account-result", "Removed: the device \u201c" + deviceLabel + "\u201d no longer reads \u201c" + account + "\u201d.");
  } else if (r.status === 503) {
    say("account-error", "The Station could not remove " + account + " right now. Try again in a few minutes.");
  } else {
    say("account-error", "Could not remove " + account + " (" + (r.status || "no answer") + ").");
  }
  await showAccounts();
}

// Forget: drop the session and the key, and lock the account section, which
// the pair screen does not hide on its own (#438 review N1).
async function forget(remove = forgetDevice) {
  sessionStorage.removeItem(TOKEN_KEY);
  lockAccounts();
  await remove();
  say("pair-error", "This browser forgot its key. Ask the operator to revoke the device on the Station.");
  show("pair");
}

function showPaired(record, print) {
  deviceLabel = record.label;
  say("paired-label", record.label);
  say("paired-device", record.deviceId);
  say("paired-fingerprint", print);
  show("paired");
}

async function pair(event) {
  event.preventDefault();
  say("pair-error", "");
  const code = normalizeCode($("code").value);
  const label = $("label").value.trim();
  if (!code) {
    say("pair-error", "The code is ten letters and digits, like ABCDE-12345.");
    return;
  }
  if (!label || label.length > 64 || /[\u0000-\u001f\u007f]/.test(label)) {
    say("pair-error", "Give this device a name of up to 64 characters.");
    return;
  }
  const button = $("pair-submit");
  button.disabled = true;
  try {
    // Station #146: the key is saved before the code is sent. A browser
    // that cannot keep it stops here, and the code is still good. A key
    // already saved for this same code is used again, so a pairing whose
    // answer was lost, or whose device id could not be saved, finishes
    // with the same key: the Station answers the same code and key with
    // the device it already made.
    let keys = null;
    try {
      const fresh = await newKeyPair();
      keys = await claimPending({
        pending: true,
        stationId,
        code,
        label,
        privateKey: fresh.privateKey,
        publicKey: fresh.publicKey,
        savedAt: Date.now(),
      });
    } catch (e) {
      say(
        "pair-error",
        "This browser could not make or save a device key, so the code was not used. " +
          "Leave private browsing or free some storage, then try again with the same code."
      );
      return;
    }
    const raw = await crypto.subtle.exportKey("raw", keys.publicKey);
    const r = await call("POST", ROUTES.pair, { code, public_key: hex(raw), label });
    if (r.status !== 201 || !r.data || typeof r.data.device_id !== "string") {
      if (r.status === 403) {
        // Refused: this key will never finish a pairing with this code. On
        // any other answer the pairing may have happened, so the key stays.
        await dropPending(code).catch(() => {});
      }
      say(
        "pair-error",
        r.status === 403
          ? "The Station did not accept that code. It may be wrong, used or expired: ask the operator for a new one."
          : r.status === 429
            ? "Too many attempts. Wait a few minutes and try again."
            : "Pairing failed (" + (r.status || "no answer") + ")."
      );
      return;
    }
    if (r.data.station_id !== stationId) {
      say("pair-error", "The Station answered with a different Station id. Not saved.");
      return;
    }
    const record = {
      stationId,
      deviceId: r.data.device_id,
      // A resumed pairing keeps the name the Station already has.
      label: typeof r.data.label === "string" ? r.data.label : label,
      privateKey: keys.privateKey,
      publicKey: keys.publicKey,
      pairedAt: Date.now(),
    };
    try {
      await finishDevice(record, code);
    } catch (e) {
      say(
        "pair-error",
        "Paired, but this browser could not save the device. Press Pair again with the same code to finish."
      );
      return;
    }
    $("pair-form").reset();
    showPaired(record, await fingerprint(raw));
    await signIn(record);
  } catch (e) {
    say("pair-error", "Could not pair this browser (" + (e && e.name ? e.name : "error") + ").");
  } finally {
    button.disabled = false;
  }
}

async function start() {
  if (!window.isSecureContext || !window.crypto || !crypto.subtle || !window.indexedDB) {
    say("unsupported-reason", "Open this page over the Station's HTTPS address in a current browser.");
    show("unsupported");
    return;
  }
  const health = await call("GET", ROUTES.health);
  if (health.status !== 200 || !health.data || typeof health.data.station_id !== "string") {
    say("unsupported-reason", "The Station did not answer. Check the Wi-Fi connection and reload.");
    show("unsupported");
    return;
  }
  stationId = health.data.station_id;
  say("station-id", stationId);

  let record = null;
  try {
    record = await loadDevice();
  } catch (e) {
    record = null;
  }
  if (record && record.stationId === stationId && record.privateKey) {
    const raw = await crypto.subtle.exportKey("raw", record.publicKey);
    showPaired(record, await fingerprint(raw));
    await showSession();
    return;
  }
  if (record) {
    // A key for another Station is never sent here.
    say("pair-error", "This browser is paired with another Station. Pairing here replaces it.");
  }
  // A pending key past its code's lifetime can never finish: drop it.
  let pending = null;
  try {
    for (const p of await allPending()) {
      if (!freshPending(p)) await dropPending(p.code);
      else if (p.stationId === stationId) pending = p;
    }
  } catch (e) {
    pending = pending || null;
  }
  if (pending) {
    $("label").value = pending.label || "";
    say("pair-error", "Pairing did not finish on this browser. Enter the same code again to finish it.");
  }
  try {
    await crypto.subtle.generateKey({ name: "Ed25519" }, false, ["sign", "verify"]);
  } catch (e) {
    say(
      "unsupported-reason",
      "This browser can't make a protected Ed25519 device key. Update it, or use another browser."
    );
    show("unsupported");
    return;
  }
  show("pair");
}

document.addEventListener("DOMContentLoaded", () => {
  $("pair-form").addEventListener("submit", pair);
  $("account-form").addEventListener("submit", addAccount);
  $("account").addEventListener("input", () => say("account-request", requestText(deviceLabel, $("account").value.trim())));
  $("sign-in").addEventListener("click", async () => {
    const record = await loadDevice();
    if (record) await signIn(record);
  });
  $("sign-out").addEventListener("click", () => {
    sessionStorage.removeItem(TOKEN_KEY);
    showSession();
  });
  $("forget").addEventListener("click", () => forget());
  $("waiting-form").addEventListener("submit", changeRequest);
  $("waiting-check").addEventListener("click", () => showSession());
  $("waiting-withdraw").addEventListener("click", () => withdraw());
  start();
});
