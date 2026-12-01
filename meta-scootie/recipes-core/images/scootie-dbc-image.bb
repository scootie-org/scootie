SUMMARY = "scootie DBC image — the dashboard computer"
LICENSE = "CC-BY-NC-SA-4.0"

inherit core-image

IMAGE_FEATURES = " \
    allow-empty-password \
    allow-root-login \
    empty-root-password \
    post-install-logging \
    ssh-server-dropbear \
"

# The gate-0 set, plus the dashboard board's device manager and tools. The UI
# package arrives with the `ui` unit; nothing graphics-related is pulled here
# until then.
IMAGE_INSTALL = "packagegroup-scootie-base"
IMAGE_INSTALL:append = " libubootenv-bin"

# The bootloader is the one boot component outside the A/B slots, so it is the
# only thing an update bundle has to carry; boot-assets packages u-boot-dtb.imx
# into the rootfs for that (and the machine conf puts it in IMAGE_INSTALL, as the
# superseded line did).
IMAGE_INSTALL:append = " boot-assets"

# The dashboard UI is DBC-only (the MDB is headless). Its s6 bundle entry is
# generated at image build time from the installed fragments (scootie-s6-rc.inc),
# so it appears only where this package is installed.
# `scootie-drm-holder` rides with the UI because the UI's s6 dependencies name it.
IMAGE_INSTALL:append = " scootie-ui scootie-drm-holder"

# The ambient illuminance → panel-brightness loop and its mode/enabled overrides
# are folded into scootie-ui (task-21): both were DBC-only and owned the same
# panel, so there is no separate backlight package or s6 unit any more.

# Offline routing, DBC-only (`valhalla`, `prime-server`, and the `scootie-valhalla`
# s6 supervision contract — tile gate, working directory, concurrency argument,
# CPU pinning, restart policy).
IMAGE_INSTALL:append = " valhalla prime-server scootie-valhalla"

# The DBC boots a read-only zstd squashfs inside the A/B rootfs slot as
# `/os.squashfs`:
#   * `do_image_squashfs_zst` builds the read-only OS+UI rootfs;
#   * `do_image_ext4` packages `/boot` (kernel, DTB, ramdisk) and `/os.squashfs`
#     into the slot payload;
#   * `scootie-ramdisk-image` is the initramfs stub that mounts the selected
#     slot and loop-mounts `/os.squashfs` as the real root.
#
# `squashfs-zst` (zstd) faults noticeably faster on Cortex-A9 than gzip for the
# UI binary; `linux-fslc_%.bbappend` enables CONFIG_SQUASHFS_ZSTD.
#
# `sdimg` and `sdimg.bmap` come from the machine conf.
require scootie-slot-payload.inc

# The board's real root is `/os.squashfs` inside the A/B slot. The slot carries
# only `/boot` and `/os.squashfs` (no duplicated unpacked rootfs). `do_image_ext4`
# depends on `do_image_squashfs_zst` via `IMAGE_TYPEDEP:ext4` in
# `scootie-slot-payload.inc` so the slot always packages the squashfs built in
# the same run.

# The name of this OS release's artefact. mender-dataimg.bbclass pulls the
# `bootstrap-artifact` type into every dataimg unconditionally
# (IMAGE_TYPEDEP:dataimg:append — the data partition of a factory image carries
# a bootstrap artefact), and mender-bootstrap-artifact.bbclass then stops the
# build without one:
#
#   ERROR: scootie-dbc-image-1.0-r0 do_image_bootstrap_artifact: Need to define
#   the MENDER_ARTIFACT_NAME_BOOTSTRAP or MENDER_ARTIFACT_NAME variables
#
# (`MENDER_ARTIFACT_NAME_BOOTSTRAP ?= "${MENDER_ARTIFACT_NAME}"` is its only
# default, so one of the two must be set.) The name is also what the updater
# reports for the installed OS. It follows the bootstrap images' convention
# (`scootie-${MACHINE}-bootstrap-${SCOOTIE_VERSION}`, which
# scootie-installer/files/check-bootstrap-images.sh asserts): the board and the
# release tag, without the qualifier.
MENDER_ARTIFACT_NAME = "scootie-${MACHINE}-${SCOOTIE_VERSION}"

require scootie-volatile-paths.inc
require scootie-hwclock-seed.inc
require scootie-s6-rc.inc
# Last: the guard reads the compiled database the line above generates.
require scootie-build-host-paths.inc
