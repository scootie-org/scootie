SUMMARY = "s6 — process supervision suite (s6-supervise and friends)"
HOMEPAGE = "https://skarnet.org/software/s6/"
LICENSE = "ISC"
LIC_FILES_CHKSUM = "file://COPYING;md5=ea5b4b9a81f21793db1a769bee7302f3"

SRC_URI = "https://skarnet.org/software/${BPN}/${BPN}-${PV}.tar.gz"
SRC_URI[sha256sum] = "eab9c46e22b66b16135f9a05ec68a0ea287d9060b84d10defaaa2caad158ab52"

S = "${UNPACKDIR}/${BPN}-${PV}"

inherit skarnet

SKARNET_DEPENDS = "skalibs execline"
SKARNET_SYSDEPS = "${STAGING_LIBDIR}/skalibs/sysdeps"

BBCLASSEXTEND = "native"
