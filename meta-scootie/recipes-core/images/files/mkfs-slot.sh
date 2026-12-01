#!/bin/sh
# Deterministic A/B slot ext4 — the single builder the image recipe uses.
#
#   mkfs-slot.sh --staging DIR --output FILE --dtb NAME [--kernel NAME]
#                [--size-kb N|auto] [--max-size-kb N] [--step-kb N]
#                [--uuid UUID] [--hash-seed UUID] [--fake-time EPOCH]
#
# The staging tree is the slot's whole listing: boot/<kernel>,
# boot/<dtb>, boot/ramdisk.cpio and os.squashfs. They are written in that
# order, which is the layout rule: the kernel is the one file large enough to
# risk a group-metadata split, so it goes first; each boot file is fed through
# slot-ext4-mark.py so it lands as one extent (U-Boot walks an extent tree
# otherwise); os.squashfs is last, unmarked. That is byte-for-byte the
# construction the recipe used inline before this helper; only the inputs that
# were random are now pinned.
#
# Reproducibility (byte-identical rebuilds) — the inputs that used to vary per build:
#
#   * the filesystem UUID: -U below (journal UUID, checksum keys and the
#     fstab-independent identity all derive from it).
#   * the directory hash seed: -E hash_seed=. Without it mke2fs invents one
#     per run, and every htree index and directory checkpoint differs.
#   * the metadata checksum seed. With the `metadata_csum_seed` feature
#     (e2fsprogs >= 1.47, on by default on many distributions) mke2fs stores a
#     *random* seed in the superblock, and it has no option to set it — `mke2fs
#     -E help` lists hash_seed but no checksum seed. Pinning it therefore means
#     dropping the feature, which makes the seed the CRC32c of the pinned UUID:
#     a pure function of an input we control. The flag is used only when this
#     e2fsprogs knows the feature name, so an older tool (which never stores a
#     random seed) builds the same bytes too.
#   * every timestamp: E2FSPROGS_FAKE_TIME is exported for mkfs, debugfs and
#     e2fsck. debugfs honours it for the inodes it creates, so directory and
#     file mtimes are the pinned value, not the build clock — this is what makes
#     the image independent of when its staging tree was written.
#
# Inode numbers and block allocation then follow from a fixed mkfs image and a
# fixed command order, which is why two runs over the same staging tree are
# byte-identical (tools/test-mkfs-slot.py measures it) and a release delta can
# reuse the previous slot's chunks.
#
# When --size-kb is `auto` (the default), the filesystem size is computed from
# the staging tree payload plus ext4 metadata headroom, rounded up to --step-kb
# (16 MiB by default) and capped at --max-size-kb (the 256 MiB A/B partition).
# Coarse steps keep ext4 geometry identical across consecutive builds while
# avoiding ~200 MiB of trailing empty zero blocks during delta OTA installs.
set -eu

SIZE_KB=auto
MAX_SIZE_KB=262144
STEP_KB=16384
SLOT_UUID=5c0071e0-0000-4000-8000-000000000001
HASH_SEED=5c0071e0-0000-4000-8000-000000000002
FAKE_TIME=1735689600
KERNEL=zImage
RAMDISK=ramdisk.cpio
DTB=
STAGING=
OUTPUT=

die() { echo "mkfs-slot: $*" >&2; exit 1; }

usage() {
    sed -n '/^#   mkfs-slot.sh/,/^#$/p' "$0" | sed 's/^# \{0,1\}//'
    exit 2
}

while [ $# -gt 0 ]; do
    case "$1" in
        --staging)     [ $# -ge 2 ] || die "--staging needs a directory"; STAGING=$2; shift 2 ;;
        --output)      [ $# -ge 2 ] || die "--output needs a file"; OUTPUT=$2; shift 2 ;;
        --kernel)      [ $# -ge 2 ] || die "--kernel needs a name"; KERNEL=$2; shift 2 ;;
        --dtb)         [ $# -ge 2 ] || die "--dtb needs a name"; DTB=$2; shift 2 ;;
        --ramdisk)     [ $# -ge 2 ] || die "--ramdisk needs a name"; RAMDISK=$2; shift 2 ;;
        --size-kb)     [ $# -ge 2 ] || die "--size-kb needs a value"; SIZE_KB=$2; shift 2 ;;
        --max-size-kb) [ $# -ge 2 ] || die "--max-size-kb needs a value"; MAX_SIZE_KB=$2; shift 2 ;;
        --step-kb)     [ $# -ge 2 ] || die "--step-kb needs a value"; STEP_KB=$2; shift 2 ;;
        --uuid)        [ $# -ge 2 ] || die "--uuid needs a value"; SLOT_UUID=$2; shift 2 ;;
        --hash-seed)   [ $# -ge 2 ] || die "--hash-seed needs a value"; HASH_SEED=$2; shift 2 ;;
        --fake-time)   [ $# -ge 2 ] || die "--fake-time needs a value"; FAKE_TIME=$2; shift 2 ;;
        -h|--help)     usage ;;
        *) die "unknown argument: $1 (try --help)" ;;
    esac
