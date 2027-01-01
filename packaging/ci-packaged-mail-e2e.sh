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
# (every call sends queued mail and pulls the peer's mail). A second such
# call is cut by SIGKILL to every Station service on both sides, which then
# restart (station #201). The only lab
# substitution is the modem: both Stations reach one disposable container
# running the two pinned Mercury peers over a PulseAudio null-sink loop
# (scripts/phase4i-mercury-docker-loop.sh), so the packaged oceanmail-mercury
# and oceanmail-rigctld units are masked. No radio, no RF: this is not
# on-air or product evidence. Custody is not delivery: the far mailbox is
# checked directly. Before any mail, B's link is started once with a stub in
# place of the pinned Mercury and must refuse it (TRN-2, station #727).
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
A=om-e2e-tsta
B=om-e2e-tstb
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
        docker exec "$c" sh -c "find $SPOOL -type f | sort; cat $SPOOL/state/*.jsonl 2>/dev/null" >"$d/ocp-spool.txt" 2>&1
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
        oceanmail-station oceanmail-station-mail oceanmail-station-radio mercury postfix \
        | tee "$EV/installed-${c#om-e2e-}.txt"
    docker exec "$c" systemctl is-enabled oceanmail-station.service oceanmail-ocp.service \
        || fail "package did not enable its units in $c"
done

section "Set up each Station with the packaged tools"
# Loopback diagnostic routes need a station_status_read credential (#116):
# one laboratory token for this run, installed for the service user only.
# shellcheck source=scripts/lab-auth.sh
. "$REPO_ROOT/scripts/lab-auth.sh"
LAB_TOKEN="$(lab_auth_new_token)"
LAB_AUTH="Authorization: Bearer $LAB_TOKEN"
setup_station() { # container grid domain peer peer-domain tnc-port user
    local c="$1" grid="$2" domain="$3" peer="$4" pdomain="$5" port="$6" user="$7"
    docker exec "$c" oceanmail-station-setup --grid-name "$grid" --mail-domain "$domain"
    docker exec "$c" oceanmail-peer add "$peer" --mail-domain "$pdomain"
    docker exec "$c" oceanmail-peer list | tee "$EV/peers-${grid}.txt"
    # The lab channel replaces the radio: rigctld and the packaged Mercury
    # unit stay masked, and OCP is pointed at this Station's lab modem.
    docker exec "$c" systemctl mask oceanmail-mercury.service oceanmail-rigctld.service
    # outbound_evidence_read: the forward trail check (station #113).
    lab_auth_json "$LAB_TOKEN" station_status_read outbound_evidence_read | docker exec -i "$c" \
        install -o oceanmail -g oceanmail -m 0600 /dev/stdin /etc/oceanmail/lab-auth.json
    docker exec "$c" sh -ec "
        printf 'OCP_TNC_PORT=$port\nOCEANMAIL_TNC_HOST=$GATEWAY\nOCP_OPTS=\"--poll-s 5 --pull-s 0\"\nOCEANMAIL_LAB_MODE=1\nOCP_PEER_AUTH=prefer\nOCEANMAIL_ROUTE_BACKOFF_BASE_SECS=2\nOCEANMAIL_ROUTE_BACKOFF_CAP_SECS=10\n' >>/etc/default/oceanmail-ocp
        printf 'OCEANMAIL_QUEUE_POLL_SECONDS=1\nOCEANMAIL_LAB_MODE=1\nOCEANMAIL_LAB_AUTH_FILE=/etc/oceanmail/lab-auth.json\n' >>/etc/default/oceanmail-station
        touch /etc/oceanmail/radio.configured
        useradd --create-home --shell /usr/sbin/nologin $user
        systemctl restart oceanmail-station.service
        systemctl restart oceanmail-ocp.service"
}
# A name the Server would refuse is refused here, and nothing is written.
if ina oceanmail-station-setup --grid-name boat1 --mail-domain stationa.test 2>"$EV/name-refused.txt"; then
    fail "setup accepted the name boat1, which the Server refuses"
fi
grep -q "'boat1' is refused: a Station name is" "$EV/name-refused.txt" || fail "setup did not say what a Station name is"
if ina test -e /etc/oceanmail/station.conf; then fail "a refused name still wrote station.conf"; fi
setup_station "$A" TSTA stationa.test tstb stationb.test 8300 alice
setup_station "$B" tstb stationb.test tsta stationa.test 8400 bob
ina oceanmail-station-setup --show | grep -qx 'grid_name=tsta' || fail "grid name not normalised to lowercase"
if ina oceanmail-station-setup --grid-name kslw --mail-domain stationa.test 2>"$EV/rename-refused.txt"; then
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
    if docker exec "$c" curl -fsS http://127.0.0.1:8080/api/v1/station >/dev/null 2>&1; then
        fail "loopback diagnostic route in $c answered without a credential"
    fi
    docker exec "$c" curl -fsS -H "$LAB_AUTH" http://127.0.0.1:8080/api/v1/station >/dev/null \
        || fail "laboratory status credential refused in $c"
done
sleep 5
for c in "$A" "$B"; do
    wait_for 60 "oceanmail-ocp in $c listening on its lab modem" docker exec "$c" sh -c \
        'journalctl -u oceanmail-ocp --no-pager -o cat | grep -q ": listening"'
    docker exec "$c" ss -tnp | tee "$EV/tnc-${c#om-e2e-}.txt" | grep -q oceanmail-ocp || fail "oceanmail-ocp in $c not connected to its lab modem"
done
for c in "$A" "$B"; do
    # Station #205: the installed Mercury is the pinned build (version, git,
    # mode table); the unit's ExecStartPre ran the same check at start.
    docker exec "$c" oceanmail-ocp mercury-check /usr/bin/mercury | tee "$EV/mercury-check-${c#om-e2e-}.txt" \
        || fail "installed Mercury in $c does not match packaging/mercury-pin.txt"
    docker exec "$c" sh -c 'journalctl -u oceanmail-ocp --no-pager -o cat | grep -q "matches the pin"' \
        || fail "oceanmail-ocp.service in $c did not run the Mercury pin check at start"
done
printf 'PASS: packaged oceanmail-ocp services connected to the lab modem\n'
# Station #774: the packaged link uses the Station database by default (no
# --state-db in OCP_OPTS above). Route admission and the lease per call are
# on, as is the departed-account guard (#773), and the file is the
# Station's, readable by oceanmail alone. The lab
# backoff above (2 s, at most 10 s) keeps the calls the kill and power-cut
# steps break from holding up the next ones.
for c in "$A" "$B"; do
    docker exec "$c" sh -c 'journalctl -u oceanmail-ocp --no-pager -o cat | grep -E "route admission: |lease per call: |departed accounts: "' \
        | tee "$EV/state-db-${c#om-e2e-}.txt"
    grep -q 'route admission: on, .*(/var/lib/oceanmail-station/station.db)' "$EV/state-db-${c#om-e2e-}.txt" \
        || fail "oceanmail-ocp in $c did not start with route admission on the Station database"
    grep -q 'lease per call: on' "$EV/state-db-${c#om-e2e-}.txt" \
        || fail "oceanmail-ocp in $c did not start with the lease per call on"
    grep -q 'departed accounts: on (/var/lib/oceanmail-station/station.db)' "$EV/state-db-${c#om-e2e-}.txt" \
        || fail "oceanmail-ocp in $c did not start with the departed-account guard on"
    docker exec "$c" stat -c '%a %U:%G %n' /var/lib/oceanmail-station /var/lib/oceanmail-station/station.db \
        | tee "$EV/state-db-mode-${c#om-e2e-}.txt"
    grep -qx '750 oceanmail:oceanmail /var/lib/oceanmail-station' "$EV/state-db-mode-${c#om-e2e-}.txt" \
        || fail "the Station database directory in $c is not 0750 oceanmail:oceanmail"
    grep -Eqx '6[0-4][0-4] oceanmail:oceanmail /var/lib/oceanmail-station/station.db' "$EV/state-db-mode-${c#om-e2e-}.txt" \
        || fail "the Station database in $c is not owned by oceanmail"
done
printf 'PASS: the packaged link uses the Station database by default (route admission, lease and departed-account guard on)\n'

