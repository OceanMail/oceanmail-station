#!/usr/bin/env bash
# Build the OceanMail Station boat packages on a Debian 13 (trixie) host for
# the host architecture (arm64 on the mounted Station, amd64 for gateways).
#
#   oceanmail-station          Rust Station service + evidence tools + unit
#   oceanmail-station-radio    rigctld/Mercury units and configuration
#                              (Architecture: all; depends on mercury,
#                              libhamlib-utils)
#   oceanmail-station-mail     setup/peer/doctor tools, OCP mail link unit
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

# Debian changelog date: SOURCE_DATE_EPOCH, else the commit time, so a rebuild
# of the same commit gives the same changelog.Debian.gz.
CHANGELOG_EPOCH="${SOURCE_DATE_EPOCH:-$(git -C "$REPO_ROOT" log -1 --format=%ct 2>/dev/null || date +%s)}"
CHANGELOG_DATE="$(LC_ALL=C date -u -R -d "@$CHANGELOG_EPOCH")"

install_changelog() { # $1 = root, $2 = package, $3 = version, $4 = entry text
    printf '%s (%s) trixie; urgency=medium\n\n  * %s\n\n -- %s  %s\n' \
        "$2" "$3" "$4" "$MAINTAINER" "$CHANGELOG_DATE" \
        | gzip -9n > "$1/usr/share/doc/$2/changelog.Debian.gz"
    chmod 0644 "$1/usr/share/doc/$2/changelog.Debian.gz"
}

deb_license_text() { # $1 = license file: copyright-format continuation lines
    sed -e 's/[[:space:]]*$//' -e 's/^$/./' -e 's/^/ /' "$1"
}

