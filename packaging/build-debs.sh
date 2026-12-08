#!/usr/bin/env bash
# Build the OceanMail Station boat packages on a Debian 13 (trixie) host for
# the host architecture (arm64 on the mounted Station, amd64 for gateways).
#
#   oceanmail-station          Rust Station service + evidence tools + unit
#   oceanmail-hermes-uucpd     HERMES uucpd/uuport at the exact pin with the
#                              tracked retirement patch + unit
#   oceanmail-station-radio    rigctld/Mercury/uucpd units and configuration
#                              (Architecture: all; depends on mercury, uucp,
#                              libhamlib-utils)
#   uucp (Rhizomatica fork)    with BUILD_UUCP=1, via the fork's own debian/
#   oceanmail-station-mail     setup/peer tools, rmail, UUCP poll timer
#                              (Architecture: all)
#   mercury (CLI daemon)       with BUILD_MERCURY=1, upstream `make install` at
#                              the exact pin (upstream v1.9.27 publishes no
#                              Linux .deb; its debian/ also builds the Go GUI)
#
# No containers on the boat: these install with apt and run under systemd.
# Usage: packaging/build-debs.sh OUT_DIR
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${1:?usage: build-debs.sh OUT_DIR}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

HERMES_NET_SHA=bf57ef14306b5788cdd1d3c2247d6552a631521c
HERMES_PATCH="$REPO_ROOT/lab/phase1/hermes-vara-discard-stale-data.patch"
HERMES_PATCH_SHA256=1e3b7adb501722f3535e5e6c2df5352a53ac557260bc0f11fc87a505adbe6270
UUCP_SHA=7d078eace86a18c8b861155777e40fcfbfd99c87
MERCURY_MIN_VERSION=1.9.27
MERCURY_TAG=v1.9.27
MERCURY_SHA=2433fa0d2141af4671b5b0d0391566667720c1c5
PKG_DIR="$REPO_ROOT/packaging/debian"

ARCH="$(dpkg --print-architecture)"
STATION_VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$REPO_ROOT/Cargo.toml" | head -n1)"
GIT_REV="$(git -C "$REPO_ROOT" rev-parse --short=12 HEAD 2>/dev/null || echo unknown)"
DEB_REVISION="${DEB_REVISION:-0~lab1}"
MAINTAINER="OceanMail Station <noreply@oceanmail.invalid>"

section() { printf '\n== %s ==\n' "$1"; }

install_common() { # $1 = root
    install -d -m 0755 "$1/DEBIAN" "$1/usr/share/doc/$2"
}

install_man8() { # $1 = root, $2 = page name: compressed the Debian way
    install -d -m 0755 "$1/usr/share/man/man8"
    gzip -9n -c "$PKG_DIR/man/$2.8" > "$1/usr/share/man/man8/$2.8.gz"
    chmod 0644 "$1/usr/share/man/man8/$2.8.gz"
}

shlib_depends() { # absolute paths of ELF binaries -> Depends value
    local d
    d="$(mktemp -d)"
    mkdir -p "$d/debian"
    printf 'Source: x\n\nPackage: x\nArchitecture: any\n' > "$d/debian/control"
    (cd "$d" && dpkg-shlibdeps -O "$@" 2>/dev/null) | sed -n 's/^shlibs:Depends=//p'
    rm -rf "$d"
}

build_deb() { # $1 = root dir
    find "$1" -path "$1/DEBIAN" -prune -o -type f -print0 \
        | sort -z | xargs -0 md5sum | sed "s| $1/| |" > "$1/DEBIAN/md5sums"
    dpkg-deb --root-owner-group -Zxz --build "$1" "$OUT/" >/dev/null
}


# Enable-by-default units, the way dh_installsystemd does it: enabled on first
# install, the admin's enable/disable choice kept across upgrades and across
# remove + reinstall (deb-systemd-helper keeps that state until purge).
dsh_postinst() { # units...
    local u
    for u in "$@"; do cat <<SNIPPET
    deb-systemd-helper unmask '$u' >/dev/null || true
    if [ -n "\$2" ] && [ ! -e '/var/lib/systemd/deb-systemd-helper-enabled/$u.dsh-also' ]; then
        # Upgrade from a version that used systemctl directly: no helper
        # state yet, so keep the admin's current enable/disable choice.
        if systemctl --quiet is-enabled '$u' 2>/dev/null; then
            deb-systemd-helper enable '$u' >/dev/null || true
        else
            deb-systemd-helper update-state '$u' >/dev/null || true
        fi
    elif deb-systemd-helper --quiet was-enabled '$u'; then
        deb-systemd-helper enable '$u' >/dev/null || true
    else
        deb-systemd-helper update-state '$u' >/dev/null || true
    fi
SNIPPET
    done
}

