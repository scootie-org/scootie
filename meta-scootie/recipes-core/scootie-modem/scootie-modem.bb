SUMMARY = "scootie-modem — modem policy, uplink and GPS for the MDB"
DESCRIPTION = "ModemManager owns the SIM7100E QMI/AT protocol and bearer lifecycle. \
The Rust service owns power, SIM/APN policy, SMS, IP addressing, routes, DNS, \
reconnect, usage accounting and GPS. NetworkManager is not installed."
HOMEPAGE = ""
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

# The applet is compiled into the multicall binary by scootie-applets (the set
# comes from scootie/applets.toml), where its dbus build dependency now lives;
# this recipe ships only its supervision contract and its runtime dependencies.
SRC_URI += "file://s6-rc"

# scootie-supervisor provides the limiter/run wrapper (scootie-run-limits); the
# broker it depends on is scootie-bus. scootie-modemmanager provides the supervised
# system bus and ModemManager; it never waits for this service to power the modem.
# `scootie-gpsd` ships the gpsd s6 fragment this recipe's `dependencies` names and
# the SIM7100E device symlink; it pulls the upstream daemon.
# Mobile broadband provider database maps PLMN -> APN so a fresh SIM comes up
# without manual APN configuration.
# falls back to "unconfigured" (settings still win when set).
RDEPENDS:${PN} = "scootie-bus scootie-supervisor execline scootie-gpsd scootie-modemmanager mobile-broadband-provider-info"
# The multicall binary and this applet's /usr/bin/scootie-modem symlink.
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
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-modem/run 2>/dev/null || true
}

FILES:${PN} = " \
    ${sysconfdir}/s6-rc/source/scootie-modem \
"
