# scootie-applets.inc — the body shared by scootie-applets.bb (the board-preset
# package) and scootie-applets-bootstrap.bb (the installer's four base applets).
#
# The recipe owns the *selection* (SCOOTIE_APPLETS) and this file owns the
# build. No preset assignment lives here on purpose: a `?=` on an override would
# otherwise beat a recipe-set base value, and the bootstrap recipe sets the base
# value literally so it can never pick up a board preset.
#
# Applying SCOOTIE_APPLETS from the recipe's base value keeps the bootstrap
# build free of UI build inputs: every conditional below — the UI DEPENDS,
# SCOOTIE_MAP_MLN_SYSROOT and the non-PIE RUSTFLAGS — asks scootie_has_ui(d),
# which reads the *resolved* selection, not a preset name.

# The Rust workspace lives beside the layer; the layer packages it.
# does not own the code. Named ceiling — this defeats sstate and assumes the
# monorepo layout, and goes away when the workspace is published. The manifest
# and every build input come from this one tree.
#
# `:=` so THISDIR is the directory of *this* file (recipes-core/scootie-applets)
# however the requiring recipe is laid out, rather than whatever file was parsed
# last when the value is expanded.
SCOOTIE_WS := "${@os.path.normpath(d.getVar('THISDIR') + '/../../../scootie')}"

inherit externalsrc cargo scootie-rust-freshness

# The UI applet's shared-library closure, shared with scootie-ui.bb so the two
# packages' RDEPENDS cannot drift; used only when the selection includes `ui`.
require ../scootie-ui/scootie-ui-runtime.inc

# `pkgconfig` is inherited unconditionally: `inherit` cannot be conditional in
# bitbake. It only puts pkgconf-native on the build host and exports the
# sysroot's PKG_CONFIG_* to the build; the *dependencies* that need it — the UI
# stack below and libdbus for the modem applet — are conditional, so each board
# pulls only the branch its applet set selects (`dbc` has no modem, `mdb` has no
# ui) and a selection with neither (the bootstrap four) gets the same parse and
# no extra target dependency.
inherit pkgconfig

SRCTREECOVEREDTASKS = "do_patch"
EXTERNALSRC = "${SCOOTIE_WS}"
EXTERNALSRC_BUILD = "${WORKDIR}/build"
S = "${EXTERNALSRC}"
B = "${WORKDIR}/build"

# Keep cargo's output out of the source tree.
export CARGO_TARGET_DIR = "${B}/target"

require ../scootie-crates.inc


# Read `<workspace>/applets.toml` with a line reader, not `tomllib`: the build
# host's python may be 3.10, where `tomllib` does not exist. The manifest's shape
# is fixed and tiny — `[applets.<name>]` sections whose `feature` is one quoted
# string — so a section tracker is the whole parser (the Rust side stays the
# same way, from the same file).
def scootie_applet_manifest(d):
    import os
    path = os.path.join(d.getVar('SCOOTIE_WS'), 'applets.toml')
    try:
        with open(path, 'r', encoding='utf-8') as fh:
            lines = fh.read().splitlines()
    except OSError as exc:
        bb.fatal("scootie-applets: cannot read the applet manifest %s: %s" % (path, exc))

    features = {}
    section = None
    for raw in lines:
        line = raw.split('#', 1)[0].strip()
        if line.startswith('[') and line.endswith(']'):
            section = line[1:-1].strip()
            continue
        if section and section.startswith('applets.') and '=' in line:
            key, _, value = line.partition('=')
            if key.strip() == 'feature':
                features[section[len('applets.'):]] = value.strip().strip('"')
    return features


def scootie_selected_applets(d):
    return (d.getVar('SCOOTIE_APPLETS') or '').split()


def scootie_has_ui(d):
    return 'ui' in scootie_selected_applets(d)


