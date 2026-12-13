#!/bin/sh
# OceanMail Station installer @VERSION@ (@ARCH@), Debian 13 (trixie).
# Run as root:  sudo sh oceanmail-station-installer-@VERSION@-@ARCH@.run
# Options are passed to the installer; --help lists them. --extract DIR
# only unpacks the bundle into DIR.
set -eu
PAYLOAD_SHA256=@SHA256@
SKIP=$(awk '/^__OCEANMAIL_PAYLOAD_BELOW__$/ { print NR + 1; exit }' "$0")
if command -v sha256sum >/dev/null 2>&1; then
    got=$(tail -n +"$SKIP" "$0" | sha256sum | cut -d' ' -f1)
    [ "$got" = "$PAYLOAD_SHA256" ] || { echo "installer is damaged (checksum mismatch); download it again" >&2; exit 1; }
fi
if [ "${1:-}" = --extract ]; then
    [ -n "${2:-}" ] || { echo "usage: $0 --extract DIR" >&2; exit 2; }
    mkdir -p "$2"
    tail -n +"$SKIP" "$0" | tar -xzf - -C "$2"
    echo "unpacked into $2; run: sudo sh $2/install.sh"
    exit 0
fi
T=$(mktemp -d "${TMPDIR:-/tmp}/oceanmail-installer.XXXXXX")
trap 'rm -rf "$T"' EXIT INT TERM
# apt reads the bundled packages as its unprivileged _apt user.
chmod 0755 "$T"
tail -n +"$SKIP" "$0" | tar -xzf - -C "$T"
rc=0
sh "$T/install.sh" "$@" || rc=$?
exit "$rc"
# shellcheck disable=SC2317 # payload marker: never run, found by the awk above
__OCEANMAIL_PAYLOAD_BELOW__
