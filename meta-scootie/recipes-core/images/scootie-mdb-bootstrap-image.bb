SUMMARY = "scootie MDB bootstrap image — the installer image"
DESCRIPTION = "Boots fast, brings up the USB link, the supervisor and the bus, and \
is reachable over SSH so the installer can push the full image. Partition layout, \
bootloader and update client are inherited from the machine config and stay \
identical to the full image so the artefact fits the other slot."
LICENSE = "CC-BY-NC-SA-4.0"

inherit core-image

IMAGE_FEATURES = " \
    allow-empty-password \
    allow-root-login \
    empty-root-password \
    post-install-logging \
    ssh-server-dropbear \
"

# Deliberately the same supervisor and bus as the full image: the bootstrap has
# to reach the bus, and the bus is the same bus. On the MDB, the nRF52840
# enforces a 2-minute boot check-in watchdog (BLE-02,
# POWER_MANAGEMENT_IMX6_BOOT_UP_TME = 120 s) and hard power-cycles the i.MX6UL
# if `scootie-bluetooth` does not send the USOCK VERSION request in time.
# Therefore the MDB bootstrap carries `scootie-bluetooth` alongside the common
# set (`packagegroup-scootie-base`), while keeping all other MDB services
# (vehicle, battery, ecu, keycard, modem, uplink, alarm, pm, motion) out.
#
# The installer's binary is `scootie-applets-bootstrap`, not the board preset:
# on MDB it carries broker, cli, link, update, and bluetooth (pure Rust, no
# libdbus or Slint/GL/seat/xkb/input dependencies). Normal images are unchanged:
# they install `scootie-applets` with the board preset.
IMAGE_INSTALL = "packagegroup-scootie-base"
IMAGE_INSTALL:append = " libubootenv-bin bmap-writer zstd android-tools-fastboot"
IMAGE_INSTALL:append = " scootie-applets-bootstrap"
# Required on MDB so the nRF52 2-minute boot-up watchdog does not power-cycle
# the board mid-install (BLE-02).
IMAGE_INSTALL:append = " scootie-bluetooth"
# The installer ships in the bootstrap image and runs on the MDB: it writes
# the MDB itself and drives the DBC through the trampoline, so it is not in
# the shared base group.
IMAGE_INSTALL:append = " scootie-installer"

# Same A/B slot layout as the full image: u-boot loads the ramdisk out of the
# slot's /boot once `mender_ramdisk_name` is set, and the initramfs /init
# mounts the slot's /os.squashfs from the shared 256 MiB payload.
require scootie-slot-payload.inc

# The installer tells a freshly bootstrapped board from one the artefact was
# applied to by this name, which carries the board and the release tag.
MENDER_ARTIFACT_NAME = "scootie-${MACHINE}-bootstrap-${SCOOTIE_VERSION}"

require scootie-volatile-paths.inc
require scootie-hwclock-seed.inc
require scootie-s6-rc.inc
# Last: the guard reads the compiled database the line above generates.
require scootie-build-host-paths.inc
