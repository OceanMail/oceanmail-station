#!/bin/bash
# Test the offline installer in a fresh Debian 13 under systemd with NO
# network: install non-interactively, then answer the questions on stdin on
# a second machine, then re-run to upgrade. Lab evidence only; no radio.
# Command output is saved to a file before grep -q reads it: under pipefail
# grep -q closing the pipe early fails the writer with SIGPIPE.
#
#   packaging/ci-installer-test.sh INSTALLER.run EVIDENCE_DIR
set -euo pipefail

RUN="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
EV="$(mkdir -p "$2" && cd "$2" && pwd)"
IMAGE=oceanmail-installer-test:ci
C1=om-inst-flags
C2=om-inst-asked

section() { printf '\n== %s ==\n' "$1"; }
fail() {
    printf 'FAIL: %s\n' "$1" >&2
    for c in "$C1" "$C2"; do
        docker exec "$c" tail -n 40 /var/log/oceanmail-station-install.log 2>/dev/null || true
        docker exec "$c" journalctl --no-pager -n 40 2>/dev/null || true
    done
    exit 1
}
cleanup() { docker rm -f "$C1" "$C2" >/dev/null 2>&1 || true; }
trap cleanup EXIT
wait_for() { # secs what cmd...
    local secs="$1" what="$2"; shift 2
    for _ in $(seq 1 "$secs"); do "$@" >/dev/null 2>&1 && return 0; sleep 1; done
    fail "timed out after ${secs}s waiting for: $what"
}

