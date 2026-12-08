# OceanMail Station boat packages

Per ADR-010 and the onboard-hardware recommendation, the mounted Station runs
Debian packages under systemd; containers are for the lab only.

| Package | Arch | Contents |
| --- | --- | --- |
| `oceanmail-station` | amd64/arm64 | Station service, evidence tools, `oceanmail-station.service`, `oceanmail` user |
| `oceanmail-hermes-uucpd` | amd64/arm64 | HERMES `uucpd`/`uuport` at the exact pin with the tracked retirement patch (only these two binaries) |
| `oceanmail-station-radio` | all | `oceanmail-rigctld`, `oceanmail-mercury`, `oceanmail-uucpd` units, `/etc/oceanmail/mercury.ini`, `oceanmail-radio` user |
| `oceanmail-station-mail` | all | `oceanmail-station-setup`, `oceanmail-peer`, `oceanmail-ocp.service` (OCP mail link); the old UUCP `rmail` and `oceanmail-uucp-poll.timer` are shipped but not enabled |
| `uucp` | amd64/arm64 | Rhizomatica Taylor UUCP fork, built from its own `debian/` (`BUILD_UUCP=1`) |
| `mercury` | amd64/arm64 | Unmodified Rhizomatica Mercury v1.9.27 CLI daemon via upstream `make install` (`BUILD_MERCURY=1`). Upstream v1.9.27 publishes no Linux `.deb`, and its `debian/` also builds the Go GUI |

Build on Debian 13 with Rust 1.98.1: `BUILD_UUCP=1 BUILD_MERCURY=1 packaging/build-debs.sh OUT_DIR`.
CI (`station-debs.yml`) builds on native amd64 and arm64 runners and runs
`packaging/ci-install-smoke.sh` in a fresh Debian 13 container.

## Service layout

```text
radio CAT serial <- oceanmail-rigctld (sole serial owner, 127.0.0.1:4532)
                        ^ Hamlib NET (model 2) PTT
radio audio <-> oceanmail-mercury (TNC 127.0.0.1:8300; other hosts refused)
                        ^ VARA-compatible TNC
               oceanmail-uucpd (-o none: never keys the radio)  <- uucico/uuport
Postfix <- oceanmail-station (queue observer, loopback API)
```

`oceanmail-station` is enabled on install. The radio units do nothing until
the owner fills in `/etc/default/oceanmail-rigctld` (and audio devices in
`/etc/default/oceanmail-mercury`) and creates `/etc/oceanmail/radio.configured`.
Mercury listens on every interface upstream; its unit restricts it to
localhost with `IPAddressAllow=localhost`, so devices on the boat Wi-Fi cannot
reach the TNC.

## Setting up the mail path

```sh
oceanmail-station-setup --grid-name WKRP --mail-domain <this Station's mail domain>
oceanmail-peer add dnkp --mail-domain <peer's mail domain>     # one per peer
oceanmail-peer add gw1 --mail-domain <gateway domain> --default-route
```

`oceanmail-station-setup` records the Grid name (the call sign, stored
lowercase per ADR-011) as the UUCP node name, points UUCP's `HFP` port at
HERMES `uuport -c \Z` (one uucpd serves every peer), sets Postfix to deliver
the Station's own domain locally, listen on 127.0.0.1 only and route other
domains through `transport_maps`. The Grid name is fixed after setup; a
second run with another name is refused without `--force`.
Vessels with no call sign use `--boat-name "Sea Witch"`, which draws the ADR-011 interim name (`seawitch-` plus 4 voice-friendly characters); `--suggest-name` prints one without changing anything.

`oceanmail-peer add` creates the peer's OCP queue
(`/var/spool/oceanmail/ocp/out/PEER`) and its Postfix transport entry
(`DOMAIN ocp:PEER`). Postfix's `ocp` pipe runs `oceanmail-ocp enqueue`, which
queues each message as one OCP mail item. ADR-011 leaves the internal form of
Grid addresses open, so neither tool invents a domain: the operator gives it.

`oceanmail-ocp.service` is the Station's one Mercury TNC client. It answers
calls from known peers (those with a queue directory) and calls a peer when
mail is queued for it (`--poll-s`, default 30 s) or a pull is due
(`--pull-s`, default 3600 s). Every call is an OCP 0.2 two-way session: queued
mail goes out and everything the peer has queued for this Station is pulled
in the same call. Received items are handed to Postfix with `sendmail`
(logged as `handed_to_postfix`, not delivery). It conflicts with
`oceanmail-uucpd.service` (Mercury serves one TNC client). Nothing starts
before `/etc/oceanmail/radio.configured` exists. Settings:
`/etc/default/oceanmail-ocp`.

CI (`station-debs.yml`, job `packaged-mail`) boots two Debian 13 containers
with systemd, installs these packages with apt, sets them up with only these
tools, and sends mail both ways through Postfix, OCP (`oceanmail-ocp`) and the
pinned Mercury over a PulseAudio loop (the radio units are masked there); the
reply is pulled inside the caller's session.
INTEGRATION evidence, not RF.

## Not yet packaged

- Scheduling calls by band, link state or Station policy; the OCP link is a
  plain poll.
- Postfix submission. When it is packaged, submission must require SMTP AUTH
  for every client (`smtpd_sasl_auth_enable=yes`,
  `smtpd_relay_restrictions=permit_sasl_authenticated,reject`, no
  `permit_mynetworks`), because per-account Sent evidence relies on the
  authenticated sender account Postfix records in the queue file. The lab
  images accept unauthenticated mail from `mynetworks` and are not a template
  for the boat.
- Compression of OCP mail items.
- Hard power-cut, thermal and real-radio qualification. CI proves build,
  install and loopback process wiring only; it is not RF or product evidence.
