SUMMARY = "maplibre-native-slint — MapLibre Native Slint backend"
DESCRIPTION = "The C++ backend `scootie-map` links through FFI: MapLibre Native \
inside a Slint surface. Built with the OpenGL renderer over EGL/GLES (never \
GLX — the DBC has no X11), and with `vendor/maplibre-native` pinned to an \
ES3-free revision so the map runs on the DBC's GLES2-only GC880."
HOMEPAGE = "https://github.com/maplibre/maplibre-native-slint"
LICENSE = "BSD-2-Clause & MIT"
LIC_FILES_CHKSUM = " \
    file://LICENSE;md5=90eefa99bd0a225d5bdaa6b630147422 \
    file://vendor/cpr/LICENSE;md5=08beaae5deae1c43c065592da8f38095 \
    file://vendor/maplibre-native/LICENSE.md;md5=9557c4180a72a6137edd96affcb140e4 \
"

# The C++ backend needs Slint's C++ API (`Slint::Slint`) and the host
# `slint-compiler` for `slint_target_sources`. meta-slint (slint-ui/meta-slint)
# provides both; the `slint` class sets DEPENDS/RDEPENDS and -DSLINT_COMPILER.
inherit cmake pkgconfig slint

# MapLibre Native's Linux platform requires these libraries (freetype and
# harfbuzz come from the sysroot for shaping; EGL + GLES2, not GLX).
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

# ---------------------------------------------------------------------------
# Submodule override for GLES2 support.
#
# `maplibre-native-slint` defaults to a newer `vendor/maplibre-native` that
# emits `#version 300 es`. The ES3-free revision lives on upstream's `opengl-2`
# backport line (GLSL ES 1.00), so `vendor/maplibre-native` is fetched
# separately at that revision.
#
# bitbake's `gitsm://` cannot repin a submodule (the gitlink wins over a recipe
# override), so the parent is a plain `git://` fetch and the trees are placed
# explicitly.
# ---------------------------------------------------------------------------
MLN_SLINT_REV = "aac49b8fe3c1798e2b276f7c38a43e57e54f604f"
# Head of upstream `opengl-2` (GLSL ES 1.00).
MLN_NATIVE_REV = "b50faeb9a24e65ed93699a610fbf6f3e45f69512"
# cpr revision matching mln-slint's gitlink.
MLN_CPR_REV = "2fa29cb5bd13ef696108beb6e40828fdaeb31f0a"
# The Slint source matching the slint-cpp meta-slint builds (1.18.1), for the
# `api/cpp/include` layout `scootie-map`'s build.rs expects.
MLN_SLINT_SRC_REV = "372cf0ee5577c3dfec309a45e7b778ba4e81b734"

SRC_URI = " \
    git://github.com/maplibre/maplibre-native-slint.git;protocol=https;name=mln-slint;nobranch=1;subdir=mln-slint \
    gitsm://github.com/maplibre/maplibre-native.git;protocol=https;name=maplibre-native;nobranch=1;subdir=mln-slint/vendor/maplibre-native \
    git://github.com/libcpr/cpr.git;protocol=https;name=cpr;nobranch=1;subdir=mln-slint/vendor/cpr \
    git://github.com/slint-ui/slint.git;protocol=https;name=slint-src;nobranch=1;subdir=slint-src \
    file://0001-linux-gate-the-GLFW-example-behind-MLN_WITH_GLFW.patch \
    file://0002-headless-adapt-to-the-pre-ES3-maplibre-api.patch \
    file://0003-cpp-gate-the-examples-behind-MLN_SLINT_BUILD_EXAMPLES.patch \
    file://0004-linux-define-MBGL_USE_GLES2-under-EGL.patch \
    file://0005-headless-offline-start-and-quiet-frames.patch \
    file://0006-headless-wait-for-the-application-style.patch \
    file://0007-maplibre-support-80-degree-pitch.patch \
"
SRCREV_mln-slint = "${MLN_SLINT_REV}"
SRCREV_maplibre-native = "${MLN_NATIVE_REV}"
SRCREV_cpr = "${MLN_CPR_REV}"
SRCREV_slint-src = "${MLN_SLINT_SRC_REV}"
# The parent is what a `maplibre-native-slint` change should invalidate.
SRCREV_FORMAT = "mln-slint"
S = "${UNPACKDIR}/mln-slint"

