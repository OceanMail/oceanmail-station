#!/usr/bin/env bash
# Two-Station mail test from the installed boat packages (INTEGRATION, lab only).
#
# Two fresh Debian 13 containers boot systemd, install the built .debs with
# apt, and are set up only with the packaged tools (oceanmail-station-setup,
# oceanmail-peer) and their /etc/default files. Mail then goes
#
#   sendmail (alice@stationa.test) -> Postfix A -> uux -> Taylor UUCP A
#     -> oceanmail-uucp-poll (uucico) -> uuport -> HERMES uucpd A
#     -> Mercury A ~ audio ~ Mercury B -> HERMES uucpd B -> uucico B
#     -> uuxqt -> OceanMail rmail -> Postfix B -> /var/mail/bob
#
# and a reply comes back the same way. The only lab substitution is the
# modem: both Stations reach one disposable container running the two pinned
# Mercury peers over a PulseAudio null-sink loop (scripts/phase4i-mercury-
# docker-loop.sh), so the packaged oceanmail-mercury and oceanmail-rigctld
# units are masked. No radio, no RF: this is not on-air or product evidence.
#
# Usage (on a Docker host, from the repo root):
#   packaging/ci-packaged-mail-e2e.sh DEB_DIR EVIDENCE_DIR
# Needs the Mercury loop image (OCEANMAIL_MERCURY_DOCKER_IMAGE) built first.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEBS="$(cd "${1:?deb dir}" && pwd)"
EV="${2:?evidence dir}"
mkdir -p "$EV"
EV="$(cd "$EV" && pwd)"
IMAGE=oceanmail-station-systemd:e2e
A=om-e2e-testa
B=om-e2e-testb
RUN_ID="$(date -u +%Y%m%dT%H%M%SZ)"
MSG_ID="<packaged-e2e-$RUN_ID@stationa.test>"
REPLY_ID="<packaged-e2e-reply-$RUN_ID@stationb.test>"
SESSION_TIMEOUT="${SESSION_TIMEOUT:-900}"

section() { printf '\n== %s ==\n' "$1"; }
ina() { docker exec "$A" "$@"; }
inb() { docker exec "$B" "$@"; }

collect() {
    set +e
    for c in "$A" "$B"; do
        d="$EV/$c"
        mkdir -p "$d"
        docker exec "$c" journalctl --no-pager -o short-precise >"$d/journal.txt" 2>&1
        docker exec "$c" sh -c 'cat /var/log/uucp/Log /var/log/uucp/Stats 2>/dev/null' >"$d/uucp-log.txt" 2>&1
        docker exec "$c" sh -c 'cat /var/log/mail.log 2>/dev/null; journalctl -u postfix@- --no-pager 2>/dev/null' >"$d/postfix.txt" 2>&1
        docker exec "$c" uustat -a >"$d/uustat-final.txt" 2>&1
        docker exec "$c" postqueue -p >"$d/postqueue-final.txt" 2>&1
        docker exec "$c" systemctl --no-pager status 'oceanmail-*' postfix >"$d/systemctl-status.txt" 2>&1
        docker exec "$c" sh -c 'cat /etc/oceanmail/station.conf /etc/uucp/config /etc/uucp/port /etc/uucp/sys /etc/postfix/oceanmail-transport /etc/default/oceanmail-uucpd' >"$d/config.txt" 2>&1
        docker exec "$c" sh -c 'for f in /var/mail/*; do echo "--- $f"; cat "$f"; done' >"$d/mailboxes.txt" 2>&1
    done
    cp -f /tmp/mA.log "$EV/mercury-a.log" 2>/dev/null
    cp -f /tmp/mB.log "$EV/mercury-b.log" 2>/dev/null
    set -e
}

