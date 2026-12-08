#!/usr/bin/env bash
# Control the disposable containerized two-peer Mercury/Pulse loop used by
# the packaged two-Station mail test. Host networking preserves the canonical TNC
# endpoints while keeping PulseAudio and Mercury build/runtime dependencies out
# of the runner host.

set -euo pipefail

ACTION="${1:-}"
IMAGE="${OCEANMAIL_MERCURY_DOCKER_IMAGE:-oceanmail-phase4i-mercury:ci}"
CONTAINER="${OCEANMAIL_MERCURY_DOCKER_CONTAINER:-oceanmail-phase4i-mercury}"
HOST_TMP="${OCEANMAIL_MERCURY_HOST_TMP:-/tmp}"
READY_FILE="$HOST_TMP/oceanmail-mercury-ready"

status() {
    docker inspect -f '{{.State.Running}}' "$CONTAINER" 2>/dev/null | grep -qx true || return 1
    docker exec "$CONTAINER" sh -lc '
        a=$(cat /tmp/oceanmail-mercury-a.pid 2>/dev/null || true)
        b=$(cat /tmp/oceanmail-mercury-b.pid 2>/dev/null || true)
        [ -n "$a" ] && [ -n "$b" ] && kill -0 "$a" 2>/dev/null && kill -0 "$b" 2>/dev/null
    '
}

case "$ACTION" in
    start)
        docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
        # The Mercury container owns the bind-mounted readiness/log files under
        # /tmp. Let the new container remove its prior files as the same UID;
        # the host runner must not try to unlink another user's files from the
        # sticky /tmp directory.
        docker run -d --name "$CONTAINER" --network host \
            -v "$HOST_TMP:/host-tmp" \
            "$IMAGE" >/dev/null
        for _ in $(seq 1 150); do
            if [[ -f "$READY_FILE" ]] && status; then
                printf 'PASS: containerized Mercury/Pulse loop is ready\n'
                exit 0
            fi
            if ! docker inspect -f '{{.State.Running}}' "$CONTAINER" 2>/dev/null | grep -qx true; then
                docker logs "$CONTAINER" >&2 2>/dev/null || true
                cat "$HOST_TMP/mA.log" >&2 2>/dev/null || true
                cat "$HOST_TMP/mB.log" >&2 2>/dev/null || true
                exit 1
            fi
            sleep 0.1
        done
        printf 'FAIL: Mercury container did not become ready\n' >&2
        docker logs "$CONTAINER" >&2 2>/dev/null || true
        cat "$HOST_TMP/mA.log" >&2 2>/dev/null || true
        cat "$HOST_TMP/mB.log" >&2 2>/dev/null || true
        exit 1
        ;;
    stop)
        # docker rm is sufficient. The next container instance, running as the
        # same image UID, owns cleanup of bind-mounted ready/log files.
        docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
        ;;
    status)
        status
        ;;
    drive)
        PAYLOAD_BYTES="${2:-1024}"
        TRANSFER_TIMEOUT="${3:-180}"
        status || {
            printf 'FAIL: Mercury container is not ready\n' >&2
            exit 1
        }
        # Mercury 1.9.23 (09f258f8) changed DISCONNECT to one notice after the
        # air-side teardown; earlier builds send an immediate one first.
        NOTICES="$(docker exec --user root "$CONTAINER" sh -c '
            git -C /opt/mercury merge-base --is-ancestor 09f258f84a0b69cb4d8556530a25822617ea17dd HEAD
            case $? in 0) echo 1 ;; 1) echo 2 ;; *) exit 3 ;; esac')"
        docker exec -i \
            -e "PAYLOAD=$PAYLOAD_BYTES" \
            -e "TIMEOUT=$TRANSFER_TIMEOUT" \
            -e "DISCONNECT_NOTICES=$NOTICES" \
            "$CONTAINER" \
            python3 - <"$(dirname "$0")/mercury-tnc-drive.py"
        ;;
    verify-pin)
        docker run --rm --user root --entrypoint /bin/sh \
            -e "EXPECTED_TAG=${OCEANMAIL_MERCURY_TAG-}" \
            -e "EXPECTED_SHA=${OCEANMAIL_MERCURY_SHA:-2433fa0d2141af4671b5b0d0391566667720c1c5}" \
            "$IMAGE" -lc '
            set -eu
            test "$(cat /opt/mercury/.oceanmail-tag)" = "$EXPECTED_TAG"
            test "$(cat /opt/mercury/.oceanmail-sha)" = "$EXPECTED_SHA"
            test "$(git -C /opt/mercury rev-parse HEAD)" = "$EXPECTED_SHA"
            printf "Mercury source: %s\n" "$EXPECTED_SHA"
            sha256sum /opt/mercury/mercury
        '
        printf 'PASS: Mercury container has exact OceanMail pin\n'
        ;;
    *)
        printf 'usage: %s {start|stop|status|drive [bytes timeout]|verify-pin}\n' "$0" >&2
        exit 2
        ;;
esac
