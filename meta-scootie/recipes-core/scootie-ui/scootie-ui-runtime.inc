# Runtime shared-library closure shared by `scootie-ui` and `scootie-applets`
# (when `ui` is selected) so per-package QA (`file-rdeps`) cannot drift.
# Covers DRM/EGL/GLES2 (etnaviv), fontconfig, and direct mbgl-core deps.
SCOOTIE_UI_RUNTIME_RDEPS = " \
    scootie-map-lib \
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
    fontconfig \
    libdrm \
    libudev \
    libegl-mesa \
    libgles2-mesa \
"