dsh_postrm() { # root units...
    local r="$1"
    shift
    cat > "$r/DEBIAN/postrm" <<SNIPPET
#!/bin/sh
set -e
systemctl daemon-reload >/dev/null 2>&1 || true
if [ "\$1" = remove ]; then
    deb-systemd-helper mask $* >/dev/null || true
fi
if [ "\$1" = purge ]; then
    deb-systemd-helper purge $* >/dev/null || true
    deb-systemd-helper unmask $* >/dev/null || true
fi
SNIPPET
    chmod 0755 "$r/DEBIAN/postrm"
}

# ---------------------------------------------------------------- station
section "oceanmail-station $STATION_VERSION-$DEB_REVISION ($ARCH, git $GIT_REV)"
cargo build --release --locked --manifest-path "$REPO_ROOT/Cargo.toml"
R="$WORK/oceanmail-station"
install_common "$R" oceanmail-station
for bin in oceanmail-station oceanmail-uucp-evidence oceanmail-remote-receipt-evidence oceanmail-returned-receipt-evidence oceanmail-device-pairing; do
    install -D -m 0755 "$REPO_ROOT/target/release/$bin" "$R/usr/bin/$bin"
done
install -D -m 0644 "$PKG_DIR/units/oceanmail-station.service" "$R/usr/lib/systemd/system/oceanmail-station.service"
install -D -m 0644 "$PKG_DIR/etc/oceanmail-station.default" "$R/etc/default/oceanmail-station"
install -D -m 0644 /dev/stdin "$R/usr/lib/sysusers.d/oceanmail-station.conf" <<'SYSUSERS'
u oceanmail - "OceanMail Station" /var/lib/oceanmail-station
SYSUSERS
install -m 0644 "$REPO_ROOT/LICENSE" "$R/usr/share/doc/oceanmail-station/LICENSE"
printf 'git %s\n' "$GIT_REV" > "$R/usr/share/doc/oceanmail-station/SOURCE"
printf '/etc/default/oceanmail-station\n' > "$R/DEBIAN/conffiles"
cat > "$R/DEBIAN/control" <<CONTROL
Package: oceanmail-station
Version: $STATION_VERSION-$DEB_REVISION
Architecture: $ARCH
Maintainer: $MAINTAINER
Section: mail
Priority: optional
Depends: $(shlib_depends "$R/usr/bin/oceanmail-station"), postfix, systemd, init-system-helpers
Description: OceanMail Station service (laboratory build)
 Station queue observer, loopback-only API and delivery-evidence tools.
 Laboratory build: production storage encryption and per-user key
 separation are not implemented.
CONTROL
{
cat <<'POSTINST'
#!/bin/sh
set -e
if [ "$1" = configure ]; then
    systemd-sysusers oceanmail-station.conf || true
    # ADR-013 submission policy socket directory, inside the Postfix queue
    # directory so a chrooted smtpd can reach it.
    if getent group postfix >/dev/null && [ -d /var/spool/postfix ]; then
        install -d -o oceanmail -g postfix -m 2750 /var/spool/postfix/oceanmail
    fi
    systemctl daemon-reload >/dev/null 2>&1 || true
POSTINST
dsh_postinst oceanmail-station.service
cat <<'POSTINST'
    # Start it when enabled (also after remove + reinstall, when prerm
    # stopped it); restart picks up a new binary on upgrade.
    if [ "$(systemctl is-enabled oceanmail-station.service 2>/dev/null || true)" = enabled ]; then
        systemctl restart oceanmail-station.service >/dev/null 2>&1 || true
    else
        # Boot startup disabled but running: still apply the new binary.
        systemctl try-restart oceanmail-station.service >/dev/null 2>&1 || true
    fi
fi
POSTINST
} > "$R/DEBIAN/postinst"
cat > "$R/DEBIAN/prerm" <<'PRERM'
#!/bin/sh
set -e
if [ "$1" = remove ]; then
    systemctl stop oceanmail-station.service >/dev/null 2>&1 || true