section "TRN-2: the packaged link refuses a Mercury build that is not the pin"
# Station #727: in B, /usr/bin/mercury becomes another build (a stub whose
# -V names another version and git hash; any other call is the pinned
# binary). The packaged Mercury unit is masked here, so only the link's
# ExecStartPre runs it. The unit must fail there, and the journal must name
# the found and the pinned version and hash. Then the pinned build is put
# back and the link must start again before any mail step.
STUB_VERSION=1.9.99
STUB_GIT=0badc0de
PIN_VERSION="$(sed -n 's/^version //p' "$REPO_ROOT/packaging/mercury-pin.txt")"
PIN_GIT="$(sed -n 's/^git //p' "$REPO_ROOT/packaging/mercury-pin.txt")"
if [ -z "$PIN_VERSION" ] || [ -z "$PIN_GIT" ]; then fail "no version or git line in packaging/mercury-pin.txt"; fi
inb mv /usr/bin/mercury /usr/bin/mercury.pinned
docker exec -i "$B" install -m 0755 /dev/stdin /usr/bin/mercury <<EOF
#!/bin/sh
# Lab stub (station #727): a Mercury build that is not the pin.
if [ "\$1" = -V ]; then echo "Rhizomatica Mercury Version $STUB_VERSION (git $STUB_GIT)"; exit 0; fi
exec /usr/bin/mercury.pinned "\$@"
EOF
# The journal is read from the next whole second on, and the restart comes
# after it: --since @N includes all of second N (Tyrol's N1 on #729).
REFUSE_SINCE="$(($(inb date +%s) + 1))"
sleep 1
# The start fails at ExecStartPre; Restart=always then keeps retrying it.
if inb systemctl restart oceanmail-ocp.service 2>"$EV/mercury-check-refusal-restart.txt"; then
    printf 'systemctl restart reported success; the journal decides below\n' >>"$EV/mercury-check-refusal-restart.txt"
fi
refused() {
    inb journalctl -u oceanmail-ocp --since "@$REFUSE_SINCE" --no-pager -o cat \
        | grep -F 'mercury-check: Mercury at /usr/bin/mercury is not the pinned build' \
        | grep -F "version $STUB_VERSION (pinned $PIN_VERSION)" \
        | grep -qF "git $STUB_GIT (pinned $PIN_GIT)"
}
wait_for 30 "oceanmail-ocp.service in B refused the stub Mercury build" refused
inb journalctl -u oceanmail-ocp --since "@$REFUSE_SINCE" --no-pager -o short-precise \
    >"$EV/mercury-check-refusal.txt" 2>&1
cat "$EV/mercury-check-refusal.txt"
grep -qF "version $STUB_VERSION (pinned $PIN_VERSION)" "$EV/mercury-check-refusal.txt" \
    || fail "refusal does not name the found and the pinned version"
grep -qF "git $STUB_GIT (pinned $PIN_GIT)" "$EV/mercury-check-refusal.txt" \
    || fail "refusal does not name the found and the pinned git hash"
grep -qF 'Control process exited, code=exited, status=1/FAILURE' "$EV/mercury-check-refusal.txt" \
    || fail "oceanmail-ocp.service in B did not fail at ExecStartPre"
if grep -qF ': listening' "$EV/mercury-check-refusal.txt"; then
    fail "oceanmail-ocp in B started its link with a Mercury build that is not the pin"
fi
if inb systemctl is-active --quiet oceanmail-ocp.service; then
    fail "oceanmail-ocp.service in B is active with a Mercury build that is not the pin"
fi
printf 'PASS: oceanmail-ocp.service refused Mercury %s (git %s), pinned %s (git %s)\n' \
    "$STUB_VERSION" "$STUB_GIT" "$PIN_VERSION" "$PIN_GIT"
inb mv -f /usr/bin/mercury.pinned /usr/bin/mercury
RESTORE_SINCE="$(($(inb date +%s) + 1))"
sleep 1
inb systemctl reset-failed oceanmail-ocp.service || true
inb systemctl restart oceanmail-ocp.service
# Cally's note on #727: the restarted unit must be active before any mail
# step, so a refusal that sticks fails here and not later.
wait_for 30 "oceanmail-ocp.service in B active again with the pinned Mercury" \
    inb systemctl is-active --quiet oceanmail-ocp.service
wait_for 60 "oceanmail-ocp in B listening again with the pinned Mercury" inb sh -c \
    "journalctl -u oceanmail-ocp --since @$RESTORE_SINCE --no-pager -o cat | grep -q ': listening'"
inb sh -c "journalctl -u oceanmail-ocp --since @$RESTORE_SINCE --no-pager -o cat | grep -q 'matches the pin'" \
    || fail "oceanmail-ocp.service in B did not run the Mercury pin check on restart"
inb oceanmail-ocp mercury-check /usr/bin/mercury >>"$EV/mercury-check-refusal.txt" \
    || fail "the pinned Mercury in B no longer matches packaging/mercury-pin.txt"
printf 'PASS: with the pinned Mercury back, oceanmail-ocp.service in B started again\n'

# One TNC client per Station answers and places calls. Each session's end
# is logged as "teardown:"; wait until every CONNECTED has its teardown.
# Counted per boot (-b): the journal is persistent across the power cut.
# And since the unit's last start: a link cut by SIGKILL (station #201)
# never logs its teardown.
link_idle() {
    local c
    for c in "$A" "$B"; do
        wait_for 120 "oceanmail-ocp in $c finished the previous link" docker exec "$c" sh -c \
            'journalctl -b -u oceanmail-ocp --no-pager -o cat | awk "/Starting oceanmail-ocp.service/ { c = 0; t = 0 } /CONNECTED / { c++ } /teardown:/ { t++ } END { exit !(c <= t) }"'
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
    docker exec "$1" curl -fsS -H "$LAB_AUTH" http://127.0.0.1:8080/api/v1/queues/outbound/history >"$EV/history-$3.json"
    python3 - "$EV/history-$3.json" "$2" <<'PY' || fail "Station evidence did not record left_postfix_queue ($3)"
import json, sys
hist = json.load(open(sys.argv[1]))
jobs = [j for j in hist["jobs"] if any(r.get("address") == sys.argv[2] for r in j["recipients"])]
assert jobs, "no job for recipient"
assert any(j["evidence_state"] == "left_postfix_queue" for j in jobs), [j["evidence_state"] for j in jobs]
print("Station evidence:", [(j["queue_id"], j["evidence_state"]) for j in jobs])
PY
}

