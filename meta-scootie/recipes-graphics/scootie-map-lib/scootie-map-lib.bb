SUMMARY = "libscootie_map — shared C ABI library wrapping MapLibre Native (mbgl-core)"
DESCRIPTION = "Compiles the scootie-map C++ shim and links it with mbgl-core and \
its vendored static archives into /usr/lib/libscootie_map.so.1 so /usr/bin/scootie \
dynamically links MapLibre Native instead of embedding it statically."
HOMEPAGE = ""
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

FILESEXTRAPATHS:prepend := "${THISDIR}/../../../scootie/crates/scootie-map/cpp:"

SRC_URI = " \
    file://scootie_map.cpp \
    file://libscootie_map.map \
"

S = "${UNPACKDIR}"

DEPENDS = " \
    maplibre-native-slint \
    curl \
    icu \
    libpng \
    jpeg \
    libwebp \
    libuv \
    sqlite3 \
    zlib \
    virtual/egl \
    virtual/libgles2 \
"

MLN_SYSROOT = "${STAGING_DATADIR}/maplibre-native-slint/sysroot"
MLN_LIB = "${MLN_SYSROOT}/lib"
MLN_INC = "${MLN_SYSROOT}/include/mln"

do_compile() {
    ${CXX} ${CXXFLAGS} -std=gnu++20 -DNDEBUG -fPIC -fvisibility=hidden \
        -ffunction-sections -fdata-sections \
        -ffile-prefix-map=${MLN_SYSROOT}=/usr/src/maplibre-native \
        -DMBGL_RENDER_BACKEND_OPENGL=1 \
        -DMBGL_USE_GLES2=1 \
        -DRAPIDJSON_HAS_STDSTRING=1 \
        -I${MLN_INC}/include \
        -I${MLN_INC}/platform/default/include \
        -isystem${MLN_INC}/vendor/mapbox-base/include \
        -isystem${MLN_INC}/vendor/mapbox-base/extras/expected-lite/include \
        -isystem${MLN_INC}/vendor/mapbox-base/extras/rapidjson/include \
        -isystem${MLN_INC}/vendor/mapbox-base/deps/cheap-ruler-cpp/include \
        -isystem${MLN_INC}/vendor/mapbox-base/deps/geojson-vt-cpp/include \
        -isystem${MLN_INC}/vendor/mapbox-base/deps/geojson.hpp/include \
        -isystem${MLN_INC}/vendor/mapbox-base/deps/geometry.hpp/include \
        -isystem${MLN_INC}/vendor/mapbox-base/deps/jni.hpp/include \
        -isystem${MLN_INC}/vendor/mapbox-base/deps/optional \
        -isystem${MLN_INC}/vendor/mapbox-base/deps/pixelmatch-cpp/include \
        -isystem${MLN_INC}/vendor/mapbox-base/deps/shelf-pack-cpp/include \
        -isystem${MLN_INC}/vendor/mapbox-base/deps/supercluster.hpp/include \
        -isystem${MLN_INC}/vendor/mapbox-base/deps/variant/include \
        -c -o ${B}/scootie_map.o ${S}/scootie_map.cpp

    ${CXX} ${LDFLAGS} -shared \
        -Wl,-soname,libscootie_map.so.1 \
        -Wl,--version-script=${S}/libscootie_map.map \
        -Wl,--exclude-libs,ALL \
        -Wl,--gc-sections \
        -Wl,-z,defs \
        -o ${B}/libscootie_map.so.1 \
        ${B}/scootie_map.o \
        -Wl,--start-group \
        ${MLN_LIB}/libmbgl-core.a \
        ${MLN_LIB}/libmbgl-vendor-parsedate.a \
        ${MLN_LIB}/libmbgl-vendor-csscolorparser.a \
        ${MLN_LIB}/libmbgl-vendor-nunicode.a \
        ${MLN_LIB}/libmbgl-vendor-sqlite.a \
        -Wl,--end-group \
        -lEGL -lGLESv2 -ljpeg -lpng -lz -lcurl -ldl -lpthread -luv -lwebp -licuuc -licui18n -lm
}

do_install() {
    install -d ${D}${libdir}
    install -m 0755 ${B}/libscootie_map.so.1 ${D}${libdir}/libscootie_map.so.1
    ln -sf libscootie_map.so.1 ${D}${libdir}/libscootie_map.so
    chown -R root:root ${D}
}

FILES:${PN} = "${libdir}/libscootie_map.so.1"
FILES:${PN}-dev = "${libdir}/libscootie_map.so"
