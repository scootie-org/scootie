SUMMARY = "zchunk's delta matching and index cost, fixed for the scootie use"
DESCRIPTION = "Three fixes the pinned zchunk needs: prefer the uncompressed chunk digests when both sides carry them, do not hash an uncompressed chunk twice, and offer a header-only mode so an index costs no data write."
FILESEXTRAPATHS:prepend := "${THISDIR}/files:"

SRC_URI:append = " file://0001-find-matching-chunks-prefer-uncompressed-digests.patch"
SRC_URI:append = " file://0002-do-not-hash-an-uncompressed-chunk-twice.patch"
SRC_URI:append = " file://0003-add-header-only-mode.patch"
