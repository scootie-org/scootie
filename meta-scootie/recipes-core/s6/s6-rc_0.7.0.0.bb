SUMMARY = "s6-rc — the service manager for s6: compiled dependency database"
HOMEPAGE = "https://skarnet.org/software/s6-rc/"
LICENSE = "ISC"
LIC_FILES_CHKSUM = "file://COPYING;md5=397588315e6b6414b74abe203749f1ee"

SRC_URI = "https://skarnet.org/software/${BPN}/${BPN}-${PV}.tar.gz"
SRC_URI[sha256sum] = "bf5b8ce0da5a4ee70d642b818b61d9916a7a9b64a457595f388113e54a188688"

S = "${UNPACKDIR}/${BPN}-${PV}"

inherit skarnet

SKARNET_DEPENDS = "skalibs execline s6"
SKARNET_SYSDEPS = "${STAGING_LIBDIR}/skalibs/sysdeps"

BBCLASSEXTEND = "native"

# Configure native s6-rc-compile with the target /usr/libexec path so compiled
# databases do not embed native sysroot paths, while installing into native sysroot.
SKARNET_CONFIGURE_EXTRA:append:class-native = " --libexecdir=${libexecdir_native}"
EXTRA_OEMAKE:append:class-native = " libexecdir=${STAGING_DIR_NATIVE}${libexecdir_native}"