install_oceanmail_copyright() { # $1 = root, $2 = package, $3 = optional Comment
    {
        printf '%s\n' \
            'Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/' \
            'Upstream-Name: OceanMail Station' \
            'Source: https://github.com/OceanMail/oceanmail-station'
        if [ -n "${3:-}" ]; then printf 'Comment: %s\n' "$3"; fi
        printf '\n%s\n' 'Files: *'
        printf '%s\n' 'Copyright: OceanMail contributors' 'License: AGPL-3.0-only' ''
        printf '%s\n' 'License: AGPL-3.0-only'
        deb_license_text "$REPO_ROOT/LICENSE"
    } > "$1/usr/share/doc/$2/copyright"
    chmod 0644 "$1/usr/share/doc/$2/copyright"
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
# deb-systemd-helper comes from init-system-helpers, which is Essential, so no
# package lists it in Depends (Debian policy 3.5; lintian E
# depends-on-essential-package-without-using-version, station #466).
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
for bin in oceanmail-station oceanmail-ocp oceanmail-device-pairing oceanmail-station-wharf; do
    install -D -m 0755 "$REPO_ROOT/target/release/$bin" "$R/usr/bin/$bin"
done
for page in oceanmail-ocp oceanmail-device-pairing oceanmail-station-wharf; do
    install_man8 "$R" "$page"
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
Depends: $(shlib_depends "$R/usr/bin/oceanmail-station"), postfix, systemd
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
install_changelog "$R" oceanmail-station "$STATION_VERSION-$DEB_REVISION" "Lab build of OceanMail Station from git $GIT_REV."
install_oceanmail_copyright "$R" oceanmail-station \
    "The binaries statically link third-party Rust crates under their own licenses, listed in Cargo.lock at the git revision in SOURCE. See LICENSING.md: this file does not clear third-party binary redistribution."
build_deb "$R"

# ---------------------------------------------------------------- radio units
RADIO_VERSION="$STATION_VERSION-$DEB_REVISION"
section "oceanmail-station-radio $RADIO_VERSION (all)"
R="$WORK/oceanmail-station-radio"
install_common "$R" oceanmail-station-radio
for unit in oceanmail-rigctld oceanmail-mercury; do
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
    /etc/oceanmail/mercury.ini > "$R/DEBIAN/conffiles"
cat > "$R/DEBIAN/control" <<CONTROL
Package: oceanmail-station-radio
Version: $RADIO_VERSION
Architecture: all
Maintainer: $MAINTAINER
Section: hamradio
Priority: optional
Depends: mercury (>= ${MERCURY_MIN_VERSION}~), libhamlib-utils, systemd
Description: OceanMail Station radio services (rigctld, Mercury)
 systemd units and configuration for the onboard Station radio path:
 rigctld is the sole owner of the radio's CAT serial port and Mercury keys
 PTT through it over Hamlib NET. The OCP mail link (oceanmail-station-mail)
 is Mercury's TNC client. Nothing starts until the owner configures the radio and creates
 /etc/oceanmail/radio.configured. Ports are restricted to localhost.
CONTROL
cat > "$R/DEBIAN/postinst" <<'POSTINST'
#!/bin/sh
set -e
if [ "$1" = configure ]; then
    systemd-sysusers oceanmail-station-radio.conf || true
    systemctl daemon-reload >/dev/null 2>&1 || true
fi
POSTINST
cat > "$R/DEBIAN/prerm" <<'PRERM'
#!/bin/sh
set -e
if [ "$1" = remove ]; then
    for u in oceanmail-mercury oceanmail-rigctld; do
        systemctl stop "$u.service" >/dev/null 2>&1 || true
        systemctl disable "$u.service" >/dev/null 2>&1 || true
    done
fi
PRERM
chmod 0755 "$R/DEBIAN/postinst" "$R/DEBIAN/prerm"
install_changelog "$R" oceanmail-station-radio "$RADIO_VERSION" "Lab build of OceanMail Station radio units from git $GIT_REV."
install_oceanmail_copyright "$R" oceanmail-station-radio
build_deb "$R"

# ---------------------------------------------------------------- mail path
MAIL_VERSION="$STATION_VERSION-$DEB_REVISION"
section "oceanmail-station-mail $MAIL_VERSION (all)"
R="$WORK/oceanmail-station-mail"
install_common "$R" oceanmail-station-mail
install -D -m 0755 "$PKG_DIR/mail/oceanmail-station-setup" "$R/usr/sbin/oceanmail-station-setup"
install -D -m 0755 "$PKG_DIR/mail/oceanmail-peer" "$R/usr/sbin/oceanmail-peer"
install -D -m 0755 "$PKG_DIR/mail/oceanmail-station-doctor" "$R/usr/sbin/oceanmail-station-doctor"
for page in oceanmail-station-setup oceanmail-peer oceanmail-station-doctor; do
    install_man8 "$R" "$page"
done
unit=oceanmail-ocp.service
install -D -m 0644 "$PKG_DIR/units/$unit" "$R/usr/lib/systemd/system/$unit"
install -D -m 0644 "$PKG_DIR/etc/oceanmail-ocp.default" "$R/etc/default/oceanmail-ocp"
printf '/etc/default/oceanmail-ocp\n' > "$R/DEBIAN/conffiles"
install -m 0644 "$REPO_ROOT/LICENSE" "$R/usr/share/doc/oceanmail-station-mail/LICENSE"
cat > "$R/DEBIAN/control" <<CONTROL
Package: oceanmail-station-mail
Version: $MAIL_VERSION
Architecture: all
Maintainer: $MAINTAINER
Section: mail
Priority: optional
Depends: oceanmail-station (= $STATION_VERSION-$DEB_REVISION), oceanmail-station-radio (= $RADIO_VERSION), postfix, systemd, openssl, iproute2
Recommends: dovecot-core
Description: OceanMail Station mail path (Postfix to OCP over Mercury)
 Wires Postfix to OCP (OceanMail Custody Protocol) over the Mercury TNC,
 the mail path between Stations. oceanmail-station-setup sets the
 Station's Grid name (call sign) and mail domain; oceanmail-peer adds the
 Stations it exchanges mail with. oceanmail-ocp.service answers calls from
 known peers and calls a peer when mail is queued for it; every call sends
 queued mail and pulls the peer's mail for this Station. Received mail is
 handed to the local Postfix. Postfix listens on loopback only; LAN
 submission is not configured.
CONTROL
{
cat <<'POSTINST'
#!/bin/sh
set -e
if [ "$1" = configure ]; then
    systemd-sysusers oceanmail-station.conf || true
    install -d -o oceanmail -g oceanmail -m 0750 /var/spool/oceanmail /var/spool/oceanmail/ocp \
        /var/spool/oceanmail/ocp/out
    systemctl daemon-reload >/dev/null 2>&1 || true
POSTINST
dsh_postinst oceanmail-ocp.service
cat <<'POSTINST'
    if [ "$(systemctl is-enabled oceanmail-ocp.service 2>/dev/null || true)" = enabled ]; then
        systemctl restart oceanmail-ocp.service >/dev/null 2>&1 || true
    fi
fi
POSTINST
} > "$R/DEBIAN/postinst"
cat > "$R/DEBIAN/prerm" <<'PRERM'
#!/bin/sh
set -e
if [ "$1" = remove ]; then
    systemctl stop oceanmail-ocp.service >/dev/null 2>&1 || true
fi
PRERM
chmod 0755 "$R/DEBIAN/postinst" "$R/DEBIAN/prerm"
dsh_postrm "$R" oceanmail-ocp.service
install_changelog "$R" oceanmail-station-mail "$MAIL_VERSION" "Lab build of OceanMail Station mail tools from git $GIT_REV."
install_oceanmail_copyright "$R" oceanmail-station-mail
build_deb "$R"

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
    # Upstream's make install leaves the binary unstripped and man pages
    # uncompressed; do what dh_strip and dh_compress would (station #467).
    find "$R/usr" -type f -print0 | while IFS= read -r -d '' f; do
        if [ "$(head -c 4 "$f" | od -An -c | tr -d ' ')" = '177ELF' ]; then
            strip --strip-unneeded --remove-section=.comment --remove-section=.note "$f"
        fi
    done
    if [ -d "$R/usr/share/man" ]; then
        find "$R/usr/share/man" -type f ! -name '*.gz' -exec gzip -9n {} +
    fi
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
    install_changelog "$R" mercury "$MERCURY_VERSION" \
        "Unmodified upstream $MERCURY_TAG, built for OceanMail Stations."
    # GPL-3+ overall (upstream README), with bundled parts under their own
    # licences; the GPL and LGPL texts are referenced from common-licenses
    # (Debian policy 12.5), the MIT and Unlicense texts are copied.
    {
        cat <<COPYRIGHT
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: Mercury
Source: https://github.com/Rhizomatica/mercury
Comment: Rhizomatica Mercury $MERCURY_TAG ($MERCURY_SHA), built unmodified for
 OceanMail Stations. Per-file notices are in the upstream source at that commit.

Files: *
Copyright: Rhizomatica and the Mercury contributors
License: GPL-3+

Files: modem/freedv/*
Copyright: the FreeDV and codec2 contributors
License: LGPL-2.1

Files: common/iniparser/*
Copyright: 2000-2024 Nicolas Devillard and many contributors
License: MIT

Files: audioio/ffaudio/* ffbase/*
Copyright: none (public domain)
License: Unlicense

License: GPL-3+
 On Debian systems, the complete text of the GNU General Public License
 version 3 can be found in "/usr/share/common-licenses/GPL-3".

License: LGPL-2.1
 On Debian systems, the complete text of the GNU Lesser General Public
 License version 2.1 can be found in "/usr/share/common-licenses/LGPL-2.1".

License: MIT
COPYRIGHT
        deb_license_text "$WORK/mercury/common/iniparser/LICENSE"
        printf '\n%s\n' 'License: Unlicense'
        deb_license_text "$WORK/mercury/audioio/ffaudio/UNLICENSE"
    } > "$R/usr/share/doc/mercury/copyright"
    chmod 0644 "$R/usr/share/doc/mercury/copyright"
    build_deb "$R"
fi

section "Built"
ls -l "$OUT"
(cd "$OUT" && sha256sum ./*.deb)
