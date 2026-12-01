# eudev — one change: udev.conf states its log level instead of implying it.
#
# Why this exists at all: `scootie-udev/run` (scootie-supervisor) used to start
# udevd with `--debug`. That flag both raised the level to LOG_DEBUG and forced
# the log target to the console (src/udev/udevd.c:1171-1174), and it made the
# DBC's serial console unusable at boot — thousands of per-device debug lines
# over the getty. Removing the flag is the fix; the level then comes from this
# file, which is why the file now carries an explicit value rather than the
# upstream's commented-out default.
#
# The mechanism, read from the 3.2.14 source that ships: udevd's `udev_new()`
# reads `/etc/udev/udev.conf` and applies `udev_log=` through
# `log_set_max_level()` (src/libudev/libudev.c:166-174). Nothing else reads the
# file.
FILESEXTRAPATHS:prepend := "${THISDIR}/files:"
SRC_URI += "file://scootie-udev.conf"

do_install:append() {
    install -d ${D}${sysconfdir}/udev
    install -m 0644 ${UNPACKDIR}/scootie-udev.conf ${D}${sysconfdir}/udev/udev.conf
}
