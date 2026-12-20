# Approve-before-transit API (recipient side)

Status: laboratory API (#170, the API half of #118). Routes are served on the
loopback listener and, for paired devices, on the ADR-013 TLS LAN listener
([DEVICE_PAIRING.md](DEVICE_PAIRING.md)). Source:
`src/delivery_approval/api.rs`. The engine, store and evidence trail are in
`src/delivery_approval.rs` and `src/delivery_approval/store.rs` (#169); this
API adds no state of its own.

A sending Station delivers a small notice first; content moves over OCP only
after the recipient's Station approves it (ADR-016 sections 4-5). This API
lets the account holder's own device list the account's items, approve or
reject them, read an item's evidence trail, and read and set the account's
four auto-approve rules.

## Authorization

Every route authenticates, then requires an **account grant** for
`{account_id}` before any lookup or body parsing:

| Route | Account permission |
| --- | --- |
| `GET  /api/v1/accounts/{account_id}/approvals?state=` | `retrieval_plan_read` |
| `GET  /api/v1/accounts/{account_id}/approvals/{fingerprint}/evidence` | `retrieval_plan_read` |
| `GET  /api/v1/accounts/{account_id}/approval-rules` | `retrieval_plan_read` |
| `POST /api/v1/accounts/{account_id}/approvals/{fingerprint}/approve` | `retrieval_plan_write` |
| `POST /api/v1/accounts/{account_id}/approvals/{fingerprint}/reject` | `retrieval_plan_write` |
| `PUT  /api/v1/accounts/{account_id}/approval-rules` | `retrieval_plan_write` |

A device holds an account grant only after it presented that account's own
mail credential (ADR-013 section 4, `src/account_grants.rs`). Station
permissions (`station_status_read`, `outbound_evidence_read`,
`station_admin`) and roles (`owner_captain`, `admin`) confer nothing here:
without the grant the answer is `403`, whatever else the caller holds.

These routes reuse the existing `retrieval_plan_read` / `retrieval_plan_write`
account permissions rather than adding approval-specific ones: deciding which
waiting items may cross the radio is the account's retrieval plan, and a
second pair of permissions would only have to be granted alongside the first.
`POST /api/v1/devices/self/accounts` grants both by default, with
`context_read` and `sent_evidence_read` (`DEFAULT_ACCOUNT_PERMISSIONS` in
`src/account_grants.rs`, #316). A device that names its own `permissions`
gets only those. Grants stored before #316 keep what they were given: such a
device removes and adds the account again to use these routes.

Responses carry `Cache-Control: no-store` and `Vary: Authorization`.

## Errors

| Status | Body | When |
| --- | --- | --- |
| `401` | `{"error":"unauthorized"}` | No, malformed, unknown or expired bearer token. |
| `403` | `{"error":"forbidden"}` | No grant for `{account_id}` with the route's permission. |
| `400` | `{"error":"bad_request","message":"invalid account_id"}` | The account id is not a valid account id (checked after the grant). |
| `400` | `{"error":"bad_request","message":"invalid fingerprint"}` | `{fingerprint}` is not 32 hex digits. Either case is accepted. |
| `400` | `{"error":"bad_request","message":"invalid state"}` | Unknown `state` filter. |
| `400` | `{"error":"bad_request","message":"invalid rules"}` | `PUT approval-rules` body is not exactly the four booleans. |
| `404` | `{"error":"not_found"}` | No item with this fingerprint **for this account**. Another account's item gives the same answer, so a response never shows that an item exists. |
| `409` | `{"error":"illegal_transition","state":"declined","requested":"approved"}` | The item cannot move to the requested state from `state`. Nothing is written. |
| `503` | `{"error":"service_unavailable"}` | The store cannot be read or a stored row is corrupt. The state is unknown, so it is never reported as absent or decided. No SQLite or path detail. |

## Item JSON

```json
{
  "fingerprint": "11111111111111111111111111111111",
  "notice": {
    "sender": "joe@example.test",
    "message_bytes": 4200,
    "attachment_bytes": [1200]
  },
  "state": "approved",
  "by": {"by": "user"},
  "waiting": "queued"
}
```

`notice` is what the sender's notice declared. The state fields are the
engine's `ItemState`, flattened:

| `state` | Other fields |
| --- | --- |
| `notice_received` | none. This is a **pending** item. |
| `approved` | `by`, `waiting` (`user_quota`, `station_quota`, `no_link`, `queued`) |
| `download_in_progress` | `by`, `bytes_received`, `total_bytes` |
| `downloaded` | `by`, `total_bytes` |
| `declined` | none |

`download_in_progress` and `downloaded` are written by the Station's OCP
link after each session (`oceanmail-ocp station --approval-db`, #358):
bytes held so far, then `downloaded` once the Station gave custody for the
item, only when the notice's declared size is the verified size. If the
store cannot be written then, the completion is replayed later from the
Station's custody log. `downloaded` is custody on this Station, not
delivery to the mailbox.

`by` is `{"by":"user"}` or `{"by":"rule","rule":"<rule name>"}` with one of
`sender_in_address_book`, `sender_in_auto_approve_group`,
`message_under_size_limit`, `attachments_under_size_limit`.

An approval made through this API is recorded with `waiting: "queued"`. The
API does not know quota or link state; the scheduler records the real reason
through the store's recorders.

## Routes

### `GET /api/v1/accounts/{account_id}/approvals?state=pending`

Lists the account's items in one state, ordered by fingerprint. `state` is
`pending` (the default; same as `notice_received`), `approved`,
`download_in_progress`, `downloaded`, `declined`, or `all`.

```json
{"account_id": "alice", "state": "pending", "items": [ <item>, ... ]}
```

There is no paging yet: the whole list for the account is returned. That is
fine at lab scale; paging is a later change.

### `POST /api/v1/accounts/{account_id}/approvals/{fingerprint}/approve`

No body. Approves a **pending** item (`notice_received`) as the user. Any
other state is `409`, including an item already approved: approving twice
does not add a second approval or reset why the item waits. Approvals are
serialized within the Station process, together with rule changes (below),
so of two concurrent approvals of the same item exactly one succeeds and the
other is `409`. An item a rule has already approved is also `409`.

### `POST /api/v1/accounts/{account_id}/approvals/{fingerprint}/reject`

No body. Declines the item. Allowed from `notice_received`, and from
`approved` while no bytes have moved (withdrawing an approval). Once a
transfer has started, or after `declined` or `downloaded`, it is `409`. The
content is then not transferred to this Station; the Server copy is
unaffected (ADR-016 section 4).

Both decision routes answer with the item after the change:

```json
{"account_id": "alice", "item": <item>}
```

### `GET /api/v1/accounts/{account_id}/approvals/{fingerprint}/evidence`

The item and its evidence trail, oldest first: one entry per state the item
entered, written by the recorder that caused it, never inferred.

```json
{
  "account_id": "alice",
  "item": <item>,
  "evidence": [
    {"from_state": null, "to_state": "notice_received", "approved_by": null,
     "rule": null, "actor": null, "at_unix": 1765400000},
    {"from_state": "notice_received", "to_state": "approved", "approved_by": "user",
     "rule": null, "actor": "device_key_token:device:dev-1@dev-1", "at_unix": 1765400100}
  ]
}
```

`actor` is the caller (`RequestContext::actor`) for an approval, a rejection
or a rule change through this API, and `null` for entries the Station made
itself (notice arrival, transit progress).

### `GET /api/v1/accounts/{account_id}/approval-rules`

```json
{
  "account_id": "alice",
  "rules": {
    "sender_in_address_book": false,
    "sender_in_auto_approve_group": false,
    "message_under_size_limit": false,
    "attachments_under_size_limit": false
  },
  "size_limits": {"message_bytes": null, "attachment_bytes": null}
}
```

All rules are off until the user sets them. `size_limits` are the
network-wide hard-set limits; `null` means not set yet, and then the
matching size rule never approves anything (fail closed). The daemon
currently starts with both unset.

### `PUT /api/v1/accounts/{account_id}/approval-rules`

Body: all four booleans, nothing else.

```json
{
  "sender_in_address_book": true,
  "sender_in_auto_approve_group": false,
  "message_under_size_limit": false,
  "attachments_under_size_limit": false
}
```

A missing, misspelled or extra field is `400`, so a typo is never read as
"off". The rules replace the account's rules, then every item of the account
still in `notice_received` is re-evaluated, in the same transaction. Rules
only approve: turning a rule off does not withdraw approvals already made.
The re-evaluation takes the same process-wide lock as a user approval, so a
rule cannot approve an item between a user's pending check and the user's
approval.

```json
{"account_id": "alice", "rules": { ... }, "newly_approved": [ <item>, ... ]}
```

Each newly approved item's trail records the rule and the caller as `actor`.

Stored rules that no longer decode make `GET` answer `503`, but a valid `PUT`
still replaces them (station #578). The store records the change with the
old value as
`{"unreadable": "<decode error>", "bytes": N, "sha256": "<hex>"}`. That
describes the stored text without copying it.

**Known gap:** a rule change that approves nothing leaves no evidence entry,
because the store's trail is per item. Recording rule changes themselves
needs a store change (#169's files; #317).

## Out of scope

The engine and store, address-book sync, new account permissions, UI, and any
Captain or Admin override. Band 2 sealing, Server, Desktop and radio hardware
are untouched.

## Evidence

STATIC / UNIT: router tests in `src/delivery_approval/api.rs` serve the real
router on a loopback port and cover every route, every refused credential
(none, unknown, Captain with every Station permission, `station_status_read`
only, read-only grant for writes, another account's grant), the cross-account
`not_found`, `400`/`404`/`409` with nothing written, and the rule
re-evaluation response. No INTEGRATION or LIVE / PRODUCT evidence.
