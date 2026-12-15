# Shared build logic for scootie-applets and scootie-applets-bootstrap.
# Each requiring recipe sets SCOOTIE_APPLETS; conditional UI/modem deps key on it.

SCOOTIE_WS := "${@os.path.normpath(d.getVar('THISDIR') + '/../../../scootie')}"

inherit externalsrc cargo scootie-rust-freshness
require ../scootie-ui/scootie-ui-runtime.inc
inherit pkgconfig

SRCTREECOVEREDTASKS = "do_patch"
EXTERNALSRC = "${SCOOTIE_WS}"
EXTERNALSRC_BUILD = "${WORKDIR}/build"
S = "${EXTERNALSRC}"
B = "${WORKDIR}/build"

export CARGO_TARGET_DIR = "${B}/target"

require ../scootie-crates.inc

# Parse <workspace>/applets.toml without tomllib (host Python may be 3.10).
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

# Append to cargo.bbclass's --frozen flags; --no-default-features keeps Slint's
# software renderer disabled so `applet-ui` builds only linuxkms-femtovg + map.
CARGO_BUILD_FLAGS:append = " -p scootie --bin scootie --no-default-features --features ${@scootie_applet_features(d)}"

DEPENDS:append = "${@' dbus' if 'modem' in scootie_selected_applets(d) else ''}"

# UI build inputs (compat-1-18 drops libseat/libinput/libxkbcommon/libudev).
DEPENDS:append = "${@' scootie-map-lib fontconfig libdrm virtual/egl virtual/libgles2' if scootie_has_ui(d) else ''}"
SCOOTIE_MAP_LIB_DIR = "${@d.getVar('STAGING_LIBDIR') if scootie_has_ui(d) else ''}"
export SCOOTIE_MAP_LIB_DIR

# Delta-friendly ELF layout: stable crate sections first, applet and generated
# Slint component sections in separate trailing output sections. -z separate-code
# keeps the trailing sections in their own segments; see
# files/scootie-delta-layout.py and files/scootie-delta-layout.ld.
SCOOTIE_DELTA_LAYOUT_ORDER = "${B}/scootie-delta-layout.order"
RUSTFLAGS:append = " -C link-arg=-Wl,-z,separate-code -C link-arg=-Wl,-T,${THISDIR}/files/scootie-delta-layout.ld -C link-arg=-Wl,--section-ordering-file=${SCOOTIE_DELTA_LAYOUT_ORDER}"
# Non-PIE link for DBC (`ui` selected) eliminates R_ARM_RELATIVE startup relocations.
RUSTFLAGS:append = "${@' -C relocation-model=static -C link-arg=-no-pie' if scootie_has_ui(d) else ''}"

do_configure:append() {
    install -d "${B}"
    python3 "${THISDIR}/files/scootie-delta-layout.py" \
        --manifest "${SCOOTIE_WS}/applets.toml" \
        --tail-crate scootie_ui_components \
        --out "${SCOOTIE_DELTA_LAYOUT_ORDER}"
}

RDEPENDS:${PN}:append = "${@' ' + d.getVar('SCOOTIE_UI_RUNTIME_RDEPS') if scootie_has_ui(d) else ''}"
RDEPENDS:${PN}:append = "${@' dbus-lib' if 'modem' in scootie_selected_applets(d) else ''}"

do_install:append() {
    install -d ${D}${bindir}
    for applet in ${SCOOTIE_APPLETS}; do
        ln -sf scootie ${D}${bindir}/scootie-$applet
    done
    chown -R root:root ${D}
}

# List exact applet symlinks rather than `${bindir}/scootie-*` so helper scripts are not claimed.
FILES:${PN} = "${@' '.join([d.getVar('bindir') + '/scootie'] + [d.getVar('bindir') + '/scootie-' + a for a in scootie_selected_applets(d)])}"
