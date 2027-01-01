#!/bin/sh
# OceanMail Station installer: installs the Station packages from the bundled
# offline package repository, then sets up the Station's name, mail domain
# and peers. Runs on Debian 13 (trixie) with systemd, as root. Needs no
# network: every package the Station needs beyond a standard Debian install
# is in the bundle.
#
#   install.sh                          ask the questions on the terminal
#   install.sh --grid-name NAME --mail-domain DOMAIN [--peer NAME=DOMAIN]...
#              [--gateway NAME=DOMAIN] [--yes]
#   install.sh --boat-name "BOAT" --mail-domain DOMAIN ...
#   install.sh --packages-only          install or upgrade packages, ask nothing
#
#   --grid-name NAME       the vessel's call sign (fixed after setup)
#   --boat-name "BOAT"     no call sign: derive the name from the boat name
#   --mail-domain DOMAIN   the mail domain this Station delivers locally
#   --peer NAME=DOMAIN     a Station to exchange mail with (repeatable)
#   --gateway NAME=DOMAIN  a peer that also takes all other outside mail
#   --yes                  do not ask; fail if something required is missing
#
# Running it again upgrades the packages and keeps the existing setup. The
# radio is set up afterwards with oceanmail-radio-setup (man 8
# oceanmail-radio-setup); this installer never keys or retunes a radio.
set -eu

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$HERE/repo"
BUNDLE_ARCH="$(cat "$HERE/ARCH")"
BUNDLE_VERSION="$(cat "$HERE/VERSION")"
LOG=/var/log/oceanmail-station-install.log

GRID=""
BOAT=""
DOMAIN=""
PEERS=""
GATEWAY=""
YES=0
PACKAGES_ONLY=0

say() { printf '%s\n' "$*"; }
step() { printf '\n== %s\n' "$*"; }
die() { printf 'oceanmail-station installer: %s\n' "$*" >&2; exit 1; }
usage() { sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'; exit "${1:-2}"; }

while [ $# -gt 0 ]; do
    case "$1" in
        --grid-name) GRID="${2:-}"; shift 2 ;;
        --boat-name) BOAT="${2:-}"; shift 2 ;;
        --mail-domain) DOMAIN="${2:-}"; shift 2 ;;
        --peer) PEERS="$PEERS ${2:-}"; shift 2 ;;
        --gateway) GATEWAY="${2:-}"; shift 2 ;;
        --yes|-y) YES=1; shift ;;
        --packages-only) PACKAGES_ONLY=1; shift ;;
        -h|--help) usage 0 ;;
        *) usage ;;
    esac
done

# Questions go to the terminal when there is one, else to stdin/stdout.
if [ "$YES" = 0 ] && [ -r /dev/tty ] && [ -w /dev/tty ] && (: </dev/tty) 2>/dev/null; then
    exec 3</dev/tty
else
    # Reuse the inherited stdin: reopening /dev/stdin would restart a
    # redirected answers file from the top for every question.
    exec 3<&0
fi
ask() { # var prompt [default]
    [ "$YES" = 0 ] || die "missing answer for: $2 (give it as an option with --yes)"
    if [ -n "${3:-}" ]; then printf '%s [%s]: ' "$2" "$3"; else printf '%s: ' "$2"; fi
    IFS= read -r answer <&3 || answer=""
    [ -n "$answer" ] || answer="${3:-}"
    eval "$1=\$answer"
}

valid_pair() { printf '%s' "$1" | grep -Eq '^[A-Za-z0-9-]+=[A-Za-z0-9.-]+$'; }

