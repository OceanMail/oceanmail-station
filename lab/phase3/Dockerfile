FROM debian:trixie

ENV DEBIAN_FRONTEND=noninteractive

RUN printf '%s\n' \
       'postfix postfix/mailname string station.test' \
       'postfix postfix/main_mailer_type select Local only' \
       | debconf-set-selections \
    && apt-get update \
    && apt-get install -y --no-install-recommends postfix dovecot-imapd procps ca-certificates \
    && rm -rf /var/lib/apt/lists/*

RUN id bob >/dev/null 2>&1 || useradd --create-home --shell /usr/sbin/nologin bob \
    && id alice >/dev/null 2>&1 || useradd --create-home --shell /usr/sbin/nologin alice \
    && usermod -a -G mail bob

RUN test -x /usr/sbin/postfix \
    && test -x /usr/sbin/dovecot \
    && test -x /usr/sbin/sendmail \
    && id -nG bob | tr ' ' '\n' | grep -Fx mail

LABEL org.opencontainers.image.title="OceanMail Phase 3 standard mail-client lab" \
      org.opencontainers.image.description="Disposable Postfix SMTP + Dovecot IMAP compatibility station"

CMD ["/bin/bash"]
