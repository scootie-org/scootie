#!/usr/bin/env python3
"""Emit debugfs commands that put one file into the slot ext4 as one extent.

libext2fs' file copier (misc/create_inode.c:copy_file_chunk) skips every
filesystem block whose content is all zero; the hole it leaves is an extent
boundary, so a file with zero runs inside it lands as several extents. U-Boot's
ext4 driver pays for that: more than four extents make a depth-1 tree, whose
index block it walks while loading (a 2.8 MB ramdisk took 9.6 s on the DBC).

This writes the file from a temporary copy whose all-zero blocks have their
first byte set, so the copier allocates them, and follows it with a debugfs
`zap_block` per marked block, which fills the already-allocated block with
zeros again. Content is byte-identical; the allocation stays in one run.

    slot-ext4-mark.py <src> <marked-copy> <block-size> <slot-path>

The commands are printed to stdout, for `debugfs -w -f`.
"""
import sys

src, marked, block_size, slot_path = sys.argv[1:5]
block_size = int(block_size)
zeros = bytes(block_size)

holes = []
with open(src, "rb") as f, open(marked, "wb") as g:
    block = 0
    while True:
        data = f.read(block_size)
        if not data:
            break
        if len(data) == block_size and data == zeros:
            g.write(b"\x01" + data[1:])
            holes.append(block)
        else:
            g.write(data)
        block += 1

print(f"write {marked} {slot_path}")
for block in holes:
    print(f"zap_block -f {slot_path} -p 0 {block}")
