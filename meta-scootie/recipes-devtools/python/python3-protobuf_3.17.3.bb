DESCRIPTION = "Protocol Buffers (python runtime, 3.17 generation)"
HOMEPAGE = "https://developers.google.com/protocol-buffers/"
SECTION = "devel/python"

LICENSE = "BSD-3-Clause"
LIC_FILES_CHKSUM = "file://PKG-INFO;beginline=8;endline=8;md5=19e8f490f9526b1de84f8d949cfcfd4e"

inherit pypi setuptools3

SRC_URI += "file://0001-setup-guard-pkg_resources-import.patch"
SRC_URI[sha256sum] = "72804ea5eaa9c22a090d2803813e280fb273b62d5ae497aaf3553d141c4fdd7b"

# PINNED to the generation `nordicsemi/dfu/dfu_cc_pb2.py` was produced with.
# meta-python ships protobuf 4.x, which refuses that generated file
# ("Descriptors cannot be created directly"); nrfutil's DFU package parsing
# needs 3.17-era. The pin is `PREFERRED_VERSION_python3-protobuf = "3.17.3"` in
# conf/distro/scootie.conf — without it bitbake would still pick 4.25.8 (higher
# PV wins over layer priority).
#
# No python3-pkg-resources: that split package is not present in wrynose's
# python3-setuptools, and the runtime does not need it — the build-time import
# is guarded by the patch above.
#
# Pure-Python build on purpose: avoiding `--cpp_implementation` decouples this
# package from oe-core's C++ protobuf version. nrfutil needs only the runtime.
CLEANBROKEN = "1"

UPSTREAM_CHECK_REGEX = "protobuf/(?P<pver>\d+(\.\d+)+)/"

RDEPENDS:${PN} += " \
    python3-datetime \
    python3-json \
    python3-logging \
    python3-netclient \
    python3-numbers \
    python3-pkgutil \
    python3-six \
    python3-unittest \
"