# Station #113: the forward job's observation, as the Station recorded it from
# postqueue -j (observation id and queue id), one line each. A message sent
# with sendmail first sits in maildrop under one queue id, and pickup queues
# it again under a new one. The observer may see both. The maildrop id never
# reaches a transport, so a job last seen in maildrop is not the forward job.
forward_job() { # container recipient
    docker exec "$1" curl -fsS -H "$LAB_AUTH" http://127.0.0.1:8080/api/v1/queues/outbound/history \
        | python3 -c '
import json, sys
jobs = [j for j in json.load(sys.stdin)["jobs"] if any(r.get("address") == sys.argv[1] for r in j["recipients"])
        and j.get("last_queue_name") != "maildrop"]
assert len(jobs) == 1, jobs
print(jobs[0]["observation_id"]); print(jobs[0]["queue_id"])' "$2"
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
# Wait for the job after pickup, not just any job for bob: the maildrop job
# can be seen first, and once the hold is lifted the pickup job may leave
# Postfix before the observer's next poll (station #583).
wait_for 30 "Station observer saw the message in Postfix after pickup (forward)" \
    forward_job "$A" bob@stationb.test
ina sh -ec 'postconf -e "defer_transports ="; postfix reload; postqueue -f' >/dev/null
wait_for 60 "Postfix handed the message to the OCP queue (forward)" queued "$A" tstb 1
ina sh -c "ls -la $SPOOL/out/tstb" | tee "$EV/ocp-queued-forward.txt"
# Station #113 AC 1: the queue id Postfix's pipe passed (${queue_id}, kept in
# .NAME.qid) is the queue id of the postqueue -j observation. If not, stop.
FWD_OBS="$(forward_job "$A" bob@stationb.test | sed -n 1p)"
FWD_QID="$(forward_job "$A" bob@stationb.test | sed -n 2p)"
PIPE_QID="$(ina sh -c "cat $SPOOL/out/tstb/.*.qid")"
printf 'observation %s\npostqueue -j queue_id %s\npipe queue_id %s\n' "$FWD_OBS" "$FWD_QID" "$PIPE_QID" \
    | tee "$EV/queue-id-forward.txt"
if [ -z "$PIPE_QID" ] || [ "$PIPE_QID" != "$FWD_QID" ]; then
    fail "pipe queue_id ($PIPE_QID) is not the observed postqueue -j queue_id ($FWD_QID)"
fi
if inb grep -qs "$MSG_ID" /var/mail/bob; then fail "mail delivered before any OCP call (forward)"; fi
link_idle
t0=$SECONDS
ina systemctl start oceanmail-ocp.service
wait_for "$SESSION_TIMEOUT" "far-side mailbox has $MSG_ID (forward)" inb grep -q "$MSG_ID" /var/mail/bob
printf 'OCP call and hand-off took %ss\n' "$((SECONDS - t0))" | tee "$EV/session-seconds-forward.txt"
wait_for 120 "A recorded custody and moved the item to sent (forward)" queue_empty "$A" tstb
evidence_left_postfix "$A" bob@stationb.test forward
# Station #113: the observation's trail now has the OCP custody step, joined
# on that queue id (no Message-ID is recorded for the observation).
ina curl -fsS -H "$LAB_AUTH" "http://127.0.0.1:8080/api/v1/messages/$FWD_OBS/evidence" >"$EV/trail-forward.json"
python3 - "$EV/trail-forward.json" "$FWD_QID" <<'PY' || fail "trail has no OCP custody step joined by queue id (forward)"
import json, sys
t = json.load(open(sys.argv[1]))
assert t["postfix_queue_id"] == sys.argv[2], t["postfix_queue_id"]
s = next(s for s in t["steps"] if s["step"] == "ocp_custody_received_by_next_hop")
assert s["recorded"], s
assert any(r["joined_by"] == "queue_id" and r["status"] == 0 for r in s["records"]), s["records"]
print("trail:", t["strongest_recorded_step"], [(r["joined_by"], r["status"]) for r in s["records"]])
PY
printf 'PASS (forward): far-side mailbox holds %s; trail joins the OCP custody by Postfix queue id %s\n' "$MSG_ID" "$FWD_QID"

section "two-way: one call from A sends a second message and pulls B's reply"
link_idle
# B answers calls but never places one (poll far longer than this test), so
# its reply can only reach A by being pulled during A's call.
# Only a ": listening" logged after this restart counts: B's journal already
# has one from each earlier start, the TRN-2 section's included (station #744).
TWOWAY_SINCE="$(($(inb date +%s) + 1))"
sleep 1
inb sh -ec "sed -i 's/^OCP_OPTS=.*/OCP_OPTS=\"--poll-s 100000 --pull-s 0\"/' /etc/default/oceanmail-ocp
            systemctl restart oceanmail-ocp.service"
wait_for 60 "oceanmail-ocp in B listening again" inb sh -c \
    "journalctl -u oceanmail-ocp --since @$TWOWAY_SINCE --no-pager -o cat | grep -q ': listening'"
ina systemctl stop oceanmail-ocp.service
submit "$B" bob@stationb.test alice@stationa.test "$REPLY_ID" "Re: Packaged Station e2e" reply
wait_for 60 "B queued the reply for A" queued "$B" tsta 1
CALLS_BEFORE="$(calls_by "$A")"
submit "$A" alice@stationa.test bob@stationb.test "$MSG2_ID" "Packaged Station e2e 2" second
wait_for 60 "A queued the second message" queued "$A" tstb 1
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
ina sh -c 'journalctl -u oceanmail-ocp --no-pager -o cat | grep "call tstb: "' | tee "$EV/two-way-call.txt"
tail -n 2 "$EV/two-way-call.txt" | grep -q "pulled 1" || fail "A's call did not report pulling the reply"
wait_for 120 "B moved the reply to sent after A's custody" queue_empty "$B" tsta
printf 'PASS (two-way): one call from A delivered %s to bob and pulled %s to alice\n' "$MSG2_ID" "$REPLY_ID"

section "Kill -9 of every Station service during a two-way session"
# Station #201 (pre-RF gate G-4, STO-6, ADR-010): SIGKILL every Station
# service on both Stations (the OCP link, the Station service and Postfix)
# while one call from A carries mail each way, then let them restart. No
# item may be lost, none handed to Postfix twice, no custody given for an
# item the far side did not hold, and the queues must drain by themselves.
# The lab modem container is not a Station service and keeps running.
K_ID="<packaged-e2e-kill-$RUN_ID@stationa.test>"
K_REPLY_ID="<packaged-e2e-kill-reply-$RUN_ID@stationb.test>"
KILL_AFTER_S="${KILL_AFTER_S:-4}"
submit_big() { # container from to msgid subject tag: ~32 KiB, so the call lasts
    {
        printf 'From: <%s>\nTo: <%s>\nDate: %s\nMessage-ID: %s\nSubject: %s\n' "$2" "$3" "$(date -Ru)" "$4" "$5"
        printf 'MIME-Version: 1.0\nContent-Type: text/plain; charset=UTF-8\n\n'
        printf 'OceanMail packaged-Station INTEGRATION test %s (%s).\nLab channel only. Not on air.\n' "$RUN_ID" "$6"
        head -c 24576 /dev/urandom | base64 -w 76
    } | docker exec -i "$1" /usr/sbin/sendmail -i -f "$2" "$3"
}
queued_item() { # container peer: the name of the one item queued for peer
    local n
    n="$(docker exec "$1" sh -c "find $SPOOL/out/$2 -maxdepth 1 -type f ! -name '.*' -printf '%f\n'")"
    [ "$(printf '%s\n' "$n" | grep -c .)" = 1 ] || fail "expected one item queued for $2 in $1, found: $n"
    printf '%s\n' "$n"
}
held_by() { # container sha256 fp16: the Station's OCP store holds the complete item
    # (in/<32 hex fingerprint>, never a .part); the bytes may be xz, so match
    # them by hash, not by Message-ID (Codex P2 on #562)
    docker exec "$1" sh -c "find $SPOOL/in -maxdepth 1 -type f -name '$3*' ! -name '*.*' -exec sha256sum {} +" |
        grep -q "^$2 "
}
pf_unit() { # container: the systemd unit Postfix's master runs in (postfix.service on Debian 13)
    docker exec "$1" sh -c 'ps -o unit= -p "$(pgrep -o -x master)"' | tr -d ' '
}
connects() { # container: link sessions opened since the last boot
    docker exec "$1" sh -c 'journalctl -b -u oceanmail-ocp --no-pager -o cat | grep -c "CONNECTED "' || true
}
link_idle
ina systemctl stop oceanmail-ocp.service
submit_big "$B" bob@stationb.test alice@stationa.test "$K_REPLY_ID" "Kill -9 reply" kill-reply
wait_for 60 "B queued the kill-test reply for A" queued "$B" tsta 1
submit_big "$A" alice@stationa.test bob@stationb.test "$K_ID" "Kill -9" kill
wait_for 60 "A queued the kill-test message" queued "$A" tstb 1
K_ITEM_A="$(queued_item "$A" tstb)"; K_ITEM_B="$(queued_item "$B" tsta)"
PF_A="$(pf_unit "$A")"; PF_B="$(pf_unit "$B")"
if [ -z "$PF_A" ] || [ -z "$PF_B" ]; then fail "no Postfix master process found"; fi
printf 'Postfix master unit: %s (A), %s (B)\n' "$PF_A" "$PF_B" | tee "$EV/kill-postfix-unit.txt"
ina sh -c "cd $SPOOL/out/tstb && find . -type f ! -name '.*' -exec sha256sum {} +" >"$EV/kill-queued-a.txt"
inb sh -c "cd $SPOOL/out/tsta && find . -type f ! -name '.*' -exec sha256sum {} +" >"$EV/kill-queued-b.txt"
CONNECTS_BEFORE="$(connects "$A")"
ina systemctl start oceanmail-ocp.service
k_connected() { [ "$(connects "$A")" -gt "$CONNECTS_BEFORE" ]; }
wait_for 120 "A's call to B connected" k_connected
sleep "$KILL_AFTER_S"
# The kill must land inside the session, or this section proves nothing.
# A's call logs "call tstb: rc=" when the OCP session is over (mail may
# still be on its way to the mailbox then), so no such line since the unit
# started means the session is still running (Codex P2 on #562).
call_over() {
    docker exec "$A" sh -c 'journalctl -b -u oceanmail-ocp --no-pager -o cat' |
        awk '/Starting oceanmail-ocp.service/ { n = 0 } /call tstb: rc=/ { n++ } END { exit !(n > 0) }'
}
if call_over; then
    fail "the call's OCP session ended within ${KILL_AFTER_S}s of CONNECTED; lower KILL_AFTER_S"
fi
# Station #611: the session can still end between that check and the kill.
# The run of A's link that is killed is named by its systemd invocation ID,
# which journald attaches to every line the run logged, even one it reads
# after the kill; Restart=always starts a new run with a new ID.
K_INVOCATION="$(docker exec "$A" systemctl show -p InvocationID --value oceanmail-ocp.service)"
[ -n "$K_INVOCATION" ] || fail "no invocation ID for A's oceanmail-ocp.service"
K_KILLED_AT="$(docker exec "$A" sh -c "systemctl kill --signal=SIGKILL oceanmail-ocp.service oceanmail-station.service $PF_A && date -u +%Y-%m-%dT%H:%M:%S.%6NZ")"
docker exec "$B" systemctl kill --signal=SIGKILL oceanmail-ocp.service oceanmail-station.service "$PF_B"
printf 'killed (SIGKILL) oceanmail-ocp, oceanmail-station and %s on both Stations %ss after CONNECTED, A at %s\n' \
    "$PF_A" "$KILL_AFTER_S" "$K_KILLED_AT" | tee "$EV/kill-moment.txt"
sleep 1
docker exec "$A" journalctl --no-pager -o short-precise "_SYSTEMD_INVOCATION_ID=$K_INVOCATION" >"$EV/kill-killed-run-a.txt"
# The killed run logged its CONNECTED (k_connected above), so none here
# means the filter matched nothing and the check below would prove nothing.
grep -q "CONNECTED " "$EV/kill-killed-run-a.txt" || fail "no journal lines found for A's killed run ($K_INVOCATION)"
K_RC_LINES="$(grep -c 'call tstb: rc=' "$EV/kill-killed-run-a.txt" || true)"
printf 'killed run of A'"'"'s link: invocation %s; "call tstb: rc=" lines from it: %s\n' \
    "$K_INVOCATION" "$K_RC_LINES" | tee -a "$EV/kill-moment.txt"
if [ "$K_RC_LINES" != 0 ]; then
    fail "A's OCP session ended before the kill landed (the killed run logged \"call tstb: rc=\"); lower KILL_AFTER_S"
fi
for c in "$A" "$B"; do
    if docker exec "$c" pgrep -x master >/dev/null; then fail "Postfix master still running in $c after SIGKILL"; fi
done
# No false custody: whatever a sender has moved to sent/ (custody given),
# the other Station already holds. The sender is read first, so a later
# custody can only add to the receiver.
# Items are matched by queue name (time-fingerprint) and hash: the queued
# bytes may be xz-compressed (OCEANMAIL-MAIL 2), so a Message-ID grep would
# never see custody.
k_custody() { # sender receiver peer item-name
    local sum
    # no custody: the item is not in sent/ yet (not a failure under set -e)
    sum="$(docker exec "$1" sh -c "cd $SPOOL/sent/$3 2>/dev/null && sha256sum ./$4 || true" 2>/dev/null | cut -d' ' -f1)"
    if [ -n "$sum" ]; then
        held_by "$2" "$sum" "${4##*-}" || fail "custody recorded for $4 but the far Station does not hold it"
        printf 'custody for %s given before the kill, and the far side holds it (sha256 %s)\n' "$4" "$sum"
    else
        printf 'no custody for %s before the kill\n' "$4"
    fi
}
{ k_custody "$A" "$B" tstb "$K_ITEM_A"; k_custody "$B" "$A" tsta "$K_ITEM_B"; } | tee "$EV/kill-custody.txt"
for c in "$A" "$B"; do
    docker exec "$c" journalctl -b -u oceanmail-ocp --no-pager -o short-precise >"$EV/kill-ocp-journal-${c#om-e2e-}.txt" 2>&1 || true
done
# oceanmail-* units restart themselves (Restart=always); Postfix is started again.
docker exec "$A" sh -c "systemctl reset-failed $PF_A; systemctl restart $PF_A"
docker exec "$B" sh -c "systemctl reset-failed $PF_B; systemctl restart $PF_B"
for c in "$A" "$B"; do
    wait_for 30 "Postfix master back in $c" docker exec "$c" pgrep -x master
done
for c in "$A" "$B"; do
    wait_for 60 "oceanmail-ocp restarted in $c" docker exec "$c" systemctl is-active --quiet oceanmail-ocp.service
    wait_for 60 "Station service restarted in $c" docker exec "$c" curl -fsS http://127.0.0.1:8080/api/v1/health
done
wait_for "$SESSION_TIMEOUT" "far-side mailbox has $K_ID after the kill" inb grep -qF "$K_ID" /var/mail/bob
wait_for "$SESSION_TIMEOUT" "A's mailbox has $K_REPLY_ID after the kill" ina grep -qF "$K_REPLY_ID" /var/mail/alice
wait_for 120 "A's queue for B drained after the kill" queue_empty "$A" tstb
wait_for 120 "B's queue for A drained after the kill" queue_empty "$B" tsta
# No duplicate hand-off: each message reached Postfix and the mailbox once.
k_once() { # container mailbox msgid
    local n q
    n="$(docker exec "$1" grep -cF "Message-ID: $3" "$2" || true)"
    [ "$n" = 1 ] || fail "$3 is in $2 $n times, expected once"
    q="$(docker exec "$1" sh -c 'journalctl --no-pager -o cat 2>/dev/null; cat /var/log/mail.log 2>/dev/null; true' \
        | grep -F "message-id=$3" | sed -n 's/^\(.*[: ]\)\{0,1\}\([0-9A-Za-z]\{5,\}\): message-id=.*/\2/p' | sort -u | wc -l)"
    [ "$q" = 1 ] || fail "$3 entered Postfix $q times on the receiving Station, expected once"
    printf '%s: once in %s, one Postfix queue ID\n' "$3" "$2"
}
{ k_once "$B" /var/mail/bob "$K_ID"; k_once "$A" /var/mail/alice "$K_REPLY_ID"; } | tee "$EV/kill-once.txt"
# No lost or changed item: the queued item is the one now in sent/.
ina sh -c "cd $SPOOL/sent/tstb && find . -type f ! -name '.*' -exec sha256sum {} +" >"$EV/kill-sent-a.txt"
inb sh -c "cd $SPOOL/sent/tsta && find . -type f ! -name '.*' -exec sha256sum {} +" >"$EV/kill-sent-b.txt"
grep -qFf "$EV/kill-queued-a.txt" "$EV/kill-sent-a.txt" || fail "A's queued item changed or was lost across the kill"
grep -qFf "$EV/kill-queued-b.txt" "$EV/kill-sent-b.txt" || fail "B's queued item changed or was lost across the kill"
printf 'PASS: kill -9 of every Station service mid-session: no item lost, none handed to Postfix twice,\n'
printf '      no false custody, and both queues drained after the services restarted\n'

section "SMTP AUTH submission (station #200)"
# ADR-013 section 5: with --submission, every SMTP client must log in
# (Dovecot, system accounts through PAM), may send only as its own address,
# and the Station records the login of each message at end of data. The
# client is curl's SMTP support; its responses are read with -w, never -v,
# so no AUTH exchange reaches the evidence.
link_idle
if ina oceanmail-station-setup --grid-name tsta --mail-domain stationa.test --submission \
    >"$EV/submission-no-dovecot.txt" 2>&1; then
    fail "setup --submission succeeded without Dovecot"
fi
grep -q 'needs Dovecot' "$EV/submission-no-dovecot.txt" || fail "setup --submission without Dovecot: wrong error"
ina sh -ec 'export DEBIAN_FRONTEND=noninteractive; apt-get install -y -q --no-install-recommends dovecot-core' \
    >"$EV/apt-install-dovecot.log" 2>&1 || { tail -n 40 "$EV/apt-install-dovecot.log"; fail "apt install dovecot-core"; }
ina oceanmail-station-setup --grid-name tsta --mail-domain stationa.test --submission | tee "$EV/submission-setup.txt"
ina grep -qx 'submission=yes' /etc/oceanmail/station.conf || fail "--submission not kept in station.conf"
ina postconf -n | grep -E '^smtpd_(sasl|client|relay|sender|end_of_data)' | tee "$EV/submission-postconf.txt"
wait_for 30 "Postfix submission listening on 127.0.0.1:587" docker exec "$A" sh -c 'ss -ltn | grep -q "127.0.0.1:587 "'
wait_for 30 "Dovecot auth socket for Postfix" docker exec "$A" test -S /var/spool/postfix/private/auth
wait_for 30 "Station policy socket" docker exec "$A" test -S /var/spool/postfix/oceanmail/policy
# alice's lab password and the Station credential holding her account grant:
# made for this run, written into the container only, never printed.
SUB_PW="$(python3 -c 'import secrets; print(secrets.token_urlsafe(18))')"
printf 'alice:%s\n' "$SUB_PW" | docker exec -i "$A" chpasswd
printf 'user = "alice:%s"\n' "$SUB_PW" | docker exec -i "$A" install -m 0600 /dev/stdin /root/alice.curlrc
printf 'user = "alice:not-%s"\n' "$SUB_PW" | docker exec -i "$A" install -m 0600 /dev/stdin /root/alice-wrong.curlrc
ALICE_TOKEN="$(lab_auth_new_token)"
python3 - "$LAB_TOKEN" "$ALICE_TOKEN" <<'PY' | docker exec -i "$A" install -o oceanmail -g oceanmail -m 0600 /dev/stdin /etc/oceanmail/lab-auth.json
import json, sys, time
exp = int(time.time()) + 6 * 3600
cred = lambda token, user, perms, grants: {
    "token": token, "user_id": user, "role": "operator", "permissions": perms,
    "device_id": user, "device_trusted": True, "account_grants": grants, "expires_at_unix": exp}
print(json.dumps({"laboratory_only": True, "credentials": [
    cred(sys.argv[1], "lab-status", ["station_status_read", "outbound_evidence_read"], []),
    cred(sys.argv[2], "lab-alice", [], [{"account_id": "alice", "permissions": ["sent_evidence_read"]}]),
]}))
PY
ina systemctl restart oceanmail-station.service
wait_for 30 "station API in $A" docker exec "$A" curl -fsS http://127.0.0.1:8080/api/v1/health
wait_for 30 "Station policy socket after restart" docker exec "$A" test -S /var/spool/postfix/oceanmail/policy

SUB_ID="<packaged-e2e-submission-$RUN_ID@stationa.test>"
smtp() { # port from auth(none|alice|wrong) msgid: prints the last SMTP reply code
    local auth=()
    case "$3" in
        alice) auth=(-K /root/alice.curlrc) ;;
        wrong) auth=(-K /root/alice-wrong.curlrc) ;;
    esac
    docker exec -i "$A" curl -sS "${auth[@]}" --url "smtp://127.0.0.1:$1/stationa.test" \
        --mail-from "$2" --mail-rcpt bob@stationb.test -T - -o /dev/null -w '%{response_code}' \
        2>>"$EV/submission-curl-errors.txt" <<EOF || true
