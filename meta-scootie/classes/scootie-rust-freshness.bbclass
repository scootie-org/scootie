# scootie-rust-freshness.bbclass — a stale Rust binary must not be produced.
#
# Inherit this in every recipe that builds the in-tree Cargo workspace
# (`inherit ... cargo` + `EXTERNALSRC = ".../scootie"`). It is a no-op for any
# other recipe, so inheriting it by mistake is harmless; *not* inheriting it is
# the mistake — see the hazard below.
#
# THE HAZARD, measured (2026-10-16, measured):
#   * the workspace is copied to the build host with `rsync -a`, which
#     *preserves mtimes*, and `${B}/target` (cargo's cache) persists across
#     builds;
#   * cargo decides freshness by *mtime*: a source file whose mtime is older
#     than the cached artefact is "Fresh" and is not recompiled, even when its
#     content changed.
#   So a file edited just before the sync can arrive *older* than the artefact
#   built from the previous version, and the image ships the previous version.
#   Reproduced with a control: adding a marker to
#   scootie-pn7150/src/lib.rs and backdating its mtime made cargo print
#   `Fresh scootie-pn7150` and left the marker out of the artefact; touching the
#   same file made cargo print
#   `Dirty ... has changed (… after last build)` and the marker was in.
#   "The build was green" is therefore not evidence that a change is in the
#   artefact.
#
# THE FIX, and why this shape: the unit of correctness is the *workspace
# content*, so gate on it. Fingerprint the workspace (path + bytes, no mtimes);
# when the fingerprint differs from the one this build tree last compiled,
# refresh every workspace source's mtime so cargo cannot call a changed crate
# "Fresh". An unchanged tree touches nothing, so the cargo cache still works.
#
# Rejected alternatives, for the record:
#   * `nostamp` on the compile — measured to be a no-op here: `do_compile`
#     already re-runs on every build (OE's externalsrc `file-checksums` are
#     content-derived), and `nostamp` does not make *cargo* compile anything.
#     It would only force the whole workspace to recompile every time.
#   * a marker string check in the image's do_rootfs guard — fragile, and
#     demonstrated so: the marker set that raised this check (`keep
#     configuration`, `truncated UID`, `UID length`) lives in doc comments and
#     `#[cfg(test)]` code, so it can never appear in a release binary, stale or
#     fresh. A guard built on arbitrary markers inherits that failure mode.
#   * touching sources in the sync step — a process rule, not enforced.
#
# Scope: the workspace tree only. Cargo's vendored dependency sources and
# rustc's own outputs are not affected, so a refresh costs one workspace
# recompile (the external crates stay Fresh), not a full rebuild.
#
# Residual ceiling, named (measured 2026-10-16): the gate
# below runs only when bitbake decides to run do_compile at all, so a `${B}`
# that has lost its `target` *while do_compile's stamp is current* is not
# repaired by a plain rebuild — bitbake skips the task and the next failure is
# do_install's "Did not find anything to install". The repair then is to change
# something the task hash covers (this class counts, which is how the first
# occurrence was cleared) or `bitbake -c compile -f <recipe>`. `nostamp` was
# rejected for that hole: no stamp is written, so every dependant of every Rust
# recipe would rerun on every build.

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
        # `target` is a stray host build dir if it exists; `.git` is not part
        # of what cargo compiles. Sorted so the walk is order-independent.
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
                # A dangling symlink or an unreadable file: the path still
                # counts, the content cannot.
                h.update(b'<unreadable>')
    return h.hexdigest()[:16]

SCOOTIE_RUST_WORKSPACE_FP = "${@scootie_rust_workspace_fp(d)}"

do_compile:prepend() {
    # Inert for everything that is not the externalsrc Cargo workspace.
    if [ -z "${EXTERNALSRC}" ] || [ ! -f "${EXTERNALSRC}/Cargo.toml" ]; then
        return 0
    fi

    # The fingerprint alone is NOT enough: it says "this workspace content was
    # compiled into this tree", not "the output is still here". Measured
    # (measured 2026-10-16): in the DBC build tree the fingerprint
    # file for scootie-ui survived while `${B}/target` was gone, so this gate
    # returned early, `cargo` never ran, and do_install died with
    # "Did not find anything to install" — deterministically, on two builds.
    # Requiring the output directory to exist costs one `test` on the healthy
    # path and cannot produce a stale artefact (the worst case is a recompile).
    fp_file="${B}/.scootie-rust-workspace-fingerprint"
    if [ -d "${CARGO_TARGET_DIR:-${B}/target}" ] \
       && [ -f "${fp_file}" ] && [ "$(cat "${fp_file}")" = "${SCOOTIE_RUST_WORKSPACE_FP}" ]; then
        return 0
    fi

    bbnote "scootie-rust-freshness: workspace content changed since the last compile of this tree; refreshing source mtimes so cargo cannot reuse a stale artefact"
    mkdir -p "${B}"
    # -print0: the tree may hold names with spaces. Prune the same two dirs the
    # fingerprint skips, so the two always agree on what "the workspace" is.
    find "${EXTERNALSRC}" \( -name target -o -name .git \) -prune -o -type f -print0 \
        | xargs -0 -r touch
    # Only record the fingerprint once the refresh has succeeded: a failed
    # `touch` must leave the gate open, not latch it shut.
    printf '%s\n' "${SCOOTIE_RUST_WORKSPACE_FP}" > "${fp_file}.tmp" \
        && mv "${fp_file}.tmp" "${fp_file}"
}
