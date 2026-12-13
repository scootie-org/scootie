SUMMARY = "scootie MDB bootstrap image — the installer image"
DESCRIPTION = "Boots fast, brings up the USB link, the supervisor and the bus, and \
is reachable over SSH so the installer can push the full image. Partition layout, \
bootloader and update client are inherited from the machine config and stay \
identical to the full image so the artefact fits the other slot."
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
IMAGE_INSTALL:append = " libubootenv-bin bmap-writer zstd android-tools-fastboot"
IMAGE_INSTALL:append = " scootie-applets-bootstrap"
# Required on MDB so the nRF52 120s boot watchdog does not power-cycle mid-install.
IMAGE_INSTALL:append = " scootie-bluetooth scootie-udhcpd"
IMAGE_INSTALL:append = " scootie-installer"

require scootie-slot-payload.inc

MENDER_ARTIFACT_NAME = "scootie-${MACHINE}-bootstrap-${SCOOTIE_VERSION}"

require scootie-volatile-paths.inc
require scootie-hwclock-seed.inc
require scootie-s6-rc.inc
# Last: checks the compiled s6-rc database generated above.
require scootie-build-host-paths.inc
