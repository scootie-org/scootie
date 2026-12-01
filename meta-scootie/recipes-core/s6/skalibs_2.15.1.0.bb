SUMMARY = "skalibs — a general-purpose C library for skarnet.org software"
HOMEPAGE = "https://skarnet.org/software/skalibs/"
LICENSE = "ISC"
LIC_FILES_CHKSUM = "file://COPYING;md5=ea5b4b9a81f21793db1a769bee7302f3"

SRC_URI = "https://skarnet.org/software/${BPN}/${BPN}-${PV}.tar.gz"
SRC_URI[sha256sum] = "f9c905e74935c6fe911c7e344e3e89d5fbd2014c1a04650b524b15ce9b5635d1"

S = "${UNPACKDIR}/${BPN}-${PV}"

inherit skarnet

# Cross-compiling: skalibs cannot autodetect the target, so the four mandatory
# sysdeps are supplied by hand (values for an armv7 Linux/glibc target).
SKARNET_CONFIGURE_EXTRA = " \
    --with-sysdep-devurandom=yes \
    --with-sysdep-posixspawnearlyreturn=no \
    --with-sysdep-procselfexe=/proc/self/exe \
    --with-sysdep-selectinfinite=yes \
"

BBCLASSEXTEND = "native"
