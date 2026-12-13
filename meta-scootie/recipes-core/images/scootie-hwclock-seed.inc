# Seed /etc/build-timestamp with SCOOTIE_CLOCK_FLOOR so scootie-hwclock has a
# clock floor that is close to the real build date, not the wall clock of the
# build host: slot rebuilds of one version stay byte-identical.
#
# The floor is, in order:
#   1. the UTC timestamp embedded in SCOOTIE_VERSION (nightly-/testing-/
#      custom-nightly-YYYYMMDDTHHMMSS...), taken by tools/build-version.sh
#      before the build starts, so it never lies in the future;
#   2. the commit time of this layer's git checkout (release tags like v1.2.3
#      carry no timestamp);
#   3. REPRODUCIBLE_TIMESTAMP_ROOTFS.
# oe-core's default for (3) is 1520598896 (2018-03-09). As a floor that is
# useless: TLS rejects every certificate as "not valid yet" until chrony syncs.
SCOOTIE_CLOCK_FLOOR ??= "${@scootie_clock_floor(d)}"

ROOTFS_POSTPROCESS_COMMAND:append = " scootie_seed_hwclock;"

def scootie_clock_floor_from_version(version):
    """Epoch seconds of the YYYYMMDDTHHMMSS stamp in `version`, or None."""
    import calendar
    import re
    import time
    m = re.search(r'(?<!\d)(\d{8}T\d{6})(?!\d)', version or '')
    if not m:
        return None
    try:
        return calendar.timegm(time.strptime(m.group(1), '%Y%m%dT%H%M%S'))
    except ValueError:
        return None

def scootie_clock_floor(d):
    floor = scootie_clock_floor_from_version(d.getVar('SCOOTIE_VERSION'))
    if floor is None:
        try:
            out, _ = bb.process.run(['git', '-C', d.getVar('FILE_DIRNAME'),
                                     'log', '-1', '--format=%ct'])
            floor = int(out.strip())
        except Exception:
            floor = None
    fallback = int(d.getVar('REPRODUCIBLE_TIMESTAMP_ROOTFS') or 0)
    return str(max(floor or 0, fallback))

scootie_seed_hwclock() {
    install -d ${IMAGE_ROOTFS}${sysconfdir}
    printf '%s\n' "${SCOOTIE_CLOCK_FLOOR}" > ${IMAGE_ROOTFS}${sysconfdir}/build-timestamp
}
