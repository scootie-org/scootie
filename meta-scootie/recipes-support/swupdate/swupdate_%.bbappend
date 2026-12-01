SUMMARY = "scootie's pinned, unsigned SWUpdate"
DESCRIPTION = "Pins swupdate to the exact 2026.05.2 SRCREV, enables the delta/zstd/\
diskformat feature set scootie-update drives, and backports the range-coalescing fix \
the pin lacks. No signing, no keyring, no web server, no systemd."
FILESEXTRAPATHS:prepend := "${THISDIR}/files:"

SRC_URI:append = " \
    file://scootie-swupdate.cfg \
    file://0001-zchunk_range-coalesce-adjacent-chunks-up-to-max-ranges.patch \
    file://0002-delta-handler-reuse-precomputed-source-index.patch \
"

# meta-swupdate's swupdate_git.bb defaults SRCBRANCH to "master", which does NOT
# contain the 2026.05.2 release commit; the release lives on the 2026.05-y
# maintenance branch (bitbake fetch: "Unable to find revision 6afadb8c… in
# branch master"). Pin both the branch and the commit — the commit alone is not
# fetchable. SRCREV is the dereferenced tag 2026.05.2^{}.
SRCBRANCH = "2026.05-y"
SRCREV = "6afadb8c03c983d4faa5b14dc259caaceea7db1b"
PV = "2026.05.2"

# CONFIG_DELTA selects CHANNEL_CURL and the inc only adds libcurl's build
# dependency for CONFIG_DOWNLOAD/CONFIG_SURICATTA, neither of which we set.
# zchunk and zstd are added by swupdate.inc from CONFIG_DELTA/CONFIG_ZSTD.
# curl for CHANNEL_CURL (the delta handler's range fetches); openssl because
# CONFIG_SSL_IMPL_OPENSSL/HASH_VERIFY compile crypto/swupdate_HASH_openssl.o and
# the delta handler's per-chunk digest verification needs it.
DEPENDS += "curl openssl"

# No init manager on this distro (s6 supervises everything). Drop the sysv
# script and the systemd units the stock recipe installs, and opt out of
# update-rc.d so no postinst references a script that is not there.
# INITSCRIPT_PACKAGES must be empty: blanking only INITSCRIPT_NAME still emits
# `update-rc.d -s defaults 70` (no name) into swupdate.postinst, which fails the
# image rootfs with "swupdate.postinst returned 1".
INITSCRIPT_PACKAGES = ""

do_install:append() {
    rm -f ${D}${sysconfdir}/init.d/swupdate
    rmdir --ignore-fail-on-non-empty ${D}${sysconfdir}/init.d 2>/dev/null || true
    rm -rf ${D}${systemd_system_unitdir}
    # The mongoose web UI is not built (CONFIG_MONGOOSE unset); the stock
    # do_install still copies it, so remove the dead assets (footprint).
    rm -rf ${D}${wwwdir}
}
