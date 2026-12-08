OceanMail Station installer
===========================

What it is: one file that installs an OceanMail Station on a computer
running Debian 13 (trixie). It carries every package the Station needs, so
the boat does not need an internet connection to install.

Before you start
  - A computer with Debian 13 installed (amd64 or arm64; take the installer
    that matches: `dpkg --print-architecture` tells you which).
  - Root access (sudo).
  - The vessel's call sign, or the boat name if it has none.
  - The mail domain for this boat (the part after @ in its addresses).
  - Optional: the Grid name and mail domain of each Station this one
    exchanges mail with.

Install
  sudo sh oceanmail-station-installer-VERSION-ARCH.run

It asks for the call sign (or boat name), the mail domain and the peers,
installs the packages, sets the Station up and runs a health check.
Without questions:

  sudo sh oceanmail-station-installer-VERSION-ARCH.run --yes \
      --grid-name CALLSIGN --mail-domain DOMAIN \
      --peer NAME=DOMAIN --gateway NAME=DOMAIN

Run it again later to upgrade; the setup is kept.

After installing
  Connect the radio's control cable and sound card, then:
    oceanmail-radio-setup --list-rigs TEXT
    oceanmail-radio-setup --rig-model N --cat-device /dev/... \
        --audio-in DEV --audio-out DEV
    oceanmail-radio-setup --test
    oceanmail-radio-setup --enable
  Check everything with: oceanmail-station-doctor
  Each tool has a manual page (man 8 oceanmail-radio-setup, and so on).

The installer writes a log to /var/log/oceanmail-station-install.log.
It never keys, retunes or powers the radio.
