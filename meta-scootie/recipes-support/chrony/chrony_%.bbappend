FILESEXTRAPATHS:prepend := "${THISDIR}/files:"

# MDB and DBC carry distinct chrony policies: MDB syncs from internet NTP and
# GPS (`manual` for `chronyc settime`) and serves time to the DBC; DBC syncs
# strictly from MDB over the internal link and never queries the internet.
PACKAGE_ARCH = "${MACHINE_ARCH}"

SRC_URI:append = " \
    file://chrony-mdb.conf \
    file://chrony-dbc.conf \
"

do_install:append() {
    case "${MACHINE}" in
        *-dbc*) src="${UNPACKDIR}/chrony-dbc.conf" ;;
        *)      src="${UNPACKDIR}/chrony-mdb.conf" ;;
    esac
    install -d ${D}${sysconfdir}
    install -m 0644 "${src}" ${D}${sysconfdir}/chrony.conf
}
