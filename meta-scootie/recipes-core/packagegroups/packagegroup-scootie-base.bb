SUMMARY = "scootie base package set — the common stack both boards run"
DESCRIPTION = "What both boards need regardless of role, and nothing more: \
the supervisor, the bus broker, link (version + netcfg), the OTA \
update client (both boards run it), ssh, the device manager, time, ca-certs \
and the IP/Ethernet basics. Board-specific services are installed by the image \
recipe that owns the board, so a DBC never pulls CAN/ECU/NFC packages onto hardware \
that lacks them."
LICENSE = "CC-BY-NC-SA-4.0"

# DEBIAN_NAMES is inherited distro-wide (`INHERIT_DISTRO` in oe-core's
# defaultsetup: "debian" is in it), so skalibs' library packages are renamed by
# SONAME — `skalibs` -> `libskarnet2.15`, `skalibs-dev` -> `libskarnet-dev`.
# An allarch packagegroup may not depend on a dynamically renamed package
# (`oe/packagedata.py` errors on it), and `allarch.bbclass` requires the
# architecture to be set *before* `inherit packagegroup`.
PACKAGE_ARCH = "${TUNE_PKGARCH}"

inherit packagegroup

# `base-files` provides standard rootfs mountpoints (/tmp, /proc, /sys, /dev, /home/root).
# `base-passwd` provides /etc/passwd and /etc/group (needed by chronyd, dropbear, login).
# `os-release` provides /etc/os-release for scootie-link version publishing;
# `zchunk-bin` provides `zck` for idle slot indexing; `swupdate` is the OTA updater.
# `bash` is omitted from base: MDB pulls it via wireguard-tools; DBC has no bash scripts.
RDEPENDS:${PN} = " \
    base-files \
    base-passwd \
    busybox \
    s6 \
    s6-rc \
    s6-linux-init \
    execline \
    skalibs \
    scootie-supervisor \
    scootie-bus \
    scootie-link \
    scootie-update \
    dropbear \
    iproute2 \
    util-linux-taskset \
    eudev \
    kmod \
    chrony \
    chronyc \
    tzdata \
    ca-certificates \
    os-release \
    swupdate \
    zchunk-bin \
    scootie-hwrevision \
"
