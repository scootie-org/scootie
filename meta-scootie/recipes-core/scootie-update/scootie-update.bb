SUMMARY = "scootie-update — OTA update service on the Scootie bus"
DESCRIPTION = "Orchestrates A/B slot updates per board: stages the release \
.swu, verifies its SHA-256, selects the inactive slot, runs SWUpdate against \
the loopback range server, then flips mender_boot_part and reboots into the \
commit gate. Uses zchunk + SWUpdate's delta handler against the active slot."
HOMEPAGE = ""
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

# The applet is compiled into the multicall binary by scootie-applets (the set
# comes from scootie/applets.toml); this recipe ships only its supervision
# contract and its runtime dependencies.
SRC_URI += "file://s6-rc"

# scootie-supervisor provides the limiter/run wrapper (scootie-run-limits) and
# /etc/scootie/netcfg (the board's role, which the binary resolves its component
# from); the broker is scootie-bus; `swupdate` is the pinned unsigned binary the
# service invokes (recipes-support/swupdate) and `zchunk` is the library its
# delta handler links, named here because the image may have been built without
# the packagegroup. dropbear keeps the board reachable over ssh for the
# installer/factory path.
RDEPENDS:${PN} = "scootie-bus scootie-supervisor swupdate zchunk dropbear execline"
# The multicall binary and this applet's /usr/bin/scootie-update symlink.
RDEPENDS:${PN}:append = " scootie-applets"

do_install:append() {
    # The s6 service directory: the reviewable contract of how the service is
    # supervised. The compiled database the init reads is compiled at
    # image build time (scootie-s6-rc.inc) from every installed unit's
    # ${sysconfdir}/s6-rc/source fragment.
    install -d ${D}${sysconfdir}/s6-rc/source
    cp -a ${UNPACKDIR}/s6-rc/. ${D}${sysconfdir}/s6-rc/source/
    # The unpack tree carries the build host uid/gid, and `cp -a` preserves it.
    # The target password database has no entry for it, so do_package dies in its
    # ownership walk with `getpwuid(): uid not found`. Everything installed here
    # belongs to root.
    chown -R root:root ${D}
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-update/run 2>/dev/null || true
}

FILES:${PN} = " \
    ${sysconfdir}/s6-rc/source/scootie-update \
"
