#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Build the pinned S0 simulator toolchain on a Debian/Ubuntu host (root/sudo).
#
#   lab/s0-sim/setup.sh [PREFIX]      default PREFIX=$HOME/s0-upstream
#
# Builds, at the same pins the Station lab images use:
#   Mercury v1.9.27 (2433fa0d) + utils/watterson_test
#   HERMES hermes-net bf57ef1 uucpd/uuport + OceanMail's tracked lab patch
#   Rhizomatica Taylor UUCP fork 7d078ea as its own Debian package (installed)
# and installs the distribution's NNCP package (version recorded per run).
# Writes the env lines the arm scripts read (S0_MERCURY, S0_WATTERSON,
# S0_UUCPD, S0_UUPORT) to PREFIX/s0.env and prints them.
set -euo pipefail

PREFIX="${1:-$HOME/s0-upstream}"
REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
MERCURY_SHA=2433fa0d2141af4671b5b0d0391566667720c1c5
HERMES_NET_SHA=bf57ef14306b5788cdd1d3c2247d6552a631521c
UUCP_SHA=7d078eace86a18c8b861155777e40fcfbfd99c87
SUDO=""
[ "$(id -u)" -eq 0 ] || SUDO=sudo

$SUDO apt-get update -q
$SUDO env DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends \
    build-essential git pkg-config ca-certificates python3 python3-numpy util-linux \
    libasound2-dev libpulse-dev libhamlib-dev libssl-dev \
    debhelper dpkg-dev fakeroot libpam0g-dev texinfo nncp

mkdir -p "$PREFIX"
cd "$PREFIX"

[ -d mercury/.git ] || git clone -q https://github.com/Rhizomatica/mercury.git mercury
git -C mercury fetch -q --tags origin
git -C mercury checkout -q --detach "$MERCURY_SHA"
test "$(git -C mercury rev-parse HEAD)" = "$MERCURY_SHA"
make -C mercury -j"$(nproc)" >/dev/null
make -C mercury/utils watterson_test >/dev/null

[ -d hermes-net/.git ] || git clone -q https://github.com/Rhizomatica/hermes-net.git hermes-net
git -C hermes-net checkout -q -- .
git -C hermes-net checkout -q --detach "$HERMES_NET_SHA"
test "$(git -C hermes-net rev-parse HEAD)" = "$HERMES_NET_SHA"
git -C hermes-net apply "$REPO_ROOT/lab/phase1/hermes-vara-discard-stale-data.patch"
make -C hermes-net/uucpd clean >/dev/null
make -C hermes-net/uucpd >/dev/null

[ -d uucp/.git ] || git clone -q https://github.com/Rhizomatica/uucp.git uucp
git -C uucp checkout -q --detach "$UUCP_SHA"
test "$(git -C uucp rev-parse HEAD)" = "$UUCP_SHA"
(cd uucp && dpkg-buildpackage -b -us -uc > ../uucp-build.log 2>&1) || { tail -n 60 uucp-build.log; exit 1; }
$SUDO apt-get install -y -q ./uucp_*.deb >/dev/null
/usr/sbin/uucico --help 2>&1 | grep -q -- '--pre-agreed'

# uucico (setuid uucp) runs uuport itself, so the HERMES binaries must sit
# where the uucp user can execute them, not under a private home directory.
LIBDIR=/usr/local/lib/oceanmail-s0
$SUDO install -d -m 0755 "$LIBDIR"
$SUDO install -m 0755 hermes-net/uucpd/uucpd hermes-net/uucpd/uuport "$LIBDIR/"
git -C hermes-net rev-parse HEAD | $SUDO tee "$LIBDIR/hermes-net.sha" >/dev/null

cat > "$PREFIX/s0.env" <<EOF
export S0_MERCURY=$PREFIX/mercury/mercury
export S0_WATTERSON=$PREFIX/mercury/utils/watterson_test
export S0_UUCPD=$LIBDIR/uucpd
export S0_UUPORT=$LIBDIR/uuport
EOF
cat "$PREFIX/s0.env"
