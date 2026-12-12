# scootie-rust-freshness.bbclass — prevent cargo from reusing stale artifacts
# when externalsrc files arrive with preserved older mtimes (e.g. rsync -a).
# Fingerprints workspace content and refreshes mtimes only when content changes
# or CARGO_TARGET_DIR is missing.

def scootie_rust_workspace_fp(d):
    """Content fingerprint of the externalsrc Cargo workspace, or '' if this
    recipe does not build one."""
    import hashlib
    import os
    root = d.getVar('EXTERNALSRC')
    if not root or not os.path.isfile(os.path.join(root, 'Cargo.toml')):
        return ''
    h = hashlib.sha256()
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(n for n in dirnames if n not in ('target', '.git'))
        for name in sorted(filenames):
            p = os.path.join(dirpath, name)
            h.update(os.path.relpath(p, root).encode('utf-8'))
            h.update(b'\0')
            try:
                with open(p, 'rb') as fh:
                    for chunk in iter(lambda: fh.read(1 << 20), b''):
                        h.update(chunk)
            except OSError:
                h.update(b'<unreadable>')
    return h.hexdigest()[:16]

SCOOTIE_RUST_WORKSPACE_FP = "${@scootie_rust_workspace_fp(d)}"

do_compile:prepend() {
    # Inert for everything that is not the externalsrc Cargo workspace.
    if [ -z "${EXTERNALSRC}" ] || [ ! -f "${EXTERNALSRC}/Cargo.toml" ]; then
        return 0
    fi

    # Also verify CARGO_TARGET_DIR exists in case `${B}/target` was cleaned while
    # the fingerprint file survived.
    fp_file="${B}/.scootie-rust-workspace-fingerprint"
    if [ -d "${CARGO_TARGET_DIR:-${B}/target}" ] \
       && [ -f "${fp_file}" ] && [ "$(cat "${fp_file}")" = "${SCOOTIE_RUST_WORKSPACE_FP}" ]; then
        return 0
    fi

    bbnote "scootie-rust-freshness: workspace content changed since the last compile of this tree; refreshing source mtimes so cargo cannot reuse a stale artefact"
    mkdir -p "${B}"
    find "${EXTERNALSRC}" \( -name target -o -name .git \) -prune -o -type f -print0 \
        | xargs -0 -r touch
    printf '%s\n' "${SCOOTIE_RUST_WORKSPACE_FP}" > "${fp_file}.tmp" \
        && mv "${fp_file}.tmp" "${fp_file}"
}
