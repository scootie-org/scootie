# Deterministic zstd squashfs for A/B slot payloads.
# Must be an IMAGE_CLASS (parsed after deferred image_types) so this override
# wins over oe-core's IMAGE_CMD:squashfs-zst. Unsets SOURCE_DATE_EPOCH because
# mksquashfs rejects combining it with explicit -all-time/-mkfs-time.
IMAGE_CMD:squashfs-zst = "env -u SOURCE_DATE_EPOCH mksquashfs ${IMAGE_ROOTFS} ${IMGDEPLOYDIR}/${IMAGE_NAME}.squashfs-zst -noappend -comp zstd -Xcompression-level 15 -all-time ${SCOOTIE_SLOT_FAKE_TIME} -mkfs-time ${SCOOTIE_SLOT_FAKE_TIME}"