From: <$2>
To: <bob@stationb.test>
Date: $(date -Ru)
Message-ID: $4
Subject: SMTP AUTH submission ($3)
MIME-Version: 1.0
Content-Type: text/plain; charset=UTF-8

OceanMail packaged-Station INTEGRATION test $RUN_ID (submission, $3).
Lab channel only. Not on air.
EOF
}
smtp_refused() { # description port from auth msgid
    local code
    code="$(smtp "$2" "$3" "$4" "$5")"
    printf '%s: %s\n' "$1" "$code" | tee -a "$EV/submission-replies.txt"
    case "$code" in 5*) ;; *) fail "$1: expected a 5xx refusal, got '$code'" ;; esac
}
# Hold the ocp transport, so the Station observer sees the accepted message
# in Postfix before it leaves (as in the forward section, station #583).
ina sh -ec 'postconf -e "defer_transports = ocp"; postfix reload' >/dev/null
smtp_refused "587 without AUTH" 587 alice@stationa.test none "<sub-noauth-$RUN_ID@stationa.test>"
smtp_refused "25 without AUTH" 25 alice@stationa.test none "<sub-noauth25-$RUN_ID@stationa.test>"
smtp_refused "587 wrong password" 587 alice@stationa.test wrong "<sub-wrongpw-$RUN_ID@stationa.test>"
smtp_refused "587 AUTH alice, MAIL FROM bob@stationa.test" 587 bob@stationa.test alice "<sub-mismatch-$RUN_ID@stationa.test>"
CODE="$(smtp 587 alice@stationa.test alice "$SUB_ID")"
printf '587 AUTH alice, MAIL FROM alice@stationa.test: %s\n' "$CODE" | tee -a "$EV/submission-replies.txt"
[ "$CODE" = 250 ] || fail "AUTH alice sending as alice@stationa.test was not accepted ($CODE)"
ina sh -c "journalctl --no-pager -o cat -t postfix/submission/smtpd 2>/dev/null | tail -n 40" \
    >"$EV/submission-postfix-log.txt" || true

