SUMMARY = "scootie kernel modules — per-board kernel module closure"
DESCRIPTION = "Explicit kernel module set for Scootie boards: the netfilter/NAT \
family `scootie-link`'s router step programs, the WireGuard module for wg-quick, \
and the SIM7100E's QMI/vendor-serial stack `scootie-modem` uses. Module \
dependencies are expressed by kernel-module-split (modinfo `depends`), so naming \
the entries also pulls their closure from modules.dep. Board-specific entries \
are appended per machine; the DBC only needs its ambient light sensor."
LICENSE = "CC-BY-NC-SA-4.0"

# Same reason as packagegroup-scootie-base: an allarch packagegroup may not
# depend on the dynamically renamed/MACHINE-specific kernel module packages.
PACKAGE_ARCH = "${TUNE_PKGARCH}"

inherit packagegroup

# The names are kernel-module-split's version-less RPROVIDES (module basename
# with `_` -> `-`, lowercased); e.g. xt_MASQUERADE.ko and cdc_wdm.ko. Only the
# required modules and their dependency closure are named — not the whole
# `kernel-modules` meta package.
RDEPENDS:${PN} = ""

# MDB only: these symbols are the MDB fragments' `=m` set; the DBC kernel does
# not build them (the DBC has no modem, NAT router, or WireGuard path).
RDEPENDS:${PN}:append:scootie-mdb = " \
    kernel-module-ip-tables \
    kernel-module-iptable-filter \
    kernel-module-iptable-nat \
    kernel-module-ip6-tables \
    kernel-module-ip6table-filter \
    kernel-module-x-tables \
    kernel-module-xt-tcpudp \
    kernel-module-xt-conntrack \
    kernel-module-xt-masquerade \
    kernel-module-nf-nat \
    kernel-module-nf-conntrack \
    kernel-module-nfnetlink \
    kernel-module-nf-defrag-ipv4 \
    kernel-module-nf-defrag-ipv6 \
    kernel-module-libcrc32c \
    kernel-module-wireguard \
    kernel-module-libchacha20poly1305 \
    kernel-module-chacha-neon \
    kernel-module-poly1305-arm \
    kernel-module-ip6-udp-tunnel \
    kernel-module-udp-tunnel \
    kernel-module-libcurve25519-generic \
"

# The MDB's USB gadget (`g_ether`, for the board-to-board usb0 link) and the
# SIM7100E stack. `imx_pwm_led` is pulled by the `linux-imx-led` package the
# machine conf installs, not repeated here.
RDEPENDS:${PN}:append:scootie-mdb = " \
    kernel-module-g-ether \
    kernel-module-option \
    kernel-module-usb-wwan \
    kernel-module-usbserial \
    kernel-module-qmi-wwan \
    kernel-module-cdc-wdm \
"

# The DBC's only module consumer (the light sensor `scootie-ui` reads).
RDEPENDS:${PN}:append:scootie-dbc = " kernel-module-opt3001"
