SUMMARY = "scootie ramdisk image — the initramfs stub that boots the OS in the slot"
DESCRIPTION = "A minimal initramfs for both boards: \
busybox, /init and the one per-board fact it cannot discover, in /ramdisk.conf. \
The OS is a squashfs inside the A/B rootfs slot and /init mounts the slot the \
bootloader selected and loop-mounts os.squashfs out of it as the real root. It \
carries nothing of the OS, and the slot carries it at /boot/ramdisk.cpio."
LICENSE = "CC-BY-NC-SA-4.0"

inherit image

PACKAGE_INSTALL = "base-files base-passwd busybox scootie-ramdisk-init"

IMAGE_LINGUAS = ""

# Uncompressed newc cpio avoids a decompression pass before /init.
IMAGE_FSTYPES = "cpio"

# Strip machine/mender whole-disk image types; this initramfs is staged into slot /boot.
IMAGE_FSTYPES:remove = "sdimg sdimg.bmap sdimg.sparse"

IMAGE_FEATURES = ""

# Bake the per-board data partition device for /init (slot comes from kernel root=).
fakeroot scootie_ramdisk_conf() {
    cat > "${IMAGE_ROOTFS}/ramdisk.conf" <<EOF
SCOOTIE_DATA_PART="${MENDER_DATA_PART}"
EOF
}

ROOTFS_POSTPROCESS_COMMAND:append = " scootie_ramdisk_conf;"

require scootie-volatile-paths.inc
require scootie-build-host-paths.inc
