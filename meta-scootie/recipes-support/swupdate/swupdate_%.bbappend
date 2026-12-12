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

# Release 2026.05.2 lives on branch 2026.05-y (not meta-swupdate's default master).
SRCBRANCH = "2026.05-y"
SRCREV = "6afadb8c03c983d4faa5b14dc259caaceea7db1b"
PV = "2026.05.2"

# Required by CONFIG_DELTA (CHANNEL_CURL) and CONFIG_SSL_IMPL_OPENSSL/HASH_VERIFY.
DEPENDS += "curl openssl"

# Disable update-rc.d postinst; blanking only INITSCRIPT_NAME leaves a broken postinst.
INITSCRIPT_PACKAGES = ""

do_install:append() {
    rm -f ${D}${sysconfdir}/init.d/swupdate
    rmdir --ignore-fail-on-non-empty ${D}${sysconfdir}/init.d 2>/dev/null || true
    rm -rf ${D}${systemd_system_unitdir}
    rm -rf ${D}${wwwdir}
}
