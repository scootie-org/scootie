SUMMARY = "scootie-link — the board-to-board link and its boot steps"
DESCRIPTION = "Configures board networking, firewall rules, and WireGuard \
profiles; manages the PPP backup link and route failover; publishes firmware \
version metadata; and handles board-to-board SSH file transfers from a single \
applet with multiple entry points."

inherit scootie_s6_service

SRC_URI += " \
    file://ppp \
    file://udev \
"

RDEPENDS:${PN} += "iproute2 busybox ppp dropbear"
# NAT/firewall rules only run on MDB; DBC does not need iptables.
RDEPENDS:${PN}:append:mdb = " \
    iptables \
    iptables-module-xt-conntrack \
    iptables-module-xt-nat \
    iptables-module-xt-udp \
    iptables-module-ipt-icmp \
    iptables-module-ip6t-icmp6 \
"

do_install:append() {
    install -d ${D}${sysconfdir}/ppp/peers
    install -d ${D}${sysconfdir}/ppp/ip-up.d
    install -d ${D}${sysconfdir}/ppp/ip-down.d
    install -m 0755 ${UNPACKDIR}/ppp/ip-up.d/50-backup-routes \
                    ${D}${sysconfdir}/ppp/ip-up.d/50-backup-routes
    install -m 0755 ${UNPACKDIR}/ppp/ip-down.d/50-backup-routes \
                    ${D}${sysconfdir}/ppp/ip-down.d/50-backup-routes

    case "${MACHINE}" in
        *-dbc*) install -m 0644 ${UNPACKDIR}/ppp/peers/uart-link-dbc ${D}${sysconfdir}/ppp/peers/uart-link ;;
        *)      install -m 0644 ${UNPACKDIR}/ppp/peers/uart-link-mdb ${D}${sysconfdir}/ppp/peers/uart-link ;;
    esac

    # Both boards use a read-only rootfs, so /etc/resolv.conf points into /run.
    ln -sf /run/resolv.conf ${D}${sysconfdir}/resolv.conf

    install -d ${D}${sysconfdir}/udev/rules.d
    case "${MACHINE}" in
        *-dbc*)
            install -m 0644 ${UNPACKDIR}/udev/90-scootie-usb0.rules \
                            ${D}${sysconfdir}/udev/rules.d/90-scootie-usb0.rules
            ;;
        *)
            install -m 0644 ${UNPACKDIR}/udev/91-scootie-usb0-mdb.rules \
                            ${D}${sysconfdir}/udev/rules.d/91-scootie-usb0-mdb.rules
            ;;
    esac
}

FILES:${PN} = " \
    ${sysconfdir}/s6-rc/source/scootie-netcfg \
    ${sysconfdir}/s6-rc/source/scootie-link \
    ${sysconfdir}/s6-rc/source/scootie-ppp \
    ${sysconfdir}/s6-rc/source/scootie-version \
    ${sysconfdir}/ppp \
    ${sysconfdir}/udev/rules.d/91-scootie-usb0-mdb.rules \
    ${sysconfdir}/resolv.conf \
"
FILES:${PN}:append:scootie-dbc = " ${sysconfdir}/udev/rules.d/90-scootie-usb0.rules"