fi
PRERM
chmod 0755 "$R/DEBIAN/postinst" "$R/DEBIAN/prerm"
dsh_postrm "$R" oceanmail-station.service
build_deb "$R"

# ---------------------------------------------------------------- HERMES uucpd
HERMES_VERSION="0.0~git${HERMES_NET_SHA:0:7}-$DEB_REVISION"
section "oceanmail-hermes-uucpd $HERMES_VERSION ($ARCH)"
test "$(sha256sum "$HERMES_PATCH" | cut -d' ' -f1)" = "$HERMES_PATCH_SHA256"
git clone --quiet https://github.com/Rhizomatica/hermes-net.git "$WORK/hermes-net"
git -C "$WORK/hermes-net" checkout --quiet --detach "$HERMES_NET_SHA"
test "$(git -C "$WORK/hermes-net" rev-parse HEAD)" = "$HERMES_NET_SHA"
git -C "$WORK/hermes-net" apply --check "$HERMES_PATCH"
git -C "$WORK/hermes-net" apply "$HERMES_PATCH"
make -C "$WORK/hermes-net/uucpd" clean >/dev/null
make -C "$WORK/hermes-net/uucpd"
R="$WORK/oceanmail-hermes-uucpd"
install_common "$R" oceanmail-hermes-uucpd
install -D -m 0755 "$WORK/hermes-net/uucpd/uucpd" "$R/usr/bin/uucpd"
install -D -m 0755 "$WORK/hermes-net/uucpd/uuport" "$R/usr/bin/uuport"
D="$R/usr/share/doc/oceanmail-hermes-uucpd"
install -m 0644 "$WORK/hermes-net/uucpd/LICENSE" "$D/LICENSE"
install -m 0644 "$HERMES_PATCH" "$D/hermes-vara-discard-stale-data.patch"
install -m 0644 "$REPO_ROOT/lab/phase1/HERMES_PATCH_NOTICE.md" "$D/HERMES_PATCH_NOTICE.md"
printf '%s\n' "$HERMES_NET_SHA" > "$D/hermes-net.sha"
printf '%s  hermes-vara-discard-stale-data.patch\n' "$HERMES_PATCH_SHA256" > "$D/patch.sha256"
cat > "$R/DEBIAN/control" <<CONTROL
Package: oceanmail-hermes-uucpd
Version: $HERMES_VERSION
Architecture: $ARCH
Maintainer: $MAINTAINER
Section: net
Priority: optional
Depends: $(shlib_depends "$R/usr/bin/uucpd" "$R/usr/bin/uuport"), uucp (>= 1.07-39), psmisc
Conflicts: uucpd
Replaces: uucpd
Provides: uucpd
Description: HERMES uucpd/uuport for OceanMail Station (pinned, patched)
 Rhizomatica hermes-net uucpd and uuport at $HERMES_NET_SHA with
 OceanMail's tracked session-retirement patch. Only uucpd/uuport are
 shipped; the rest of hermes-net is not. See HERMES_PATCH_NOTICE.md.
CONTROL
build_deb "$R"

# ---------------------------------------------------------------- radio units
RADIO_VERSION="$STATION_VERSION-$DEB_REVISION"
section "oceanmail-station-radio $RADIO_VERSION (all)"
R="$WORK/oceanmail-station-radio"
install_common "$R" oceanmail-station-radio
for unit in oceanmail-rigctld oceanmail-mercury oceanmail-uucpd; do
    install -D -m 0644 "$PKG_DIR/units/$unit.service" "$R/usr/lib/systemd/system/$unit.service"
    install -D -m 0644 "$PKG_DIR/etc/$unit.default" "$R/etc/default/$unit"
