#!/usr/bin/env bash
# Install-and-start smoke test for the Station boat packages inside a fresh
# Debian 13 container (no systemd as PID 1, no radio, no sound card).
# Runs each service's command line as its unit would and checks the chain
# rigctld (dummy rig) -> Mercury (null audio, Hamlib NET PTT) -> OCP link.
# LAB ONLY: proves packaging, install and process wiring, not RF.
# Usage (as root in debian:trixie): ci-install-smoke.sh DEB_DIR EVIDENCE_DIR
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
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
dpkg-query -W -f '${Package} ${Version} ${Architecture}\n' \
    oceanmail-station oceanmail-station-mail oceanmail-station-radio mercury libhamlib-utils postfix \
    | tee "$EV/installed.txt"
getent passwd oceanmail oceanmail-radio | tee "$EV/users.txt"
id oceanmail-radio | grep -q dialout || fail "oceanmail-radio not in dialout"
id oceanmail-radio | grep -q audio || fail "oceanmail-radio not in audio"

section "Static unit checks"
for u in oceanmail-station oceanmail-rigctld oceanmail-mercury oceanmail-ocp; do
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
for page in oceanmail-station-setup oceanmail-peer oceanmail-station-doctor oceanmail-radio-setup \
    oceanmail-ocp oceanmail-device-pairing oceanmail-station-wharf; do
    grep -q "usr/share/man/man8/$page.8.gz" "$EV/deb-contents.txt" \
        || fail "manual page $page(8) not packaged"
