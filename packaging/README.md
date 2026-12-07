# OceanMail Station boat packages

Per ADR-010 and the onboard-hardware recommendation, the mounted Station runs
Debian packages under systemd; containers are for the lab only.

| Package | Arch | Contents |
| --- | --- | --- |
| `oceanmail-station` | amd64/arm64 | Station service, evidence tools, `oceanmail-station.service`, `oceanmail` user |
| `oceanmail-hermes-uucpd` | amd64/arm64 | HERMES `uucpd`/`uuport` at the exact pin with the tracked retirement patch (only these two binaries) |
| `oceanmail-station-radio` | all | `oceanmail-rigctld`, `oceanmail-mercury`, `oceanmail-uucpd` units, `/etc/oceanmail/mercury.ini`, `oceanmail-radio` user |
| `oceanmail-station-mail` | all | `oceanmail-station-setup`, `oceanmail-peer`, the peer-only `rmail`, `oceanmail-uucp-poll.timer` |
| `uucp` | amd64/arm64 | Rhizomatica Taylor UUCP fork, built from its own `debian/` (`BUILD_UUCP=1`) |
| `mercury` | amd64/arm64 | Unmodified Rhizomatica Mercury v1.9.27 CLI daemon via upstream `make install` (`BUILD_MERCURY=1`). Upstream v1.9.27 publishes no Linux `.deb`, and its `debian/` also builds the Go GUI |

Build on Debian 13 with Rust 1.98.1: `BUILD_UUCP=1 BUILD_MERCURY=1 packaging/build-debs.sh OUT_DIR`.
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
holds `uucp` at the Rhizomatica fork, runs `oceanmail-station-setup` and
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
               oceanmail-uucpd (-o none: never keys the radio)  <- uucico/uuport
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
lowercase per ADR-011) as the UUCP node name, points UUCP's `HFP` port at
HERMES `uuport -c \Z` (one uucpd serves every peer), sets Postfix to deliver
the Station's own domain locally, listen on 127.0.0.1 only and route other
domains through `transport_maps`. The Grid name is fixed after setup; a
second run with another name is refused without `--force`.
Vessels with no call sign use `--boat-name "Sea Witch"`, which draws the ADR-011 interim name (`seawitch-` plus 4 voice-friendly characters); `--suggest-name` prints one without changing anything.

`oceanmail-peer add` writes the peer's UUCP system block (calls through
`HFP`; the peer may run only `/usr/lib/oceanmail/rmail`, which hands mail to
Postfix and accepts no options) and its Postfix transport entry. ADR-011
leaves the internal form of Grid addresses open, so neither tool invents a
domain: the operator gives it.

`oceanmail-uucp-poll.timer` runs one `uucico -r1` pass every 3 minutes, which
calls each peer with queued work. Taylor UUCP's own retry wait still applies:
after a failed call to a peer it waits 10 minutes times the number of failures
in a row before calling that peer again (`uucico -f -s PEER` calls now), and
after 26 failures in a row it stops calling for a day. A successful call
resets both. Nothing is called before `/etc/oceanmail/radio.configured` exists.

`oceanmail-station-doctor` (run as root) checks the whole mail path in one
screen: setup, peers, services, the call timer, Postfix routing and queue,
mail waiting in UUCP, the last call to each peer, failed incoming requests
and the Station API. Each line is OK, WARN or FAIL; it exits 1 on any FAIL.
It only reads.

`oceanmail-uucpd` runs as the `uucp` user (so do the `uucico`, `uuxqt` and
`rmail` it starts for incoming calls) with the usual systemd sandboxing.
Removing a package keeps its configuration and the administrator's choice of
enabled services; reinstalling restores both.

CI (`station-debs.yml`, job `packaged-mail`) boots two Debian 13 containers
with systemd, installs these packages with apt, sets them up with only these
tools, and sends mail both ways through Postfix, UUCP, HERMES uucpd and the
pinned Mercury over a PulseAudio loop (the radio units are masked there).
INTEGRATION evidence, not RF.

## Not yet packaged

- Scheduling calls by band, link state or Station policy; the timer is a
  plain poll.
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
