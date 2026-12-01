SUMMARY = "scootie ramdisk image — the initramfs stub that boots the OS in the slot"
DESCRIPTION = "A minimal initramfs for both boards: \
busybox, /init and the one per-board fact it cannot discover, in /ramdisk.conf. \
The OS is a squashfs inside the A/B rootfs slot and /init mounts the slot the \
bootloader selected and loop-mounts os.squashfs out of it as the real root. It \
carries nothing of the OS, and the slot carries it at /boot/ramdisk.cpio."
LICENSE = "CC-BY-NC-SA-4.0"

# An initramfs: no package management, no shell beyond busybox, /init is ours.
inherit image

PACKAGE_INSTALL = "base-files base-passwd busybox scootie-ramdisk-init"

# No locale data. Nothing in this image has a userspace that reads a locale
# (busybox and a shell script), and OE's default IMAGE_LINGUAS ("c en-us en-gb"
# for glibc, via default-distrovars.inc) would otherwise install
# glibc-locale-en-gb and its locale-archive — 3 074 720 B, which was most of
# what the OS squashfs did not account for in the old 70 835 712 B ramdisk.
IMAGE_LINGUAS = ""

# Uncompressed `cpio`, not `cpio.gz`: the initramfs stub is only a few MB and
# leaving it uncompressed avoids a decompression pass between U-Boot and /init.
# initramfs as-is (CONFIG_BLK_DEV_INITRD; no RD_* decompressor is involved), and
# IMAGE_CMD:cpio writes ${IMAGE_NAME}.cpio, newc.
IMAGE_FSTYPES = "cpio"

# Nothing else may be built for this image. The machine conf's
# `IMAGE_FSTYPES:append = " sdimg sdimg.bmap"` reaches *every* image of the machine,
# and mender-setup-image.inc adds `sdimg sdimg.bmap` again for the
# mender-image-sd feature — both are resolved before this line and the append
# is applied after it, so the append has to be taken back out here. An sdimg of
# an initramfs is meaningless (there is no rootfs partition of its own to write:
# this image is the initramfs, and the bootable images install it at
# /boot/ramdisk.cpio *inside their A/B slot*, via scootie-slot-payload.inc, so
# the slot artefact mender writes is what carries it). The only form this image
# ships in is the cpio the kernel unpacks.
IMAGE_FSTYPES:remove = "sdimg sdimg.bmap sdimg.sparse"

# No init on this root; /init is the entry point.
IMAGE_FEATURES = ""

# /init needs the one per-board fact it cannot discover: which device is the
# small persistence store. The OS slot is deliberately not here — mender names
# it on the kernel command line (`root=`) and /init reads /proc/cmdline, so this
# image holds no copy of the slot's identity and no dependence on the OS image.
fakeroot scootie_ramdisk_conf() {
    cat > "${IMAGE_ROOTFS}/ramdisk.conf" <<EOF
SCOOTIE_DATA_PART="${MENDER_DATA_PART}"
EOF
}

ROOTFS_POSTPROCESS_COMMAND:append = " scootie_ramdisk_conf;"

require scootie-volatile-paths.inc
require scootie-build-host-paths.inc
