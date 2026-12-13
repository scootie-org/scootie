SUMMARY = "scootie-udhcpd — supervised USB-ethernet DHCP server on the MDB"
DESCRIPTION = "s6-rc longrun supervising busybox udhcpd on usb0 using \
/etc/udhcpd-usb0.conf after scootie-netcfg brings up the interface."

COMPATIBLE_MACHINE = "scootie-mdb"

SCOOTIE_S6_BASE_RDEPENDS = "execline scootie-supervisor"
SCOOTIE_S6_FRAGMENTS = "scootie-udhcpd"

inherit scootie_s6_service

RDEPENDS:${PN} += "busybox scootie-link"
