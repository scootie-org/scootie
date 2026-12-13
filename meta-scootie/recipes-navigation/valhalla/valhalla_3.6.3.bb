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
    protobuf-native \
    zlib \
    lz4 \
"

# Optional features: upstream only builds valhalla_service when both
# ENABLE_SERVICES and ENABLE_TOOLS are ON; device images strip all other
# binaries in do_install:append when data-tools is disabled.
PACKAGECONFIG ??= "services tools"
PACKAGECONFIG[tools] = "-DENABLE_TOOLS=ON,-DENABLE_TOOLS=OFF"
PACKAGECONFIG[data-tools] = "-DENABLE_DATA_TOOLS=ON,-DENABLE_DATA_TOOLS=OFF,luajit libspatialite sqlite3 protobuf-c,libspatialite sqlite3"
PACKAGECONFIG[http] = "-DENABLE_HTTP=ON,-DENABLE_HTTP=OFF,curl"
PACKAGECONFIG[services] = "-DENABLE_SERVICES=ON,-DENABLE_SERVICES=OFF,prime-server czmq"
PACKAGECONFIG[benchmarks] = "-DENABLE_BENCHMARKS=ON,-DENABLE_BENCHMARKS=OFF"
PACKAGECONFIG[tests] = "-DENABLE_TESTS=ON,-DENABLE_TESTS=OFF"
PACKAGECONFIG[ccache] = "-DENABLE_CCACHE=ON,-DENABLE_CCACHE=OFF,ccache"
PACKAGECONFIG[gdal] = "-DENABLE_GDAL=ON,-DENABLE_GDAL=OFF,gdal"

# Supervised by the `scootie-valhalla` s6-rc longrun (no systemd).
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
    if ${@bb.utils.contains('PACKAGECONFIG', 'data-tools', 'false', 'true', d)}; then
        find ${D}${bindir} -maxdepth 1 ! -type d ! -name valhalla_service -delete
        test -x ${D}${bindir}/valhalla_service || bbfatal "valhalla_service was not installed into ${D}${bindir}"
    fi
    install -d ${D}${sysconfdir}/valhalla
    install -m 0644 ${UNPACKDIR}/valhalla_config.json ${D}${sysconfdir}/valhalla/
}

# Package files
FILES:${PN} = " \
    ${@bb.utils.contains('PACKAGECONFIG', 'data-tools', '${bindir}/valhalla_*', '${bindir}/valhalla_service', d)} \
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

# Ensure C++17 support
CXXFLAGS:append = " -std=c++17"

BBCLASSEXTEND = "native nativesdk"
