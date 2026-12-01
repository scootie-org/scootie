# The A/B slot payload, shared by every bootable scootie image.
#
# Both boards boot the same way: the slot carries an ext4 the
# bootloader only reads, and inside it
#
#   /boot/zImage, /boot/<dtb>, /boot/ramdisk.cpio   the whole boot chain, and
#   /os.squashfs                                    the read-only root
#
# which the initramfs /init (`scootie-ramdisk-init`) mounts: slot read-only, then
# the squashfs loop-mounted out of it as the real root.
#
# The ext4 is built from a minimal staging tree containing only those four
# files, never from `${IMAGE_ROOTFS}`, so the slot does not duplicate an
# unpacked copy of the OS alongside `/os.squashfs`.
#
# The filesystem is not populated by `mkfs.ext4 -d`: U-Boot's ext4 driver is
# slow walking depth-1 extent trees, and sparse zero-block holes split files
# into many extents. Instead, `files/mkfs-slot.sh` creates a fresh ext4, writes
# the files in fixed order (boot files first, `os.squashfs` last), marks zero
# blocks during write, and zeroes them back in place (`zap_block` via
# `files/slot-ext4-mark.py`) so each boot file occupies a single inline extent.
#
# U-Boot loads kernel, DTB, and ramdisk from `${mender_uboot_root}`, so updates
# and rollback cover the entire boot chain atomically. The FAT boot partition
# (p1) holds no files (`IMAGE_BOOT_FILES` is empty).
#
# The bootstrap/installer image needs this too, and not for symmetry: it boots
# from a slot as well, and its /init is the same file — a plain ext4 slot with no
# /os.squashfs would stop in the initramfs rescue shell. Making every image of a
# machine a squashfs slot also keeps one image form per partition layout.
#
# Reproducibility is a requirement, not a bonus: the release delta reuses the
# previous slot's bytes by hash, so the same payload must build to the same
# image. The inline construction this file used to carry took a random ext4
# UUID, hash seed and checksum seed, and the build clock for every inode
# timestamp. files/mkfs-slot.sh pins all of them and is now the only builder —
# run here and unit-tested on the build host by tools/test-mkfs-slot.py, which
# asserts two runs over one staging tree are byte-identical.
#
# Task ordering is what makes the slot carry the squashfs built in the same run:
# `do_image_ext4` depends on `do_image_squashfs_zst`, so the OS image exists
# when the staging tree is assembled. `[file-checksums]` cannot express it:
# ${IMAGE_NAME} carries ${DATETIME}, which bitbake re-evaluates between hashing
# the task and running it, so it resolves to a name that never exists (observed).
# The task dependency is the real ordering.

IMAGE_FSTYPES = "ext4 squashfs-zst"

# The slot's /boot is the only place the kernel image is installed (it is staged
# there from DEPLOY_DIR_IMAGE, above). An out-of-tree kernel module — the MDB's
# linux-imx-led — RDEPENDS on the kernel meta package, and kernel-base
# RRECOMMENDS kernel-image; on the MDB that dragged a second zImage into the OS
# squashfs at /boot, where nothing reads it. BAD_RECOMMENDATIONS is handed to
# dnf as `-x`, and the packages are version-renamed
# (`kernel-image-zimage-6.12.34-…`), so the exclusion must be a glob.
BAD_RECOMMENDATIONS += "kernel-image-*"

# The boot partition (p1) is intentionally empty. This boot chain reads the
# U-Boot loads kernel, DTB, and ramdisk from /boot inside the selected slot,
# so p1 carries no files (it stays for a consistent partition table across
# full and bootstrap images).
IMAGE_BOOT_FILES = ""

# The deployed ramdisk's name; `;ramdisk.cpio` would rename it in a boot
# partition, but here the *slot path* is fixed instead, so the file must be
# installed under that name.
SCOOTIE_RAMDISK_CPIO = "scootie-ramdisk-image-${MACHINE}.cpio"

