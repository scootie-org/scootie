SUMMARY = "scootie MDB image — the main driver board"
LICENSE = "CC-BY-NC-SA-4.0"

inherit core-image

# Passwordless root and ssh, as the old line had: the boards are bench devices
# reached over the USB link, and the installer needs the same access.
IMAGE_FEATURES = " \
    allow-empty-password \
    allow-root-login \
    empty-root-password \
    post-install-logging \
    ssh-server-dropbear \
"

# The gate-0 set: the supervisor, the bus, and the infrastructure §7.3/§7.4
# mandate.
IMAGE_INSTALL = "packagegroup-scootie-base"

# MDB-only service set, placed here (not in the shared packagegroup) because
# it drives main-driver-board hardware — CAN/ECU, battery, motion, NFC,
# modem/uplink, and the board-to-board USB ethernet link.
#   scootie-vehicle scootie-battery scootie-motion scootie-ecu scootie-keycard scootie-modem
#   scootie-uplink scootie-alarm scootie-pm scootie-bluetooth
IMAGE_INSTALL:append = " \
    scootie-vehicle \
    scootie-battery \
    scootie-motion \
    scootie-ecu \
    scootie-keycard \
    scootie-modem \
    scootie-uplink \
    scootie-alarm \
    scootie-pm \
    scootie-bluetooth \
"

# gpsd is the GPS transport `scootie-modem`'s GpsService reads (MDM-06/07): the
# upstream daemon plus this layer's s6 unit (`scootie-gpsd`) and the SIM7100E
# device symlink. MDB-only — the DBC has neither a modem nor a GPS receiver.
IMAGE_INSTALL:append = " gpsd scootie-gpsd"

# GLib recommends a desktop MIME database, but MDB modem/network services do
# not inspect content types or launch desktop applications. Keep the optional
# database and its updater off this image without changing the dashboard.
BAD_RECOMMENDATIONS:append = " shared-mime-info"

# Shared A/B slot boot form: the slot carries the zstd OS squashfs and the
# initramfs stub that loop-mounts it, and u-boot loads kernel, DTB and ramdisk
# out of the same slot. One mender artifact therefore updates the whole boot
# chain with A/B rollback. See scootie-slot-payload.inc for the mechanics and
# why the bootstrap image has the identical form.
require scootie-slot-payload.inc

IMAGE_INSTALL:append = " libubootenv-bin"

# `fastboot` client (`/usr/bin/fastboot`, from meta-oe's `android-tools` split
# into `android-tools-fastboot`) so the MDB can act as the USB trampoline host
# flashing sparse images to the DBC in U-Boot Fastboot mode.
IMAGE_INSTALL:append = " android-tools-fastboot"

# `wireguard-tools` for `scootie-link`'s netcfg: brings imported
# `/data/wireguard/*.conf` profiles up with `wg-quick`/`ip`.
# and `wg` on PATH; the recipes live in meta-networking, which is already a layer.
#
# Here and not in packagegroup-scootie-base: the DBC has no store and no WAN, and
# netcfg applies WireGuard on the MDB only — a DBC would carry the tools for
# nothing.
IMAGE_INSTALL:append = " wireguard-tools"

# The name of this OS release's artefact — see the DBC image recipe for why
# mender-bootstrap-artifact.bbclass (pulled in through mender-dataimg) requires
# it. The name carries the same two identities as every other artifact: the
# board (MACHINE) and the release tag (SCOOTIE_VERSION), so two releases can
# never share a name. Same convention as `scootie-mdb-bootstrap`, with the tag.
# It stays: the dataimg/bootstrap-artifact chain is part of the image
# layout, not of the deleted update runtime.
MENDER_ARTIFACT_NAME = "scootie-${MACHINE}-${SCOOTIE_VERSION}"

# The /var/log symlink keeps every writer on the volatile side, which is what
# makes the same postprocess work on the read-only DBC rootfs.

require scootie-volatile-paths.inc
require scootie-hwclock-seed.inc
require scootie-s6-rc.inc
# Last: the guard reads the compiled database the line above generates.
require scootie-build-host-paths.inc