done

[ -n "$STAGING" ] || die "--staging is required"
[ -n "$OUTPUT" ] || die "--output is required"
[ -n "$DTB" ] || die "--dtb is required"
[ -d "$STAGING" ] || die "staging tree not found: $STAGING"
[ -f "$STAGING/os.squashfs" ] || die "staging tree has no /os.squashfs: $STAGING"
for name in "$KERNEL" "$DTB" "$RAMDISK"; do
    [ -f "$STAGING/boot/$name" ] || die "staging tree has no /boot/$name: $STAGING"
done

if [ "$SIZE_KB" = "auto" ]; then
    [ "$STEP_KB" -gt 0 ] 2>/dev/null || die "--step-kb must be a positive integer: $STEP_KB"
    [ "$MAX_SIZE_KB" -gt 0 ] 2>/dev/null || die "--max-size-kb must be a positive integer: $MAX_SIZE_KB"
    payload_bytes=0
    for f in "$STAGING/boot/$KERNEL" "$STAGING/boot/$DTB" "$STAGING/boot/$RAMDISK" "$STAGING/os.squashfs"; do
        sz=$(stat -Lc%s "$f")
        payload_bytes=$((payload_bytes + sz))
    done
    payload_kb=$(((payload_bytes + 1023) / 1024))
    [ "$payload_kb" -lt "$MAX_SIZE_KB" ] \
        || die "staging payload (${payload_kb} KiB) exceeds --max-size-kb (${MAX_SIZE_KB} KiB)"
    # Reserve 12.5% + 8 MiB for ext4 journal, inode tables, bitmaps, and headroom,
    # then round up to the next STEP_KB boundary (capped at MAX_SIZE_KB).
    need_kb=$((payload_kb + payload_kb / 8 + 8192))
    SIZE_KB=$(((need_kb + STEP_KB - 1) / STEP_KB * STEP_KB))
    if [ "$SIZE_KB" -gt "$MAX_SIZE_KB" ]; then
        SIZE_KB=$MAX_SIZE_KB
    fi
fi
[ "$SIZE_KB" -le "$MAX_SIZE_KB" ] \
    || die "--size-kb (${SIZE_KB} KiB) exceeds --max-size-kb (${MAX_SIZE_KB} KiB)"

work=$(dirname "$OUTPUT")
[ -d "$work" ] || die "output directory not found: $work"

tmpd="${TMPDIR:-/tmp}/mkfs-slot.$$"
mkdir -p "$tmpd"
trap 'rm -rf "$tmpd"' EXIT INT TERM

export E2FSPROGS_FAKE_TIME="$FAKE_TIME"

# Does this e2fsprogs know the feature we must switch off (see the header)?
# Probing with the real tool on a throwaway 1 MiB file, because a feature name
# is accepted or rejected by mke2fs itself, not by any query option.
probe="$tmpd/probe.img"
dd if=/dev/zero of="$probe" bs=1024 count=0 seek=1024 2>/dev/null
if mkfs.ext4 -q -F -O ^metadata_csum_seed "$probe" >/dev/null 2>&1; then
    no_csum_seed='-O ^metadata_csum_seed'
else
    mkfs.ext4 -q -F "$probe" >/dev/null 2>&1 \
        || die "mkfs.ext4 cannot create a filesystem (host e2fsprogs is broken)"
    no_csum_seed=
fi
rm -f "$probe"

# Sparse image of exactly the partition size; the same construction oe-core's
# oe_mkext234fs uses, and nothing here reads ROOTFS_SIZE.
rm -f "$OUTPUT"
dd if=/dev/zero of="$OUTPUT" bs=1024 seek="$SIZE_KB" count=0 2>/dev/null

