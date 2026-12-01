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

# Hardcode the configured paths in the generated init so a stage-1 that runs
# before any environment is set still finds its binaries. The skeleton lives
# where OE puts configuration, so `s6-linux-init-maker` is usable on-device.
SKARNET_CONFIGURE_EXTRA = "--enable-absolute-paths --skeldir=${sysconfdir}/s6-linux-init/skel"

# The maker is needed at build time, by the recipe that ships the basedir
# (scootie-supervisor): the basedir it writes must be the one the *binary* on the
# target reads, and only the maker knows what that is. A committed copy of the
# maker's output would silently survive a version bump.
BBCLASSEXTEND = "native"

# The native build exists only to run the maker, and the maker bakes its
# compiled-in paths into the scripts it writes (`#!/usr/bin/execlineb`, calls to
# /usr/bin/s6-linux-init-*). Those paths are the target's, so the native build is
# configured with the target's bindir — the same value the target build compiles
# in — and the tools are therefore installed into ${D}/usr/bin.
SKARNET_CONFIGURE_EXTRA:append:class-native = " --bindir=/usr/bin"

# ... which is not where the skarnet class stages native tools (it stages
# ${D}${bindir}), so the one tool the build calls is put there too. Staging it at
# ${D}/usr/bin instead moves it out of the native sysroot, and uninative's
# relocatable preprocessing then cannot express its rpath as a short $ORIGIN path
# — chrpath fails the task with "new rpath ... too large".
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