# The binding: alice's Sent evidence lists the message she submitted, and
# no message sent with sendmail; her grant does not reach bob's.
alice_sent() {
    ina curl -fsS -H "Authorization: Bearer $ALICE_TOKEN" http://127.0.0.1:8080/api/v1/accounts/alice/sent
}
# The observer records no Message-ID (postqueue -j has none), so the message
# is found by its Postfix queue ID, as in the power-cut section.
sub_qid() {
    { ina sh -c 'journalctl --no-pager -o cat 2>/dev/null' | grep -F "message-id=$SUB_ID" \
        | sed -n 's/^\(.*[: ]\)\{0,1\}\([0-9A-Za-z]\{5,\}\): message-id=.*/\2/p' | head -n 1; } || true
}
sub_qid_known() { [ -n "$(sub_qid)" ]; }
wait_for 30 "Postfix logged the submitted mail's queue ID" sub_qid_known
SUB_QID="$(sub_qid)"
printf '%s\n' "$SUB_QID" >"$EV/submission-queue-id.txt"
alice_lists() { alice_sent | grep -F ":postfix:$SUB_QID:" >/dev/null; }
listed=0
for _ in $(seq 1 30); do
    if alice_lists >/dev/null 2>&1; then listed=1; break; fi
    sleep 1
done
if [ "$listed" != 1 ]; then
    # What the route answered, and whether the observer saw the job.
    ina curl -sS -H "Authorization: Bearer $ALICE_TOKEN" -w '\nHTTP %{http_code}\n' \
        http://127.0.0.1:8080/api/v1/accounts/alice/sent | tee "$EV/submission-alice-sent-failed.txt"
    ina curl -fsS -H "$LAB_AUTH" http://127.0.0.1:8080/api/v1/queues/outbound/history \
        >"$EV/submission-history.json" || true
    ina sh -c 'ls -la /var/spool/postfix/oceanmail; journalctl -b -u oceanmail-station --no-pager -o cat | tail -n 20' \
        | tee "$EV/submission-station.txt"
    fail "alice's Sent evidence does not list $SUB_ID"
fi
alice_sent >"$EV/submission-alice-sent.json"
# Exactly one listed message is the submitted one; the forward message,
# sent with sendmail, is not listed.
python3 - "$EV/submission-alice-sent.json" "$SUB_QID" "$FWD_QID" <<'PY' || fail "alice's Sent evidence is wrong"
import json, sys
d = json.load(open(sys.argv[1]))
obs = [m["observation_id"] for m in d["messages"]]
assert d["account_id"] == "alice", d["account_id"]
assert sum((":postfix:%s:" % sys.argv[2]) in o for o in obs) == 1, obs
assert not any((":postfix:%s:" % sys.argv[3]) in o for o in obs), obs
print("alice sent:", d["binding_source"], obs)
PY
if ina curl -fsS -H "Authorization: Bearer $ALICE_TOKEN" http://127.0.0.1:8080/api/v1/accounts/bob/sent >/dev/null 2>&1; then
    fail "alice's credential read bob's Sent evidence"
fi
if ina curl -fsS -H "$LAB_AUTH" http://127.0.0.1:8080/api/v1/accounts/alice/sent >/dev/null 2>&1; then
    fail "a credential without alice's account grant read her Sent evidence"
fi
ina sh -ec 'postconf -e "defer_transports ="; postfix reload; postqueue -f' >/dev/null
wait_for "$SESSION_TIMEOUT" "far-side mailbox has $SUB_ID (submission)" inb grep -q "$SUB_ID" /var/mail/bob
for id in sub-noauth sub-noauth25 sub-wrongpw sub-mismatch; do
    if inb grep -q "$id-$RUN_ID" /var/mail/bob || ina grep -qs "$id-$RUN_ID" -r /var/spool/postfix; then
        fail "refused message $id was queued or delivered"
    fi
done
wait_for 120 "A recorded custody and moved the item to sent (submission)" queue_empty "$A" tstb
printf 'PASS (submission): SMTP AUTH required on 587 and 25, sender bound to the login, alice'"'"'s Sent evidence lists %s, delivered to bob over OCP\n' "$SUB_ID"

section "LAN submission with STARTTLS (station #616)"
# A crew device on the vessel network: Station B's container stands in for
# it and submits to Station A's container address, not loopback. AUTH must
# never be offered before STARTTLS; after it, alice logs in, may send only
# as herself, and her Sent evidence lists the message. The certificate is
# issued by the Station CA that devices pin for pairing.
A_IP="$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$A")"
[ -n "$A_IP" ] || fail "no container address for $A"
printf 'Station A on the lab LAN: %s\n' "$A_IP" | tee "$EV/lan-address.txt"
# No Station CA yet (OCEANMAIL_LAN_TLS_BIND unset): setup says what is
# missing and changes nothing.
if ina oceanmail-station-setup --grid-name tsta --mail-domain stationa.test --submission-lan "$A_IP" \
    >"$EV/lan-no-ca.txt" 2>&1; then
    fail "setup --submission-lan succeeded without the Station CA"
fi
grep -q 'OCEANMAIL_LAN_TLS_BIND' "$EV/lan-no-ca.txt" || fail "setup --submission-lan without a CA did not say what is missing"
if ina grep -q '^submission_lan=' /etc/oceanmail/station.conf; then
    fail "setup --submission-lan without a CA recorded the listener anyway"
fi
for bad_ip in 0.0.0.0 127.0.0.1; do
    if ina oceanmail-station-setup --grid-name tsta --mail-domain stationa.test --submission-lan "$bad_ip" \
        >>"$EV/lan-bad-address.txt" 2>&1; then
        fail "setup --submission-lan accepted $bad_ip"
    fi
