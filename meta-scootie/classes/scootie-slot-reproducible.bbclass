# Deterministic zstd squashfs for A/B slot payloads.
# Must be an IMAGE_CLASS (parsed after deferred image_types) so this override
# wins over oe-core's IMAGE_CMD:squashfs-zst. Unsets SOURCE_DATE_EPOCH because
# mksquashfs rejects combining it with explicit -all-time/-mkfs-time.
#
# The generated sort file puts the per-build version/stamp files last, so their
# compressed-size changes never move the stable rootfs data before them and the
# zchunk delta only pays for the small tail. Keep this layout deterministic.
SCOOTIE_DELTA_SORT = "${WORKDIR}/squashfs-delta.sort"
IMAGE_CMD:squashfs-zst = "python3 ${SCOOTIE_LAYERDIR}/scripts/squashfs-delta-sort.py ${IMAGE_ROOTFS} ${SCOOTIE_DELTA_SORT} && env -u SOURCE_DATE_EPOCH mksquashfs ${IMAGE_ROOTFS} ${IMGDEPLOYDIR}/${IMAGE_NAME}.squashfs-zst -noappend -comp zstd -Xcompression-level 15 -all-time ${SCOOTIE_SLOT_FAKE_TIME} -mkfs-time ${SCOOTIE_SLOT_FAKE_TIME} -sort ${SCOOTIE_DELTA_SORT}"
