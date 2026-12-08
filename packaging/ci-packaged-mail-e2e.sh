#!/usr/bin/env bash
# Two-Station mail test from the installed boat packages (INTEGRATION, lab only).
#
# Two fresh Debian 13 containers boot systemd, install the built .debs with
# apt, and are set up only with the packaged tools (oceanmail-station-setup,
# oceanmail-peer) and their /etc/default files. Mail then goes
#
#   sendmail (alice@stationa.test) -> Postfix A -> ocp pipe (oceanmail-ocp
#     enqueue) -> oceanmail-ocp.service A -> Mercury A ~ audio ~ Mercury B
#     -> oceanmail-ocp.service B -> sendmail -> Postfix B -> /var/mail/bob
#
# Then the reply goes the other way inside one call placed by A: A sends a
# second message and pulls B's queued reply in the same OCP 0.2 session
# (every call sends queued mail and pulls the peer's mail). The only lab
# substitution is the modem: both Stations reach one disposable container
# running the two pinned Mercury peers over a PulseAudio null-sink loop
# (scripts/phase4i-mercury-docker-loop.sh), so the packaged oceanmail-mercury
# and oceanmail-rigctld units are masked. No radio, no RF: this is not
# on-air or product evidence. Custody is not delivery: the far mailbox is
# checked directly.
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
MSG2_ID="<packaged-e2e-2-$RUN_ID@stationa.test>"
REPLY_ID="<packaged-e2e-reply-$RUN_ID@stationb.test>"
SPOOL=/var/spool/oceanmail/ocp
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
        docker exec "$c" journalctl -u oceanmail-ocp --no-pager -o short-precise >"$d/ocp-journal.txt" 2>&1
        docker exec "$c" sh -c "find $SPOOL -type f | sort; cat $SPOOL/state/*.jsonl $SPOOL/in/custody-given.jsonl 2>/dev/null" >"$d/ocp-spool.txt" 2>&1
        docker exec "$c" sh -c 'cat /var/log/mail.log 2>/dev/null; journalctl -u postfix@- --no-pager 2>/dev/null' >"$d/postfix.txt" 2>&1
        docker exec "$c" postqueue -p >"$d/postqueue-final.txt" 2>&1
        docker exec "$c" systemctl --no-pager status 'oceanmail-*' postfix >"$d/systemctl-status.txt" 2>&1
        docker exec "$c" sh -c 'cat /etc/oceanmail/station.conf /etc/postfix/oceanmail-transport /etc/default/oceanmail-ocp; postconf -M ocp/unix' >"$d/config.txt" 2>&1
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
        printf -- '--- %s: OCP spool, OCP journal, mailboxes\n' "$c" >&2
        docker exec "$c" sh -c "find $SPOOL -type f | sort; journalctl -u oceanmail-ocp --no-pager -o cat | tail -n 60; ls -l /var/mail; postqueue -p" >&2 2>&1 || true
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
    docker exec "$c" systemctl is-enabled oceanmail-station.service oceanmail-ocp.service \
        || fail "package did not enable its units in $c"
done

