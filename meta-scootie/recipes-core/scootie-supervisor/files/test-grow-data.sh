#!/bin/sh
# test-grow-data.sh — host-side tests for scootie-grow-data.
#
# Two halves:
#   * the decision/no-op paths run with any user (no device needed);
#   * the real grow runs against a loop device and therefore needs root:
#       sudo sh files/test-grow-data.sh
#     It is skipped, loudly, when not root — the partition/filsystem half is the
#     whole point of the script, so a green no-root run is NOT the proof.
#
# Verifies the /sys/block geometry calculation, the 8196-sector (4 MiB) free
# space threshold, and online ext4 filesystem expansion.
set -u

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
grow="$here/bin/scootie-grow-data"

pass=0
fail=0
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; }
assert_contains() {
    case "$3" in *"$2"*) ok "$1" ;; *) bad "$1 (missing [$2] in [$3])" ;; esac
}
assert_eq() {
    if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (want [$2] got [$3])"; fi
}

# ------------------------------------------------------- decision paths ------
# No conf at all: nothing to grow, and not fatal.
out=$(SCOOTIE_GROW_CONF="$tmp/absent.conf" "$grow" 2>&1); rc=$?
assert_eq "no conf exits 0" 0 "$rc"
assert_contains "no conf says so" "no data partition configured" "$out"

# A configured device with no geometry (no such block device): reported, exit 0,
# and no tool is invoked.
cat > "$tmp/nodisk.conf" <<'EOF'
SCOOTIE_DATA_PART="/dev/does-not-existp4"
EOF
out=$(SCOOTIE_GROW_CONF="$tmp/nodisk.conf" "$grow" 2>&1); rc=$?
assert_eq "unreadable geometry exits 0" 0 "$rc"
assert_contains "unreadable geometry says so" "cannot read the geometry" "$out"

# Tools missing: loud, non-fatal, and named. A PATH that carries only the shell
# utilities the script itself needs (its `command -v` is a shell builtin).
mkdir -p "$tmp/minpath"
for u in basename readlink cat; do
    p=$(command -v "$u") && ln -sf "$p" "$tmp/minpath/$u"
done

# ------------------------------------------------------- real grow (root) ----
if [ "$(id -u)" != 0 ]; then
    printf 'SKIP the loop-device half (needs root: sudo sh %s)\n' "$0"
    printf '%s passed, %s failed (decision paths only)\n' "$pass" "$fail"
    [ "$fail" -eq 0 ]
    exit $?
fi

command -v losetup >/dev/null 2>&1 || { echo "losetup missing; cannot test"; exit 1; }
command -v sfdisk  >/dev/null 2>&1 || { echo "sfdisk missing; cannot test"; exit 1; }
command -v dumpe2fs >/dev/null 2>&1 || { echo "dumpe2fs missing; cannot test"; exit 1; }

# A 600 MiB disk, four partitions, the last one 128 MiB with ~180 MiB free after
# it — the shape of a freshly flashed eMMC (128 MiB /data, the rest unallocated).
img="$tmp/disk.img"
truncate -s 600M "$img" 2>/dev/null || dd if=/dev/zero of="$img" bs=1M count=600 status=none
sfdisk "$img" >/dev/null 2>&1 <<'EOF'
label: dos
unit: sectors

1 : start=2048,   size=65536, type=83
2 : start=67584,  size=262144, type=83
3 : start=329728, size=262144, type=83
4 : start=591872, size=262144, type=83
EOF

loop=$(losetup --show -P -f "$img")
loops="$loop"
cleanup() {
    mountpoint -q "$tmp/mnt" && umount "$tmp/mnt"
    for l in $loops; do losetup -d "$l" 2>/dev/null; done
    rm -rf "$tmp"
}
trap cleanup EXIT INT TERM
sleep 1  # let the partition scan settle
part="${loop}p4"
[ -b "$part" ] || { echo "no $part; loop partition scan failed"; exit 1; }

# The filesystem is the image-time one: it fills its 128 MiB partition.
mkfs.ext4 -q -F "$part"
cat > "$tmp/grow.conf" <<EOF
SCOOTIE_DATA_PART="$part"
EOF

before_part=$(cat "/sys/class/block/$(basename "$part")/size")
before_fs=$(dumpe2fs -h "$part" 2>/dev/null | sed -n 's/^Block count:[[:space:]]*//p')