section "Minimal Debian 13 with systemd (what a standard install has, nothing more)"
docker build -q -t "$IMAGE" - <<'DOCKERFILE' | tee "$EV/image-id.txt"
FROM debian:trixie
ENV container=docker
RUN apt-get update -qq \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends systemd systemd-sysv dbus >/dev/null \
 && rm -rf /var/lib/apt/lists/* \
 && rm -f /etc/systemd/system/*.wants/* /lib/systemd/system/multi-user.target.wants/getty* \
 && systemctl mask systemd-firstboot.service getty.target console-getty.service >/dev/null
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
DOCKERFILE

for c in "$C1" "$C2"; do
    docker rm -f "$c" >/dev/null 2>&1 || true
    # --network none: the installer must not need the internet.
    docker run -d --name "$c" --network none --privileged --cgroupns=private \
        --tmpfs /run --tmpfs /run/lock -v "$RUN:/opt/installer.run:ro" "$IMAGE" >/dev/null
    wait_for 60 "systemd in $c" docker exec "$c" sh -c 'systemctl is-system-running 2>/dev/null | grep -Eq "running|degraded"'
done
docker exec "$C1" sh -c 'getent hosts deb.debian.org || echo "no DNS, no network: as intended"' | tee "$EV/network.txt"

section "Refuses to run without root and checks the bundle"
if docker exec -u nobody "$C1" sh /opt/installer.run --yes >"$EV/nonroot.txt" 2>&1; then
    fail "installer ran as a non-root user"
fi
cat "$EV/nonroot.txt"

section "Install with options, no questions, no network"
docker exec "$C1" sh /opt/installer.run --yes --grid-name KL7TST --mail-domain kl7tst.test \
    --peer wde2=wde2.test --gateway shore1=shore1.test 2>&1 | tee "$EV/install-flags.txt" \
    || fail "non-interactive install failed"
docker exec "$C1" dpkg-query -W -f '${Package} ${Version} ${Status}\n' \
    oceanmail-station oceanmail-station-mail oceanmail-station-radio oceanmail-hermes-uucpd mercury uucp postfix \
    | tee "$EV/installed-flags.txt"
grep -c ' ok installed$' "$EV/installed-flags.txt" | grep -qx 7 || fail "not every package installed"
docker exec "$C1" apt-mark showhold >"$EV/held.txt"
grep -qx uucp "$EV/held.txt" || fail "uucp not held"
docker exec "$C1" oceanmail-station-setup --show | tee "$EV/setup-flags.txt"
grep -qx 'grid_name=kl7tst' "$EV/setup-flags.txt" || fail "grid name not set"
docker exec "$C1" oceanmail-peer list | tee "$EV/peers-flags.txt"
grep -q '^wde2' "$EV/peers-flags.txt" && grep -q '^shore1' "$EV/peers-flags.txt" || fail "peers missing"
docker exec "$C1" postconf -h transport_maps >/dev/null
docker exec "$C1" grep -q 'uucp:shore1' /etc/postfix/oceanmail-transport || fail "gateway route missing"
for u in postfix oceanmail-station; do
    docker exec "$C1" systemctl is-active --quiet "$u.service" || fail "$u not running"
done
docker exec "$C1" systemctl is-enabled --quiet oceanmail-uucp-poll.timer || fail "poll timer not enabled"
grep -q '^OK    Station API answers on loopback' "$EV/install-flags.txt" || fail "health check did not see the API"
grep -q 'Mail path ready' "$EV/install-flags.txt" || fail "health check did not pass"
printf 'PASS: offline non-interactive install sets up a working Station\n'

section "Install answering the questions (stdin, no terminal)"
# Call sign empty -> boat name; two peers; end of peers; shore1 is the gateway.
printf '\nSea Witch\nseawitch.test\nwde2=wde2.test\nshore1=shore1.test\n\nshore1\n' >"$EV/answers.txt"
docker exec -i "$C2" sh /opt/installer.run <"$EV/answers.txt" 2>&1 | tee "$EV/install-asked.txt" \
    || fail "interactive install failed"
GRID="$(docker exec "$C2" sed -n 's/^grid_name=//p' /etc/oceanmail/station.conf)"
printf 'interim Grid name: %s\n' "$GRID"
printf '%s' "$GRID" | grep -Eq '^seawitch-[a-z0-9]{4}$' || fail "boat name did not give an interim Grid name"
docker exec "$C2" grep -q 'uucp:shore1' /etc/postfix/oceanmail-transport || fail "gateway not set from the answers"
docker exec "$C2" oceanmail-peer list >"$EV/peers-asked.txt"
grep -q '^wde2' "$EV/peers-asked.txt" || fail "peer not set from the answers"
printf 'PASS: interactive install from answers\n'

section "Running it again upgrades and keeps the setup"
docker exec "$C1" sh /opt/installer.run --yes 2>&1 | tee "$EV/reinstall.txt" || fail "re-run failed"
grep -q "already set up as 'kl7tst'" "$EV/reinstall.txt" || fail "re-run did not notice the existing setup"
docker exec "$C1" oceanmail-station-setup --show >"$EV/setup-rerun.txt"
grep -qx 'grid_name=kl7tst' "$EV/setup-rerun.txt" || fail "re-run changed the Grid name"
docker exec "$C1" oceanmail-peer list >"$EV/peers-rerun.txt"
grep -q '^shore1' "$EV/peers-rerun.txt" || fail "re-run lost a peer"
printf 'PASS: re-run keeps the Station as it was\n'

section "Radio setup turns the Station's radio reading on and off"
# Hamlib's dummy rig (model 1) stands in for a radio; /dev/null is a
# character device. Mercury has no sound card here, which does not matter:
# only the Station service's environment is checked.
docker exec "$C1" oceanmail-radio-setup --rig-model 1 --cat-device /dev/null >"$EV/radio-set.txt" 2>&1 \
    || { cat "$EV/radio-set.txt"; fail "radio setup refused the dummy rig"; }
docker exec "$C1" oceanmail-radio-setup --enable >"$EV/radio-enable.txt" 2>&1 \
    || { cat "$EV/radio-enable.txt"; fail "radio --enable failed"; }
wait_for 30 "Station service back after --enable" docker exec "$C1" systemctl is-active --quiet oceanmail-station.service
station_env() {
    docker exec "$C1" sh -c 'tr "\0" "\n" </proc/$(systemctl show -P MainPID oceanmail-station.service)/environ'
}
station_env >"$EV/station-env-enabled.txt"
grep -qx 'OCEANMAIL_RIGCTLD_ADDR=127.0.0.1:4532' "$EV/station-env-enabled.txt" \
    || fail "Station service does not read the radio after --enable"
wait_for 30 "rigctld running" docker exec "$C1" systemctl is-active --quiet oceanmail-rigctld.service
docker exec "$C1" oceanmail-radio-setup --disable >"$EV/radio-disable.txt" 2>&1 || fail "radio --disable failed"
wait_for 30 "Station service back after --disable" docker exec "$C1" systemctl is-active --quiet oceanmail-station.service
station_env >"$EV/station-env-disabled.txt"
if grep -q '^OCEANMAIL_RIGCTLD_ADDR=' "$EV/station-env-disabled.txt"; then
    fail "Station service still reads the radio after --disable"
fi
printf 'PASS: radio --enable/--disable switch the Station radio observer\n'

section "Damaged download is refused"
docker exec "$C1" sh -c 'cp /opt/installer.run /tmp/bad.run && printf x >>/tmp/bad.run'
if docker exec "$C1" sh /tmp/bad.run --yes >"$EV/damaged.txt" 2>&1; then
    fail "damaged installer ran"
fi
grep -q 'damaged' "$EV/damaged.txt" || fail "damaged installer gave no clear message"
printf 'PASS: checksum guards the download\n'

section "PASS"
printf 'PASS: the offline installer installs, sets up, re-runs and refuses damage on a fresh Debian 13 with no network. Lab only; no radio.\n'
