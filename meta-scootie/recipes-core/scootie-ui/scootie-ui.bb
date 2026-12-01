SUMMARY = "scootie-ui — Rust/Slint dashboard UI service"
DESCRIPTION = "Rust/Slint dashboard UI running directly on DRM/KMS as DRM \
master: publishes dashboard.ready, renders the instrument cluster on the first \
frame, blacks out the display on shutdown, and communicates over the Scootie \
bus."

HOMEPAGE = ""
LICENSE = "CC-BY-NC-SA-4.0"
LIC_FILES_CHKSUM = "file://${SCOOTIE_LAYERDIR}/files/common-licenses/CC-BY-NC-SA-4.0;md5=8d649ac9d684ced179cbad40ff105852"

# The shared-library closure the applet and this package both record (one list,
# two RDEPENDS owners — QA is per package).
require ./scootie-ui-runtime.inc

# The UI applet is compiled into the multicall binary by scootie-applets: one
# `--bin scootie --no-default-features --features <selected applet-* features>`
# build for the whole selected set (e.g. `applet-ui` for this applet), never
# `--workspace`. The build-only inputs it used to
# carry (DEPENDS on the Slint/MapLibre/DRM stack, `SCOOTIE_MAP_MLN_SYSROOT`, the
# non-PIE RUSTFLAGS, and feature selection) live there now. This recipe
# keeps what is still this package's: the supervision contract, the fbcon
# unbind, the prefetch helpers, the font fontconfig needs and the *runtime*
# libraries the UI applet still NEEDs — the code moved into the multicall ELF,
# its NEEDED set did not change.
#
# The font is a monorepo file installed read-only. There is no `S` here (no
# compilation, no unpack of the workspace), so the path is resolved explicitly;
# this reads one file from the tree and never builds from it.
SCOOTIE_WS = "${@os.path.normpath(d.getVar('THISDIR') + '/../../../scootie')}"

SRC_URI += " \
    file://s6-rc \
    file://scootie-ui-fbcon-unbind \
    file://scootie-ui-prefetch \
    file://scootie-ui-prefetch-start \
"

# scootie-supervisor provides the limiter/run wrapper (scootie-run-limits); the
# broker it depends on is scootie-bus. The Slint linuxkms backend's runtime stack
# is the BSP's DRM/EGL one: libdrm, libudev (from eudev) and libseat (the
# `seatd` package, built with the builtin backend — this image has no seat
# manager) are what the UI applet links, libxkbcommon is what the input path
# links, and `libegl-mesa`/`libgles2-mesa` are the etnaviv GLES2 stack.
#
# The map's shared surface: maplibre-native's static archives are merged into
# the binary, and these are the libraries they resolve at runtime.
# GLESv2/EGL are the etnaviv stack, not GLX; `libcrypto`/
# `libssl` are `cpr`'s (it is static here, so OpenSSL is a direct NEEDED of the
# binary, not a transitive one); `libicuuc`/`libicui18n` are MapLibre's.
# `do_rootfs` resolves every name below, so a wrong one fails the image build
# loudly.
#
# `slint-cpp` is the packaging decision for `libslint_cpp.so` (item 2 of the
# brief): meta-slint's library is **soname-less** and is the one shared object
# the merged shim links, so the binary records `NEEDED libslint_cpp.so`. It is
# shipped as-is rather than re-versioned or reached through an RPATH, because
# the `slint-cpp` package already installs it directly in `${libdir}`, which the
# loader searches by default: an RPATH to a standard directory would add nothing
# and is exactly what `insane.bbclass` fails as `useless-rpaths` (this
# programme hit that on the skarnet stack). Giving it a soname would mean
# patching meta-slint's build, a layer this recipe does not own, for no runtime
# benefit — nothing else links it and it is version-locked to `slint-cpp`'s
# 1.18.1 by the sysroot it was built in.
RDEPENDS:${PN} = " \
    busybox \
    scootie-bus \
    scootie-supervisor \
    execline \
    ${SCOOTIE_UI_RUNTIME_RDEPS} \
"
# The multicall binary and this applet's /usr/bin/scootie-ui symlink. The
# libraries above are the UI applet's NEEDED set and stay this package's.
RDEPENDS:${PN}:append = " scootie-applets"

