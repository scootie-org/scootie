DESCRIPTION = "Simplified nrfutil packaging for serial DFU flashing and restart over USB."
HOMEPAGE = "https://github.com/NordicSemiconductor/pc-nrfutil"
# Nordic's proprietary license text (non-SPDX).
LICENSE = "Proprietary"
LIC_FILES_CHKSUM = "file://${S}/LICENSE;md5=1e9df9ce515a549de0523956ebef8304"

# Pinned pc-nrfutil 6.4.0 fork providing the `nordicsemi` package used by
# `scootie-bluetooth` (`python3 -m nordicsemi dfu serial`).
SRC_URI = "git://github.com/scootie-org/pc-nrfutil;protocol=https;branch=master"
SRCREV = "8646ab62313b7e8127d6fd6151016f22f8ecdc10"
# The BLE backend is not shipped (the nRF is flashed over serial). Four modules
# import NordicSemiException at import time; the patch routes them through one
# shim with a local fallback, so `python3 -m nordicsemi dfu serial` imports
# without pc_ble_driver_py. The BLE transport itself still needs the backend.
SRC_URI += " file://0001-lazy-pc-ble-driver-import.patch"

inherit python3-dir

# Pure-Python file install: no compile step is required.
DEPENDS = ""

RDEPENDS:${PN} += " \
        libudev \
        udev \
        "

do_install() {
    install -d ${D}${libdir}/${PYTHON_DIR}/site-packages/nordicsemi
    install -d ${D}${libdir}/${PYTHON_DIR}/site-packages/nordicsemi/dfu
    install -d ${D}${libdir}/${PYTHON_DIR}/site-packages/nordicsemi/lister
    install -d ${D}${libdir}/${PYTHON_DIR}/site-packages/nordicsemi/lister/unix
    install -d ${D}${libdir}/${PYTHON_DIR}/site-packages/nordicsemi/lister/windows
    install -d ${D}${libdir}/${PYTHON_DIR}/site-packages/nordicsemi/utility

    install -m 644 ${S}/nordicsemi/*.py ${D}${libdir}/${PYTHON_DIR}/site-packages/nordicsemi/
    install -m 644 ${S}/nordicsemi/dfu/*.py ${D}${libdir}/${PYTHON_DIR}/site-packages/nordicsemi/dfu/
    install -m 644 ${S}/nordicsemi/lister/*.py ${D}${libdir}/${PYTHON_DIR}/site-packages/nordicsemi/lister/
    install -m 644 ${S}/nordicsemi/lister/unix/*.py ${D}${libdir}/${PYTHON_DIR}/site-packages/nordicsemi/lister/unix/
    install -m 644 ${S}/nordicsemi/lister/windows/*.py ${D}${libdir}/${PYTHON_DIR}/site-packages/nordicsemi/lister/windows/
    install -m 644 ${S}/nordicsemi/utility/*.py ${D}${libdir}/${PYTHON_DIR}/site-packages/nordicsemi/utility/
}

FILES:${PN} += "\
    ${libdir}/${PYTHON_DIR}/site-packages/* \
"

# Runtime closure for `python3 -m nordicsemi dfu serial` is declared by the
# consumer (`scootie-bluetooth.bb`): python3-protobuf (pinned to 3.17.3 in
# conf/distro/scootie.conf for the generated dfu_cc_pb2), python3-intelhex,
# python3-ecdsa, python3-click and python3-pyserial. `pc_ble_driver_py` is
# optional and handled by the patch above; `libusb1` is only needed by the
# DFU-trigger path, which is not used.
