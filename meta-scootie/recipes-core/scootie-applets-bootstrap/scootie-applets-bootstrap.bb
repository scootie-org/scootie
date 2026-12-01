SUMMARY = "scootie-applets-bootstrap — the base applets an installer image execs"
DESCRIPTION = "The bootstrap/installer image's multicall binary: `/usr/bin/scootie` \
compiled with broker, cli, link and update (plus bluetooth on MDB so the nRF52 \
2-minute boot check-in keeps the board powered during flashing). It is the same \
build as scootie-applets (both require scootie-applets.inc), without the full \
board preset's runtime libraries — libdbus for modem, the Slint/GL/seat/xkb/input \
stack for ui — none of which a bootstrap image installs."
HOMEPAGE = ""
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

# Machine-scoped because MDB bootstrap adds `bluetooth` for the nRF52 2-minute
# boot check-in while DBC bootstrap keeps only the four common applets.
PACKAGE_ARCH = "${MACHINE_ARCH}"

# Base four for DBC bootstrap; MDB bootstrap also compiles `bluetooth` (pure
# Rust, no dbus/UI deps) so `scootie-bluetooth` can satisfy the nRF52840
# 2-minute check-in (BLE-02) while the installer flashes the full image.
SCOOTIE_APPLETS = "broker cli link update"
SCOOTIE_APPLETS:mdb = "broker cli link update bluetooth"

require ../scootie-applets/scootie-applets.inc

# One ELF per image. The service recipes RDEPEND on `scootie-applets`; this
# package answers that name for an installer image instead of the full package.
# RCONFLICTS in both directions keeps the two from ever sharing a rootfs — both
# own /usr/bin/scootie and its symlinks.
RPROVIDES:${PN} = "scootie-applets"
RCONFLICTS:${PN} = "scootie-applets"