done
install -D -m 0644 "$PKG_DIR/etc/mercury.ini" "$R/etc/oceanmail/mercury.ini"
install -D -m 0755 "$PKG_DIR/radio/oceanmail-radio-setup" "$R/usr/sbin/oceanmail-radio-setup"
install_man8 "$R" oceanmail-radio-setup
install -D -m 0644 /dev/stdin "$R/usr/lib/sysusers.d/oceanmail-station-radio.conf" <<'SYSUSERS'
u oceanmail-radio - "OceanMail radio (rigctld, Mercury)" /nonexistent
m oceanmail-radio dialout
m oceanmail-radio audio
SYSUSERS
printf '%s\n' /etc/default/oceanmail-rigctld /etc/default/oceanmail-mercury \
    /etc/default/oceanmail-uucpd /etc/oceanmail/mercury.ini > "$R/DEBIAN/conffiles"
cat > "$R/DEBIAN/control" <<CONTROL
Package: oceanmail-station-radio
Version: $RADIO_VERSION
Architecture: all
Maintainer: $MAINTAINER
Section: hamradio
Priority: optional
Depends: oceanmail-hermes-uucpd, mercury (>= ${MERCURY_MIN_VERSION}~), libhamlib-utils, uucp (>= 1.07-39), postfix, systemd
Description: OceanMail Station radio services (rigctld, Mercury, uucpd)
 systemd units and configuration for the onboard Station radio path:
 rigctld is the sole owner of the radio's CAT serial port, Mercury keys PTT
 through it over Hamlib NET, and HERMES uucpd carries UUCP over Mercury's
 TNC. Nothing starts until the owner configures the radio and creates
 /etc/oceanmail/radio.configured. Ports are restricted to localhost.
CONTROL
cat > "$R/DEBIAN/postinst" <<'POSTINST'
#!/bin/sh
set -e
if [ "$1" = configure ]; then
    systemd-sysusers oceanmail-station-radio.conf || true
    systemctl daemon-reload >/dev/null 2>&1 || true
    # On upgrade, restart uucpd only if it is already running, so it picks up
    # the new unit's user and sandbox. Stopped units stay stopped.
    if [ -n "$2" ]; then
        systemctl try-restart oceanmail-uucpd.service >/dev/null 2>&1 || true
    fi
fi
POSTINST
cat > "$R/DEBIAN/prerm" <<'PRERM'
#!/bin/sh
set -e
if [ "$1" = remove ]; then
    for u in oceanmail-uucpd oceanmail-mercury oceanmail-rigctld; do
        systemctl stop "$u.service" >/dev/null 2>&1 || true
        systemctl disable "$u.service" >/dev/null 2>&1 || true
    done
fi
PRERM
chmod 0755 "$R/DEBIAN/postinst" "$R/DEBIAN/prerm"
build_deb "$R"

# ---------------------------------------------------------------- mail path
MAIL_VERSION="$STATION_VERSION-$DEB_REVISION"
section "oceanmail-station-mail $MAIL_VERSION (all)"
R="$WORK/oceanmail-station-mail"
install_common "$R" oceanmail-station-mail
install -D -m 0755 "$PKG_DIR/mail/oceanmail-station-setup" "$R/usr/sbin/oceanmail-station-setup"
install -D -m 0755 "$PKG_DIR/mail/oceanmail-peer" "$R/usr/sbin/oceanmail-peer"
install -D -m 0755 "$PKG_DIR/mail/oceanmail-station-doctor" "$R/usr/sbin/oceanmail-station-doctor"
install -D -m 0755 "$PKG_DIR/mail/rmail" "$R/usr/lib/oceanmail/rmail"
for page in oceanmail-station-setup oceanmail-peer oceanmail-station-doctor; do
    install_man8 "$R" "$page"
done
for unit in oceanmail-uucp-poll.service oceanmail-uucp-poll.timer; do
    install -D -m 0644 "$PKG_DIR/units/$unit" "$R/usr/lib/systemd/system/$unit"
done
install -m 0644 "$REPO_ROOT/LICENSE" "$R/usr/share/doc/oceanmail-station-mail/LICENSE"
cat > "$R/DEBIAN/control" <<CONTROL
Package: oceanmail-station-mail
Version: $MAIL_VERSION
Architecture: all
Maintainer: $MAINTAINER
Section: mail
Priority: optional
Depends: oceanmail-station (= $STATION_VERSION-$DEB_REVISION), oceanmail-station-radio (= $RADIO_VERSION), postfix, uucp (>= 1.07-39), systemd, init-system-helpers
Description: OceanMail Station mail path (Postfix to UUCP over HERMES)
 Wires Postfix to Taylor UUCP and HERMES uucpd, the OceanMail 0.2 running
 mail path between Stations. oceanmail-station-setup sets the Station's
 Grid name (call sign) and mail domain; oceanmail-peer adds the Stations
 it exchanges mail with; a systemd timer calls peers that have queued mail.
 Peers may run only rmail, which hands mail to the local Postfix. Postfix
 listens on loopback only; LAN submission is not configured.
