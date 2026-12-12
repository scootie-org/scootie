SUMMARY = "s6-linux-init — /sbin/init and the boot scripts for s6 on Linux"
HOMEPAGE = "https://skarnet.org/software/s6-linux-init/"
LICENSE = "ISC"
LIC_FILES_CHKSUM = "file://COPYING;md5=397588315e6b6414b74abe203749f1ee"

SRC_URI = "https://skarnet.org/software/${BPN}/${BPN}-${PV}.tar.gz"
SRC_URI[sha256sum] = "6fad014da162c0c81924197c57d16e1a75c133b34a20e423431a1b741e907b1d"

S = "${UNPACKDIR}/${BPN}-${PV}"

inherit skarnet

SKARNET_DEPENDS = "skalibs execline s6"
SKARNET_SYSDEPS = "${STAGING_LIBDIR}/skalibs/sysdeps"

# Hardcode absolute target paths for stage-1 before PATH is set.
SKARNET_CONFIGURE_EXTRA = "--enable-absolute-paths --skeldir=${sysconfdir}/s6-linux-init/skel"

BBCLASSEXTEND = "native"

# Configure native s6-linux-init-maker with target /usr/bin so generated scripts
# reference target paths, then copy the binary into ${D}${bindir} for native staging.
SKARNET_CONFIGURE_EXTRA:append:class-native = " --bindir=/usr/bin"

do_install:append:class-native() {
    install -d ${D}${bindir}
    install -m 0755 ${D}/usr/bin/s6-linux-init-maker ${D}${bindir}/
}

do_install:append:class-target() {
    install -d ${D}${sysconfdir}/s6-linux-init/skel
    install -m 0755 ${S}/skel/rc.init ${S}/skel/rc.shutdown \
        ${S}/skel/rc.shutdown.final ${S}/skel/runlevel \
        ${D}${sysconfdir}/s6-linux-init/skel/
}

