SUMMARY = "scootie-installer — on-board factory installer mechanics"
DESCRIPTION = "The on-board half of the factory path: the first-boot marker gate \
(scootie-firstboot) and the install-step planner (scootie-installer). Settings \
and channel writes go through the bus, DBC power through vehicle-service/GPIO, \
and MDB->DBC image transfers over SSH. The dry-run/testable form of each step \
lives in files/ and is exercised host-side by files/test-installer.sh; flashing a \
board is a separate, destructive, board-only step."
HOMEPAGE = ""
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

# Only the two on-board scripts ship; the test/check scripts are host tooling.
SRC_URI = " \
    file://scootie-firstboot \
    file://scootie-installer \
"

S = "${UNPACKDIR}"

# ssh is the transfer path the installer uses (the trampoline's dbc_put,
# installer/assets/trampoline.sh.template:442-456); libubootenv-bin is the fw_env
# layout reader/writer the slot step needs. Both boards' images already carry
# both, so this only makes the dependency explicit.
RDEPENDS:${PN} = "dropbear libubootenv-bin"

do_install() {
    install -d ${D}${sbindir}
    install -m 0755 ${UNPACKDIR}/scootie-firstboot ${D}${sbindir}/scootie-firstboot
    install -m 0755 ${UNPACKDIR}/scootie-installer ${D}${sbindir}/scootie-installer
}

FILES:${PN} = "${sbindir}/scootie-firstboot ${sbindir}/scootie-installer"
