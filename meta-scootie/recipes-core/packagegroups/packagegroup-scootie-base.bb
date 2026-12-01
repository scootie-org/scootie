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

# `base-passwd` is explicit because it is the account database, not a library.
# Without it there is no /etc/passwd and no /etc/group in the rootfs: `getpwnam`
# fails for every name, chronyd dies at start ("Could not get user/group ID of
# root"), dropbear cannot resolve a login user, and `login` on the console has
# nothing to check. The DBC image has shipped it only by accident — `seatd`
# (pulled in by the dashboard UI) is what RDEPENDS it — so the headless MDB never
# got it and its image had no account files at all. Both boards need accounts;
# state it once, here, and the image's own package list no longer decides it.
# OTA/image-identity requirements:
#   * `os-release` is what creates /etc/os-release at all — no package installed
#     it before, so scootie-link had no VERSION_ID/VARIANT_ID to publish;
#   * `zchunk-bin` is the `zck` CLI, used by scootie-update to index the
#     running slot at idle (sourceindex.rs). Without it the install indexes the
#     source itself, which costs minutes on the MDB.
#   * `swupdate` is the updater both boards run, using the pinned unsigned
#     build from meta-swupdate (recipes-support/swupdate).
RDEPENDS:${PN} = " \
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
    rsync \
    bash \
    iproute2 \
    iproute2-tc \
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
