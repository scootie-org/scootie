SUMMARY = "scootie-keycard — NFC card authentication and role management service"
DESCRIPTION = "Reads PN7150 tags on /dev/pn5xx_i2c2, resolves card roles from \
the credential settings held by the broker (keycard.masters, keycard.authorized, \
keycard.phone-keys), publishes the transient authentication hash, and drives \
the LP5562 card-feedback LED and PWM learn-mode indicators."
HOMEPAGE = ""
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

# The applet is compiled into the multicall binary by scootie-applets (the set
# comes from scootie/applets.toml); this recipe ships only its supervision
# contract and its runtime dependencies.
SRC_URI += "file://s6-rc"

# scootie-supervisor provides the limiter/run wrapper (scootie-run-limits); the
# broker it depends on is scootie-bus.
RDEPENDS:${PN} = "scootie-bus scootie-supervisor execline"
# The multicall binary and this applet's /usr/bin/scootie-keycard symlink.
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
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-keycard/run 2>/dev/null || true
}

FILES:${PN} = " \
    ${sysconfdir}/s6-rc/source/scootie-keycard \
"