done
ina cp -p /etc/default/oceanmail-station /etc/default/oceanmail-station.e2e-saved
ina sh -ec "printf 'OCEANMAIL_LAN_TLS_BIND=%s:8443\nOCEANMAIL_TLS_SANS=stationa.local,%s\n' '$A_IP' '$A_IP' >>/etc/default/oceanmail-station"
ina systemctl restart oceanmail-station.service
wait_for 30 "station API in $A (LAN TLS on)" docker exec "$A" curl -fsS http://127.0.0.1:8080/api/v1/health
wait_for 30 "Station CA made" docker exec "$A" test -s /var/lib/oceanmail-station/tls/ca.pem
# The service first started at install, before setup named the Station; the CA
# is made for the name setup gave, in the default domain (station #875).
ina cat /var/lib/oceanmail-station/tls/ca.names | tee "$EV/lan-ca-names.txt"
grep -qx 'tsta.oceangrid.fyi' "$EV/lan-ca-names.txt" || fail "the Station CA was not made for tsta.oceangrid.fyi"
ina oceanmail-station-setup --grid-name tsta --mail-domain stationa.test --submission-lan "$A_IP" | tee "$EV/lan-setup.txt"
ina grep -qx "submission_lan=$A_IP" /etc/oceanmail/station.conf || fail "--submission-lan not kept in station.conf"
ina postconf -P | grep -F "$A_IP:submission/inet/" | tee "$EV/lan-postconf.txt"
grep -qx "$A_IP:submission/inet/smtpd_tls_security_level = encrypt" "$EV/lan-postconf.txt" || fail "LAN listener does not require STARTTLS"
grep -qx "$A_IP:submission/inet/smtpd_tls_auth_only = yes" "$EV/lan-postconf.txt" || fail "LAN listener may offer AUTH without TLS"
wait_for 30 "Postfix listening on $A_IP:587" docker exec "$A" sh -c "ss -ltn | grep -q ' $A_IP:587 '"
wait_for 30 "Station policy socket (LAN)" docker exec "$A" test -S /var/spool/postfix/oceanmail/policy
ina oceanmail-station-doctor >"$EV/lan-doctor.txt" 2>&1 || true
grep -q "^OK    LAN submission listener on $A_IP:587" "$EV/lan-doctor.txt" || fail "doctor did not see the LAN listener"
grep -q '^OK    LAN submission certificate from the Station CA' "$EV/lan-doctor.txt" || fail "doctor did not accept the LAN certificate"

# The device side: the pinned CA and alice's password, never printed.
docker exec "$A" cat /var/lib/oceanmail-station/tls/ca.pem | docker exec -i "$B" install -m 0644 /dev/stdin /root/stationa-ca.pem
printf '%s\n' "$SUB_PW" | docker exec -i "$B" install -m 0600 /dev/stdin /root/alice.pw
LAN_ID="<packaged-e2e-lan-submission-$RUN_ID@stationa.test>"
LAN_BAD_ID="<packaged-e2e-lan-mismatch-$RUN_ID@stationa.test>"
ina sh -ec 'postconf -e "defer_transports = ocp"; postfix reload' >/dev/null
docker exec -i "$B" python3 - "$A_IP" "$LAN_ID" "$LAN_BAD_ID" "$RUN_ID" <<'PY' 2>&1 | tee "$EV/lan-smtp.txt" || true
import smtplib, ssl, sys
from email.message import EmailMessage
from email.utils import formatdate
ip, good_id, bad_id, run = sys.argv[1:5]
def msg(frm, mid):
    m = EmailMessage()
    m["From"], m["To"], m["Date"], m["Message-ID"] = frm, "bob@stationb.test", formatdate(usegmt=True), mid
    m["Subject"] = "LAN submission with STARTTLS"
    m.set_content("OceanMail packaged-Station INTEGRATION test %s (LAN submission).\nLab channel only. Not on air.\n" % run)
    return m
# 1. In clear text: STARTTLS offered, AUTH not; AUTH and MAIL refused. The
#    AUTH attempt carries a dummy credential, never alice's password.
s = smtplib.SMTP(ip, 587, timeout=30)
s.ehlo("crew-device")
print("before STARTTLS, EHLO offers:", sorted(s.esmtp_features))
assert s.has_extn("starttls"), "STARTTLS not offered"
assert not s.has_extn("auth"), "AUTH offered before STARTTLS"
code, reply = s.docmd("AUTH", "PLAIN AGFsaWNlAG5vdC10aGUtcGFzc3dvcmQ=")
print("AUTH before STARTTLS:", code, reply.decode(errors="replace"))
assert 500 <= code < 600, code
code, reply = s.docmd("MAIL", "FROM:<alice@stationa.test>")
print("MAIL before STARTTLS:", code, reply.decode(errors="replace"))
assert 500 <= code < 600, code
s.close()
# 2. A client that does not pin the Station CA refuses the certificate.
s = smtplib.SMTP(ip, 587, timeout=30)
try:
    s.starttls(context=ssl.create_default_context())
    raise SystemExit("certificate accepted without the Station CA")
except ssl.SSLCertVerificationError as e:
    print("without the Station CA:", e.verify_message)
s.close()
# 3. Pinned CA, checked against the address: AUTH offered and works.
ctx = ssl.create_default_context(cafile="/root/stationa-ca.pem")
ctx.minimum_version = ssl.TLSVersion.TLSv1_2
s = smtplib.SMTP(ip, 587, timeout=30)
s.ehlo("crew-device")
s.starttls(context=ctx)
print("STARTTLS:", s.sock.version(), s.sock.cipher()[0])
s.ehlo("crew-device")
assert s.has_extn("auth"), "AUTH not offered after STARTTLS"
s.login("alice", open("/root/alice.pw").read().strip())
print("AUTH alice after STARTTLS: accepted")
# The sender-login rule still holds.
try:
    s.send_message(msg("bob@stationa.test", bad_id), from_addr="bob@stationa.test", to_addrs=["bob@stationb.test"])
    raise SystemExit("AUTH alice sending as bob@stationa.test was accepted")
except (smtplib.SMTPSenderRefused, smtplib.SMTPRecipientsRefused, smtplib.SMTPDataError) as e:
    print("AUTH alice, MAIL FROM bob@stationa.test: refused", type(e).__name__)
s.rset()
s.send_message(msg("alice@stationa.test", good_id), from_addr="alice@stationa.test", to_addrs=["bob@stationb.test"])
print("AUTH alice, MAIL FROM alice@stationa.test: accepted")
s.quit()
print("LAN-CLIENT-OK")
PY
grep -qx 'LAN-CLIENT-OK' "$EV/lan-smtp.txt" || fail "LAN submission client checks failed (see lan-smtp.txt)"
inb rm -f /root/alice.pw
ina sh -c "journalctl --no-pager -o cat -t postfix/submission-lan/smtpd 2>/dev/null | tail -n 40" \
    >"$EV/lan-postfix-log.txt" || true
# The binding, as on loopback: alice's Sent evidence lists the LAN message.
lan_qid() {
    { ina sh -c 'journalctl --no-pager -o cat 2>/dev/null' | grep -F "message-id=$LAN_ID" \
        | sed -n 's/^\(.*[: ]\)\{0,1\}\([0-9A-Za-z]\{5,\}\): message-id=.*/\2/p' | head -n 1; } || true
}
lan_qid_known() { [ -n "$(lan_qid)" ]; }
wait_for 30 "Postfix logged the LAN message's queue ID" lan_qid_known
LAN_QID="$(lan_qid)"
printf '%s\n' "$LAN_QID" >"$EV/lan-queue-id.txt"
lan_listed() { alice_sent | grep -F ":postfix:$LAN_QID:" >/dev/null; }
wait_for 30 "alice's Sent evidence lists the LAN message" lan_listed
alice_sent >"$EV/lan-alice-sent.json"
ina sh -ec 'postconf -e "defer_transports ="; postfix reload; postqueue -f' >/dev/null
wait_for "$SESSION_TIMEOUT" "far-side mailbox has $LAN_ID (LAN submission)" inb grep -qF "$LAN_ID" /var/mail/bob
if inb grep -qF "$LAN_BAD_ID" /var/mail/bob || ina grep -qsF "$LAN_BAD_ID" -r /var/spool/postfix; then
    fail "the refused LAN message was queued or delivered"
fi
wait_for 120 "A recorded custody and moved the item to sent (LAN submission)" queue_empty "$A" tstb

