#!/bin/bash
# Build the offline Station installer from the packages build-debs.sh made.
#
#   packaging/build-installer.sh DEBS_DIR OUT_DIR
#
# Runs in a fresh Debian 13 (trixie) system of the target architecture, with
# network: it downloads every package the Station packages need that a
# minimal Debian 13 does not already have, makes a flat apt repository of
# them plus the Station packages, and wraps it with install.sh into one
# self-extracting file:
#
#   OUT_DIR/oceanmail-station-installer-VERSION-ARCH.run
#   OUT_DIR/oceanmail-station-installer-VERSION-ARCH.run.sha256
#
# The dependency set is computed against the debian:trixie container image,
# which holds only Debian's required packages, so every standard Debian 13
# install already has whatever is not bundled.
set -euo pipefail

DEBS="$(cd "$1" && pwd)"
OUT="$(mkdir -p "$2" && cd "$2" && pwd)"
HERE="$(cd "$(dirname "$0")" && pwd)"
export DEBIAN_FRONTEND=noninteractive

ARCH="$(dpkg --print-architecture)"
VERSION="$(dpkg-deb -f "$DEBS"/oceanmail-station_*_"$ARCH".deb Version)"
NAME="oceanmail-station-installer-$VERSION-$ARCH"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

apt-get update -qq
# Dependency closure first, while the system is still the bare base image:
# download-only installs nothing, so the set is what a minimal Debian 13
# would need. curl is bundled for the health check.
apt-get clean
echo "postfix postfix/main_mailer_type select Local only" | debconf-set-selections
apt-get install -y -q --no-install-recommends --download-only \
    "$DEBS"/oceanmail-station_*.deb "$DEBS"/oceanmail-station-mail_*.deb \
    "$DEBS"/oceanmail-station-radio_*.deb "$DEBS"/oceanmail-hermes-uucpd_*.deb \
    "$DEBS"/mercury_*.deb "$DEBS"/uucp_*.deb curl >"$WORK/download.log" 2>&1 \
    || { tail -n 40 "$WORK/download.log"; exit 1; }

# Only now the tool that indexes the repository (it would have hidden its
# own dependencies from the closure above).
cp /var/cache/apt/archives/*.deb "$WORK/" 2>/dev/null || true
apt-get install -y -qq --no-install-recommends dpkg-dev >/dev/null

B="$WORK/$NAME"
mkdir -p "$B/repo"
mv "$WORK"/*.deb "$B/repo/"
cp "$DEBS"/*.deb "$B/repo/"
(cd "$B/repo" && dpkg-scanpackages --multiversion . /dev/null >Packages 2>/dev/null && gzip -9nk Packages)
cp "$HERE/installer/install.sh" "$B/install.sh"
chmod 0755 "$B/install.sh"
printf '%s\n' "$ARCH" >"$B/ARCH"
printf '%s\n' "$VERSION" >"$B/VERSION"
(cd "$B/repo" && ls -1 *.deb) >"$B/PACKAGES.txt"
cp "$HERE/installer/README.txt" "$B/README.txt"

tar -C "$B" -czf "$WORK/payload.tar.gz" .
SHA="$(sha256sum "$WORK/payload.tar.gz" | cut -d' ' -f1)"
sed -e "s/@VERSION@/$VERSION/g" -e "s/@ARCH@/$ARCH/g" -e "s/@SHA256@/$SHA/" \
    "$HERE/installer/selfextract.sh" >"$OUT/$NAME.run"
cat "$WORK/payload.tar.gz" >>"$OUT/$NAME.run"
chmod 0755 "$OUT/$NAME.run"
(cd "$OUT" && sha256sum "$NAME.run" >"$NAME.run.sha256")
printf 'Built %s (%s packages, %s)\n' "$OUT/$NAME.run" \
    "$(wc -l <"$B/PACKAGES.txt")" "$(du -h "$OUT/$NAME.run" | cut -f1)"