out=$(SCOOTIE_GROW_CONF="$tmp/grow.conf" "$grow" 2>&1); rc=$?
assert_eq "grow exits 0" 0 "$rc"
assert_contains "grow reports the partition grew" "grew partition 4" "$out"
after_part=$(cat "/sys/class/block/$(basename "$part")/size")

if [ "$after_part" -gt "$before_part" ]; then
    ok "the partition grew ($before_part -> $after_part sectors)"
else
    bad "the partition grew (still $after_part sectors)"
fi

# It must reach the end of the device: < 4 MiB free after it.
total=$(cat "/sys/class/block/$(basename "$loop")/size")
start=$(cat "/sys/class/block/$(basename "$part")/start")
free=$((total - start - after_part))
if [ "$free" -lt 8196 ]; then
    ok "the partition reaches the end of the device ($free blocks free)"
else
    bad "the partition reaches the end of the device ($free blocks still free)"
fi

after_fs=$(dumpe2fs -h "$part" 2>/dev/null | sed -n 's/^Block count:[[:space:]]*//p')
if [ "$after_fs" -gt "$before_fs" ]; then
    ok "the filesystem grew ($before_fs -> $after_fs blocks)"
else
    bad "the filesystem grew (still $after_fs blocks)"
fi

# Idempotence: a second boot must not grow again (free space is now < 4 MiB).
out=$(SCOOTIE_GROW_CONF="$tmp/grow.conf" "$grow" 2>&1); rc=$?
assert_eq "second run exits 0" 0 "$rc"
assert_contains "second run finds the partition already full" "already fills the device" "$out"
assert_eq "second run leaves the partition alone" "$after_part" "$(cat "/sys/class/block/$(basename "$part")/size")"

# Online grow: the DBC's case, where /init has already mounted the store.
img2="$tmp/disk2.img"
truncate -s 600M "$img2" 2>/dev/null || dd if=/dev/zero of="$img2" bs=1M count=600 status=none
sfdisk "$img2" >/dev/null 2>&1 <<'EOF'
label: dos
unit: sectors

1 : start=2048,   size=65536, type=83
2 : start=67584,  size=262144, type=83
3 : start=329728, size=262144, type=83
4 : start=591872, size=262144, type=83
EOF
loop2=$(losetup --show -P -f "$img2"); loops="$loops $loop2"
sleep 1
part2="${loop2}p4"
mkfs.ext4 -q -F "$part2"
mkdir -p "$tmp/mnt"
mount "$part2" "$tmp/mnt"
cat > "$tmp/grow2.conf" <<EOF
SCOOTIE_DATA_PART="$part2"
EOF
out=$(SCOOTIE_GROW_CONF="$tmp/grow2.conf" "$grow" 2>&1); rc=$?
assert_eq "mounted-filesystem grow exits 0" 0 "$rc"
assert_contains "mounted-filesystem grow reports success" "filesystem fills it" "$out"
if [ "$(cat "/sys/class/block/$(basename "$part2")/size")" -gt 262144 ]; then
    ok "the mounted store's partition grew"
else
    bad "the mounted store's partition grew"
fi
umount "$tmp/mnt"
losetup -d "$loop2"

# Tool missing on a real device: loud, non-fatal, and the partition is untouched.
img3="$tmp/disk3.img"
truncate -s 600M "$img3" 2>/dev/null || dd if=/dev/zero of="$img3" bs=1M count=600 status=none
sfdisk "$img3" >/dev/null 2>&1 <<'EOF'
label: dos
unit: sectors

1 : start=2048,   size=65536, type=83
2 : start=67584,  size=262144, type=83
3 : start=329728, size=262144, type=83
4 : start=591872, size=262144, type=83
EOF
loop3=$(losetup --show -P -f "$img3"); loops="$loops $loop3"
sleep 1
part3="${loop3}p4"
cat > "$tmp/grow3.conf" <<EOF
SCOOTIE_DATA_PART="$part3"
EOF
before3=$(cat "/sys/class/block/$(basename "$part3")/size")
out=$(SCOOTIE_GROW_CONF="$tmp/grow3.conf" PATH="$tmp/minpath" "$grow" 2>&1); rc=$?
assert_eq "missing tools exits 0" 0 "$rc"
assert_contains "missing tools is named loudly" "missing tool(s): sfdisk resizepart resize2fs" "$out"
assert_eq "missing tools leaves the partition alone" "$before3" "$(cat "/sys/class/block/$(basename "$part3")/size")"
losetup -d "$loop3"

printf '%s passed, %s failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