# OpenGL backend, over EGL, no X11/Wayland (the DBC has neither), exactly one
# backend selected, examples/tests off, and -Werror off: a cross compiler emits
# warnings the host compiler does not, and MLN_WITH_WERROR defaults ON.
#
# GLES, and `OPENGL_opengl_LIBRARY` named explicitly, because of what the board
# is: the pinned `vendor/maplibre-native/platform/linux/linux.cmake` reaches
# `find_package(OpenGL REQUIRED EGL)` under MLN_WITH_EGL, but CMake 4.x's
# FindOpenGL still demands the GLVND `libOpenGL` (or `libGL`) before it will
# create `OpenGL::EGL` — and a GLES2-only i.MX6 with no X11 has neither. On this
# device the GL library is `libGLESv2`, so pass it explicitly. Without this,
# configure dies with `Could NOT find OpenGL (missing: OPENGL_opengl_LIBRARY)`.
#
# `OPENGL_USE_GLES2` is CMake's view of the same fact; the *backend's* view is
# `MBGL_USE_GLES2`, which upstream's Linux platform never sets and patch 0004
# adds. Without it `platform/linux/src/gl_functions.cpp` instantiates the
# desktop-GL wrapper pointers (`glDrawPixels`, `glRasterPos4d`, …) and the
# `scootie-ui` link has no library to resolve them against.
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
    -DMLN_SLINT_USE_SYSTEM=ON \
    -DMLN_SLINT_BUILD_EXAMPLES=OFF \
    -DOPENGL_USE_GLES2=ON \
    -DOPENGL_opengl_LIBRARY=${STAGING_LIBDIR}/libGLESv2.so \
    -DBUILD_TESTING=OFF \
    -DCMAKE_BUILD_TYPE=Release \
"
# mln-slint's `vendor/cpr` and the maplibre-native submodules are all vendored;
# nothing may hit the network at configure time.
do_configure[network] = "0"
do_compile[network] = "0"

# The static archives carry no PIC/versioning, the source tree carries .git, and
# the checkout ships host-only bits (a prebuilt `ninja-linux`, CMake's compiler
# probe `a.out`s, distro build scripts). None of this is a device file, it is the
# *build* interface `scootie-map` consumes — so the target QA checks that assume a
# shipped binary are simply not applicable here.
INSANE_SKIP:${PN} += "already-stripped staticdev dev-so libdir buildpaths arch ldflags file-rdeps"
INSANE_SKIP:${PN}-dev += "buildpaths"

# ---------------------------------------------------------------------------
# do_install — this is an INTERFACE, not a device package.
#
# `scootie/crates/scootie-map/build.rs` consumes a **sysroot-shaped** contract on a
# cross build: one exported root (`SCOOTIE_MAP_MLN_SYSROOT`, which `scootie-ui.bb`
# points at this) holding
#
#   lib/            the static archives the cross CMake build produces, plus
#                   `libslint_cpp.so` (Slint's C++ surface, the only shared
#                   object the shim links)
#   include/mln           the checkout's headers the backend compiles against
#   include/mln-build     the generated headers from the CMake build tree
#   include/slint         the system `slint-cpp` headers
#
# The paths come from the backend's own `compile_commands.json` — they are what
# `cpp/src/slint_maplibre_headless.cpp` (and so the shim) really includes.
#
# Note what is NOT here: `libmlt-cpp.a` and `libmbgl-{harfbuzz,freetype}.a`
# exist only in the *host spike's* tree. This pin vendors neither (freetype and
# harfbuzz are the sysroot's own libraries — hence `DEPENDS`) and has no
# maplibre-tile-spec submodule, so the cross build produces neither.
#
# Note: the build sysroot stages source headers and static archives including
# `libmbgl-core.a` (~550 MB, build-time dependency only, never on the device).
# ---------------------------------------------------------------------------
MLN_STAGE = "${datadir}/maplibre-native-slint"
MLN_SYSROOT = "${MLN_STAGE}/sysroot"