# Off again, so later sections (power cut, reinstall) do not depend on the
# container keeping its address.
ina oceanmail-station-setup --grid-name tsta --mail-domain stationa.test --no-submission-lan | tee "$EV/lan-off-setup.txt"
if ina grep -q '^submission_lan=' /etc/oceanmail/station.conf; then fail "--no-submission-lan left submission_lan"; fi
[ -z "$(ina postconf -M "$A_IP:submission/inet" 2>/dev/null)" ] || fail "--no-submission-lan left the LAN service in master.cf"
if ina test -e /etc/postfix/oceanmail-submission-lan.pem; then fail "--no-submission-lan left the certificate"; fi
ina grep -qx 'submission=yes' /etc/oceanmail/station.conf || fail "--no-submission-lan turned SMTP AUTH off"
not_on_lan_587() { ! docker exec "$A" sh -c "ss -ltn | grep -q ' $A_IP:587 '"; }
wait_for 30 "nothing listening on $A_IP:587" not_on_lan_587
ina mv /etc/default/oceanmail-station.e2e-saved /etc/default/oceanmail-station
ina systemctl restart oceanmail-station.service
wait_for 30 "station API in $A (LAN TLS off)" docker exec "$A" curl -fsS http://127.0.0.1:8080/api/v1/health
wait_for 30 "Station policy socket (LAN off)" docker exec "$A" test -S /var/spool/postfix/oceanmail/policy
printf 'PASS (LAN submission): on %s:587 AUTH is not offered or accepted before STARTTLS, the certificate chains to the Station CA, alice sends only as herself, her Sent evidence lists %s, delivered to bob over OCP\n' "$A_IP" "$LAN_ID"

section "SMTP AUTH turned off (station #607)"
# With submission=yes, a stopped Dovecot makes every SMTP login fail; the
# doctor must say so and name the fix.
ina systemctl stop dovecot.service
if ina oceanmail-station-doctor >"$EV/doctor-no-dovecot.txt" 2>&1; then
    fail "doctor passed with submission=yes and Dovecot stopped"
fi
grep -q '^FAIL  SMTP AUTH is required (submission=yes) but Dovecot is not running' "$EV/doctor-no-dovecot.txt" \
    || fail "doctor did not report the stopped Dovecot"
grep -q -- '--no-submission' "$EV/doctor-no-dovecot.txt" || fail "doctor did not name --no-submission"
ina systemctl start dovecot.service
ina oceanmail-station-setup --grid-name tsta --mail-domain stationa.test --no-submission \
    | tee "$EV/submission-off-setup.txt"
if ina grep -q '^submission=' /etc/oceanmail/station.conf; then
    fail "--no-submission left submission in station.conf"
fi
if ina postconf -n | grep -E '^smtpd_(sasl|client|relay|sender|end_of_data)' >"$EV/submission-off-postconf.txt"; then
    cat "$EV/submission-off-postconf.txt"
    fail "--no-submission left SMTP AUTH settings in main.cf"
fi
[ -z "$(ina postconf -M 127.0.0.1:submission/inet 2>/dev/null)" ] || fail "--no-submission left the submission service in master.cf"
for f in /etc/dovecot/conf.d/90-oceanmail-submission.conf /etc/postfix/oceanmail-sender-logins; do
    if ina test -e "$f"; then fail "--no-submission left $f"; fi
done
if ina grep -q '^OCEANMAIL_SUBMISSION_POLICY_SOCKET=' /etc/default/oceanmail-station; then
    fail "--no-submission left OCEANMAIL_SUBMISSION_POLICY_SOCKET"
fi
not_on_587() { ! docker exec "$A" sh -c 'ss -ltn | grep -q ":587 "'; }
wait_for 30 "nothing listening on 587 after --no-submission" not_on_587
# A later run with neither flag keeps it off.
ina oceanmail-station-setup --grid-name tsta --mail-domain stationa.test >/dev/null
if ina grep -q '^submission=' /etc/oceanmail/station.conf; then
    fail "a run without either flag turned submission back on"
fi
wait_for 30 "nothing listening on 587 after a plain re-run" not_on_587
wait_for 60 "Station service back after setup" docker exec "$A" curl -fsS http://127.0.0.1:8080/api/v1/health
OFF_ID="<packaged-e2e-submission-off-$RUN_ID@stationa.test>"
submit "$A" alice@stationa.test bob@stationb.test "$OFF_ID" "Submission off" "sendmail after --no-submission"
wait_for "$SESSION_TIMEOUT" "far-side mailbox has $OFF_ID (submission off)" inb grep -qF "$OFF_ID" /var/mail/bob
wait_for 120 "A's queue for B drained (submission off)" queue_empty "$A" tstb
printf 'PASS (submission off): doctor fails on a stopped Dovecot, --no-submission removes SMTP AUTH and 587, the choice is kept, sendmail mail reaches bob over OCP\n'

section "Refusals"
if ina /usr/bin/oceanmail-ocp enqueue "$SPOOL" nopeer alice@stationa.test bob@stationb.test </dev/null 2>"$EV/enqueue-refused.txt"; then
    fail "enqueue accepted mail for an unknown peer"
fi
if printf 'x\n' | docker exec -i "$A" /usr/bin/oceanmail-ocp enqueue "$SPOOL" tstb alice@stationa.test -oQ/tmp 2>>"$EV/enqueue-refused.txt"; then
    fail "enqueue accepted an option-shaped recipient"
fi
printf 'PASS: enqueue refuses unknown peers and option-shaped recipients\n'

section "Least privilege"
for c in "$A" "$B"; do
    u="$(docker exec "$c" ps -o user= -C oceanmail-ocp | head -n1 | tr -d ' ')"
    [ "$u" = oceanmail ] || fail "oceanmail-ocp in $c runs as '$u', expected oceanmail"
done
printf 'PASS: the OCP link (and the sendmail it starts) runs as oceanmail, not root\n'

section "Administrator health check"
for c in "$A" "$B"; do
    docker exec "$c" oceanmail-station-doctor | tee "$EV/doctor-${c#om-e2e-}.txt" \
        || fail "oceanmail-station-doctor reported a problem on $c"
done
grep -q '^OK    no mail waiting in OCP' "$EV/doctor-tsta.txt" || fail "doctor did not report an empty OCP queue"
grep -q '^OK    peer tstb carries mail for stationb.test' "$EV/doctor-tsta.txt" || fail "doctor did not list the peer"
grep -q '^OK    OCP link connected to the Mercury TNC' "$EV/doctor-tsta.txt" || fail "doctor did not see the OCP link on the lab modem"
# Station #774: on the packaged default the doctor checks the Station
# database for the link and gives no #739 mismatch WARN.
grep -q '^OK    OCP link scheduler state readable: .*(/var/lib/oceanmail-station/station.db)' "$EV/doctor-tsta.txt" \
    || fail "doctor did not check the link's default --state-db"
if grep -q 'is not the Station database' "$EV/doctor-tsta.txt"; then
    fail "doctor warned of two databases on the packaged default"
fi
# A Station with a stopped service must FAIL, not pass.
inb systemctl stop oceanmail-station.service
if inb oceanmail-station-doctor >"$EV/doctor-tstb-stopped.txt" 2>&1; then
    fail "doctor passed with the Station service stopped"
fi
grep -q '^FAIL  Station service' "$EV/doctor-tstb-stopped.txt" || fail "doctor did not name the stopped service"
inb systemctl start oceanmail-station.service
printf 'PASS: oceanmail-station-doctor passes a working Station and fails a broken one\n'

# The size limit enqueue reads (station #261): unset, a valid limit, and a bad
# value that makes enqueue defer all mail. The packaged file leaves it unset,
# so the named defaults apply (station #640): 256 KiB radio maximum, warning
# over 64 KiB.
grep -q '^OK    mail for peers over 262144 bytes (as queued) is bounced to its sender as Internet-only (the default' \
    "$EV/doctor-tsta.txt" || fail "doctor did not report the default OCP_ENQUEUE_MAX_ITEM_BYTES"
grep -q '^OK    mail for peers over 65536 bytes (as queued) is queued with a warning (the default' \
    "$EV/doctor-tsta.txt" || fail "doctor did not report the default OCP_ENQUEUE_WARN_ITEM_BYTES"
ina cp -p /etc/default/oceanmail-ocp /etc/default/oceanmail-ocp.e2e-saved
ina sh -ec 'printf "OCP_ENQUEUE_MAX_ITEM_BYTES=\"65536\"\n" >>/etc/default/oceanmail-ocp'
ina oceanmail-station-doctor >"$EV/doctor-tsta-limit.txt" 2>&1 \
    || fail "doctor failed with a valid OCP_ENQUEUE_MAX_ITEM_BYTES"
grep -q '^OK    mail for peers over 65536 bytes (as queued) is bounced' "$EV/doctor-tsta-limit.txt" \
    || fail "doctor did not report the OCP_ENQUEUE_MAX_ITEM_BYTES limit"
