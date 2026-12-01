SUMMARY = "s6 system bus and ModemManager wiring for the MDB modem"
DESCRIPTION = "Root-only ModemManager control over a supervised system D-Bus. \
ModemManager owns QMI and AT; scootie-modem owns policy, power and IP configuration. \
No NetworkManager, session bus or D-Bus activation."
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

SRC_URI = "file://s6-rc file://scootie-dbus-system"
S = "${UNPACKDIR}"
# These packages supply the MDB startup prerequisites named by dbus-system.
# Only vehicle has an application-ready notification; the others are ordered
# by longrun launch, without waiting for optional hardware/SIM connectivity.
RDEPENDS:${PN} = "dbus modemmanager execline scootie-supervisor \
    scootie-vehicle scootie-battery scootie-ecu scootie-keycard scootie-link scootie-bluetooth"

do_install() {
    install -d ${D}${sysconfdir}/s6-rc/source ${D}${bindir} ${D}${localstatedir}/lib/dbus
    cp -a ${UNPACKDIR}/s6-rc/. ${D}${sysconfdir}/s6-rc/source/
    chown -R root:root ${D}
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/*/run ${D}${sysconfdir}/s6-rc/source/*/finish
    install -m 0755 ${UNPACKDIR}/scootie-dbus-system ${D}${bindir}/scootie-dbus-system
    # Squashfs is immutable; the startup helper derives the ID on /run.
    ln -s /run/dbus/machine-id ${D}${localstatedir}/lib/dbus/machine-id
}

FILES:${PN} = " \
    ${sysconfdir}/s6-rc/source/dbus-system \
    ${sysconfdir}/s6-rc/source/modemmanager \
    ${bindir}/scootie-dbus-system \
    ${localstatedir}/lib/dbus/machine-id \
"
