# Deterministic A/B slot payload shared by all bootable scootie images.
# Each slot ext4 carries only /boot/{zImage,<dtb>,ramdisk.cpio} and /os.squashfs,
# built via files/mkfs-slot.sh so boot files land as single extents for U-Boot
# and rebuilds are byte-identical for delta OTA updates.

IMAGE_FSTYPES = "ext4 squashfs-zst"

# Keep kernel-image out of /os.squashfs; the kernel lives in slot /boot.
BAD_RECOMMENDATIONS += "kernel-image-*"

# Boot partition p1 stays empty; U-Boot loads kernel/DTB/ramdisk from slot /boot.
IMAGE_BOOT_FILES = ""

SCOOTIE_RAMDISK_CPIO = "scootie-ramdisk-image-${MACHINE}.cpio"
SCOOTIE_SLOT_KERNEL ?= "${KERNEL_IMAGETYPE}"
SCOOTIE_SLOT_DTB ?= "${@os.path.basename(d.getVar('KERNEL_DEVICETREE').split()[0])}"

# Auto-size the slot ext4 in 16 MiB steps up to the 256 MiB A/B partition.
SCOOTIE_SLOT_EXT4_SIZE_KB ?= "auto"
SCOOTIE_SLOT_EXT4_MAX_SIZE_KB ?= "${MENDER_CALC_ROOTFS_SIZE}"
SCOOTIE_SLOT_EXT4_STEP_KB ?= "16384"

# Fixed ext4 metadata seeds for reproducible slot images.
SCOOTIE_SLOT_UUID ?= "5c0071e0-0000-4000-8000-000000000001"
SCOOTIE_SLOT_HASH_SEED ?= "5c0071e0-0000-4000-8000-000000000002"
SCOOTIE_SLOT_FAKE_TIME ?= "1735689600"

# Must be an IMAGE_CLASS so it overrides image_types' deferred IMAGE_CMD:squashfs-zst.
IMAGE_CLASSES += "scootie-slot-reproducible"

IMAGE_CMD:ext4:forcevariable() {
    staging="${WORKDIR}/slot-root"
    image="${IMGDEPLOYDIR}/${IMAGE_NAME}.ext4"

    rm -rf "${staging}"
    install -d "${staging}/boot"
    install -m 0644 "${DEPLOY_DIR_IMAGE}/${SCOOTIE_SLOT_KERNEL}" \
        "${staging}/boot/${SCOOTIE_SLOT_KERNEL}"
    install -m 0644 "${DEPLOY_DIR_IMAGE}/${SCOOTIE_SLOT_DTB}" \
        "${staging}/boot/${SCOOTIE_SLOT_DTB}"
    install -m 0644 "${DEPLOY_DIR_IMAGE}/${SCOOTIE_RAMDISK_CPIO}" \
        "${staging}/boot/ramdisk.cpio"
    # Fall back to the stable link if do_image_squashfs_zst was reused from sstate.
    squashfs="${IMGDEPLOYDIR}/${IMAGE_NAME}.squashfs-zst"
    [ -e "${squashfs}" ] || squashfs="${IMGDEPLOYDIR}/${IMAGE_LINK_NAME}.squashfs-zst"

    install -m 0644 "${squashfs}" "${staging}/os.squashfs"

    "${THISDIR}/files/mkfs-slot.sh" \
        --staging "${staging}" \
        --output "${image}" \
        --size-kb "${SCOOTIE_SLOT_EXT4_SIZE_KB}" \
        --max-size-kb "${SCOOTIE_SLOT_EXT4_MAX_SIZE_KB}" \
        --step-kb "${SCOOTIE_SLOT_EXT4_STEP_KB}" \
        --kernel "${SCOOTIE_SLOT_KERNEL}" \
        --dtb "${SCOOTIE_SLOT_DTB}" \
        --uuid "${SCOOTIE_SLOT_UUID}" \
        --hash-seed "${SCOOTIE_SLOT_HASH_SEED}" \
        --fake-time "${SCOOTIE_SLOT_FAKE_TIME}"
}

do_image_ext4[depends] += " \
    virtual/kernel:do_deploy \
    scootie-ramdisk-image:do_image_complete \
"
IMAGE_TYPEDEP:ext4 = "squashfs-zst"