section "Set up each Station with the packaged tools"
setup_station() { # container grid domain peer peer-domain tnc-port user
    local c="$1" grid="$2" domain="$3" peer="$4" pdomain="$5" port="$6" user="$7"
    docker exec "$c" oceanmail-station-setup --grid-name "$grid" --mail-domain "$domain"
    docker exec "$c" oceanmail-peer add "$peer" --mail-domain "$pdomain"
    docker exec "$c" oceanmail-peer list | tee "$EV/peers-${grid}.txt"
    # The lab channel replaces the radio: rigctld and the packaged Mercury
    # unit stay masked, and OCP is pointed at this Station's lab modem.
    docker exec "$c" systemctl mask oceanmail-mercury.service oceanmail-rigctld.service
    docker exec "$c" sh -ec "
        printf 'OCP_TNC_PORT=$port\nOCEANMAIL_TNC_HOST=$GATEWAY\nOCP_OPTS=\"--poll-s 5 --pull-s 0\"\n' >>/etc/default/oceanmail-ocp
        printf 'OCEANMAIL_QUEUE_POLL_SECONDS=1\n' >>/etc/default/oceanmail-station
        touch /etc/oceanmail/radio.configured
        useradd --create-home --shell /usr/sbin/nologin $user
        systemctl restart oceanmail-station.service
        systemctl restart oceanmail-ocp.service"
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
    wait_for 30 "oceanmail-ocp running in $c" docker exec "$c" systemctl is-active --quiet oceanmail-ocp.service
    wait_for 30 "station API in $c" docker exec "$c" curl -fsS http://127.0.0.1:8080/api/v1/health
done
sleep 5
for c in "$A" "$B"; do
    wait_for 60 "oceanmail-ocp in $c listening on its lab modem" docker exec "$c" sh -c \
        'journalctl -u oceanmail-ocp --no-pager -o cat | grep -q ": listening"'
    docker exec "$c" ss -tnp | tee "$EV/tnc-${c#om-e2e-}.txt" | grep -q oceanmail-ocp || fail "oceanmail-ocp in $c not connected to its lab modem"
done
printf 'PASS: packaged oceanmail-ocp services connected to the lab modem\n'

# One TNC client per Station answers and places calls. Each session's end
# is logged as "teardown:"; wait until every CONNECTED has its teardown.
link_idle() {
    local c
    for c in "$A" "$B"; do
        wait_for 120 "oceanmail-ocp in $c finished the previous link" docker exec "$c" sh -c \
            '[ "$(journalctl -u oceanmail-ocp --no-pager -o cat | grep -c "CONNECTED ")" -le "$(journalctl -u oceanmail-ocp --no-pager -o cat | grep -c "teardown:")" ]'
    done
    sleep 10 # the lab modem needs ~10 s to tear a link down
}

submit() { # container from to msgid subject tag
    docker exec -i "$1" /usr/sbin/sendmail -i -f "$2" "$3" <<EOF
From: <$2>
To: <$3>
Date: $(date -Ru)
Message-ID: $4
Subject: $5
MIME-Version: 1.0
Content-Type: text/plain; charset=UTF-8

OceanMail packaged-Station INTEGRATION test $RUN_ID ($6).
Lab channel only. Not on air.
EOF
}

# Postfix hands the message to the ocp pipe, which queues one item file.
queued() { # container peer count
    docker exec "$1" sh -c "[ \"\$(find $SPOOL/out/$2 -maxdepth 1 -type f ! -name '.*' | wc -l)\" -ge $3 ]"
}

queue_empty() { # container peer
    ! docker exec "$1" sh -c "find $SPOOL/out/$2 -maxdepth 1 -type f ! -name '.*'" | grep -q .
}

evidence_left_postfix() { # container recipient tag
    docker exec "$1" curl -fsS http://127.0.0.1:8080/api/v1/queues/outbound/history >"$EV/history-$3.json"
    python3 - "$EV/history-$3.json" "$2" <<'PY' || fail "Station evidence did not record left_postfix_queue ($3)"
import json, sys
hist = json.load(open(sys.argv[1]))
jobs = [j for j in hist["jobs"] if any(r.get("address") == sys.argv[2] for r in j["recipients"])]
assert jobs, "no job for recipient"
assert any(j["evidence_state"] == "left_postfix_queue" for j in jobs), [j["evidence_state"] for j in jobs]
print("Station evidence:", [(j["queue_id"], j["evidence_state"]) for j in jobs])
PY
}

calls_by() { # container: completed caller sessions
    docker exec "$1" sh -c 'journalctl -u oceanmail-ocp --no-pager -o cat | grep -c "call [a-z0-9-]*: rc="' || true
}

section "forward: alice@stationa.test -> bob@stationb.test"
# A's link is stopped so the message provably waits in the OCP queue, and
# Postfix is held so the Station observer sees it first (it polls each second).
ina systemctl stop oceanmail-ocp.service
ina sh -ec 'postconf -e "defer_transports = ocp"; postfix reload' >/dev/null
submit "$A" alice@stationa.test bob@stationb.test "$MSG_ID" "Packaged Station e2e" forward
wait_for 30 "Station observer saw the message in Postfix (forward)" ina sh -c \
    "curl -fsS http://127.0.0.1:8080/api/v1/queues/outbound/history | grep -q bob@stationb.test"
ina sh -ec 'postconf -e "defer_transports ="; postfix reload; postqueue -f' >/dev/null
wait_for 60 "Postfix handed the message to the OCP queue (forward)" queued "$A" testb 1
ina sh -c "ls -l $SPOOL/out/testb" | tee "$EV/ocp-queued-forward.txt"
if inb grep -qs "$MSG_ID" /var/mail/bob; then fail "mail delivered before any OCP call (forward)"; fi
link_idle
t0=$SECONDS
ina systemctl start oceanmail-ocp.service
wait_for "$SESSION_TIMEOUT" "far-side mailbox has $MSG_ID (forward)" inb grep -q "$MSG_ID" /var/mail/bob
printf 'OCP call and hand-off took %ss\n' "$((SECONDS - t0))" | tee "$EV/session-seconds-forward.txt"
wait_for 120 "A recorded custody and moved the item to sent (forward)" queue_empty "$A" testb
evidence_left_postfix "$A" bob@stationb.test forward
printf 'PASS (forward): far-side mailbox holds %s; sender Station recorded only left_postfix_queue\n' "$MSG_ID"

section "two-way: one call from A sends a second message and pulls B's reply"
link_idle
# B answers calls but never places one (poll far longer than this test), so
# its reply can only reach A by being pulled during A's call.
inb sh -ec "sed -i 's/^OCP_OPTS=.*/OCP_OPTS=\"--poll-s 100000 --pull-s 0\"/' /etc/default/oceanmail-ocp
            systemctl restart oceanmail-ocp.service"
wait_for 60 "oceanmail-ocp in B listening again" inb sh -c \
    '[ "$(journalctl -u oceanmail-ocp --no-pager -o cat | grep -c ": listening")" -ge 2 ]'
ina systemctl stop oceanmail-ocp.service
submit "$B" bob@stationb.test alice@stationa.test "$REPLY_ID" "Re: Packaged Station e2e" reply
wait_for 60 "B queued the reply for A" queued "$B" testa 1
CALLS_BEFORE="$(calls_by "$A")"
submit "$A" alice@stationa.test bob@stationb.test "$MSG2_ID" "Packaged Station e2e 2" second
wait_for 60 "A queued the second message" queued "$A" testb 1
sleep 5
if ina grep -qs "$REPLY_ID" /var/mail/alice; then fail "reply delivered before A called"; fi
t0=$SECONDS
ina systemctl start oceanmail-ocp.service
wait_for "$SESSION_TIMEOUT" "far-side mailbox has $MSG2_ID (second)" inb grep -q "$MSG2_ID" /var/mail/bob
wait_for 120 "A's mailbox has the pulled reply $REPLY_ID" ina grep -q "$REPLY_ID" /var/mail/alice
printf 'two-way call and hand-offs took %ss\n' "$((SECONDS - t0))" | tee "$EV/session-seconds-two-way.txt"
CALLS_AFTER="$(calls_by "$A")"
[ "$((CALLS_AFTER - CALLS_BEFORE))" = 1 ] || fail "expected one call from A, saw $((CALLS_AFTER - CALLS_BEFORE))"
[ "$(calls_by "$B")" = 0 ] || fail "B placed a call; the reply must come back inside A's call"
ina sh -c 'journalctl -u oceanmail-ocp --no-pager -o cat | grep "call testb: "' | tee "$EV/two-way-call.txt"
tail -n 2 "$EV/two-way-call.txt" | grep -q "pulled 1" || fail "A's call did not report pulling the reply"
wait_for 120 "B moved the reply to sent after A's custody" queue_empty "$B" testa
printf 'PASS (two-way): one call from A delivered %s to bob and pulled %s to alice\n' "$MSG2_ID" "$REPLY_ID"

section "Refusals"
if ina /usr/bin/oceanmail-ocp enqueue "$SPOOL" nopeer alice@stationa.test bob@stationb.test </dev/null 2>"$EV/enqueue-refused.txt"; then
    fail "enqueue accepted mail for an unknown peer"
fi
if printf 'x\n' | docker exec -i "$A" /usr/bin/oceanmail-ocp enqueue "$SPOOL" testb alice@stationa.test -oQ/tmp 2>>"$EV/enqueue-refused.txt"; then
    fail "enqueue accepted an option-shaped recipient"
fi
printf 'PASS: enqueue refuses unknown peers and option-shaped recipients\n'

collect
section "PASS"
printf 'PASS: two Stations installed from .debs under systemd exchanged mail both ways over\n'
printf '      Postfix -> OCP 0.2 (oceanmail-ocp) -> Mercury (lab audio loop) -> Postfix mailbox,\n'
printf '      the reply pulled inside the caller session. Evidence class: INTEGRATION.\n'
printf '      Lab channel, no radio, not on air.\n'
