SUMMARY = "execline — a small scripting language used by the s6 supervision suite"
HOMEPAGE = "https://skarnet.org/software/execline/"
LICENSE = "ISC"
LIC_FILES_CHKSUM = "file://COPYING;md5=ea5b4b9a81f21793db1a769bee7302f3"

SRC_URI = "https://skarnet.org/software/${BPN}/${BPN}-${PV}.tar.gz"
SRC_URI[sha256sum] = "908ed4db3a6b3a23a205d8fd4cf2a71089156f2aeae0f54656045aafad2dee32"

S = "${UNPACKDIR}/${BPN}-${PV}"

inherit skarnet

SKARNET_DEPENDS = "skalibs"
SKARNET_SYSDEPS = "${STAGING_LIBDIR}/skalibs/sysdeps"

BBCLASSEXTEND = "native"

# s6-linux-init-maker writes the scripts it generates with execline's
# compiled-in shebang prefix, and those scripts run on the target, where that
# directory is /usr/bin. The native execline is built only as a build-time
# dependency of the maker (nothing else reads the value), so give it the target's
# prefix. Deliberately *not* a bindir override: a native tool installed outside
# ${STAGING_BINDIR_NATIVE} stops being relocatable and uninative's
# preprocessing fails on its rpath.
SKARNET_CONFIGURE_EXTRA:append:class-native = " --shebangdir=/usr/bin"
