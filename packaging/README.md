# OceanMail Station boat packages

Per ADR-010 and the onboard-hardware recommendation, the mounted Station runs
Debian packages under systemd; containers are for the lab only.

| Package | Arch | Contents |
| --- | --- | --- |
| `oceanmail-station` | amd64/arm64 | Station service, evidence tools, `oceanmail-station.service`, `oceanmail` user |
| `oceanmail-hermes-uucpd` | amd64/arm64 | HERMES `uucpd`/`uuport` at the exact pin with the tracked retirement patch (only these two binaries) |
| `oceanmail-station-radio` | all | `oceanmail-rigctld`, `oceanmail-mercury`, `oceanmail-uucpd` units, `/etc/oceanmail/mercury.ini`, `oceanmail-radio` user |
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

## Not yet packaged

- UUCP `port`/`sys` and Postfix transport configuration (site-specific; the
  lab scripts show working examples).
- Postfix submission. When it is packaged, submission must require SMTP AUTH
  for every client (`smtpd_sasl_auth_enable=yes`,
  `smtpd_relay_restrictions=permit_sasl_authenticated,reject`, no
  `permit_mynetworks`), because per-account Sent evidence relies on the
  authenticated sender account Postfix records in the queue file. The lab
  images accept unauthenticated mail from `mynetworks` and are not a template
  for the boat.
- The mail compression path between Postfix and UUCP.
- Hard power-cut, thermal and real-radio qualification. CI proves build,
  install and loopback process wiring only; it is not RF or product evidence.
