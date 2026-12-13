SUMMARY = "MapLibre Native (mbgl-core) GLES2 build sysroot for scootie-map"
DESCRIPTION = "Builds mbgl-core and its vendored static archives directly from \
the pinned ES3-free maplibre-native opengl-2 revision over EGL/GLES2 (no X11, \
no Wayland, no slint-cpp). Stages a build-only sysroot consumed by scootie-map."
HOMEPAGE = "https://github.com/maplibre/maplibre-native"
LICENSE = "BSD-2-Clause"
LIC_FILES_CHKSUM = "file://LICENSE.md;md5=9557c4180a72a6137edd96affcb140e4"

inherit cmake pkgconfig

DEPENDS = " \
    curl \
    icu \
    libpng \
    jpeg \
    libwebp \
    libuv \
    sqlite3 \
    zlib \
    freetype \
    harfbuzz \
    virtual/egl \
    virtual/libgles2 \
"

# Head of upstream `opengl-2` (GLSL ES 1.00) for the DBC's GLES2-only GC880.
MLN_NATIVE_REV = "b50faeb9a24e65ed93699a610fbf6f3e45f69512"

SRC_URI = " \
    gitsm://github.com/maplibre/maplibre-native.git;protocol=https;nobranch=1;subdir=maplibre-native \
    file://0001-linux-gate-the-GLFW-example-behind-MLN_WITH_GLFW.patch \
    file://0004-linux-define-MBGL_USE_GLES2-under-EGL.patch \
    file://0007-maplibre-support-80-degree-pitch.patch \
"
SRCREV = "${MLN_NATIVE_REV}"
S = "${UNPACKDIR}/maplibre-native"

# Build only mbgl-core (and its vendored static deps), skipping CLI tools/tests.
OECMAKE_TARGET_COMPILE = "mbgl-core"

# EGL + GLES2 without X11/Wayland. Pass libGLESv2 explicitly so CMake 4's
# FindOpenGL satisfies OpenGL::EGL without desktop libGL/libOpenGL.
EXTRA_OECMAKE = " \
    -DMLN_WITH_WEBGPU=OFF \
    -DMLN_WITH_OPENGL=ON \
    -DMLN_WITH_EGL=ON \
    -DMLN_WITH_X11=OFF \
    -DMLN_WITH_WAYLAND=OFF \
    -DMLN_WITH_GLFW=OFF \
    -DMLN_WITH_QT=OFF \
    -DMLN_WITH_NODE=OFF \
    -DMLN_WITH_WERROR=OFF \
    -DMLN_WITH_TESTS=OFF \
    -DMLN_WITH_RENDER_TESTS=OFF \
    -DMLN_WITH_BENCHMARKS=OFF \
    -DOPENGL_USE_GLES2=ON \
    -DOPENGL_opengl_LIBRARY=${STAGING_LIBDIR}/libGLESv2.so \
    -DBUILD_TESTING=OFF \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
"

do_configure[network] = "0"
do_compile[network] = "0"

# Build-time static archive + header sysroot only; nothing is shipped to the device.
INSANE_SKIP:${PN} += "already-stripped staticdev dev-so libdir buildpaths arch ldflags file-rdeps"
INSANE_SKIP:${PN}-dev += "buildpaths"

MLN_STAGE = "${datadir}/maplibre-native-slint"
MLN_SYSROOT = "${MLN_STAGE}/sysroot"

MLN_ARCHIVES = " \
    libmbgl-core.a \
    libmbgl-vendor-parsedate.a \
    libmbgl-vendor-csscolorparser.a \
    libmbgl-vendor-nunicode.a \
    libmbgl-vendor-sqlite.a \
"

MLN_HEADER_DIRS = " \
    include \
    platform/default/include \
    vendor/mapbox-base/include \
    vendor/mapbox-base/extras/expected-lite/include \
    vendor/mapbox-base/extras/rapidjson/include \
    vendor/mapbox-base/deps/cheap-ruler-cpp/include \
    vendor/mapbox-base/deps/geojson-vt-cpp/include \
    vendor/mapbox-base/deps/geojson.hpp/include \
    vendor/mapbox-base/deps/geometry.hpp/include \
    vendor/mapbox-base/deps/jni.hpp/include \
    vendor/mapbox-base/deps/optional \
    vendor/mapbox-base/deps/pixelmatch-cpp/include \
    vendor/mapbox-base/deps/shelf-pack-cpp/include \
    vendor/mapbox-base/deps/supercluster.hpp/include \
    vendor/mapbox-base/deps/variant/include \
"

do_install() {
    install -d ${D}${MLN_SYSROOT}/lib
    for a in ${MLN_ARCHIVES}; do
        install -m 0644 ${B}/$a ${D}${MLN_SYSROOT}/lib/
    done

    for d in ${MLN_HEADER_DIRS}; do
        install -d ${D}${MLN_SYSROOT}/include/mln/$d
        cp -a ${S}/$d/. ${D}${MLN_SYSROOT}/include/mln/$d/
    done

    chown -R root:root ${D}${MLN_STAGE}
}

FILES:${PN} = "${MLN_STAGE}"
SYSROOT_DIRS += "${MLN_STAGE}"
RDEPENDS:${PN} = ""
