# Seed /etc/build-timestamp with REPRODUCIBLE_TIMESTAMP_ROOTFS (not wall clock)
# so scootie-hwclock has a clock floor while slot rebuilds stay byte-identical.
ROOTFS_POSTPROCESS_COMMAND:append = " scootie_seed_hwclock;"

scootie_seed_hwclock() {
    install -d ${IMAGE_ROOTFS}${sysconfdir}
    printf '%s\n' "${REPRODUCIBLE_TIMESTAMP_ROOTFS}" > ${IMAGE_ROOTFS}${sysconfdir}/build-timestamp
}
