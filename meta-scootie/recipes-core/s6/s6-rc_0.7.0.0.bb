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

# s6-rc-compile *generates* the target's database: /etc/s6-rc/compiled is compiled
# at image build time (recipes-core/images/scootie-s6-rc.inc) and every script in
# it runs on the board, never here. Two of those scripts name a libexec path —
# `servicedirs/s6rc-oneshot-runner/run` and `servicedirs/s6rc-fdholder/run` — and
# s6-rc-compile writes it from S6RC_EXTLIBEXECPREFIX (s6-rc-compile.c:1090 and
# :1143), which its configure derives from --libexecdir. There is no second way to
# set it: s6-rc-compile takes only -v, -h and -b (its USAGE line, and no `getenv`
# anywhere under src/), and s6-rc ships no post-compile rewrite step.
#
# A *native* recipe's ${libexecdir} is ${STAGING_DIR_NATIVE}${libexecdir_native}
# (native.bbclass) — this build host's staging directory — so the native build
# baked that into the database, and every 2026-10-15 image shipped it:
#
#   s6-sudod: fatal: unable to spawn /work/build-dbc/tmp/work/x86_64-linux/
#   s6-rc-native/0.7.0.0/recipe-sysroot-native/usr/libexec/s6-rc-oneshot-run
#
# Every oneshot then exited 111 — scootie-early among them, the third member of the
# default bundle — and a failing member stops the bundle, so the board never
# reached the UI.
#
# The database has to name the path the *target* package installs those two
# binaries to, so the native build is configured with it: the same move, for the
# same reason, as execline's --shebangdir and s6-linux-init's --bindir above.
# ${libexecdir_native} is OE's unprefixed libexec path (bitbake.conf:
# "${prefix_native}/libexec", prefix_native = "/usr"), i.e. /usr/libexec — where
# the target's own s6-rc package installs them, as the shipped rootfs carries
# (/usr/libexec/s6-rc-oneshot-run, /usr/libexec/s6-rc-fdholder-filler).
#
# --libexecdir also governs where *this* native package installs those binaries,
# and a native recipe may not install outside ${STAGING_DIR_NATIVE}: native.bbclass
# stages ${SYSROOT_DESTDIR}${STAGING_DIR_NATIVE}/ only, so anything else is
# silently dropped from the native sysroot. Nothing at build time executes them
# (s6-rc-compile only writes the path down; s6-rc-init and s6-rc run on the board),
# but the second line keeps the staged layout exactly as it was — passed on the
# make command line, as the class already does with AR/RANLIB — so this recipe
# changes the string it generates and nothing else.
SKARNET_CONFIGURE_EXTRA:append:class-native = " --libexecdir=${libexecdir_native}"
EXTRA_OEMAKE:append:class-native = " libexecdir=${STAGING_DIR_NATIVE}${libexecdir_native}"
