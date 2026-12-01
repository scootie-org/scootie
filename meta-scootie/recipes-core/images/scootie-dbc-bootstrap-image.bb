SUMMARY = "scootie DBC bootstrap image — the installer image"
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

# The bootstrap carries the common set only (packagegroup-scootie-base
# = supervisor + bus + link + update + ssh), NOT scootie-ui — the installer only
# needs ssh and the bus to push the full image, and the generated `default`
# bundle (scootie-s6-rc.inc) therefore names no DBC service here even though this
# image's MACHINE is `*-dbc*`.
#
# The installer's binary is `scootie-applets-bootstrap`, not the board preset:
# it carries exactly the four applets this image execs (broker, cli, link,
# update), so the image carries no UI code and needs none of the DBC preset's
# runtime libraries — the Slint/GL/seat/xkb/input stack that only `scootie-ui`
# brings. Normal images are unchanged: they install `scootie-applets` with the
# board preset.
IMAGE_INSTALL = "packagegroup-scootie-base"
IMAGE_INSTALL:append = " libubootenv-bin zstd"
IMAGE_INSTALL:append = " scootie-applets-bootstrap"

# The bootstrap boots from a slot exactly like the full image, and it must use
# the same form or it cannot boot at all: u-boot loads the ramdisk out of the
# slot's /boot unconditionally once `mender_ramdisk_name` is set, and the
# initramfs /init mounts the slot's /os.squashfs.
require scootie-slot-payload.inc

MENDER_ARTIFACT_NAME = "scootie-${MACHINE}-bootstrap-${SCOOTIE_VERSION}"

require scootie-volatile-paths.inc
require scootie-hwclock-seed.inc
require scootie-s6-rc.inc
# Last: the guard reads the compiled database the line above generates.
require scootie-build-host-paths.inc
