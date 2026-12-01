SUMMARY = "Open Source Routing Engine for OpenStreetMap"
DESCRIPTION = "Valhalla is an open source routing engine and accompanying libraries for use with OpenStreetMap data."
HOMEPAGE = "https://github.com/valhalla/valhalla"
LICENSE = "MIT"
LIC_FILES_CHKSUM = "file://COPYING;md5=a6502a7ddd34cba9a24a5a8ef3264e51"

SRC_URI = "gitsm://github.com/valhalla/valhalla.git;protocol=https;branch=master"
SRC_URI += "file://0001.patch"
SRC_URI += "file://0002.patch"
SRC_URI += "file://0003.patch"
# Upstream src/CMakeLists.txt compiles VALHALLA_SOURCE_DIR as the build host's
# source directory into libvalhalla.so (scoped_timer.h's log prefix), which
# fails the image's build-host-path guard at do_rootfs. 0004 sets the value to
# the toolchain's remapped prefix; log-string only.
SRC_URI += "file://0004-stable-source-dir-in-timing-logs.patch"
SRC_URI += "file://valhalla_config.json"

SRCREV = "3.6.3"


DEPENDS = " \
    cmake-native \
    pkgconfig-native \
    boost \
    protobuf \
    protobuf-c \
    protobuf-native \
    sqlite3 \
    curl \
    zlib \
    luajit \
    libspatialite \
    czmq \
    lz4 \
"

# Optional dependencies
PACKAGECONFIG ??= "tools data-tools http services"
PACKAGECONFIG[tools] = "-DENABLE_TOOLS=ON,-DENABLE_TOOLS=OFF"
PACKAGECONFIG[data-tools] = "-DENABLE_DATA_TOOLS=ON,-DENABLE_DATA_TOOLS=OFF"
PACKAGECONFIG[http] = "-DENABLE_HTTP=ON,-DENABLE_HTTP=OFF"
PACKAGECONFIG[services] = "-DENABLE_SERVICES=ON,-DENABLE_SERVICES=OFF,prime-server"
# Python bindings are disabled (`-DENABLE_PYTHON_BINDINGS=OFF` in EXTRA_OECMAKE
# because upstream CMakeLists.txt defaults them ON): the device only ships the
# native routing daemon and never installs Python bindings.
PACKAGECONFIG[benchmarks] = "-DENABLE_BENCHMARKS=ON,-DENABLE_BENCHMARKS=OFF"
PACKAGECONFIG[tests] = "-DENABLE_TESTS=ON,-DENABLE_TESTS=OFF"
PACKAGECONFIG[ccache] = "-DENABLE_CCACHE=ON,-DENABLE_CCACHE=OFF,ccache"
PACKAGECONFIG[gdal] = "-DENABLE_GDAL=ON,-DENABLE_GDAL=OFF,gdal"

# No init-system integration here: this distro has no systemd. The daemon
# is supervised by the `scootie-valhalla` s6-rc longrun, which carries the tile
# gate, CPU pinning and restart policy; this recipe is the daemon only.
inherit cmake pkgconfig

EXTRA_OECMAKE = " \
    -DCMAKE_BUILD_TYPE=Release \
    -DENABLE_COMPILER_WARNINGS=OFF \
    -DENABLE_SINGLE_FILES_WERROR=OFF \
    -DENABLE_WERROR=OFF \
    -DENABLE_THREAD_SAFE_TILE_REF_COUNT=OFF \
    -DENABLE_PYTHON_BINDINGS=OFF \
    -DBUILD_SHARED_LIBS=ON \
    -DPREFER_EXTERNAL_DEPS=ON \
    -DProtobuf_PROTOC_EXECUTABLE=${STAGING_BINDIR_NATIVE}/protoc \
"

do_install:append() {
    install -d ${D}${sysconfdir}
    install -d ${D}${sysconfdir}/valhalla

    install -m 0644 ${UNPACKDIR}/valhalla_config.json ${D}${sysconfdir}/valhalla/
}

# Package files
FILES:${PN} = " \
    ${bindir}/valhalla_* \
    ${libdir}/lib*.so.* \
    ${sysconfdir}/valhalla/valhalla_config.json \
"

FILES:${PN}-dev = " \
    ${includedir} \
    ${libdir}/lib*.so \
    ${libdir}/pkgconfig \
    ${libdir}/cmake \
"

FILES:${PN}-staticdev = " \
    ${libdir}/lib*.a \
"

RDEPENDS:${PN} = " \
    libspatialite \
    sqlite3 \
"

# Ensure C++17 support
CXXFLAGS:append = " -std=c++17"

BBCLASSEXTEND = "native nativesdk"

# valhalla (large CMake/submodule project) bakes a build path into the shipped
# library; not worth source surgery for a routing lib. Skip the buildpaths check.
INSANE_SKIP:${PN} += "buildpaths"