CONTROL
{
cat <<'POSTINST'
#!/bin/sh
set -e
if [ "$1" = configure ]; then
    systemctl daemon-reload >/dev/null 2>&1 || true
POSTINST
dsh_postinst oceanmail-uucp-poll.timer
cat <<'POSTINST'
    if [ "$(systemctl is-enabled oceanmail-uucp-poll.timer 2>/dev/null || true)" = enabled ]; then
        systemctl start oceanmail-uucp-poll.timer >/dev/null 2>&1 || true
    fi
fi
POSTINST
} > "$R/DEBIAN/postinst"
cat > "$R/DEBIAN/prerm" <<'PRERM'
#!/bin/sh
set -e
if [ "$1" = remove ]; then
    systemctl stop oceanmail-uucp-poll.timer oceanmail-uucp-poll.service >/dev/null 2>&1 || true
fi
PRERM
chmod 0755 "$R/DEBIAN/postinst" "$R/DEBIAN/prerm"
dsh_postrm "$R" oceanmail-uucp-poll.timer
build_deb "$R"

# ---------------------------------------------------------------- uucp fork
if [ "${BUILD_UUCP:-0}" = 1 ]; then
    section "uucp (Rhizomatica fork $UUCP_SHA, $ARCH)"
    git clone --quiet https://github.com/Rhizomatica/uucp.git "$WORK/uucp"
    git -C "$WORK/uucp" checkout --quiet --detach "$UUCP_SHA"
    test "$(git -C "$WORK/uucp" rev-parse HEAD)" = "$UUCP_SHA"
    (cd "$WORK/uucp" && dpkg-buildpackage -b -us -uc >/dev/null)
    cp "$WORK"/uucp_*.deb "$OUT/"
fi

# ---------------------------------------------------------------- mercury
if [ "${BUILD_MERCURY:-0}" = 1 ]; then
    MERCURY_VERSION="${MERCURY_TAG#v}-0~oceanmail1"
    section "mercury $MERCURY_VERSION ($MERCURY_SHA, $ARCH)"
    git clone --quiet https://github.com/Rhizomatica/mercury.git "$WORK/mercury"
    git -C "$WORK/mercury" fetch --quiet --tags origin
    test "$(git -C "$WORK/mercury" rev-parse "refs/tags/${MERCURY_TAG}^{commit}")" = "$MERCURY_SHA"
    git -C "$WORK/mercury" checkout --quiet --detach "$MERCURY_SHA"
    make -C "$WORK/mercury" -j"$(nproc)"
    make -C "$WORK/mercury" test
    R="$WORK/mercury-pkg"
    install_common "$R" mercury
    make -C "$WORK/mercury" install DESTDIR="$R" prefix=/usr PREFIX=/usr
    test -x "$R/usr/bin/mercury"
    install -m 0644 "$WORK/mercury/LICENSE" "$R/usr/share/doc/mercury/LICENSE"
    printf '%s %s\n' "$MERCURY_TAG" "$MERCURY_SHA" > "$R/usr/share/doc/mercury/SOURCE"
    cat > "$R/DEBIAN/control" <<CONTROL
Package: mercury
Version: $MERCURY_VERSION
Architecture: $ARCH
Maintainer: $MAINTAINER
Section: comm
Priority: optional
Depends: $(shlib_depends "$R/usr/bin/mercury")
Homepage: https://github.com/Rhizomatica/mercury
Description: HF modem for store-and-forward communication (OceanMail build)
 Unmodified Rhizomatica Mercury $MERCURY_TAG ($MERCURY_SHA), command-line
 daemon only, built with upstream make install for OceanMail Stations.
CONTROL
    build_deb "$R"
fi

section "Built"
ls -l "$OUT"
(cd "$OUT" && sha256sum ./*.deb)