done
# Every packaged page renders without groff warnings (station #148).
apt-get install -y -qq --no-install-recommends man-db >/dev/null
for deb in "$DEBS"/*.deb; do
    for page in $(dpkg-deb -c "$deb" | grep -o 'usr/share/man/man8/[^ ]*\.8\.gz'); do
        warn="$(dpkg-deb --fsys-tarfile "$deb" | tar -xOf - "./$page" | gzip -dc \
            | MANWIDTH=80 man --warnings -E UTF-8 -l - 2>&1 >/dev/null)"
        [ -z "$warn" ] || fail "manual page $page renders with warnings: $warn"
        printf 'man page OK: %s\n' "$page" >>"$EV/man-render.txt"
    done
done
if grep -Eq 'uucp|uucpd|uuport|rmail' "$EV/deb-contents.txt"; then
    fail "a package still ships UUCP files"
fi

section "Station service against a running Postfix"
postfix start >/dev/null 2>&1 || postfix reload
install -d -o oceanmail -g oceanmail -m 0750 /var/lib/oceanmail-station
# Loopback diagnostic routes need a station_status_read credential (#116):
# a laboratory token for this run, in a file only the service user can read.
# shellcheck source=scripts/lab-auth.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/scripts/lab-auth.sh"
LAB_TOKEN="$(lab_auth_new_token)"
LAB_AUTH_FILE=/var/lib/oceanmail-station/lab-auth.json
lab_auth_json "$LAB_TOKEN" | install -o oceanmail -g oceanmail -m 0600 /dev/stdin "$LAB_AUTH_FILE"

section "Lab bearer file is ignored outside lab mode (#188)"
# The shipped unit and defaults never turn lab mode on or name a lab file.
for f in /usr/lib/systemd/system/oceanmail-station.service /etc/default/oceanmail-station; do
    [ -f "$f" ] || fail "$f missing"
done
# Any mention, any position on a line, in the unit, a packaged drop-in or the defaults.
LAB_CONFIG=(/usr/lib/systemd/system/oceanmail-station.service /etc/default/oceanmail-station)
for d in /usr/lib/systemd/system/oceanmail-station.service.d /etc/systemd/system/oceanmail-station.service.d; do
    [ -d "$d" ] && LAB_CONFIG+=("$d")
done
if grep -rEq 'OCEANMAIL_LAB_(MODE|AUTH_FILE)' "${LAB_CONFIG[@]}"; then
    fail "the shipped Station unit or defaults name OCEANMAIL_LAB_MODE or OCEANMAIL_LAB_AUTH_FILE"
fi
# Set anyway, without OCEANMAIL_LAB_MODE=1: logged and ignored, token refused.
setpriv --reuid oceanmail --regid oceanmail --groups postdrop --no-new-privs \
    env -u OCEANMAIL_LAB_MODE OCEANMAIL_BIND=127.0.0.1:8081 \
        OCEANMAIL_STATE_DB=/var/lib/oceanmail-station/nolab.db OCEANMAIL_LAB_AUTH_FILE="$LAB_AUTH_FILE" \
    /usr/bin/oceanmail-station >"$EV/station-nolab.log" 2>&1 &
NOLAB_PID=$!
for _ in $(seq 1 50); do curl -fsS http://127.0.0.1:8081/api/v1/health >/dev/null 2>&1 && break; sleep 0.2; done
curl -fsS http://127.0.0.1:8081/api/v1/health >/dev/null || fail "station (no lab mode) not up"
NOLAB_CODE="$(curl -sS -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $LAB_TOKEN" http://127.0.0.1:8081/api/v1/station)"
kill "$NOLAB_PID"; wait "$NOLAB_PID" 2>/dev/null || true
rm -f /var/lib/oceanmail-station/nolab.db*
[ "$NOLAB_CODE" = 401 ] || fail "lab bearer accepted outside lab mode (HTTP $NOLAB_CODE)"
grep -q 'OCEANMAIL_LAB_AUTH_FILE is set but OCEANMAIL_LAB_MODE is not 1; ignoring it' "$EV/station-nolab.log" \
    || fail "no warning logged for a lab auth file outside lab mode"
printf 'PASS: shipped unit/defaults leave lab mode off; a lab auth file outside lab mode is ignored with a warning\n'

# Same credentials as the unit: User=oceanmail, SupplementaryGroups=postdrop,
# NoNewPrivileges=yes (so postqueue's setgid bit is not honoured). This run is
# lab mode: the laboratory token is honoured.
setpriv --reuid oceanmail --regid oceanmail --groups postdrop --no-new-privs \
    env OCEANMAIL_BIND=127.0.0.1:8080 OCEANMAIL_STATE_DB=/var/lib/oceanmail-station/station.db \
        OCEANMAIL_QUEUE_POLL_SECONDS=1 OCEANMAIL_LAB_MODE=1 OCEANMAIL_LAB_AUTH_FILE="$LAB_AUTH_FILE" \
    /usr/bin/oceanmail-station >"$EV/station.log" 2>&1 &
for _ in $(seq 1 50); do curl -fsS http://127.0.0.1:8080/api/v1/health >"$EV/health.json" 2>/dev/null && break; sleep 0.2; done
curl -fsS http://127.0.0.1:8080/api/v1/health >"$EV/health.json" || fail "station API not up"

section "Device pairing console tool"
test -x /usr/bin/oceanmail-station-wharf || fail "oceanmail-station-wharf missing"
test -x /usr/bin/oceanmail-device-pairing || fail "oceanmail-device-pairing missing"
# As the service user with no flags: must find the packaged state DB.
setpriv --reuid oceanmail --regid oceanmail --init-groups \
    env -u OCEANMAIL_STATE_DB /usr/bin/oceanmail-device-pairing start \
    >"$EV/pairing-start.json" || fail "oceanmail-device-pairing start failed"
# Station #769: a code carries no permissions; an admin approves the device.
python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d["code"] and "permissions" not in d, d' "$EV/pairing-start.json" \
    || fail "pairing code output incomplete"
# As root it must refuse rather than leave root-owned SQLite side files.
if /usr/bin/oceanmail-device-pairing list >"$EV/pairing-root.log" 2>&1; then
    fail "pairing tool ran as root against the service-owned database"
fi
sleep 3
if curl -fsS http://127.0.0.1:8080/api/v1/queues/outbound/observer >/dev/null 2>&1; then
    fail "loopback diagnostic route answered without a credential"
fi
lab_curl http://127.0.0.1:8080/api/v1/queues/outbound/observer | tee "$EV/observer.json"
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

section "Radio chain: rigctld (dummy) -> Mercury (null audio) -> OCP link"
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

section "OCP link runs peer_auth = require outside lab mode (#278)"
# ADR-026 §4: off is lab and simulator only, prefer lab mail only. Read the
# shipped unit, its drop-ins and the defaults the way systemd layers them,
# and fail if a packaged Station outside lab mode would run below require.
OCP_UNIT=/usr/lib/systemd/system/oceanmail-ocp.service
OCP_DEFAULTS=/etc/default/oceanmail-ocp
for f in "$OCP_UNIT" "$OCP_DEFAULTS"; do [ -f "$f" ] || fail "$f missing"; done
# Station #867: the unit as systemd layers it, drop-ins included. A drop-in
# can replace ExecStart= or set Environment= and EnvironmentFile=, so those
# come from every layer, not from the main unit alone.
OCP_LAYERS="$(python3 "$HERE/systemd-unit-layers.py" oceanmail-ocp.service)" \
    || fail "could not layer oceanmail-ocp.service and its drop-ins"
printf '%s\n' "$OCP_LAYERS" | tee "$EV/ocp-unit-layers.txt"
EXEC_START='' ENV_ASSIGN=() ENV_FILES=()
eval "$OCP_LAYERS"
# shellcheck disable=SC2016 # the unit's literal ${OCP_PEER_AUTH} and $OCP_OPTS.
grep -q '^/usr/bin/oceanmail-ocp station .* --peer-auth \${OCP_PEER_AUTH} \$OCP_OPTS$' <<<"$EXEC_START" \
    || fail "oceanmail-ocp.service, with its drop-ins, does not run oceanmail-ocp station with --peer-auth \${OCP_PEER_AUTH} last before \$OCP_OPTS"
OCP_ENV=("$OCP_UNIT")
for d in /usr/lib/systemd/system/oceanmail-ocp.service.d /etc/systemd/system/oceanmail-ocp.service.d; do
    [ -d "$d" ] && OCP_ENV+=("$d")
done
# The unit's first EnvironmentFile= is station.conf, when setup has made it.
[ -f /etc/oceanmail/station.conf ] && OCP_ENV+=(/etc/oceanmail/station.conf)
if grep -rEq '^[[:space:]]*(Environment=)?"?OCEANMAIL_LAB_MODE=' "${OCP_ENV[@]}" "$OCP_DEFAULTS"; then
    fail "the shipped OCP unit, station.conf or defaults set OCEANMAIL_LAB_MODE"
fi
# The values the unit would start with: every layer's Environment=, then
# each EnvironmentFile= in order (systemd lets an EnvironmentFile= override
# Environment=). A file that isn't there is skipped: with a "-" systemd
# skips it too, and without one (station.conf before setup) the unit
# doesn't start. --peer-auth in OCP_OPTS comes last on the command line, so
# it wins.
# shellcheck disable=SC2016 # expanded by the inner bash, not here.
OCP_EFFECTIVE="$(env -i bash -c '
    n=$1; shift
    set -a
    for ((i = 0; i < n; i++)); do export "$1"; shift; done
    shopt -s nullglob
    for f in "$@"; do
        # systemd expands a wildcard EnvironmentFile= to its matches, in
        # sorted order. An empty IFS keeps a path whole while it expands.
        IFS=
        m=(${f#-})
        unset IFS
        for g in "${m[@]}"; do
            [ -f "$g" ] || continue
            . "$g"
        done
    done
    [ -z "${OCEANMAIL_LAB_MODE+x}" ] || { echo "OCEANMAIL_LAB_MODE is set" >&2; exit 1; }
    printf "%s %s\n" "--peer-auth $OCP_PEER_AUTH" "$OCP_OPTS"' _ \
    "${#ENV_ASSIGN[@]}" "${ENV_ASSIGN[@]}" "${ENV_FILES[@]}")" \
    || fail "the OCP unit's layered environment sets OCEANMAIL_LAB_MODE, or a file in it fails to load"
printf 'effective: %s\n' "$OCP_EFFECTIVE" | tee "$EV/ocp-peer-auth.txt"
OCP_POLICY="$(printf '%s\n' "$OCP_EFFECTIVE" | grep -o -- '--peer-auth [a-z]*' | tail -n 1 | cut -d' ' -f2)"
[ "$OCP_POLICY" = require ] || fail "a packaged Station would run OCP with peer_auth '$OCP_POLICY', not require"
# And the binary enforces it: below require without lab mode, it refuses.
test -d /var/spool/oceanmail/ocp/out || fail "OCP spool not created by the package"
for p in off prefer; do
    if setpriv --reuid oceanmail --regid oceanmail --groups postdrop --no-new-privs \
        env -u OCEANMAIL_LAB_MODE timeout 10 /usr/bin/oceanmail-ocp station --spool /var/spool/oceanmail/ocp \
        --mycall testa --tnc-port 8300 --peer-auth "$p" >"$EV/ocp-nolab-$p.log" 2>&1; then
        fail "oceanmail-ocp station ran with --peer-auth $p outside lab mode"
    fi
    grep -q -- "--peer-auth $p: outside lab mode the Station needs require" "$EV/ocp-nolab-$p.log" \
        || fail "no clear refusal logged for --peer-auth $p outside lab mode"
done
printf 'PASS: shipped OCP unit/defaults run peer_auth require; off/prefer refused outside lab mode\n'

section "OCP link connects to the Mercury TNC"
# As its unit runs it: User=oceanmail, SupplementaryGroups=postdrop, the
# shipped peer_auth (require).
# shellcheck disable=SC2086 # OCP_EFFECTIVE is the unit's word-split $OCP_OPTS.
setpriv --reuid oceanmail --regid oceanmail --groups postdrop --no-new-privs \
    env -u OCEANMAIL_LAB_MODE /usr/bin/oceanmail-ocp station --spool /var/spool/oceanmail/ocp \
    --mycall testa --tnc-port 8300 $OCP_EFFECTIVE >"$EV/ocp.log" 2>&1 &
OCP_PID=$!
sleep 8
kill -0 "$OCP_PID" 2>/dev/null || fail "oceanmail-ocp station exited"
# An unprivileged container's root cannot read another user's /proc fds, so
# `ss -p` shows no process name. Match the TNC connection by socket owner.
ss -tne state established '( dport = :8300 )' | tee "$EV/tnc-connections.txt"
grep -q "uid:$(id -u oceanmail) " "$EV/tnc-connections.txt" || fail "the OCP link (oceanmail) did not connect to the Mercury TNC"
# PTT through Hamlib NET: ask rigctld for PTT state (dummy rig) and record.
printf 't\n' | timeout 5 bash -c 'exec 3<>/dev/tcp/127.0.0.1/4532; cat >&3; timeout 2 cat <&3' | tee "$EV/rigctld-ptt.txt" || true

section "PASS"
printf 'PASS: packages install, users/groups exist, units verify, Station reads Postfix queue as oceanmail,\n'
printf '      rigctld(dummy) + Mercury(null audio, Hamlib NET) + OCP link connect on loopback. Lab only; no RF.\n'