# The slot file names are the ones u-boot's environment loads: the kernel under
# `${KERNEL_IMAGETYPE}` (`zImage` on both boards, matching `mender_kernel_name`)
# and the DTB under the basename of KERNEL_DEVICETREE (`mender_dtb_name`).
SCOOTIE_SLOT_KERNEL ?= "${KERNEL_IMAGETYPE}"
SCOOTIE_SLOT_DTB ?= "${@os.path.basename(d.getVar('KERNEL_DEVICETREE').split()[0])}"

# Size the read-only ext4 dynamically from the staging payload in 16 MiB steps
# (up to MENDER_CALC_ROOTFS_SIZE, the 256 MiB A/B partition). The partition
# table stays fixed at 256 MiB (`wic --fixed-size ${MENDER_CALC_ROOTFS_SIZE}k`),
# while SWUpdate deltas only hash and write the actual stepped filesystem image
# instead of ~200 MiB of trailing empty zeros.
SCOOTIE_SLOT_EXT4_SIZE_KB ?= "auto"
SCOOTIE_SLOT_EXT4_MAX_SIZE_KB ?= "${MENDER_CALC_ROOTFS_SIZE}"
SCOOTIE_SLOT_EXT4_STEP_KB ?= "16384"

# The inputs that used to be random. They are constants, not knobs:
# changing one changes every byte of every slot for no functional gain, and the
# helper documents what each one seeds. The slot image is one file used for
# both A/B partitions, exactly as before, so both slots carry the same UUID.
SCOOTIE_SLOT_UUID ?= "5c0071e0-0000-4000-8000-000000000001"
SCOOTIE_SLOT_HASH_SEED ?= "5c0071e0-0000-4000-8000-000000000002"
SCOOTIE_SLOT_FAKE_TIME ?= "1735689600"

# Deterministic os.squashfs: the squashfs is written into the slot, so the
# slot is only byte-identical across rebuilds of one tag if this image is. The
# override cannot live in this file: image.bbclass inherits image_types with
# `inherit_defer`, i.e. after the recipe body, so a recipe-level
# IMAGE_CMD:squashfs-zst is silently overwritten by oe-core's (measured —
# bitbake -e showed image_types' assignment last). It is an IMAGE_CLASSES entry
# instead, which that same deferred inherit parses after image_types; the class
# documents the pins (the clock and the compressor level).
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
    # The squashfs is this recipe's own task. When it had nothing to rebuild,
    # bitbake skips it and its output keeps the *earlier* run's datestamped name;
    # the stable deployment symlink is then the current one. When it did rebuild,
    # the exact ${IMAGE_NAME} path exists. Using the symlink unconditionally would
    # be wrong in the first case of a clean build (it may not exist yet), hence
    # exact first, symlink second.
    squashfs="${IMGDEPLOYDIR}/${IMAGE_NAME}.squashfs-zst"
    [ -e "${squashfs}" ] || squashfs="${IMGDEPLOYDIR}/${IMAGE_LINK_NAME}.squashfs-zst"

    # The squashfs joins the staging tree so the whole slot payload is one
    # tree; the helper writes exactly these four files and asserts the listing.
    install -m 0644 "${squashfs}" "${staging}/os.squashfs"

    # Construction, verification and the deterministic mkfs all live in one
    # helper: pinned UUID/hash seed/clock, the fixed write order and extent
    # rule above, the size/extent assertions and a read-only fsck. Keeping it
    # out of bitbake is what lets tools/test-mkfs-slot.py run the real builder
    # on the build host.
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

# The kernel and the ramdisk are deployed artefacts owned by other recipes.
do_image_ext4[depends] += " \
    virtual/kernel:do_deploy \
    scootie-ramdisk-image:do_image_complete \
"
# `do_image_ext4` must run after the squashfs task of the same recipe. The
# supported way to express an intra-recipe image-type dependency is
# IMAGE_TYPEDEP: image.bbclass turns it into `after do_image_squashfs_zst` on the
# ext4 task. (A `[depends]` entry takes recipe:task pairs only, and the internal
# `[deps]` flag is not for metadata.)
IMAGE_TYPEDEP:ext4 = "squashfs-zst"