def scootie_applet_features(d):
    """The Cargo feature list for the selected applets, in manifest feature
    spelling and in SCOOTIE_APPLETS order."""
    features = scootie_applet_manifest(d)
    selected = scootie_selected_applets(d)
    if not selected:
        bb.fatal("scootie-applets: SCOOTIE_APPLETS is empty; no board preset "
                 "matched this MACHINE")
    unknown = [name for name in selected if name not in features]
    if unknown:
        bb.fatal("scootie-applets: SCOOTIE_APPLETS names applets absent from "
                 "applets.toml: %s" % ' '.join(unknown))
    return ','.join(features[name] for name in selected)


python do_validate_applets() {
    # Manifest feature names follow the applet name by contract; a mismatch means
    # the manifest and this recipe disagree about what `applet-<name>` selects.
    features = scootie_applet_manifest(d)
    if not features:
        bb.fatal("scootie-applets: %s/applets.toml has no [applets.*] entries"
                 % d.getVar('SCOOTIE_WS'))
    bad = sorted(name for name, feature in features.items()
                 if feature != 'applet-' + name)
    if bad:
        bb.fatal("scootie-applets: applets.toml features do not match "
                 "applet-<name>: %s" % ' '.join(bad))
    # Fail here, before cargo starts, for an unknown or unselected applet too.
    bb.note("scootie-applets: building applets: %s"
            % scootie_applet_features(d))
}

addtask validate_applets after do_configure before do_compile

# One binary, one feature set. Appended, not assigned: cargo.bbclass owns
# `--frozen --target ${RUST_HOST_SYS} --manifest-path=...`, and replacing that
# line would drop the offline build the vendored crate mirror depends on. Never
# `--workspace`: that would also build the harness and the host/dev bins.
#
# `--no-default-features` is load-bearing: `scootie`'s default is
# empty and `applet-ui` is what selects `linuxkms` (backend-linuxkms +
# renderer-femtovg, the GC880's GLES2 path) and `map`, with the crate's own
# defaults — Slint's *software* renderer, the host/dev path — switched off. The
# device must not carry the software renderer at all. Drop the
# `--no-default-features` and a board that selects `ui` silently becomes
# software-only again, which is exactly the regression this line prevents.
# [build-host-unverified] The feature/backend combination is the linuxkms
# bring-up spike's outcome (07-dashboard-ui-slint.md §4): confirm it compiles for
# armhf before the first DBC image, and pick femtovg-vs-software for the GC880's
# GLES2 there.
#
# The features are named bare under `-p scootie` (the only package selected):
# the `package/feature` spelling is resolved against whatever packages cargo has
# selected, which a workspace-wide build does not fix.
CARGO_BUILD_FLAGS:append = " -p scootie --bin scootie --no-default-features --features ${@scootie_applet_features(d)}"

# The modem applet's dbus-rs links the native system-bus client library, so its
# build needs libdbus in the sysroot. Only when `modem` is selected: neither the
# DBC preset nor the bootstrap selection carries it.
DEPENDS:append = "${@' dbus' if 'modem' in scootie_selected_applets(d) else ''}"

# UI-only build inputs, applied exactly when `ui` is selected.
#
# Slint's font database (fontdb/fontique) enumerates system fonts through
# fontconfig, and its build script resolves it with `pkg-config` — hence the
# `pkgconfig` inherit above (pkgconf-native plus the sysroot's PKG_CONFIG_*).
# `libdrm` and `udev` are the same kind of build-script dependency for Slint's
# linuxkms backend (`drm-sys` probes libdrm, `libudev-sys` probes libudev);
# both are named the way the layer set resolves them — `udev` is eudev
# (`PREFERRED_PROVIDER_udev`, no systemd in this distro).
#
# `seatd` (libseat), `libxkbcommon` and `libinput` are not the renderer's:
# Slint's `compat-1-2` feature — which the crate enables — turns on the linuxkms
# crate's `libseat` and `libinput` features, and those are what the crate
# resolves to (`libseat-sys` probes it with pkg-config, the `xkbcommon` crate
# links it with `#[link]`, and `input-sys` links `-linput` from pre-generated
# bindings). Dropping `compat-1-2` from `scootie-ui`'s Slint dependency would
# drop all three. The runtime halves are named by both packages' RDEPENDS
# through `scootie-ui-runtime.inc` (QA is per package).
#
# `map` pulls `scootie-map`, the maplibre-native-slint C++ FFI shim,
# so the device dashboard ships WITH a map (offline, from the local
# `map.mbtiles`). `build.rs` consumes the maplibre-native-slint recipe's
# **sysroot-shaped** interface — one root with `lib/` (the cross archives and
# `libslint_cpp.so`) and `include/` — exported below. A cross build resolves
# nothing else, and an incomplete interface is a hard error there (not the host's
# stub), so a map-less binary cannot ship.
DEPENDS:append = "${@' maplibre-native-slint fontconfig libdrm udev seatd libxkbcommon libinput' if scootie_has_ui(d) else ''}"
SCOOTIE_MAP_MLN_SYSROOT = "${@d.getVar('STAGING_DATADIR') + '/maplibre-native-slint/sysroot' if scootie_has_ui(d) else ''}"
export SCOOTIE_MAP_MLN_SYSROOT