MLN_ARCHIVES = " \
    cpp/libmbgl-slint.a \
    vendor/maplibre-native/libmbgl-core.a \
    vendor/maplibre-native/libmbgl-vendor-parsedate.a \
    vendor/maplibre-native/libmbgl-vendor-csscolorparser.a \
    vendor/maplibre-native/libmbgl-vendor-nunicode.a \
    vendor/maplibre-native/libmbgl-vendor-sqlite.a \
    vendor/cpr/cpr/libcpr.a \
"
# The checkout's headers (mirrored under include/mln).
MLN_HEADER_DIRS = " \
    cpp/src \
    vendor/maplibre-native/include \
    vendor/maplibre-native/platform/default/include \
    vendor/cpr/include \
    vendor/maplibre-native/vendor/mapbox-base/include \
    vendor/maplibre-native/vendor/mapbox-base/extras/expected-lite/include \
    vendor/maplibre-native/vendor/mapbox-base/extras/rapidjson/include \
    vendor/maplibre-native/vendor/mapbox-base/deps/cheap-ruler-cpp/include \
    vendor/maplibre-native/vendor/mapbox-base/deps/geojson-vt-cpp/include \
    vendor/maplibre-native/vendor/mapbox-base/deps/geojson.hpp/include \
    vendor/maplibre-native/vendor/mapbox-base/deps/geometry.hpp/include \
    vendor/maplibre-native/vendor/mapbox-base/deps/jni.hpp/include \
    vendor/maplibre-native/vendor/mapbox-base/deps/optional \
    vendor/maplibre-native/vendor/mapbox-base/deps/pixelmatch-cpp/include \
    vendor/maplibre-native/vendor/mapbox-base/deps/shelf-pack-cpp/include \
    vendor/maplibre-native/vendor/mapbox-base/deps/supercluster.hpp/include \
    vendor/maplibre-native/vendor/mapbox-base/deps/variant/include \
"
# The generated headers (mirrored under include/mln-build). Only cpr's: the
# `vendor/maplibre-native/include` CMake also names on its include line is a
# path in the *build* tree that CMake never creates (the real headers are the
# checkout's), so there is nothing to install for it.
MLN_BUILD_HEADER_DIRS = " \
    vendor/cpr/cpr_generated_includes \
"

do_install() {
    install -d ${D}${MLN_SYSROOT}/lib
    for a in ${MLN_ARCHIVES}; do
        install -m 0644 ${B}/$a ${D}${MLN_SYSROOT}/lib/
    done
    # The Slint C++ surface. meta-slint installs it in the sysroot without a
    # soname; `slint-cpp` is the target package that ships it (scootie-ui's
    # RDEPENDS), and this copy is what the shim links against at build time.
    install -m 0755 ${STAGING_LIBDIR}/libslint_cpp.so ${D}${MLN_SYSROOT}/lib/

    for d in ${MLN_HEADER_DIRS}; do
        install -d ${D}${MLN_SYSROOT}/include/mln/$d
        cp -a ${S}/$d/. ${D}${MLN_SYSROOT}/include/mln/$d/
    done
    for d in ${MLN_BUILD_HEADER_DIRS}; do
        install -d ${D}${MLN_SYSROOT}/include/mln-build/$d
        cp -a ${B}/$d/. ${D}${MLN_SYSROOT}/include/mln-build/$d/
    done
    # Same headers the backend configured against (MLN_SLINT_USE_SYSTEM=ON).
    install -d ${D}${MLN_SYSROOT}/include/slint
    cp -a ${STAGING_INCDIR}/slint/. ${D}${MLN_SYSROOT}/include/slint/

    # The fetcher's checkouts carry the build host's uid/gid, which do_package's
    # sstate hashing then fails on ("owned by uid N, which doesn't match any
    # user/group on target"). ${D} is expected root-owned anyway.
    chown -R root:root ${D}${MLN_STAGE}
}

FILES:${PN} = "${MLN_STAGE}"
SYSROOT_DIRS += "${MLN_STAGE}"

# Nothing on the device links this at runtime: the archives are merged into the
# `scootie-ui` binary at its build time, and the shared libs (curl, jpeg, …) come
# in through scootie-ui's own RDEPENDS.
RDEPENDS:${PN} = ""
