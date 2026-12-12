SUMMARY = "s6 system bus and ModemManager wiring for the MDB modem"
DESCRIPTION = "Root-only ModemManager control over a supervised system D-Bus. \
ModemManager owns QMI and AT; scootie-modem owns policy, power and IP configuration. \
No NetworkManager, session bus or D-Bus activation."

SCOOTIE_S6_BASE_RDEPENDS = "execline scootie-supervisor"
SCOOTIE_S6_FRAGMENTS = "dbus-system modemmanager"

inherit scootie-s6-service

SRC_URI += "file://scootie-dbus-system"

# Ordering prerequisites named by dbus-system.
RDEPENDS:${PN} += "dbus modemmanager \
    scootie-vehicle scootie-battery scootie-ecu scootie-keycard scootie-link scootie-bluetooth"

do_install:append() {
    install -d ${D}${bindir} ${D}${localstatedir}/lib/dbus
    install -m 0755 ${UNPACKDIR}/scootie-dbus-system ${D}${bindir}/scootie-dbus-system
    # Squashfs is immutable; the startup helper derives the ID on /run.
    ln -s /run/dbus/machine-id ${D}${localstatedir}/lib/dbus/machine-id
}

FILES:${PN} += " \
    ${bindir}/scootie-dbus-system \
    ${localstatedir}/lib/dbus/machine-id \
"