# Pinned 4 KiB block size, UUID and hash seed; `metadata_csum_seed` off when
# the tool has it. Pinning `-b 4096` avoids mke2fs's `small` 1 KiB block size
# below 512 MiB so every stepped slot size keeps 128 MiB block groups and
# single-extent boot files.
# shellcheck disable=SC2086
mkfs.ext4 -q -F -b 4096 -U "$SLOT_UUID" -E "hash_seed=$HASH_SEED" $no_csum_seed "$OUTPUT" \
    || die "mkfs.ext4 failed"

block_size=$(dumpe2fs -h "$OUTPUT" 2>/dev/null | sed -n 's/^Block size: *//p')
[ -n "$block_size" ] || die "cannot read the block size from $OUTPUT"

# Explicit creation order is the layout (see the header). debugfs states no
# failure through its exit status, so each file is checked against its source
# below; mkdir is checked the same way.
debugfs -w -R "mkdir /boot" "$OUTPUT" >/dev/null 2>&1
debugfs -R "stat /boot" "$OUTPUT" 2>/dev/null | grep -q '^Inode:' \
    || die "could not create /boot in $OUTPUT"

cmds="$tmpd/debugfs.cmds"
: > "$cmds"
mark=$(dirname "$0")/slot-ext4-mark.py
[ -f "$mark" ] || die "missing slot-ext4-mark.py next to $0"
slot_file() {  # <staging file> <slot path>
    python3 "$mark" "$1" "$tmpd/marked.$(basename "$2")" "$block_size" "$2" >> "$cmds"
}
slot_file "$STAGING/boot/$KERNEL" "/boot/$KERNEL"
slot_file "$STAGING/boot/$DTB" "/boot/$DTB"
slot_file "$STAGING/boot/$RAMDISK" "/boot/ramdisk.cpio"
echo "write $STAGING/os.squashfs /os.squashfs" >> "$cmds"
debugfs -w -f "$cmds" "$OUTPUT" >/dev/null 2>&1

slot_check() {  # <source file> <slot path> <extents required>
    stat_out=$(debugfs -R "stat $2" "$OUTPUT" 2>/dev/null)
    got=$(printf '%s\n' "$stat_out" | sed -n 's/^User:.*Size: *\([0-9]*\).*/\1/p')
    want=$(stat -Lc%s "$1")
    [ "$got" = "$want" ] \
        || die "$2 is '${got}' B in the slot, expected ${want} B"
    [ "$3" = 1 ] || return 0
    n=$(printf '%s\n' "$stat_out" | sed -n '/^EXTENTS:/,$p' | grep -c '^(' || true)
    if printf '%s\n' "$stat_out" | grep -q '^(ETB'; then n=99; fi
    [ "$n" = 1 ] || die "$2 has ${n} extents; U-Boot must load it as one"
}
slot_check "$STAGING/boot/$KERNEL" "/boot/$KERNEL" 1
slot_check "$STAGING/boot/$DTB" "/boot/$DTB" 1
slot_check "$STAGING/boot/$RAMDISK" "/boot/ramdisk.cpio" 1
slot_check "$STAGING/os.squashfs" "/os.squashfs" 0

# Read-only filesystem check. The historical recipe ran `fsck.ext4 -pvfD`,
# which writes: e2fsck stamps s_wtime/s_lastcheck from the wall clock even
# under E2FSPROGS_FAKE_TIME (measured, e2fsprogs 1.47 — one job that made two
# otherwise identical builds differ in block 0), and tallies s_kbytes_written.
# A build must also not ship a filesystem it has just repaired, so the check
# runs with -n: any inconsistency is a build failure, not a silent fix.
if fsck.ext4 -fn "$OUTPUT" > "$tmpd/fsck.log" 2>&1; then
    :
else
    rc=$?
    cat "$tmpd/fsck.log" >&2
    die "fsck.ext4 rejected the slot image (exit $rc)"
fi

want_bytes=$((SIZE_KB * 1024))
got_bytes=$(stat -Lc%s "$OUTPUT")
[ "$got_bytes" = "$want_bytes" ] \
    || die "$OUTPUT is ${got_bytes} B, expected ${want_bytes} B (the partition image)"