ina sh -ec 'printf "OCP_ENQUEUE_MAX_ITEM_BYTES=64k\n" >>/etc/default/oceanmail-ocp'
if ina oceanmail-station-doctor >"$EV/doctor-tsta-badlimit.txt" 2>&1; then
    fail "doctor passed with OCP_ENQUEUE_MAX_ITEM_BYTES=64k"
fi
grep -q '^FAIL  /etc/default/oceanmail-ocp line [0-9]*: OCP_ENQUEUE_MAX_ITEM_BYTES=64k is not a whole number' \
    "$EV/doctor-tsta-badlimit.txt" || fail "doctor did not name the bad OCP_ENQUEUE_MAX_ITEM_BYTES line"
ina sh -ec 'printf "OCP_ENQUEUE_MAX_ITEM_BYTES=0\n" >>/etc/default/oceanmail-ocp'
ina oceanmail-station-doctor >"$EV/doctor-tsta-nolimit.txt" 2>&1 \
    || fail "doctor failed with OCP_ENQUEUE_MAX_ITEM_BYTES=0"
grep -q '^OK    no size limit for mail queued for OCP' "$EV/doctor-tsta-nolimit.txt" \
    || fail "doctor did not read OCP_ENQUEUE_MAX_ITEM_BYTES=0 as no limit"
# enqueue reads the file as UTF-8, as user oceanmail: one Latin-1 byte in a
# comment, or a file only root can read, defers all mail, so both FAIL.
ina sh -ec 'printf "# caf\351\n" >>/etc/default/oceanmail-ocp'
if ina oceanmail-station-doctor >"$EV/doctor-tsta-latin1.txt" 2>&1; then
    fail "doctor passed with a non-UTF-8 byte in /etc/default/oceanmail-ocp"
fi
grep -q '^FAIL  /etc/default/oceanmail-ocp is not valid UTF-8' "$EV/doctor-tsta-latin1.txt" \
    || fail "doctor did not report the non-UTF-8 /etc/default/oceanmail-ocp"
ina cp /etc/default/oceanmail-ocp.e2e-saved /etc/default/oceanmail-ocp
ina chmod 0600 /etc/default/oceanmail-ocp
ina chown root:root /etc/default/oceanmail-ocp
if ina oceanmail-station-doctor >"$EV/doctor-tsta-unreadable.txt" 2>&1; then
    fail "doctor passed with /etc/default/oceanmail-ocp unreadable by oceanmail"
fi
grep -q '^FAIL  user oceanmail cannot read /etc/default/oceanmail-ocp' "$EV/doctor-tsta-unreadable.txt" \
    || fail "doctor did not report /etc/default/oceanmail-ocp unreadable by oceanmail"
ina mv /etc/default/oceanmail-ocp.e2e-saved /etc/default/oceanmail-ocp
printf 'PASS: oceanmail-station-doctor reports the OCP size limit unset, set, bad, unreadable and not UTF-8\n'

section "Power cut with mail waiting in OCP"
# ADR: abrupt power removal is a supported operating condition. Queue mail
# for tstb, cut tsta's power (SIGKILL to the whole container, no shutdown),
# boot it again, and check nothing was lost and the mail still goes.
PC_ID="<packaged-e2e-powercut-$RUN_ID@stationa.test>"
link_idle
# B answers but does not dial; A's link is stopped so the mail waits queued.
ina systemctl stop oceanmail-ocp.service
ina sh -ec 'postconf -e "defer_transports = ocp"; postfix reload' >/dev/null
submit "$A" alice@stationa.test bob@stationb.test "$PC_ID" "Power cut" powercut
# Bind the evidence to this message: its own Postfix queue ID.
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
    ina curl -fsS -H "$LAB_AUTH" http://127.0.0.1:8080/api/v1/queues/outbound/history | python3 -c '
import json, sys
jobs = [j for j in json.load(sys.stdin)["jobs"] if j["queue_id"] == sys.argv[1]]
print(jobs[0]["evidence_state"] if jobs else "")
sys.exit(0 if jobs else 1)' "$PC_QID"
}
pc_job_seen() { pc_job_state >/dev/null; }
pc_job_left() { [ "$(pc_job_state || true)" = left_postfix_queue ]; }
wait_for 30 "Station observer saw the power-cut mail ($PC_QID) in Postfix" pc_job_seen
ina sh -ec 'postconf -e "defer_transports ="; postfix reload; postqueue -f' >/dev/null
wait_for 60 "power-cut mail queued for OCP" queued "$A" tstb 1
wait_for 30 "Station observer saw the power-cut mail ($PC_QID) leave Postfix" pc_job_left
ina sh -c "cd $SPOOL/out/tstb && find . -type f ! -name '.*' -exec sha256sum {} +" >"$EV/powercut-before.txt"
docker kill "$A" >/dev/null
docker start "$A" >/dev/null
wait_for 90 "systemd back in $A after the power cut" ina sh -c 'systemctl is-system-running 2>/dev/null | grep -Eq "running|degraded"'
wait_for 60 "Station API back after the power cut" ina curl -fsS http://127.0.0.1:8080/api/v1/health
# The link was stopped before the cut but is enabled: it comes back at boot.
wait_for 60 "OCP link back after the power cut" ina systemctl is-active --quiet oceanmail-ocp.service
wait_for 120 "far-side mailbox has the power-cut mail" inb grep -qF "$PC_ID" /var/mail/bob
ina sh -c "cd $SPOOL/sent/tstb && find . -type f ! -name '.*' -exec sha256sum {} +" >"$EV/powercut-sent.txt"
grep -qFf "$EV/powercut-before.txt" "$EV/powercut-sent.txt" || fail "queued item changed across the power cut"
pc_job_left || fail "Station evidence for the power-cut mail ($PC_QID) lost across the power cut"
printf 'PASS: mail queued for OCP survived a power cut and was delivered after boot\n'

section "Package lifecycle: remove, reinstall, admin choices kept"
ina sh -ec 'apt-get remove -y -q oceanmail-station-mail' >"$EV/lifecycle-remove.log" 2>&1 \
    || fail "apt-get remove oceanmail-station-mail failed"
ina test ! -e /usr/lib/systemd/system/oceanmail-ocp.service || fail "OCP unit left after remove"
ina test -f /etc/oceanmail/station.conf || fail "remove deleted the Station's setup"
ina sh -ec 'apt-get install -y -q --no-install-recommends /debs/oceanmail-station-mail_*.deb' \
    >"$EV/lifecycle-reinstall.log" 2>&1 || fail "reinstall of oceanmail-station-mail failed"
[ "$(ina systemctl is-enabled oceanmail-ocp.service)" = enabled ] || fail "OCP link not enabled after remove + reinstall"
wait_for 30 "OCP link running after remove + reinstall" ina systemctl is-active --quiet oceanmail-ocp.service
ina oceanmail-station-doctor --quiet >"$EV/doctor-tsta-reinstalled.txt" || fail "doctor failed after reinstall"
# An administrator who turned the link off keeps it off across a reinstall.
inb systemctl disable --now oceanmail-ocp.service >/dev/null 2>&1
inb sh -ec 'apt-get install -y -q --reinstall --no-install-recommends /debs/oceanmail-station-mail_*.deb' \
    >"$EV/lifecycle-reinstall-b.log" 2>&1 || fail "reinstall on tstb failed"
[ "$(inb systemctl is-enabled oceanmail-ocp.service)" = disabled ] || fail "reinstall re-enabled an OCP link the admin disabled"
# The Station service the same way: remove both packages, reinstall.
inb sh -ec 'apt-get remove -y -q oceanmail-station-mail oceanmail-station' >"$EV/lifecycle-remove-b.log" 2>&1 \
    || fail "apt-get remove oceanmail-station failed"
inb test -d /var/lib/oceanmail-station || fail "remove deleted the Station's state"
inb sh -ec 'apt-get install -y -q --no-install-recommends /debs/oceanmail-station_*.deb /debs/oceanmail-station-mail_*.deb' \
    >"$EV/lifecycle-reinstall-b2.log" 2>&1 || fail "reinstall of oceanmail-station failed"
[ "$(inb systemctl is-enabled oceanmail-station.service)" = enabled ] || fail "Station service not enabled after remove + reinstall"
wait_for 30 "Station service back after reinstall" inb curl -fsS http://127.0.0.1:8080/api/v1/health
[ "$(inb systemctl is-enabled oceanmail-ocp.service)" = disabled ] || fail "OCP link state lost across remove + reinstall"
printf 'PASS: remove keeps setup and state; reinstall restores enabled units and keeps disabled ones off\n'

collect
section "PASS"
printf 'PASS: two Stations installed from .debs under systemd exchanged mail both ways over\n'
printf '      Postfix -> OCP 0.2 (oceanmail-ocp) -> Mercury (lab audio loop) -> Postfix mailbox,\n'
printf '      the reply pulled inside the caller session. Evidence class: INTEGRATION.\n'
printf '      Lab channel, no radio, not on air.\n'
