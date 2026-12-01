# The UI applet's shared-library closure, declared once.
#
# Two packages ship a file with this NEEDED set: `scootie-ui` (the s6 fragments,
# helper scripts and font) and `scootie-applets` (the multicall binary, when `ui`
# is in the selection). `do_package_qa`'s `file-rdeps` check is **per package**,
# so each must name the providers; this file is the single list, so the two
# cannot drift. The DBC build failed on exactly that omission: the applets
# package's ELF recorded `NEEDED libslint_cpp.so` while only `scootie-ui` named
# `slint-cpp`.
#
# The set is the built DBC ELF's NEEDED list, mapped through the layer's pkgdata:
# libslint_cpp.so -> slint-cpp (soname-less library, shipped as-is);
# libEGL.so.1/libGLESv2.so.2 -> libegl-mesa/libgles2-mesa (etnaviv GLES2);
# libseat.so.1 -> seatd (builtin backend, no seat manager on the image);
# libxkbcommon/libinput/libudev/libdrm -> their namesakes;
# libgbm.so.1 -> libgbm (reached through libegl-mesa's own dependency);
# libfontconfig.so.1 -> fontconfig; libjpeg/libpng/libwebp/libuv/zlib ->
# jpeg/libpng/libwebp/libuv/zlib; libcurl -> curl; libicuuc/libicui18n ->
# libicuuc/libicui18n; libcrypto/libssl -> libcrypto/libssl. `libstdc++`,
# `libgcc_s`, `libc` and the loader are the toolchain's implicit set and are not
# listed (the UI package has never needed them named, and its QA has passed).
#
# `do_rootfs` resolves every name below, so a wrong one fails the image build
# loudly rather than shipping a binary that cannot load.
SCOOTIE_UI_RUNTIME_RDEPS = " \
    curl \
    libpng \
    libwebp \
    libuv \
    zlib \
    jpeg \
    libcrypto \
    libssl \
    libicuuc \
    libicui18n \
    slint-cpp \
    fontconfig \
    libdrm \
    libudev \
    seatd \
    libxkbcommon \
    libinput \
    libegl-mesa \
    libgles2-mesa \
"