fail() {
    printf 'FAIL: %s\n' "$1" >&2
    collect
    for c in "$A" "$B"; do
        printf -- '--- %s: uustat -a, spool, UUCP log, mailboxes\n' "$c" >&2
        docker exec "$c" sh -c 'uustat -a; find /var/spool/uucp -type f | head -40; tail -n 40 /var/log/uucp/Log /var/log/uucp/Debug 2>/dev/null; ls -l /var/mail; tail -n 60 /var/mail/uucp /var/mail/root 2>/dev/null; journalctl -t oceanmail-rmail --no-pager 2>/dev/null | tail -n 20
            for d in /var/spool/uucp/.Failed/*/D./*; do [ -f "$d" ] || continue
                echo "--- replay $d through rmail as uucp (stderr shown)"; head -n 3 "$d"
                setpriv --reuid uucp --regid uucp --init-groups env -i PATH=/usr/lib/oceanmail /bin/sh -x /usr/lib/oceanmail/rmail bob@stationb.test <"$d"; echo "exit $?"
            done' >&2 2>&1 || true
    done
    for f in "$EV"/*/journal.txt; do printf -- '--- tail %s (queue observer lines dropped)\n' "$f" >&2; grep -v 'queue observer' "$f" | tail -n 60 >&2; done
    exit 1
}

cleanup() {
    docker rm -f "$A" "$B" >/dev/null 2>&1 || true
    bash "$REPO_ROOT/scripts/phase4i-mercury-docker-loop.sh" stop >/dev/null 2>&1 || true
}
trap cleanup EXIT

wait_for() { # seconds description command...
    local secs="$1" what="$2"
    shift 2
    for _ in $(seq 1 "$secs"); do
        if "$@" >/dev/null 2>&1; then return 0; fi
        sleep 1
    done
    fail "timed out after ${secs}s waiting for: $what"
}