do_install:append() {
    # The s6 service directory: the reviewable contract of how the UI is
    # supervised. The compiled database the init reads is compiled at
    # image build time (scootie-s6-rc.inc) from every installed unit's
    # ${sysconfdir}/s6-rc/source fragment.
    install -d ${D}${sysconfdir}/s6-rc/source
    cp -a ${UNPACKDIR}/s6-rc/. ${D}${sysconfdir}/s6-rc/source/

    # The fbcon unbind called immediately before exec'ing the UI.
    # A separate POSIX-sh file rather than an inline `sh -c "..."` inside the
    # execline script: no nested quoting to get wrong, and `sh -n` can check it.
    install -d ${D}${bindir}
    install -m 0755 ${UNPACKDIR}/scootie-ui-fbcon-unbind ${D}${bindir}/scootie-ui-fbcon-unbind

    # The page-cache warm for the UI's loader objects. `up` is a single execline
    # command line (`/bin/sh /usr/bin/scootie-ui-prefetch-start`): the shell
    # script cannot live in `up` itself, because s6-rc-compile lexes `up` as
    # execline and stores an argv — a sh script there is tokenised, not run.
    # `-start` detaches the warm and exits at once; the warm derives its two
    # paths from the loader and stops if the UI has already started.
    install -m 0755 ${UNPACKDIR}/scootie-ui-prefetch ${D}${bindir}/scootie-ui-prefetch
    install -m 0755 ${UNPACKDIR}/scootie-ui-prefetch-start ${D}${bindir}/scootie-ui-prefetch-start

    # One real font for fontconfig, or the UI cannot start at all.
    #
    # Slint's font backend (fontique 0.11.1) enumerates the SYSTEM font set
    # through fontconfig on startup, in `SystemFonts::new()` — before the first
    # frame, before any window. For each of its generic families (serif,
    # sans-serif, monospace, cursive, fantasy, system-ui, emoji, math) it calls
    # `config.font_sort(&pattern, true)` and unwraps the result; with an EMPTY
    # font set fontconfig answers `FcResultNoMatch`, and the unwrap aborts the
    # process:
    #
    #   panicked at fontique-0.11.1/src/backend/fontconfig.rs:685:61:
    #   called `Result::unwrap()` on an `Err` value: NoMatch   → SIGABRT
    #
    # The image shipped no fonts at all (`/usr/share/fonts` did not exist), so
    # the dashboard died on the panel-less image and the panel stayed black.
    #
    # The font chosen is the UI's own bundled Apache-2.0 face
    # (crates/scootie-ui/assets/fonts/README.md), already compiled into the multicall binary — this only puts a copy where
    # fontconfig can see it. `Roboto-Regular.ttf` (47 764 B) is the
    # smallest face that is a normal upright body face; ONE file is enough,
    # because fontconfig returns every font in its set, sorted, for any generic
    # family — so one face makes all eight families resolve.
    #
    # `/usr/share/fonts` is the directory the shipped `/etc/fonts/fonts.conf`
    # names (`<dir>/usr/share/fonts</dir>`), so no fontconfig configuration is
    # touched by this. The UI's *rendering* fonts stay where they were, embedded
    # in the binary; this copy exists only so fontconfig has an answer.
    install -d ${D}${datadir}/fonts/ttf
    install -m 0644 ${SCOOTIE_WS}/crates/scootie-ui/assets/fonts/Roboto-Regular.ttf \
        ${D}${datadir}/fonts/ttf/Roboto-Regular.ttf

    # The unpack tree carries the build host uid/gid, and `cp -a` preserves it.
    # The target password database has no entry for it, so do_package dies in its
    # ownership walk with `getpwuid(): uid not found`. Everything installed here
    # belongs to root.
    chown -R root:root ${D}
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-ui/run 2>/dev/null || true
    # `finish` is exec'd directly by s6-supervise, so its executable bit is
    # load-bearing and is set here rather than trusted to the checkout's umask —
    # `cp -a` above preserves whatever mode the git tree happened to carry.
    # (Its `timeout-finish` bound ships as a plain data file; no mode needed.)
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-ui/finish 2>/dev/null || true
    # The oneshot's `up` is lexed at compile time and executed by s6-rc's
    # oneshot runner directly; keep the bit as for `finish`.
    chmod 0755 ${D}${sysconfdir}/s6-rc/source/scootie-ui-prefetch/up 2>/dev/null || true
}

FILES:${PN} = " \
    ${bindir}/scootie-ui-fbcon-unbind \
    ${bindir}/scootie-ui-prefetch \
    ${bindir}/scootie-ui-prefetch-start \
    ${sysconfdir}/s6-rc/source/scootie-ui \
    ${sysconfdir}/s6-rc/source/scootie-ui-prefetch \
    ${datadir}/fonts/ttf/Roboto-Regular.ttf \
"
