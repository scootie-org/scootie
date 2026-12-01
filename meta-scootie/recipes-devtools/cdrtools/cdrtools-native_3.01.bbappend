# cdrtools' build system is not parallel-make safe.
#
# At -j16 the link of `readcd` runs before the libscg objects it references have
# been built, and do_compile dies with a wall of
#   ld: scsi_scan.c:(.text+0x1ed): undefined reference to `getdev'
# (also `select_secsize`, `do_inquiry`, `read_disk_info`, `get_trackinfo`, …),
# then `make[1]: *** [../RULES/rules.cmd:45: OBJ/x86_64-linux-gcc/readcd]`.
# The symbols are cdrtools' own, so it is an ordering failure inside its
# hand-rolled RULES/, not a missing dependency.
#
# Serialising this one *native* tool costs seconds: it is reached only through
# the wic path that meta-mender uses to assemble the sdimg.
PARALLEL_MAKE = ""