# NON-PIE UI (loader measurement, 2026-10-18/19). `FLAGS_1: PIE` on the shipped
# binary is the reason 26 747 of its 27 768 relocations are R_ARM_RELATIVE: a
# position-independent executable must fix up its own absolute addresses at
# load. The UI is an executable loaded at a fixed, kernel-chosen address on one
# board with no ASLR-dependent behaviour; building it non-PIE removes that
# relocation class from the loader's pre-`main` work. `relocation-model=static`
# is the codegen half (rustc emits non-PIC code) and `-no-pie` the link half
# (the OE toolchain's driver defaults to PIE).
#
# It reaches the UI applet and, with a multicall binary, the whole `scootie`
# link: there is one ELF now, so the flag is either on for it or absent. It is
# applied only when `ui` is selected, so every other board and the bootstrap
# selection keep the toolchain's PIE default unchanged. RUSTFLAGS is exported by
# the OE cargo class.
#
# NOT changed: full RELRO (`-z now` stays, rustc's default), and
# libslint_cpp.so stays PIC — a shared object must be. Its own 35 016
# R_ARM_RELATIVE relocations remain and are the named ceiling.
RUSTFLAGS:append = "${@' -C relocation-model=static -C link-arg=-no-pie' if scootie_has_ui(d) else ''}"

# Packaging QA (`file-rdeps`) is per package: the multicall ELF's NEEDED closure
# must be named by *this* package's RDEPENDS too, not only by `scootie-ui`'s.
# The DBC build failed here — the applets package recorded `NEEDED
# libslint_cpp.so` while only `scootie-ui` depended on `slint-cpp`. The two
# conditionals below are the closure of the applets each board selects: the UI
# stack for `ui`, and the D-Bus client library for the modem applet.
RDEPENDS:${PN}:append = "${@' ' + d.getVar('SCOOTIE_UI_RUNTIME_RDEPS') if scootie_has_ui(d) else ''}"
RDEPENDS:${PN}:append = "${@' dbus-lib' if 'modem' in scootie_selected_applets(d) else ''}"

do_install:append() {
    # cargo_do_install has already put /usr/bin/scootie here. Each selected
    # applet gets a *relative* symlink to it: the dispatcher resolves the applet
    # from argv[0], and a relative target keeps the link valid if bindir is
    # ever staged or relocated.
    install -d ${D}${bindir}
    for applet in ${SCOOTIE_APPLETS}; do
        ln -sf scootie ${D}${bindir}/scootie-$applet
    done
    # The binary and the links are root-owned; the target password database has
    # no entry for the build host uid/gid a preserving install could carry.
    chown -R root:root ${D}
}

# The exact selected set, not a `${bindir}/scootie-*` glob: other recipes ship
# helper *scripts* with that prefix (`scootie-run-limits`, `scootie-ui-prefetch`,
# `scootie-gpsd-device`, …), and a glob here would claim them and make the
# image's file-ownership check fail. No other package owns these paths: the
# per-service recipes drop `${bindir}/scootie-<applet>` from their FILES and
# RDEPEND on this package.
FILES:${PN} = "${@' '.join([d.getVar('bindir') + '/scootie'] + [d.getVar('bindir') + '/scootie-' + a for a in scootie_selected_applets(d)])}"
