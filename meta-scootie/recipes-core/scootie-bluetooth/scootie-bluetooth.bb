SUMMARY = "scootie-bluetooth — nRF52 USOCK link, watchdog check-in, and BLE state sync"
DESCRIPTION = "Owns the /dev/ttymxc1 USOCK link to the nRF52840, runs the init \
sequence whose VERSION request satisfies the 2-minute boot watchdog, mirrors \
vehicle/battery/power state onto the nRF, and routes BLE events and mux tunnel \
traffic back onto the bus."

inherit scootie_s6_service

# nRF52 DFU tooling and v1.0.7-sct bootloader/app firmware images staged in /usr/share/nrf-fw.
SRC_URI += "file://nrfupdate.py \
            file://mdb-nrf52-bl-v1.0.7-sct.zip;unpack=0 \
            file://mdb-nrf52-app-v1.0.7-sct.zip;unpack=0"

# Runtime closure for nrfupdate.py and `python3 -m nordicsemi dfu serial`.
# python3-ctypes and python3-terminal are hard imports on the serial DFU path.
RDEPENDS:${PN} += " \
    python3-core python3-ctypes python3-terminal \
    python3-crccheck python3-pyserial python3-nrfutil \
    python3-protobuf python3-intelhex python3-ecdsa python3-click \
"

do_install:append() {
    install -d ${D}${datadir}/nrf-fw
    install -m 0644 ${UNPACKDIR}/nrfupdate.py ${D}${datadir}/nrf-fw/nrfupdate.py
    install -m 0644 ${UNPACKDIR}/mdb-nrf52-bl-v1.0.7-sct.zip ${D}${datadir}/nrf-fw/mdb-nrf52-bl-v1.0.7-sct.zip
    install -m 0644 ${UNPACKDIR}/mdb-nrf52-app-v1.0.7-sct.zip ${D}${datadir}/nrf-fw/mdb-nrf52-app-v1.0.7-sct.zip
}

FILES:${PN} += "${datadir}/nrf-fw"
