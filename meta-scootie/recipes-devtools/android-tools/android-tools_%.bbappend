# Split `/usr/bin/fastboot` into its own subpackage (`android-tools-fastboot`)
# and build only `fastboot` on the target so the MDB (full + bootstrap) can
# flash the DBC over USB as a trampoline host without pulling in `adb`, `adbd`,
# `mkbootimg`, or OpenSSL. `android-tools-native` keeps meta-oe's full
# `TOOLS:class-native` (`fastboot ext4_utils mkbootimg`) so `img2simg` continues
# to work unchanged.
TOOLS:class-target = "fastboot"

PACKAGES =+ "${PN}-fastboot"

FILES:${PN}-fastboot = "${bindir}/fastboot"