# The same check as oceanmail-station-setup, made before anything is installed.
NAME_RULE="a Station name is the vessel's call sign (such as WDC1234 or WKRP), or for a vessel without one the boat name, a hyphen and 4 characters without 0, o, 1, l or i (such as seawitch-7k2q)"
valid_grid_name() { # ADR-011, as the Server takes it (src/station_name.rs)
    case "$1" in ""|root|ship|*[!a-z0-9-]*) return 1 ;; esac
    [ "${#1}" -le 32 ] || return 1
    printf '%s' "$1" | LC_ALL=C grep -Eq \
        -e '^[a-z][0-9][a-z0-9]{1,5}$' \
        -e '^([a-z][a-z0-9]|[0-9][a-z])[0-9][a-z0-9]{1,4}$' \
        -e '^([a-z][a-z0-9]{2}|[0-9][a-z][a-z0-9]|[0-9]{2}[a-z])[0-9][a-z0-9]{1,3}$' \
        -e '^[a-z]{4}$' \
        -e '^[a-z0-9]+-[a-hjkmnp-z2-9]{4}$'
}

# ------------------------------------------------------------ preflight
[ "$(id -u)" = 0 ] || die "run as root (sudo sh $(basename "$0"))"
[ -r /etc/os-release ] || die "cannot read /etc/os-release"
# shellcheck source=/dev/null # read on the target host
OS_ID="$(. /etc/os-release && printf '%s' "${ID:-}")"
# shellcheck source=/dev/null # read on the target host
OS_LIKE="$(. /etc/os-release && printf '%s' "${ID_LIKE:-}")"
# shellcheck source=/dev/null # read on the target host
OS_CODENAME="$(. /etc/os-release && printf '%s' "${VERSION_CODENAME:-}")"
case " $OS_ID $OS_LIKE " in
    *" debian "*) ;;
    *) die "this installer is for Debian 13 (trixie); this system is '$OS_ID'" ;;
esac
[ "$OS_CODENAME" = trixie ] || die "this installer is for Debian 13 (trixie); this system is '${OS_CODENAME:-unknown}'"
ARCH="$(dpkg --print-architecture)"
[ "$ARCH" = "$BUNDLE_ARCH" ] || die "this installer is for $BUNDLE_ARCH; this system is $ARCH. Download the $ARCH installer."
[ -d /run/systemd/system ] || die "systemd is not running; the Station runs as systemd services"
for p in $PEERS $GATEWAY; do valid_pair "$p" || die "peer must be NAME=DOMAIN, got '$p'"; done

say "OceanMail Station $BUNDLE_VERSION ($BUNDLE_ARCH) installer"
say "Log: $LOG"

ALREADY=""
[ -f /etc/oceanmail/station.conf ] && ALREADY="$(sed -n 's/^grid_name=//p' /etc/oceanmail/station.conf)"

# ------------------------------------------------------------ questions
if [ "$PACKAGES_ONLY" = 0 ] && [ -z "$ALREADY" ]; then
    if [ -z "$GRID" ] && [ -z "$BOAT" ]; then
        say ""
        say "The Station's Grid name is the vessel's call sign. It is fixed after"
        say "setup. A boat with no call sign can use its boat name instead."
        ask GRID "Call sign (leave empty to use the boat name)" ""
        if [ -z "$GRID" ]; then
            ask BOAT "Boat name" ""
            [ -n "$BOAT" ] || die "a call sign or a boat name is needed"
        fi
    fi
    if [ -n "$GRID" ]; then
        GRID="$(printf '%s' "$GRID" | tr '[:upper:]' '[:lower:]')"
        valid_grid_name "$GRID" || die "'$GRID' is refused: $NAME_RULE"
    fi
    if [ -z "$DOMAIN" ]; then
        say ""
        say "The mail domain is the part after @ in this boat's addresses."
        ask DOMAIN "Mail domain" ""
        [ -n "$DOMAIN" ] || die "a mail domain is needed"
    fi
    if [ -z "$PEERS" ] && [ -z "$GATEWAY" ] && [ "$YES" = 0 ]; then
        say ""
        say "Peers are the Stations this one exchanges mail with, as NAME=DOMAIN"
        say "(for example shore1=shore1.example). Leave empty when done."
        while :; do
            ask p "Peer" ""
            [ -n "$p" ] || break
            if valid_pair "$p"; then PEERS="$PEERS $p"; else say "  not NAME=DOMAIN, try again"; fi
        done
        if [ -n "$PEERS" ]; then
            ask g "Which peer is the gateway for all other mail? (name, or empty for none)" ""
            if [ -n "$g" ]; then
                for p in $PEERS; do [ "${p%%=*}" = "$g" ] && GATEWAY="$p"; done
                [ -n "$GATEWAY" ] || die "'$g' is not one of the peers given"
                NEW=""; for p in $PEERS; do [ "$p" = "$GATEWAY" ] || NEW="$NEW $p"; done
                PEERS="$NEW"
            fi
        fi
    fi
