# OceanMail Station boat packages

Per ADR-010 and the onboard-hardware recommendation, the mounted Station runs
Debian packages under systemd; containers are for the lab only.

| Package | Arch | Contents |
| --- | --- | --- |
| `oceanmail-station` | amd64/arm64 | Station service, evidence tools, `oceanmail-station.service`, `oceanmail` user |
| `oceanmail-station-radio` | all | `oceanmail-rigctld`, `oceanmail-mercury` units, `/etc/oceanmail/mercury.ini`, `oceanmail-radio` user |
| `oceanmail-station-mail` | all | `oceanmail-station-setup`, `oceanmail-peer`, `oceanmail-station-doctor`, `oceanmail-ocp.service` (OCP mail link) |
| `mercury` | amd64/arm64 | Unmodified Rhizomatica Mercury v1.9.27 CLI daemon via upstream `make install` (`BUILD_MERCURY=1`). Upstream v1.9.27 publishes no Linux `.deb`, and its `debian/` also builds the Go GUI |

Build on Debian 13 with Rust 1.98.1: `BUILD_MERCURY=1 packaging/build-debs.sh OUT_DIR`.
CI (`station-debs.yml`) builds on native amd64 and arm64 runners and runs
`packaging/ci-install-smoke.sh` in a fresh Debian 13 container.

## Installing a Station: the offline installer

CI builds one self-extracting installer per architecture,
`oceanmail-station-installer-VERSION-ARCH.run` (artifact
`oceanmail-station-installer-amd64` / `-arm64` of the Station packages
workflow). It carries the Station packages and every package they need that
a standard Debian 13 install lacks, as a local apt repository, so it installs
with no network:

```sh
sudo sh oceanmail-station-installer-VERSION-ARCH.run          # asks the questions
sudo sh oceanmail-station-installer-VERSION-ARCH.run --yes \
    --grid-name CALLSIGN --mail-domain DOMAIN --peer NAME=DOMAIN --gateway NAME=DOMAIN
```

It checks it is on Debian 13 of the right architecture with systemd, verifies
its own checksum, installs from the bundle only (never from other sources),
runs `oceanmail-station-setup` and
`oceanmail-peer`, and finishes with `oceanmail-station-doctor`. Running it
again upgrades the packages and keeps the setup. The radio is set up after
with `oceanmail-radio-setup`. Build it with
`packaging/build-installer.sh DEBS_DIR OUT_DIR` in a Debian 13 container of
the target architecture; `packaging/ci-installer-test.sh` installs it in a
minimal Debian 13 under systemd with `--network none`.

## Service layout

```text
radio CAT serial <- oceanmail-rigctld (sole serial owner, 127.0.0.1:4532)
                        ^ Hamlib NET (model 2) PTT
radio audio <-> oceanmail-mercury (TNC 127.0.0.1:8300; other hosts refused)
                        ^ VARA-compatible TNC
               oceanmail-ocp.service (OCP link; never keys the radio)  <- OCP spool <- Postfix ocp pipe
Postfix <- oceanmail-station (queue observer, loopback API)
```

`oceanmail-station` is enabled on install. The radio units do nothing until
the owner fills in `/etc/default/oceanmail-rigctld` (and audio devices in
`/etc/default/oceanmail-mercury`) and creates `/etc/oceanmail/radio.configured`,
or lets `oceanmail-radio-setup` do it:

```sh
oceanmail-radio-setup --list-rigs icom            # Hamlib model numbers
oceanmail-radio-setup --list-audio                # Mercury's sound devices
oceanmail-radio-setup --rig-model 30002 --cat-device /dev/serial/by-id/... \
    --cat-speed 4800 --audio-in plughw:1,0 --audio-out plughw:1,0 --profile r1
oceanmail-radio-setup --test                      # reads frequency and mode only
oceanmail-radio-setup --enable                    # radio services on (--disable: off)
```

