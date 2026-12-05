FROM debian:trixie AS uucp-builder

# Rhizomatica's Taylor UUCP fork (Taylor 1.07 + Debian 1.07 patches + pre-agreed
# startup `-Y` + 180 s required-command wait). Built as its own Debian package so
# the runtime keeps Debian's layout, uucp user, setuid modes and config paths.
ARG UUCP_SHA=7d078eace86a18c8b861155777e40fcfbfd99c87

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
       build-essential \
       ca-certificates \
       debhelper \
       dpkg-dev \
       fakeroot \
       git \
       libpam0g-dev \
       texinfo \
    && rm -rf /var/lib/apt/lists/*

RUN git clone https://github.com/Rhizomatica/uucp.git /src/uucp \
    && cd /src/uucp \
    && git checkout --detach "$UUCP_SHA" \
    && test "$UUCP_SHA" = 7d078eace86a18c8b861155777e40fcfbfd99c87 \
    && test "$(git rev-parse HEAD)" = "$UUCP_SHA" \
    && dpkg-buildpackage -b -us -uc \
    && mkdir /out \
    && cp /src/uucp_*.deb /out/ \
    && ls /out/uucp_*.deb

FROM debian:trixie AS builder

ARG HERMES_NET_SHA=bf57ef14306b5788cdd1d3c2247d6552a631521c

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
       build-essential \
       ca-certificates \
       git \
    && rm -rf /var/lib/apt/lists/*

COPY lab/phase1/hermes-vara-discard-stale-data.patch /tmp/hermes-vara-discard-stale-data.patch

RUN git clone https://github.com/Rhizomatica/hermes-net.git /src/hermes-net \
    && cd /src/hermes-net \
    && git checkout --detach "$HERMES_NET_SHA" \
    && test "$HERMES_NET_SHA" = bf57ef14306b5788cdd1d3c2247d6552a631521c \
    && test "$(git rev-parse HEAD)" = "$HERMES_NET_SHA" \
    && git apply --check /tmp/hermes-vara-discard-stale-data.patch \
    && git apply /tmp/hermes-vara-discard-stale-data.patch \
    && make -C uucpd clean \
    && make -C uucpd \
    && test -x uucpd/uucpd \
    && test -x uucpd/uuport

FROM debian:trixie

ARG HERMES_NET_SHA=bf57ef14306b5788cdd1d3c2247d6552a631521c
ARG UUCP_SHA=7d078eace86a18c8b861155777e40fcfbfd99c87

COPY --from=uucp-builder /out/ /tmp/uucp-deb/

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
       ca-certificates \
       iproute2 \
       procps \
       psmisc \
       /tmp/uucp-deb/uucp_*.deb \
    && apt-mark hold uucp \
    && rm -rf /var/lib/apt/lists/* /tmp/uucp-deb

COPY --from=builder /src/hermes-net/uucpd/uucpd /usr/local/bin/uucpd
COPY --from=builder /src/hermes-net/uucpd/uuport /usr/local/bin/uuport
COPY --from=builder /src/hermes-net/uucpd/LICENSE /usr/local/share/licenses/hermes-uucpd/LICENSE
COPY lab/phase1/hermes-vara-discard-stale-data.patch /usr/local/share/oceanmail/hermes-vara-discard-stale-data.patch
COPY lab/phase1/HERMES_PATCH_NOTICE.md /usr/local/share/oceanmail/HERMES_PATCH_NOTICE.md

RUN mkdir -p /usr/local/share/oceanmail \
    && printf '%s\n' "$HERMES_NET_SHA" > /usr/local/share/oceanmail/hermes-net.sha \
    && printf '%s\n' "$UUCP_SHA" > /usr/local/share/oceanmail/uucp.sha \
    && sha256sum /usr/local/share/oceanmail/hermes-vara-discard-stale-data.patch \
       > /usr/local/share/oceanmail/hermes-vara-discard-stale-data.patch.sha256 \
    && test -x /usr/sbin/uucico \
    && /usr/sbin/uucico --help 2>&1 | grep -q -- '--pre-agreed' \
    && test -x /usr/bin/uucp \
    && test -x /usr/local/bin/uucpd \
    && test -x /usr/local/bin/uuport \
    && test -x /usr/bin/killall

LABEL org.opencontainers.image.title="OceanMail Phase 1 UUCP lab station" \
      org.opencontainers.image.description="Disposable Debian 13 lab image with pinned Rhizomatica Taylor UUCP fork and pinned HERMES uucpd/uuport plus tracked stale-session data patch" \
      org.opencontainers.image.source="https://github.com/OceanMail/oceanmail-station"

CMD ["/bin/bash"]
