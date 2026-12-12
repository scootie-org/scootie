#!/bin/sh
# Deterministic A/B slot ext4 builder.
#
#   mkfs-slot.sh --staging DIR --output FILE --dtb NAME [--kernel NAME]
#                [--size-kb N|auto] [--max-size-kb N] [--step-kb N]
#                [--uuid UUID] [--hash-seed UUID] [--fake-time EPOCH]
#
# Writes /boot/{<kernel>,<dtb>,ramdisk.cpio} first (via slot-ext4-mark.py so
# each lands as a single inline extent for U-Boot) and /os.squashfs last,
# pinning UUID, hash_seed, metadata_csum_seed, and E2FSPROGS_FAKE_TIME for
# byte-identical rebuilds.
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

# Disable metadata_csum_seed when supported so mke2fs derives the checksum seed
# deterministically from the pinned UUID instead of generating a random seed.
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

rm -f "$OUTPUT"
dd if=/dev/zero of="$OUTPUT" bs=1024 seek="$SIZE_KB" count=0 2>/dev/null

# Pin 4 KiB blocks to keep 128 MiB block groups and single-extent boot files below 512 MiB.
# shellcheck disable=SC2086
mkfs.ext4 -q -F -b 4096 -U "$SLOT_UUID" -E "hash_seed=$HASH_SEED" $no_csum_seed "$OUTPUT" \
    || die "mkfs.ext4 failed"

block_size=$(dumpe2fs -h "$OUTPUT" 2>/dev/null | sed -n 's/^Block size: *//p')
[ -n "$block_size" ] || die "cannot read the block size from $OUTPUT"

# debugfs does not report errors via exit code; verify files and extents below.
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

# Read-only fsck (-n) so e2fsck cannot stamp wall-clock s_wtime/s_lastcheck.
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