section "Systemd Debian 13 image"
docker build -q -t "$IMAGE" - <<'DOCKERFILE' | tee "$EV/image-id.txt"
FROM debian:trixie
ENV DEBIAN_FRONTEND=noninteractive container=docker
RUN apt-get update -qq \
 && apt-get install -y -qq --no-install-recommends systemd systemd-sysv dbus procps \
    iproute2 python3 curl ca-certificates psmisc >/dev/null \
 && rm -f /etc/systemd/system/*.wants/* /lib/systemd/system/multi-user.target.wants/getty* \
 && systemctl mask systemd-firstboot.service getty.target console-getty.service >/dev/null
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
DOCKERFILE

GATEWAY="$(docker network inspect bridge -f '{{(index .IPAM.Config 0).Gateway}}')"
[ -n "$GATEWAY" ] || fail "no Docker bridge gateway address"
printf 'Lab modem reached at %s:8300 (A) and %s:8400 (B)\n' "$GATEWAY" "$GATEWAY"

section "Shared lab modem: two pinned Mercury peers on a PulseAudio loop"
bash "$REPO_ROOT/scripts/phase4i-mercury-docker-loop.sh" verify-pin | tee "$EV/mercury-pin.txt"
bash "$REPO_ROOT/scripts/phase4i-mercury-docker-loop.sh" start

section "Boot two Stations"
for c in "$A" "$B"; do
    docker rm -f "$c" >/dev/null 2>&1 || true
    docker run -d --name "$c" --hostname "${c#om-e2e-}" --privileged --cgroupns=private \
        --tmpfs /run --tmpfs /run/lock -v "$DEBS:/debs:ro" "$IMAGE" >/dev/null
done
for c in "$A" "$B"; do
    wait_for 60 "systemd in $c" docker exec "$c" sh -c 'systemctl is-system-running 2>/dev/null | grep -Eq "running|degraded"'
done
printf 'PASS: systemd is PID 1 in both Stations\n'

section "Install the boat packages with apt"
for c in "$A" "$B"; do
    docker exec "$c" sh -ec '
        export DEBIAN_FRONTEND=noninteractive
        echo "postfix postfix/main_mailer_type select Local only" | debconf-set-selections
        echo "postfix postfix/mailname string localhost" | debconf-set-selections
        apt-get update -qq
        apt-get install -y -q --no-install-recommends /debs/*.deb' >"$EV/apt-install-${c#om-e2e-}.log" 2>&1 \
        || { tail -n 40 "$EV/apt-install-${c#om-e2e-}.log"; fail "apt install in $c"; }
    docker exec "$c" dpkg-query -W -f '${Package} ${Version} ${Architecture}\n' \
        oceanmail-station oceanmail-station-mail oceanmail-station-radio oceanmail-hermes-uucpd uucp mercury postfix \
        | tee "$EV/installed-${c#om-e2e-}.txt"
    docker exec "$c" systemctl is-enabled oceanmail-station.service oceanmail-uucp-poll.timer \
        || fail "package did not enable its units in $c"
done

section "Set up each Station with the packaged tools"
setup_station() { # container grid domain peer peer-domain tnc-port user
    local c="$1" grid="$2" domain="$3" peer="$4" pdomain="$5" port="$6" user="$7"
    docker exec "$c" oceanmail-station-setup --grid-name "$grid" --mail-domain "$domain"
    docker exec "$c" oceanmail-peer add "$peer" --mail-domain "$pdomain"
    docker exec "$c" oceanmail-peer list | tee "$EV/peers-${grid}.txt"
    # The lab channel replaces the radio: rigctld and the packaged Mercury
    # unit stay masked, and uucpd is pointed at this Station's lab modem.
    docker exec "$c" systemctl mask oceanmail-mercury.service oceanmail-rigctld.service
    docker exec "$c" sh -ec "
        printf 'UUCPD_OPTS=\"-a $GATEWAY -p $port -r vara -o none -f 2300\"\n' >>/etc/default/oceanmail-uucpd
        printf 'OCEANMAIL_QUEUE_POLL_SECONDS=1\n' >>/etc/default/oceanmail-station
        touch /etc/oceanmail/radio.configured
        useradd --create-home --shell /usr/sbin/nologin $user
        systemctl restart oceanmail-station.service
        systemctl enable --now oceanmail-uucpd.service"
}
setup_station "$A" TESTA stationa.test testb stationb.test 8300 alice
setup_station "$B" testb stationb.test testa stationa.test 8400 bob
ina oceanmail-station-setup --show | grep -qx 'grid_name=testa' || fail "grid name not normalised to lowercase"
if ina oceanmail-station-setup --grid-name other --mail-domain stationa.test 2>"$EV/rename-refused.txt"; then
    fail "setup allowed renaming a commissioned Station without --force"
fi
printf 'PASS: renaming refused without --force (ADR-011)\n'
SUGGESTED="$(ina oceanmail-station-setup --suggest-name 'Sea Witch')"
printf '%s\n' "$SUGGESTED" | tee "$EV/interim-name.txt" | grep -Eq '^seawitch-[a-hjkmnp-z2-9]{4}$' \
    || fail "interim boat-name rule (ADR-011) produced '$SUGGESTED'"
printf 'PASS: interim Grid name for a boat with no call sign: %s\n' "$SUGGESTED"
for c in "$A" "$B"; do
    wait_for 30 "uucpd running in $c" docker exec "$c" systemctl is-active --quiet oceanmail-uucpd.service
    wait_for 30 "station API in $c" docker exec "$c" curl -fsS http://127.0.0.1:8080/api/v1/health
done
sleep 5
for c in "$A" "$B"; do
    docker exec "$c" ss -tnp | tee "$EV/tnc-${c#om-e2e-}.txt" | grep -q uucpd || fail "uucpd in $c not connected to its lab modem"
done
printf 'PASS: packaged uucpd services connected to the lab modem\n'

# The lab modem takes ~10 s to tear a link down after a session. A call placed
# before both uucpd have finished cleanup fails ("Line disconnected") and
# UUCP then waits out its retry time, so wait for the link to go idle first.
link_idle() {
    local c
    for c in "$A" "$B"; do
        wait_for 60 "uucpd in $c finished the previous link" docker exec "$c" sh -c \
            '[ "$(journalctl -u oceanmail-uucpd --no-pager -o cat | grep -c "TNC: CONNECTED")" -le "$(journalctl -u oceanmail-uucpd --no-pager -o cat | grep -c "Connection cleanup complete")" ]'
    done
}

send_and_deliver() { # from-container to-container from to msgid subject mailbox-user
    local fc="$1" tc="$2" from="$3" to="$4" mid="$5" subj="$6" mbox="$7" tag="$8"
    section "$tag: $from -> $to"
    # Hold the uucp transport so the Station observer sees the message in
    # Postfix before it moves on (it polls once a second).
    docker exec "$fc" sh -ec 'postconf -e "defer_transports = uucp"; postfix reload' >/dev/null
    docker exec -i "$fc" /usr/sbin/sendmail -i -f "$from" "$to" <<EOF
From: <$from>
To: <$to>
Date: $(date -Ru)
Message-ID: $mid
Subject: $subj
MIME-Version: 1.0
Content-Type: text/plain; charset=UTF-8

OceanMail packaged-Station INTEGRATION test $RUN_ID ($tag).
Lab channel only. Not on air.
EOF
    wait_for 30 "Station observer saw the message in Postfix ($tag)" docker exec "$fc" sh -c \
        "curl -fsS http://127.0.0.1:8080/api/v1/queues/outbound/history | grep -q '$to'"
    docker exec "$fc" sh -ec 'postconf -e "defer_transports ="; postfix reload; postqueue -f' >/dev/null
    # Taylor UUCP queues the job as a C. command file in the peer's spool.
    wait_for 60 "Postfix handed the message to UUCP ($tag)" docker exec "$fc" sh -c \
        'find /var/spool/uucp -type f -name "C.*" | grep -q .'
    docker exec "$fc" sh -c 'uustat -a; find /var/spool/uucp -type f' | tee "$EV/uustat-queued-$tag.txt"
    if docker exec "$tc" grep -qs "$mid" "/var/mail/$mbox"; then
        fail "mail delivered before any UUCP call ($tag)"
    fi
    # One pass of the packaged poll service: uucico calls the peer with work.
    link_idle
    local t0=$SECONDS
    timeout "$SESSION_TIMEOUT" docker exec "$fc" systemctl start oceanmail-uucp-poll.service \
        || fail "uucp poll service failed or timed out ($tag)"
    printf 'uucico session took %ss\n' "$((SECONDS - t0))" | tee "$EV/session-seconds-$tag.txt"
    wait_for 120 "far-side mailbox has $mid ($tag)" docker exec "$tc" grep -q "$mid" "/var/mail/$mbox"
    docker exec "$fc" sh -c 'find /var/spool/uucp -type f -name "C.*" | wc -l' | tee "$EV/uustat-after-$tag.txt"
    [ "$(cat "$EV/uustat-after-$tag.txt")" = 0 ] || fail "UUCP job still queued after delivery ($tag)"
    docker exec "$fc" curl -fsS http://127.0.0.1:8080/api/v1/queues/outbound/history >"$EV/history-$tag.json"
    python3 - "$EV/history-$tag.json" "$to" <<'PY' || fail "Station evidence did not record left_postfix_queue ($tag)"
import json, sys
hist = json.load(open(sys.argv[1]))
jobs = [j for j in hist["jobs"] if any(r.get("address") == sys.argv[2] for r in j["recipients"])]
assert jobs, "no job for recipient"
assert any(j["evidence_state"] == "left_postfix_queue" for j in jobs), [j["evidence_state"] for j in jobs]
print("Station evidence:", [(j["queue_id"], j["evidence_state"]) for j in jobs])
PY
    printf 'PASS (%s): far-side mailbox holds %s; sender Station recorded only left_postfix_queue\n' "$tag" "$mid"
}

send_and_deliver "$A" "$B" alice@stationa.test bob@stationb.test "$MSG_ID" "Packaged Station e2e" bob forward
send_and_deliver "$B" "$A" bob@stationb.test alice@stationa.test "$REPLY_ID" "Re: Packaged Station e2e" alice reply

section "Refusals"
# A peer may run only rmail.
if inb uux -r - 'testa!uname' </dev/null 2>"$EV/uux-refused.txt"; then
    link_idle
    timeout "$SESSION_TIMEOUT" docker exec "$B" systemctl start oceanmail-uucp-poll.service || true
    # testa runs uuxqt only once its side of the call has ended.
    wait_for 120 "testa uuxqt handled the uname request" ina sh -c \
        '! find /var/spool/uucp/testb -type f -name "X.*" | grep -q .'
    ina sh -c 'grep -Ei "permit|denied|not allowed" /var/log/uucp/Log' | tee "$EV/uuxqt-refused.txt" \
        || fail "testa ran or did not log refusing a non-rmail command"
fi
printf 'PASS: peers can run rmail only\n'

collect
section "PASS"
printf 'PASS: two Stations installed from .debs under systemd exchanged mail both ways over\n'
printf '      Postfix -> UUCP -> HERMES uucpd -> Mercury (lab audio loop) -> rmail -> Postfix mailbox.\n'
printf '      Evidence class: INTEGRATION. Lab channel, no radio, not on air.\n'
