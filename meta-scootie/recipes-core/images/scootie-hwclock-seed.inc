# Seed the read-only OS with its declared build epoch (not the assembler's
# wall clock). `/etc/build-timestamp` feeds scootie-pm's clock plausibility
# floor, and the slot must be
# byte-identical across rebuilds of one tag: `date -u +%s` made every
# rootfs — and so every os.squashfs and every slot — different per build, which
# is what broke the delta's chunk reuse. REPRODUCIBLE_TIMESTAMP_ROOTFS is the
# epoch OE already stamps every file in this rootfs with, so the stamp now
# agrees with `stat /` instead of leaking when the builder happened to run.
# The release identity stays in /usr/lib/os-release (VERSION/VERSION_ID); that
# is what diagnostics should read for "when", since this value is deliberately
# fixed. Generated in do_rootfs, so it is the built rootfs's value and not a
# cached package's.
ROOTFS_POSTPROCESS_COMMAND:append = " scootie_seed_hwclock;"

scootie_seed_hwclock() {
    install -d ${IMAGE_ROOTFS}${sysconfdir}
    printf '%s\n' "${REPRODUCIBLE_TIMESTAMP_ROOTFS}" > ${IMAGE_ROOTFS}${sysconfdir}/build-timestamp
}
