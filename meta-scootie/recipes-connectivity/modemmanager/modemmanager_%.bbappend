# The SIM7100E needs QMI, its SIMTech plugin and vendor AT over D-Bus.
# NetworkManager is deliberately absent; scootie-modem owns IP/routes/DNS.
FILESEXTRAPATHS:prepend := "${THISDIR}/files:"
SRC_URI += " \
    file://0001-netlink-do-not-read-completion_fn-out-of-a-freed-tran.patch \
    file://org.freedesktop.ModemManager1.conf \
"
PACKAGECONFIG = "qmi at"
EXTRA_OEMESON:append = " \
    -Dauto_features=disabled \
    -Dplugin_generic=enabled -Dplugin_simtech=enabled \
    -Dbuiltin_plugins=true \
    -Dexamples=false -Dtests=false -Dman=false -Dgtk_doc=false \
    -Dbash_completion=false -Dintrospection=false \
    -Ddbus_policy_dir=${datadir}/dbus-1/system.d \
"

do_install:append() {
    # s6 alone starts the daemon. No D-Bus activation racing its longrun.
    rm -f ${D}${datadir}/dbus-1/system-services/org.freedesktop.ModemManager1.service
    # Upstream's no-polkit policy allows everyone; only root controls this modem.
    install -m 0644 ${UNPACKDIR}/org.freedesktop.ModemManager1.conf \
        ${D}${datadir}/dbus-1/system.d/org.freedesktop.ModemManager1.conf
    rm -f ${D}${datadir}/icons/hicolor/22x22/apps/ModemManager.png
}

# API descriptions are build-time metadata; runtime introspection is compiled
# into the daemon/libmm-glib. Keep them with headers, off the device image.
FILES:${PN}-dev += "${datadir}/dbus-1/interfaces"
