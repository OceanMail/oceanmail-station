#!/usr/bin/env bash
# Install-and-start smoke test for the Station boat packages inside a fresh
# Debian 13 container (no systemd as PID 1, no radio, no sound card).
# Runs each service's command line as its unit would and checks the chain
# rigctld (dummy rig) -> Mercury (null audio, Hamlib NET PTT) -> uucpd.
# LAB ONLY: proves packaging, install and process wiring, not RF.
# Usage (as root in debian:trixie): ci-install-smoke.sh DEB_DIR EVIDENCE_DIR
set -euo pipefail
DEBS="$(cd "${1:?deb dir}" && pwd)"
EV="${2:?evidence dir}"
mkdir -p "$EV"
export DEBIAN_FRONTEND=noninteractive
section() { printf '\n== %s ==\n' "$1"; }
fail() { printf 'FAIL: %s\n' "$1" >&2; for f in "$EV"/*.log; do [ -f "$f" ] && { printf -- '--- %s ---\n' "$f"; tail -n 40 "$f"; }; done; exit 1; }

section "Install packages"
apt-get update -qq
apt-get install -y -qq --no-install-recommends systemd curl procps iproute2 python3 ca-certificates >/dev/null
echo "postfix postfix/main_mailer_type select Local only" | debconf-set-selections
echo "postfix postfix/mailname string station.invalid" | debconf-set-selections
apt-get install -y --no-install-recommends "$DEBS"/*.deb 2>&1 | tee "$EV/apt-install.log" | tail -n 20
apt-mark hold uucp
dpkg-query -W -f '${Package} ${Version} ${Architecture}\n' \
    oceanmail-station oceanmail-hermes-uucpd oceanmail-station-radio uucp mercury libhamlib-utils postfix \
    | tee "$EV/installed.txt"
getent passwd oceanmail oceanmail-radio | tee "$EV/users.txt"
id oceanmail-radio | grep -q dialout || fail "oceanmail-radio not in dialout"
id oceanmail-radio | grep -q audio || fail "oceanmail-radio not in audio"

section "Static unit checks"
for u in oceanmail-station oceanmail-rigctld oceanmail-mercury oceanmail-uucpd oceanmail-uucp-poll oceanmail-ocp; do
    systemd-analyze verify "/usr/lib/systemd/system/$u.service" 2>&1 | tee -a "$EV/systemd-verify.log" || true
    # Exposure score, for the record (lower is better; not a gate).
    systemd-analyze security --no-pager "$u.service" 2>/dev/null | tail -n 1 | sed "s/^/$u: /" \
        | tee -a "$EV/systemd-security.txt" || true
done
if grep -Ei 'error|failed|unknown' "$EV/systemd-verify.log" | grep -v 'Failed to connect\|System has not been booted\|dev-oceanmail' ; then
    fail "systemd-analyze reported unit problems"
fi
# Read from the .debs: some images exclude /usr/share/man at install time.
# List to a file first: grep -q closing the pipe early kills dpkg-deb's tar.
for deb in "$DEBS"/*.deb; do dpkg-deb -c "$deb"; done >"$EV/deb-contents.txt"
for page in oceanmail-station-setup oceanmail-peer oceanmail-station-doctor oceanmail-radio-setup; do
    grep -q "usr/share/man/man8/$page.8.gz" "$EV/deb-contents.txt" \
        || fail "manual page $page(8) not packaged"
done
/usr/sbin/uucico --help 2>&1 | grep -q -- '--pre-agreed' || fail "uucico is not the Rhizomatica fork"
test -x /usr/bin/uuport || fail "uuport missing"
command -v killall >/dev/null || fail "killall (psmisc) missing; uucpd session retirement calls it"
/usr/bin/uucpd -h >"$EV/uucpd-help.log" 2>&1 || true
grep -q -- '-r \[ardop,vara\]' "$EV/uucpd-help.log" || fail "uucpd does not run"
sha256sum -c --status <(cd /usr/share/doc/oceanmail-hermes-uucpd && cat patch.sha256) 2>/dev/null \
    || (cd /usr/share/doc/oceanmail-hermes-uucpd && sha256sum -c patch.sha256) || fail "patch digest"

section "Station service against a running Postfix"
postfix start >/dev/null 2>&1 || postfix reload
install -d -o oceanmail -g oceanmail -m 0750 /var/lib/oceanmail-station
# Same credentials as the unit: User=oceanmail, SupplementaryGroups=postdrop,
# NoNewPrivileges=yes (so postqueue's setgid bit is not honoured).
setpriv --reuid oceanmail --regid oceanmail --groups postdrop --no-new-privs \
    env OCEANMAIL_BIND=127.0.0.1:8080 OCEANMAIL_STATE_DB=/var/lib/oceanmail-station/station.db \
        OCEANMAIL_QUEUE_POLL_SECONDS=1 \
    /usr/bin/oceanmail-station >"$EV/station.log" 2>&1 &
for _ in $(seq 1 50); do curl -fsS http://127.0.0.1:8080/api/v1/health >"$EV/health.json" 2>/dev/null && break; sleep 0.2; done
curl -fsS http://127.0.0.1:8080/api/v1/health >"$EV/health.json" || fail "station API not up"

section "Device pairing console tool"
test -x /usr/bin/oceanmail-device-pairing || fail "oceanmail-device-pairing missing"
# As the service user with no flags: must find the packaged state DB.
setpriv --reuid oceanmail --regid oceanmail --init-groups \
    env -u OCEANMAIL_STATE_DB /usr/bin/oceanmail-device-pairing start --permission station_status_read \
    >"$EV/pairing-start.json" || fail "oceanmail-device-pairing start failed"
python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d["code"] and d["permissions"] == ["station_status_read"], d' "$EV/pairing-start.json" \
    || fail "pairing code output incomplete"
# As root it must refuse rather than leave root-owned SQLite side files.
if /usr/bin/oceanmail-device-pairing list >"$EV/pairing-root.log" 2>&1; then
    fail "pairing tool ran as root against the service-owned database"
fi
sleep 3
curl -fsS http://127.0.0.1:8080/api/v1/queues/outbound/observer | tee "$EV/observer.json"
python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d.get("last_success_at_unix"), d' "$EV/observer.json" \
    || fail "queue observer could not read postqueue as oceanmail with NoNewPrivileges"

section "Radio setup tool (Hamlib dummy rig, read only)"
oceanmail-radio-setup --list-rigs dummy | tee "$EV/radio-list.txt" | grep -q 'Dummy' || fail "--list-rigs found no dummy rig"
if oceanmail-radio-setup --rig-model 999999 --cat-device /dev/null 2>"$EV/radio-bad-model.txt"; then
    fail "radio setup accepted an unknown Hamlib model"
fi
if oceanmail-radio-setup --rig-model 2 --cat-device /dev/null 2>"$EV/radio-net-model.txt"; then
    fail "radio setup accepted Hamlib NET rigctl as the radio"
fi
if oceanmail-radio-setup --rig-model 1 --cat-device /tmp 2>"$EV/radio-bad-device.txt"; then
    fail "radio setup accepted a directory as the CAT device"
fi
oceanmail-radio-setup --rig-model 1 --cat-device /dev/null --cat-speed 4800 --profile R1 \
    --sound-system alsa --audio-in plughw:1,0 --audio-out plughw:1,0
oceanmail-radio-setup --show | tee "$EV/radio-show.txt"
grep -qx 'RIGCTLD_MODEL=1' "$EV/radio-show.txt" || fail "model not saved"
grep -qx 'radio_profile=r1' "$EV/radio-show.txt" || fail "profile not saved"
grep -qx 'MERCURY_INPUT=plughw:1,0' "$EV/radio-show.txt" || fail "audio input not saved"
grep -c '^RIGCTLD_MODEL=' /etc/default/oceanmail-rigctld | grep -qx 1 || fail "model written twice"
oceanmail-radio-setup --test | tee "$EV/radio-test.txt"
grep -q '^Radio answers: [0-9]* Hz' "$EV/radio-test.txt" || fail "--test did not read the dummy rig"
printf 'PASS: radio setup saves and validates settings and reads the rig without changing it\n'

section "Radio chain: rigctld (dummy) -> Mercury (null audio) -> uucpd"
setpriv --reuid oceanmail-radio --regid oceanmail-radio --init-groups --no-new-privs \
    /usr/bin/rigctld -m 1 -T 127.0.0.1 -t 4532 >"$EV/rigctld.log" 2>&1 &
for _ in $(seq 1 50); do ss -ltn | grep -q '127.0.0.1:4532' && break; sleep 0.2; done
ss -ltn | grep -q '127.0.0.1:4532' || fail "rigctld not listening"
cd /tmp
setpriv --reuid oceanmail-radio --regid oceanmail-radio --init-groups --no-new-privs \
    /usr/bin/mercury -C /etc/oceanmail/mercury.ini -x null >"$EV/mercury.log" 2>&1 &
for _ in $(seq 1 100); do ss -ltn | grep -q ':8300 ' && break; sleep 0.3; done
ss -ltnp | tee "$EV/listeners.txt"
grep -q ':8300 ' "$EV/listeners.txt" || fail "Mercury TNC not listening on 8300"
# As its unit runs it: User=uucp, Group=uucp.
setpriv --reuid uucp --regid uucp --init-groups \
    /usr/bin/uucpd -a 127.0.0.1 -p 8300 -r vara -o none -f 2300 -c TESTA >"$EV/uucpd.log" 2>&1 &
UUCPD_PID=$!
sleep 8
kill -0 "$UUCPD_PID" 2>/dev/null || fail "uucpd exited"
# uucpd runs as uucp now, and an unprivileged container's root cannot read
# another user's /proc fds, so `ss -p` shows no process name. Match the
# connection to the TNC by its socket owner (uid) instead.
ss -tne state established '( dport = :8300 )' | tee "$EV/tnc-connections.txt"
grep -q "uid:$(id -u uucp) " "$EV/tnc-connections.txt" || fail "uucpd (uucp) did not connect to the Mercury TNC"
# PTT through Hamlib NET: ask rigctld for PTT state (dummy rig) and record.
printf 't\n' | timeout 5 bash -c 'exec 3<>/dev/tcp/127.0.0.1/4532; cat >&3; timeout 2 cat <&3' | tee "$EV/rigctld-ptt.txt" || true

section "PASS"
printf 'PASS: packages install, users/groups exist, units verify, Station reads Postfix queue as oceanmail,\n'
printf '      rigctld(dummy) + Mercury(null audio, Hamlib NET) + uucpd connect on loopback. Lab only; no RF.\n'