elif [ -n "$ALREADY" ] && [ "$PACKAGES_ONLY" = 0 ]; then
    say "This Station is already set up as '$ALREADY'; upgrading packages and keeping its setup."
fi

# ------------------------------------------------------------ packages
step "Installing packages from the bundle (no network needed)"
export DEBIAN_FRONTEND=noninteractive
if ! dpkg -s postfix >/dev/null 2>&1; then
    echo "postfix postfix/main_mailer_type select Local only" | debconf-set-selections
    echo "postfix postfix/mailname string ${DOMAIN:-localhost}" | debconf-set-selections
fi
LIST="$(mktemp)"
trap 'rm -f "$LIST"' EXIT
printf 'deb [trusted=yes] file:%s ./\n' "$REPO" >"$LIST"
# Only the bundle is used as a source, so this works on a boat with no
# internet and never pulls a different version from elsewhere.
APT_OPTS="-o Dir::Etc::SourceList=$LIST -o Dir::Etc::SourceParts=- -o APT::Get::List-Cleanup=0"
# shellcheck disable=SC2086
{
    apt-get $APT_OPTS update
    apt-get $APT_OPTS install -y --no-install-recommends \
        oceanmail-station oceanmail-station-mail oceanmail-station-radio mercury curl
} >>"$LOG" 2>&1 || { tail -n 30 "$LOG" >&2; die "package installation failed; see $LOG"; }
dpkg-query -W -f '  ${Package} ${Version}\n' oceanmail-station oceanmail-station-mail \
    oceanmail-station-radio mercury postfix

[ "$PACKAGES_ONLY" = 0 ] || { say ""; say "Packages installed. Set up with: oceanmail-station-setup (man 8 oceanmail-station-setup)"; exit 0; }

# ------------------------------------------------------------ setup
if [ -z "$ALREADY" ]; then
    step "Setting up the Station"
    if [ -n "$BOAT" ]; then
        oceanmail-station-setup --boat-name "$BOAT" --mail-domain "$DOMAIN"
    else
        oceanmail-station-setup --grid-name "$GRID" --mail-domain "$DOMAIN"
    fi
fi
for p in $PEERS; do
    oceanmail-peer add "${p%%=*}" --mail-domain "${p#*=}"
done
if [ -n "$GATEWAY" ]; then
    oceanmail-peer add "${GATEWAY%%=*}" --mail-domain "${GATEWAY#*=}" --default-route
fi
systemctl restart oceanmail-station.service

step "Health check"
# Give the Station service a moment to open its API after the restart.
for _ in 1 2 3 4 5 6 7 8 9 10; do
    curl -fsS --max-time 2 http://127.0.0.1:8080/api/v1/health >/dev/null 2>&1 && break
    sleep 1
done
rc=0
oceanmail-station-doctor || rc=$?

say ""
say "Next: connect the radio and sound card, then run"
say "  oceanmail-radio-setup --list-rigs TEXT       (find the radio's model number)"
say "  oceanmail-radio-setup --rig-model N --cat-device /dev/... --audio-in DEV --audio-out DEV"
say "  oceanmail-radio-setup --test && oceanmail-radio-setup --enable"
say "See man 8 oceanmail-radio-setup. Add peers later with oceanmail-peer."
exit "$rc"
