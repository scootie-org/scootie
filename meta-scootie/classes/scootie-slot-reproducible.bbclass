# Deterministic slot payload.
#
# The slot carries os.squashfs byte for byte, so a release delta can only reuse
# a chunk if two builds of one tag produce the same image. oe-core's
# oe_mksquashfs exports SOURCE_DATE_EPOCH from the rootfs directory's mtime and
# passes no clock or compression pins; mksquashfs then stamps the superblock
# mkfs_time from that value and every inode from its source file.
#
# This is an IMAGE_CLASS, not a recipe-body assignment, and it must stay one:
# image.bbclass inherits image_types through `inherit_defer ${IMGCLASSES}`, so
# image_types is parsed *after* the recipe body and overwrites any
# IMAGE_CMD:squashfs-zst set there (measured: bitbake -e reported "[2
# operations]" with image_types last, and the task ran oe_mksquashfs).
# IMAGE_CLASSES entries sit after image_types in that same list, so a class is
# the supported place for this override.
#
#   -all-time/-mkfs-time  every inode and the superblock get the epoch the slot
#                         ext4 carries (SCOOTIE_SLOT_FAKE_TIME), so no
#                         timestamp can differ between builds.
#   -Xcompression-level   zstd at an explicit level (15 is mksquashfs' default).
# SOURCE_DATE_EPOCH is unset for the call because mksquashfs refuses to take it
# and explicit -all-time/-mkfs-time together ("SOURCE_DATE_EPOCH and command
# line options can't be used at the same time", measured) — the pins above are
# the stricter contract.
#
# File order is deliberately not pinned: mksquashfs sorts each directory's
# entries itself, so readdir order never reaches the image (measured — creating
# the same tree with its files in reverse order produced identical bytes, with
# and without -sort, mksquashfs 4.5/4.6).
IMAGE_CMD:squashfs-zst = "env -u SOURCE_DATE_EPOCH mksquashfs ${IMAGE_ROOTFS} ${IMGDEPLOYDIR}/${IMAGE_NAME}.squashfs-zst -noappend -comp zstd -Xcompression-level 15 -all-time ${SCOOTIE_SLOT_FAKE_TIME} -mkfs-time ${SCOOTIE_SLOT_FAKE_TIME}"