It checks the model exists in Hamlib, refuses model 2 (NET rigctl, which is
how Mercury reaches rigctld), and refuses a CAT device that is not a serial
device. `--test` reads the rig's frequency and mode, through rigctld when it
is running; nothing in the tool keys the transmitter, retunes, or powers the
radio on or off. `--profile` records the ADR-012 radio profile in
`/etc/oceanmail/radio.conf`; nothing reads it yet.
Mercury listens on every interface upstream; its unit restricts it to
localhost with `IPAddressAllow=localhost`, so devices on the boat Wi-Fi cannot
reach the TNC.

## Setting up the mail path

Each administrator tool has a manual page: `man 8 oceanmail-station-setup`,
`oceanmail-peer`, `oceanmail-station-doctor` and `oceanmail-radio-setup`.

```sh
oceanmail-station-setup --grid-name WKRP --mail-domain <this Station's mail domain>
oceanmail-peer add dnkp --mail-domain <peer's mail domain>     # one per peer
oceanmail-peer add gw1 --mail-domain <gateway domain> --default-route
```

`oceanmail-station-setup` records the Grid name (the call sign, stored
lowercase per ADR-011; OCP's call sign), sets Postfix to deliver
the Station's own domain locally, listen on 127.0.0.1 only and route other
domains through `transport_maps`. The Grid name is fixed after setup; a
second run with another name is refused without `--force`.
A name must be a call sign (`WDC1234`, `WKRP`) or an interim name as below;
setup refuses any other, such as `boat1`, because the Server refuses it when
the Station registers. `--check-name NAME` checks one and changes nothing.
Vessels with no call sign use `--boat-name "Sea Witch"`, which draws the ADR-011 interim name (`seawitch-` plus 4 voice-friendly characters); `--suggest-name` prints one without changing anything.

`oceanmail-peer add` creates the peer's OCP queue
(`/var/spool/oceanmail/ocp/out/PEER`) and its Postfix transport entry
(`DOMAIN ocp:PEER`). Postfix's `ocp` pipe runs `oceanmail-ocp enqueue`, which
queues each message as one OCP mail item. ADR-011 leaves the internal form of
Grid addresses open, so neither tool invents a domain: the operator gives it.

`OCP_ENQUEUE_MAX_ITEM_BYTES` in `/etc/default/oceanmail-ocp` caps the size of
an item `enqueue` queues, in bytes as queued (the unit of `--max-item-bytes`;
set it no larger than the smallest your peers use). This is the radio maximum,
256 KiB when unset (station #640). A larger message is Internet-only: it exits
69 with status 5.3.4, so Postfix bounces it to its sender at once instead of
the peer refusing it over the air on every call, and the reason is kept in
`SPOOL/state/item-size.jsonl`. An item over `OCP_ENQUEUE_WARN_ITEM_BYTES`
(64 KiB when unset) is queued with a warning in the same file. A bad value,
including a trailing `# comment` on the same line, or an unreadable file exits
75, so Postfix defers the mail until the setting is fixed. `0` turns a limit
off. See `docs/OCP_RUST.md`.

`oceanmail-ocp.service` is the Station's one Mercury TNC client. It answers
calls from known peers (those with a queue directory) and calls a peer when
mail is queued for it (`--poll-s`, default 30 s) or a pull is due
(`--pull-s`, default 3600 s). Every call is an OCP 0.2 two-way session: queued
mail goes out and everything the peer has queued for this Station is pulled
in the same call. Received items are handed to Postfix with `sendmail`
(logged as `handed_to_postfix`, not delivery). Mercury serves one TNC
client, and this is it. Nothing starts
before `/etc/oceanmail/radio.configured` exists. Settings:
`/etc/default/oceanmail-ocp`.

The link uses the Station database, `/var/lib/oceanmail-station/station.db`
(the `oceanmail-station` service's `OCEANMAIL_STATE_DB`), by default
(station #774): the unit passes `$OCP_STATE_DB_OPTS`, which is
`--state-db /var/lib/oceanmail-station/station.db`, before `$OCP_OPTS`.
Route admission, the lease per call and airtime ledger, and the guard that
keeps new mail out of an account that has left this Station all need it.
Both services run as `oceanmail`, and the link's unit names the same
`StateDirectory=oceanmail-station` (0750, `oceanmail:oceanmail`), so the
directory exists whichever starts first and no one else gets access. A
`--state-db` an administrator put in `OCP_OPTS` comes later on the command
line and wins, so an upgrade keeps it; `OCP_STATE_DB_OPTS=` (empty) in
`/etc/default/oceanmail-ocp` turns it off.

`oceanmail-station-doctor` (run as root) checks the whole mail path in one
screen: setup, peers, services, the OCP link, Postfix routing and queue,
mail waiting in OCP, the last call, received items set aside and the
Station API. Each line is OK, WARN or FAIL; it exits 1 on any FAIL.
It only reads.

`oceanmail-ocp` runs as the `oceanmail` user with the usual systemd
sandboxing.
Removing a package keeps its configuration and the administrator's choice of
enabled services; reinstalling restores both.

CI (`station-debs.yml`, job `packaged-mail`) boots two Debian 13 containers
with systemd, installs these packages with apt, sets them up with only these
tools, and sends mail both ways through Postfix, OCP (`oceanmail-ocp`) and the
pinned Mercury over a PulseAudio loop (the radio units are masked there); the
reply is pulled inside the caller's session.
INTEGRATION evidence, not RF.

## SMTP AUTH submission (`--submission`)

`oceanmail-station-setup --submission` (station #200, ADR-013 section 5)
makes SMTP AUTH required for every SMTP client, on the submission port
(127.0.0.1:587) and port 25 alike:

- Dovecot checks the login (`smtpd_sasl_type=dovecot`, socket
  `/var/spool/postfix/private/auth`, written to
  `/etc/dovecot/conf.d/90-oceanmail-submission.conf`). The accounts are
  Dovecot's passdb: the system accounts through PAM by default. It needs
  `dovecot-core`, which `oceanmail-station-mail` recommends; setup stops if it
  is missing.
- `smtpd_client_restrictions` and `smtpd_relay_restrictions` are
  `permit_sasl_authenticated, reject`: no `permit_mynetworks`.
- A login sends only as itself (`login@DOMAIN` or `login+tag@DOMAIN`):
  `reject_sender_login_mismatch` with `/etc/postfix/oceanmail-sender-logins`.
  The one exception is an address an admin granted that login on this
  Station, such as the vessel or a role address (station #770,
  `PUT /api/v1/accounts/{account_id}/senders`). The Station's policy service
  runs first in `smtpd_sender_restrictions` (`policy_context=oceanmail-sender`)
  and answers `OK` for such a sender. Anything else falls through to the
  login check, also while the Station service is down.
- The Station's policy service records the login of each message at end of
  data (`OCEANMAIL_SUBMISSION_POLICY_SOCKET`), and the per-account Sent routes
  read that binding. If the Station service is down, mail still flows
  (`default_action=DUNNO`) but is not bound to an account.
- Programs that use `sendmail(1)` are not SMTP clients and are not affected;
  their mail is not listed as any account's Sent mail.

The choice is kept in `/etc/oceanmail/station.conf` (`submission=yes`), so a
later run of setup keeps it. `oceanmail-station-setup --no-submission`
(station #607) turns it off again. It removes `submission=yes`, puts the
SASL settings and the client, relay, sender and end-of-data restrictions back
to Postfix's defaults (`postconf -X`; loopback clients send on port 25
without AUTH), removes the `127.0.0.1:submission` service, the Dovecot
snippet, the sender-login map and `OCEANMAIL_SUBMISSION_POLICY_SOCKET`. A
later run with neither flag keeps that choice too.

If Dovecot does not start, every SMTP login fails. That fails closed, but
quietly. Setup prints a warning, and `oceanmail-station-doctor` reports a
FAIL when `submission=yes` and Dovecot is not active or
`/var/spool/postfix/private/auth` is not a socket, with the fix (or the
`--no-submission` command) as its hint. CI (`packaged-mail`) installs `dovecot-core` on
Station A, runs `--submission`, and checks with curl's SMTP client that mail
without AUTH, with a wrong password, or from another login's address is
refused on 587 and 25, and that an accepted message is listed in the
sender's Sent evidence and reaches the far Station over OCP. It then stops
Dovecot and checks that the doctor fails naming it, and runs
`--no-submission`. It checks that 587 no longer listens, the SMTP AUTH
settings and files are gone, and sendmail delivery to the far Station still
works. INTEGRATION evidence.

## LAN submission with STARTTLS (`--submission-lan IP`)

`oceanmail-station-setup --submission --submission-lan IP` (station #616)
adds a submission listener on `IP:587` for crew devices on the vessel
network. IP is the Station's own IPv4 address there; setup refuses
`0.0.0.0`, loopback, broadcast and an address the host does not have, as
`OCEANMAIL_LAN_TLS_BIND` does, because in gateway mode a wildcard would also
listen on the WAN side.

- STARTTLS is required before any other command
  (`smtpd_tls_security_level = encrypt`) and AUTH is offered only after it
  (`smtpd_tls_auth_only = yes`), TLS 1.2 or later. Everything from the
  section above holds on this listener too: AUTH required, sender = login,
  the login recorded for the Sent evidence.
- **Certificate: the pairing CA.** The listener's certificate is issued by
  the Station CA that crew devices already pin for pairing
  (`docs/DEVICE_PAIRING.md`, `ca.pem` in the Station's TLS directory,
  `OCEANMAIL_TLS_DIR` or `/var/lib/oceanmail-station/tls`). It names IP and
  the `OCEANMAIL_TLS_SANS` names, is valid for 730 days and is re-issued on
  every run of setup. Key and chain are in
  `/etc/postfix/oceanmail-submission-lan.pem` (root only). A device's mail
  client trusts the same `ca.pem` (its `ca_sha256` comes with every pairing
  code); no second CA to manage.
- The CA exists once the Station service has started with
  `OCEANMAIL_LAN_TLS_BIND` and `OCEANMAIL_TLS_SANS` set in
  `/etc/default/oceanmail-station`. Until then setup stops, says exactly that,
  and changes nothing.
- **Use a static address.** Postfix's master process stops at start when
  a listener's address is not up, and the loopback listeners and the OCP
  hand-off stop with it. So IP must be the Station's fixed vessel-network
  address, up before Postfix starts at boot, not one handed out by DHCP
  later. Setup checks the address with `ip -4 addr` when it runs (it needs
  `iproute2`), and `oceanmail-station-doctor` FAILs when Postfix is not
  listening on it.
- The choice is kept in `station.conf` (`submission_lan=IP`).
  `--no-submission-lan` removes the listener and the certificate file and
  keeps SMTP AUTH on loopback.
- `oceanmail-station-doctor` fails when the listener is missing or not
  listening, or when the certificate does not chain to the current `ca.pem`
  or has expired, and warns 30 days before it expires.

CI (`packaged-mail`) checks it from Station B's container against Station A's
container address: setup without the CA stops and names
`OCEANMAIL_LAN_TLS_BIND`; before STARTTLS, EHLO offers no AUTH and AUTH and
MAIL are refused; a client without the Station CA refuses the certificate;
with the pinned CA (checked against the address) alice logs in, cannot send
as bob, and her message is listed in her Sent evidence and reaches the far
Station over OCP. Then `--no-submission-lan` removes it. INTEGRATION
evidence.

## Not yet packaged

- Scheduling calls by band, link state or Station policy; the OCP link is a
  plain poll.
- Without `--submission`, Postfix accepts unauthenticated mail from
  `mynetworks` (loopback), as the lab images do; that is not a template for
  the boat. LAN submission is above (`--submission-lan`); IPv6 LAN addresses
  are not supported yet.
- Compression of OCP mail items.
- Hard power-cut, thermal and real-radio qualification. CI proves build,
  install and loopback process wiring only; it is not RF or product evidence.
