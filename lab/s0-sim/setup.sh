#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Build the pinned S0 simulator toolchain on a Debian/Ubuntu host (root/sudo).
#
#   lab/s0-sim/setup.sh [PREFIX]      default PREFIX=$HOME/s0-upstream
#
# Builds, at the same pin the Station packages use:
#   Mercury v1.9.27 (2433fa0d) + utils/watterson_test
# Writes the env lines the arm scripts read (S0_MERCURY, S0_WATTERSON) to
# PREFIX/s0.env and prints them.
set -euo pipefail

PREFIX="${1:-$HOME/s0-upstream}"
MERCURY_SHA=2433fa0d2141af4671b5b0d0391566667720c1c5
SUDO=""
[ "$(id -u)" -eq 0 ] || SUDO=sudo

$SUDO apt-get update -q
$SUDO env DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends \
    build-essential git pkg-config ca-certificates python3 python3-numpy util-linux \
    libasound2-dev libpulse-dev libhamlib-dev libssl-dev

mkdir -p "$PREFIX"
cd "$PREFIX"

[ -d mercury/.git ] || git clone -q https://github.com/Rhizomatica/mercury.git mercury
git -C mercury fetch -q --tags origin
git -C mercury checkout -q --detach "$MERCURY_SHA"
test "$(git -C mercury rev-parse HEAD)" = "$MERCURY_SHA"
make -C mercury -j"$(nproc)" >/dev/null
make -C mercury/utils watterson_test >/dev/null

cat > "$PREFIX/s0.env" <<ENV
export S0_MERCURY=$PREFIX/mercury/mercury
export S0_WATTERSON=$PREFIX/mercury/utils/watterson_test
ENV
cat "$PREFIX/s0.env"
