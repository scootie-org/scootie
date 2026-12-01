SUMMARY = "scootie-link — the board-to-board link and its boot steps (LNK-01…LNK-07)"
DESCRIPTION = "Replaces the two board netconfig scripts and the networkd \
*.network files, the PPP link unit, the link route monitor, the version one-shot \
and the HTTP file server's transfer job. One binary, several entry points, so the \
fold of version-service does not come back as its own binary, unit and recipe."
HOMEPAGE = ""
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

# The applet is compiled into the multicall binary by scootie-applets (the set
# comes from scootie/applets.toml); this recipe ships only the supervision
# contract, the PPP/udev tooling and the runtime dependencies.
SRC_URI += " \
    file://s6-rc \
    file://ppp \
    file://udev \
"

# iproute2 for `ip`, busybox for `udhcpd`/`ping`, iptables for the router step,
# ppp for `pppd`, dropbear for the `ssh` the transfer path uses (the trampoline
# already reaches the DBC that way), scootie-supervisor for `/etc/scootie/netcfg`
# (the board's role, read by the steps) and the run-limits wrapper.
RDEPENDS:${PN} = "iproute2 busybox iptables ppp dropbear scootie-supervisor execline"
# These are required by the authoritative restore files even when image
# recommendations are disabled. Do not depend on iptables' optional all-module
# recommendation to provide essential firewall parsing.
RDEPENDS:${PN}:append = " iptables-module-xt-conntrack iptables-module-xt-nat iptables-module-xt-udp iptables-module-ipt-icmp iptables-module-ip6t-icmp6"
# The multicall binary and this applet's /usr/bin/scootie-link symlink.
RDEPENDS:${PN}:append = " scootie-applets"

do_install:append() {
    # The s6 service directories. They are the reviewable contract of how each
    # step is supervised; the compiled database the init reads is compiled at
    # image build time (scootie-s6-rc.inc) from every installed unit's
    # fragment.
    install -d ${D}${sysconfdir}/s6-rc/source
    cp -a ${UNPACKDIR}/s6-rc/. ${D}${sysconfdir}/s6-rc/source/
    # The unpack tree carries the build host uid/gid, and `cp -a` preserves it.
    # The target password database has no entry for it, so do_package dies in its
    # ownership walk with `getpwuid(): uid not found`. Everything installed here
    # belongs to root.
    chown -R root:root ${D}
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/*/run ${D}${sysconfdir}/s6-rc/source/*/up 2>/dev/null || true

    # The PPP peer and the two hooks pppd calls. `uart-link` is the peer name
    # pppd is started with; the board's end of the link is baked per machine,
    # the same way the role is.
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

    # usb0 interfaces appearing after boot are configured by udev via
    # `scootie-link netcfg-iface`. DBC only: on the MDB usb0 is the server side.
    # The DBC resolves names over the link; on the read-only rootfs the resolver
    # lives in /run, where scootie-link (DBC) and scootie-modem (MDB) write it.
    # One convention on both machines: /etc/resolv.conf -> /run/resolv.conf.
    ln -sf /run/resolv.conf ${D}${sysconfdir}/resolv.conf

    case "${MACHINE}" in
        *-dbc*)
            install -d ${D}${sysconfdir}/udev/rules.d
            install -m 0644 ${UNPACKDIR}/udev/90-scootie-usb0.rules \
                            ${D}${sysconfdir}/udev/rules.d/90-scootie-usb0.rules
            ;;
        *)
            # The MDB re-adds the server addresses after a gadget re-bind. The
            # DBC rule is not installed here: on the MDB usb0 is the server
            # side, and it would duplicate the DBC plan.
            install -d ${D}${sysconfdir}/udev/rules.d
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
# The DBC udev rule exists only on the DBC (MACHINE-gated install above). Both
# DBC machines must carry it: `scootie-dbc-rpi4` has the `scootie-rpi4`
# override, not `scootie-dbc`, so one append would leave the file unowned. The
# overrides are disjoint, so no file is packaged twice. The resolver symlink is
# unconditional: its convention is identical on both boards.
FILES:${PN}:append:scootie-dbc = " ${sysconfdir}/udev/rules.d/90-scootie-usb0.rules"
FILES:${PN}:append:scootie-rpi4 = " ${sysconfdir}/udev/rules.d/90-scootie-usb0.rules"
