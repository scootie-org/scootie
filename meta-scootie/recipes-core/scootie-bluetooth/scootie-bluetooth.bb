SUMMARY = "scootie-bluetooth — nRF52 USOCK link, watchdog check-in, and BLE state sync"
DESCRIPTION = "Owns the /dev/ttymxc1 USOCK link to the nRF52840, runs the init \
sequence whose VERSION request satisfies the 2-minute boot watchdog, mirrors \
vehicle/battery/power state onto the nRF, and routes BLE events and mux tunnel \
traffic back onto the bus."
HOMEPAGE = ""
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

# The applet is compiled into the multicall binary by scootie-applets (the set
# comes from scootie/applets.toml); this recipe ships only its supervision
# contract, its DFU tooling and its runtime dependencies.
SRC_URI += "file://s6-rc"
# DFU tooling: nrfupdate.py enters the nRF bootloader and the two zips are
# the firmware images the service stages and flashes at runtime.
# (`python3 <nrfupdate.py> -p <dev> --dfu usock`) reached from
# `Service::run_pending_flash` (`scootie-bluetooth/src/service.rs`), and the flash
# step runs `python3 -m nordicsemi` (same file, `run_nordic_dfu`). The zips are
# found by `dfu::find_latest_zip_pair` in this same directory. Removing them would
# break the service's firmware path, so they stay until that path itself goes.
# The flash step's module and its whole run-time closure are packaged:
# `python3-nrfutil` ships `nordicsemi` (recipes-devtools/python), and the NRF
# DFU run below declares what `python3 -m nordicsemi dfu serial` imports:
# protobuf (pinned 3.17.3 for its generated dfu_cc_pb2), intelhex, ecdsa, click
# and pyserial. `pc_ble_driver_py` is optional — the nrfutil recipe's patch puts
# the exception import behind one fallback shim, so the serial path imports and
# flashes without the BLE backend.
# The image pair is `v1.0.3-sct` — renames the advertised BLE device to
# "Scootie", switches to the Scootie base UUID (`24cc0000-...`), hardens
# tunnel relay/policy/PM/usock, and tightens app-only DFU `--sd-req 0x0100`
# (annotated tag on scootie-nrf commit 7fd9944) — built by Segger Embedded
# Studio 7.32a + pc-nrfutil (`utils/build.sh`, `utils/firmware-release.sh`).
# Both halves are in files/ and ship in /usr/share/nrf-fw so
# `find_latest_zip_pair` stages them and the caps gate can bootstrap an nRF
# that predates the mux.
SRC_URI += "file://nrfupdate.py \
            file://mdb-nrf52-bl-v1.0.3-sct.zip;unpack=0 \
            file://mdb-nrf52-app-v1.0.3-sct.zip;unpack=0"

# scootie-supervisor provides the limiter/run wrapper (scootie-run-limits); the
# broker it must reach before it opens the UART is scootie-bus (BLE-02).
# nrfupdate.py imports crccheck and pyserial (files/nrfupdate.py:5-6).
# python3-nrfutil provides the `nordicsemi` package the flash step runs; the
# rest are that package's serial-DFU imports (no pc_ble_driver_py: the recipe
# makes it optional, and libusb1 is only for the unused DFU-trigger path).
# Two python3 subpackages are hard imports on the DFU path, not optional:
#   python3-ctypes   `nordicsemi.dfu.dfu_trigger` imports ctypes at module scope
#   python3-terminal `click._termui_impl` imports tty on the non-Windows branch,
#                    and `nordicsemi ... dfu serial` uses click.progressbar
# Without them the flash dies with `ModuleNotFoundError` after the nRF is
# already in its bootloader. `_hmac` (python3-misc) and `getpass`
# (python3-unixadmin, function-local in click.termui) are not on this path and
# are deliberately not pulled in.
RDEPENDS:${PN} = "scootie-bus scootie-supervisor execline \
    python3-core python3-ctypes python3-terminal \
    python3-crccheck python3-pyserial python3-nrfutil \
    python3-protobuf python3-intelhex python3-ecdsa python3-click"
# The multicall binary and this applet's /usr/bin/scootie-bluetooth symlink.
RDEPENDS:${PN}:append = " scootie-applets"

do_install:append() {
    # Install the DFU tooling where the service defaults point.
    # (scootie-bluetooth/src/firmware_update.rs:326-327).
    # Tunnel state: the grant store lives in /data/ble (0600 inside an 0700
    # dir). It is NOT created here: an empty directory is not packaged, so
    # installing it trips `installed-vs-shipped`. `GrantStore::save` creates the
    # directory 0700 on the first grant (shares.rs), which is when it is needed.
    install -d ${D}${datadir}/nrf-fw/
    install -m 0644 ${UNPACKDIR}/nrfupdate.py ${D}${datadir}/nrf-fw/nrfupdate.py
    install -m 0644 ${UNPACKDIR}/mdb-nrf52-bl-v1.0.3-sct.zip ${D}${datadir}/nrf-fw/mdb-nrf52-bl-v1.0.3-sct.zip
    install -m 0644 ${UNPACKDIR}/mdb-nrf52-app-v1.0.3-sct.zip ${D}${datadir}/nrf-fw/mdb-nrf52-app-v1.0.3-sct.zip
    # The s6 service directory: the reviewable contract of how the service is
    # supervised. The compiled database the init reads is compiled at
    # image build time (scootie-s6-rc.inc) from every installed unit's
    # ${sysconfdir}/s6-rc/source fragment.
    install -d ${D}${sysconfdir}/s6-rc/source
    cp -a ${UNPACKDIR}/s6-rc/. ${D}${sysconfdir}/s6-rc/source/
    # The unpack tree carries the build host uid/gid, and `cp -a` preserves it.
    # The target password database has no entry for it, so do_package dies in its
    # ownership walk with `getpwuid(): uid not found`. Everything installed here
    # belongs to root.
    chown -R root:root ${D}
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-bluetooth/run 2>/dev/null || true
}

FILES:${PN} = " \
    ${datadir}/nrf-fw \
    ${sysconfdir}/s6-rc/source/scootie-bluetooth \
"
