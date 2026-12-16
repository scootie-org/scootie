SUMMARY = "scootie MDB image — the main driver board"
LICENSE = "CC-BY-NC-SA-4.0"

inherit core-image

IMAGE_FEATURES = " \
    allow-empty-password \
    allow-root-login \
    empty-root-password \
    post-install-logging \
    ssh-server-dropbear \
"

IMAGE_INSTALL = "packagegroup-scootie-base"

IMAGE_INSTALL:append = " \
    scootie-vehicle \
    scootie-battery \
    scootie-motion \
    scootie-ecu \
    scootie-keycard \
    scootie-modem \
    scootie-telemetry \
    scootie-alarm \
    scootie-pm \
    scootie-bluetooth \
    scootie-udhcpd \
"

IMAGE_INSTALL:append = " gpsd scootie-gpsd"

# Omit GLib's recommended desktop MIME database on the headless MDB.
BAD_RECOMMENDATIONS:append = " shared-mime-info"

require scootie-slot-payload.inc

IMAGE_INSTALL:append = " libubootenv-bin"
IMAGE_INSTALL:append = " boot-assets"
# Used by MDB to flash DBC over USB in U-Boot Fastboot mode.
IMAGE_INSTALL:append = " android-tools-fastboot"
IMAGE_INSTALL:append = " wireguard-tools"

# Required by mender-dataimg -> mender-bootstrap-artifact.bbclass.
MENDER_ARTIFACT_NAME = "scootie-${MACHINE}-${SCOOTIE_VERSION}"

require scootie-volatile-paths.inc
require scootie-hwclock-seed.inc
require scootie-s6-rc.inc
# Last: checks the compiled s6-rc database generated above.
require scootie-build-host-paths.inc
