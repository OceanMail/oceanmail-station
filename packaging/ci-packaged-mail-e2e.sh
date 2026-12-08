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
# Counted per boot (-b): the journal is persistent across the power cut.
link_idle() {
    local c
    for c in "$A" "$B"; do
        wait_for 60 "uucpd in $c finished the previous link" docker exec "$c" sh -c \
            '[ "$(journalctl -b -u oceanmail-uucpd --no-pager -o cat | grep -c "TNC: CONNECTED")" -le "$(journalctl -b -u oceanmail-uucpd --no-pager -o cat | grep -c "Connection cleanup complete")" ]'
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

section "Least privilege"
for c in "$A" "$B"; do
    u="$(docker exec "$c" ps -o user= -C uucpd | head -n1 | tr -d ' ')"
    [ "$u" = uucp ] || fail "uucpd in $c runs as '$u', expected uucp"
done
ina grep -q 'Incoming call (login uucp' /var/log/uucp/Log \
    || fail "incoming uucico on testa did not run as uucp"
printf 'PASS: uucpd and the uucico/uuxqt/rmail it starts run as uucp, not root\n'
# Either uuxqt may run an incoming rmail: the one uucpd's uucico starts, or
# the poll pass's own. Deliver through rmail under each unit's exact
# credentials and sandbox, read back from the installed unit.
for unit in oceanmail-uucpd oceanmail-uucp-poll; do
    props="$(ina systemctl show -P SupplementaryGroups "$unit.service")"
    nnp="$(ina systemctl show -P NoNewPrivileges "$unit.service")"
    mid="<creds-$unit-$RUN_ID@stationb.test>"
    printf 'From bob@stationb.test  %s\nMessage-ID: %s\nSubject: credentials %s\n\nlab\n' \
        "$(date -u '+%a %b %e %H:%M:%S %Y')" "$mid" "$unit" \
        | docker exec -i "$A" systemd-run --quiet --wait --pipe --collect \
            -p User=uucp -p Group=uucp -p "SupplementaryGroups=$props" -p "NoNewPrivileges=$nnp" \
            -p PrivateTmp=yes -p ProtectHome=yes -p RuntimeMaxSec=60 \
            /usr/lib/oceanmail/rmail alice@stationa.test \
        || fail "rmail under $unit credentials failed"
    wait_for 30 "rmail under $unit credentials delivered" ina grep -qF "$mid" /var/mail/alice
done
printf 'PASS: rmail delivers under both units that can run it (uucpd, poll timer)\n'

section "Administrator health check"
for c in "$A" "$B"; do
    docker exec "$c" oceanmail-station-doctor | tee "$EV/doctor-${c#om-e2e-}.txt" \
        || fail "oceanmail-station-doctor reported a problem on $c"
done
grep -q '^OK    no mail waiting in UUCP' "$EV/doctor-testa.txt" || fail "doctor did not report an empty UUCP queue"
grep -q '^OK    peer testb carries mail for stationb.test' "$EV/doctor-testa.txt" || fail "doctor did not list the peer"
grep -q '^OK    uucpd connected to the Mercury TNC' "$EV/doctor-testa.txt" || fail "doctor did not see uucpd on the lab modem"
# A Station with a stopped service must FAIL, not pass.
inb systemctl stop oceanmail-station.service
if inb oceanmail-station-doctor >"$EV/doctor-testb-stopped.txt" 2>&1; then
    fail "doctor passed with the Station service stopped"
fi
grep -q '^FAIL  Station service' "$EV/doctor-testb-stopped.txt" || fail "doctor did not name the stopped service"
inb systemctl start oceanmail-station.service
printf 'PASS: oceanmail-station-doctor passes a working Station and fails a broken one\n'

section "Power cut with mail waiting in UUCP"
# ADR: abrupt power removal is a supported operating condition. Queue mail
# for testb, cut testa's power (SIGKILL to the whole container, no shutdown),
# boot it again, and check nothing was lost and the mail still goes.
PC_ID="<packaged-e2e-powercut-$RUN_ID@stationa.test>"
# Cut power with no link up: this checks the stored queue, not a call cut
# mid-transfer (counts per boot, so a cut link would also never balance).
link_idle
ina systemctl stop oceanmail-uucp-poll.timer
# Hold the uucp transport until the observer has recorded this queue ID
# (it polls once a second), as send_and_deliver does.
ina sh -ec 'postconf -e "defer_transports = uucp"; postfix reload' >/dev/null
docker exec -i "$A" /usr/sbin/sendmail -i -f alice@stationa.test bob@stationb.test <<EOF
From: <alice@stationa.test>
To: <bob@stationb.test>
Date: $(date -Ru)
Message-ID: $PC_ID
Subject: Power cut

Queued in UUCP when the Station lost power. Lab channel only.
EOF
# Bind the evidence to this message: its own Postfix queue ID, not any
# older record for the same recipient. journalctl -o cat prints only the
# message ("QUEUEID: message-id=..."); mail.log lines carry a prefix.
pc_qid() {
    { ina sh -c 'journalctl --no-pager -o cat 2>/dev/null; cat /var/log/mail.log 2>/dev/null; true' \
        | grep -F "message-id=$PC_ID" \
        | sed -n 's/^\(.*[: ]\)\{0,1\}\([0-9A-Za-z]\{5,\}\): message-id=.*/\2/p' | head -n 1; } || true
}
pc_qid_known() { [ -n "$(pc_qid)" ]; }
wait_for 30 "Postfix logged the power-cut mail's queue ID" pc_qid_known
PC_QID="$(pc_qid)"
[ -n "$PC_QID" ] || fail "no Postfix queue ID for the power-cut mail"
printf '%s\n' "$PC_QID" >"$EV/powercut-queue-id.txt"
pc_job_state() { # evidence state of the power-cut job, by queue ID (exit 1 if absent)
    ina curl -fsS http://127.0.0.1:8080/api/v1/queues/outbound/history | python3 -c '
import json, sys
jobs = [j for j in json.load(sys.stdin)["jobs"] if j["queue_id"] == sys.argv[1]]
print(jobs[0]["evidence_state"] if jobs else "")
sys.exit(0 if jobs else 1)' "$PC_QID"
}
pc_job_seen() { pc_job_state >/dev/null; }
pc_job_left() { [ "$(pc_job_state || true)" = left_postfix_queue ]; }
wait_for 30 "Station observer saw the power-cut mail ($PC_QID) in Postfix" pc_job_seen
ina sh -ec 'postconf -e "defer_transports ="; postfix reload; postqueue -f' >/dev/null
wait_for 60 "power-cut mail handed to UUCP" ina sh -c 'find /var/spool/uucp -type f -name "C.*" | grep -q .'
wait_for 30 "Station observer saw the power-cut mail ($PC_QID) leave Postfix" pc_job_left
ina sh -c 'find /var/spool/uucp -type f -name "C.*"' >"$EV/powercut-before.txt"
docker kill "$A" >/dev/null
docker start "$A" >/dev/null
wait_for 90 "systemd back in $A after the power cut" ina sh -c 'systemctl is-system-running 2>/dev/null | grep -Eq "running|degraded"'
wait_for 60 "Station API back after the power cut" ina curl -fsS http://127.0.0.1:8080/api/v1/health
wait_for 60 "uucpd back after the power cut" ina systemctl is-active --quiet oceanmail-uucpd.service
ina systemctl is-active --quiet oceanmail-uucp-poll.timer || fail "call timer not running after the power cut"
ina sh -c 'find /var/spool/uucp -type f -name "C.*"' >"$EV/powercut-after.txt"
cmp -s "$EV/powercut-before.txt" "$EV/powercut-after.txt" || fail "UUCP job changed across the power cut"
ina sh -c "curl -fsS http://127.0.0.1:8080/api/v1/queues/outbound/history" >"$EV/powercut-history.json"
pc_job_left || fail "Station evidence for the power-cut mail ($PC_QID) lost across the power cut"
sleep 5
link_idle
timeout "$SESSION_TIMEOUT" docker exec "$A" systemctl start oceanmail-uucp-poll.service \
    || fail "poll after the power cut failed"
wait_for 120 "far-side mailbox has the power-cut mail" inb grep -qF "$PC_ID" /var/mail/bob
printf 'PASS: mail queued in UUCP survived a power cut and was delivered after boot\n'

section "Package lifecycle: remove, reinstall, admin choices kept"
ina sh -ec 'apt-get remove -y -q oceanmail-station-mail' >"$EV/lifecycle-remove.log" 2>&1 \
    || fail "apt-get remove oceanmail-station-mail failed"
ina test ! -e /usr/lib/systemd/system/oceanmail-uucp-poll.timer || fail "timer unit left after remove"
ina test -f /etc/oceanmail/station.conf || fail "remove deleted the Station's setup"
ina sh -ec 'apt-get install -y -q --no-install-recommends /debs/oceanmail-station-mail_*.deb' \
    >"$EV/lifecycle-reinstall.log" 2>&1 || fail "reinstall of oceanmail-station-mail failed"
[ "$(ina systemctl is-enabled oceanmail-uucp-poll.timer)" = enabled ] || fail "timer not enabled after remove + reinstall"
ina systemctl is-active --quiet oceanmail-uucp-poll.timer || fail "timer not running after remove + reinstall"
ina oceanmail-station-doctor --quiet >"$EV/doctor-testa-reinstalled.txt" || fail "doctor failed after reinstall"
# An administrator who turned the timer off keeps it off across a reinstall.
inb systemctl disable --now oceanmail-uucp-poll.timer >/dev/null 2>&1
inb sh -ec 'apt-get install -y -q --reinstall --no-install-recommends /debs/oceanmail-station-mail_*.deb' \
    >"$EV/lifecycle-reinstall-b.log" 2>&1 || fail "reinstall on testb failed"
[ "$(inb systemctl is-enabled oceanmail-uucp-poll.timer)" = disabled ] || fail "reinstall re-enabled a timer the admin disabled"
# The Station service the same way: remove both packages, reinstall.
inb sh -ec 'apt-get remove -y -q oceanmail-station-mail oceanmail-station' >"$EV/lifecycle-remove-b.log" 2>&1 \
    || fail "apt-get remove oceanmail-station failed"
inb test -d /var/lib/oceanmail-station || fail "remove deleted the Station's state"
inb sh -ec 'apt-get install -y -q --no-install-recommends /debs/oceanmail-station_*.deb /debs/oceanmail-station-mail_*.deb' \
    >"$EV/lifecycle-reinstall-b2.log" 2>&1 || fail "reinstall of oceanmail-station failed"
[ "$(inb systemctl is-enabled oceanmail-station.service)" = enabled ] || fail "Station service not enabled after remove + reinstall"
wait_for 30 "Station service back after reinstall" inb curl -fsS http://127.0.0.1:8080/api/v1/health
[ "$(inb systemctl is-enabled oceanmail-uucp-poll.timer)" = disabled ] || fail "timer state lost across remove + reinstall"
printf 'PASS: remove keeps setup and state; reinstall restores enabled units and keeps disabled ones off\n'

collect
section "PASS"
printf 'PASS: two Stations installed from .debs under systemd exchanged mail both ways over\n'
printf '      Postfix -> UUCP -> HERMES uucpd -> Mercury (lab audio loop) -> rmail -> Postfix mailbox.\n'
printf '      Evidence class: INTEGRATION. Lab channel, no radio, not on air.\n'
