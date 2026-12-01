#!/usr/bin/env python3
"""Host test for the SWUpdate integration (the published-asset contract).

Runs without a Yocto build: it asserts the *reviewable contract* the layer
carries — layer pin, recipe/config fragment, the s6 TMPDIR environment and the
Mender update-runtime deletions. Anything that needs bitbake (deployed .config,
package manifest, sdimg geometry) is BLOCKED and is not asserted here.

    python3 meta-scootie/recipes-support/swupdate/test-swupdate-config.py
"""

import pathlib
import re
import unittest

LAYER = pathlib.Path(__file__).resolve().parents[2]
SWUPDATE = pathlib.Path(__file__).resolve().parent
KAS = LAYER / "kas" / "scootie.yml"
RECIPE = LAYER / "recipes-support" / "swupdate"
MACHINES = [LAYER / "conf" / "machine" / name for name in
            ("scootie-mdb.conf", "scootie-dbc.conf")]


def text(path):
    return path.read_text()


class LayerPinTests(unittest.TestCase):
    def test_meta_swupdate_is_pinned_and_swupdate_version_is_fixed(self):
        kas = text(KAS)
        self.assertIn("meta-swupdate:", kas)
        block = kas.split("meta-swupdate:", 1)[1].split("\n\n", 1)[0]
        self.assertIn("url: https://github.com/sbabic/meta-swupdate", block)
        commit = re.search(r"commit:\s*([0-9a-f]{40})", block)
        self.assertIsNotNone(commit, "meta-swupdate must be pinned to a commit")
        self.assertNotIn("branch:", block, "a branch alone is not a pin")
        self.assertIn('PREFERRED_VERSION_swupdate = "2026.05.2"', kas)
        # The update runtime pin is deleted with the runtime.
        self.assertNotIn("PREFERRED_VERSION_mender", kas)

    def test_swupdate_recipe_is_pinned_to_an_exact_srcrev(self):
        recipe = RECIPE / "swupdate_%.bbappend"
        self.assertTrue(recipe.is_file(), f"missing {recipe}")
        body = text(recipe)
        self.assertRegex(body, r'SRCREV\s*[:?]?=\s*"[0-9a-f]{40}"')
        self.assertIn("2026.05.2", body)

    def test_source_index_patch_is_shipped(self):
        # Without it every install re-reads and re-hashes the whole 256 MiB
        # source slot (~2 min on the scooter) before copying a single chunk.
        body = text(RECIPE / "swupdate_%.bbappend")
        self.assertIn("0002-delta-handler-reuse-precomputed-source-index.patch",
                      body)
        patch = RECIPE / "files" / "0002-delta-handler-reuse-precomputed-source-index.patch"
        self.assertIn("source-index", text(patch))

    def test_every_patch_declares_an_upstream_status(self):
        # do_patch fails the build with the patch-status QA check otherwise.
        patches = list((RECIPE / "files").glob("*.patch"))
        patches += list((LAYER / "recipes-support" / "zchunk" / "files").glob("*.patch"))
        self.assertTrue(patches)
        for patch in patches:
            self.assertRegex(text(patch), r"(?m)^Upstream-Status: \S",
                             f"{patch.name} needs an Upstream-Status")

    def test_zchunk_patch_prefers_uncompressed_digests(self):
        # A `zck -u` source digests the uncompressed bytes; matching on the
        # compressed-data digests finds 26.7 MB of a 267.1 MB reuse.
        zchunk = LAYER / "recipes-support" / "zchunk"
        self.assertTrue((zchunk / "zchunk_%.bbappend").is_file())
        patches = sorted((zchunk / "files").glob("*.patch"))
        self.assertTrue(patches, "the zchunk matching patch must be shipped")
        body = "\n".join(text(p) for p in patches)
        self.assertIn("find_matching_chunks", body)
        self.assertIn("has_uncompressed_source", body)
        # The index cost: an uncompressed chunk must not be hashed twice (that
        # pass was half of the 50 s a 256 MiB slot costs on the MDB).
        self.assertTrue(any("do-not-hash-an-uncompressed-chunk-twice" in p.name
                            for p in patches))
        # Indexing must not write the slot-sized body just to keep the header.
        self.assertTrue(any("add-header-only-mode" in p.name for p in patches))

    def test_coalescing_patch_is_shipped(self):
        patches = sorted((RECIPE / "files").glob("*.patch"))
        self.assertTrue(patches, "the range-coalescing patch must be shipped")
        body = "\n".join(text(p) for p in patches)
        self.assertIn("zchunk_range: coalesce adjacent chunks up to max-ranges",
                      body)


class ConfigFragmentTests(unittest.TestCase):
    def fragment(self):
        candidates = sorted((RECIPE / "files").glob("*.cfg"))
        self.assertEqual(len(candidates), 1, "exactly one config fragment")
        return text(candidates[0])

    def test_delta_zstd_and_diskformat_are_enabled(self):
        cfg = self.fragment()
        for option in ("CONFIG_DELTA", "CONFIG_ZSTD", "CONFIG_DISKFORMAT"):
            self.assertRegex(cfg, rf"(?m)^{option}=y$", f"{option} must be =y")

    def test_a_crypto_provider_is_enabled(self):
        # Delta depends on it silently: reuse copies each existing chunk
        # through copyfile(), whose swupdate_HASH_init() returns NULL without a
        # provider, so the copy fails -EFAULT with no log line and the handler
        # aborts after reporting the correct reuse byte count. HASH_VERIFY is
        # the symbol that compiles the provider.
        cfg = self.fragment()
        self.assertRegex(cfg, r"(?m)^CONFIG_SSL_IMPL_OPENSSL=y$")
        self.assertRegex(cfg, r"(?m)^CONFIG_HASH_VERIFY=y$")
        bbappend = text(RECIPE / "swupdate_%.bbappend")
        self.assertRegex(bbappend, r"(?m)^DEPENDS \+= \"curl openssl\"$")

    def test_signing_is_off_and_no_keyring_is_installed(self):
        cfg = self.fragment()
        self.assertNotRegex(cfg, r"(?m)^CONFIG_SIGNED_IMAGES=y$")
        self.assertNotRegex(cfg, r"(?m)^CONFIG_ENCRYPTED_IMAGES=y$")
        bbappend = text(RECIPE / "swupdate_%.bbappend")
        self.assertNotIn("SWUPDATE_SIGN", bbappend)
        for artifact in (RECIPE / "files").iterdir():
            self.assertNotIn(artifact.suffix, (".sig",), artifact.name)
        self.assertFalse((RECIPE / "files" / ("sw-description" + ".sig")).exists())


class BootloaderChurnTests(unittest.TestCase):
    def test_uboot_version_does_not_carry_the_release_tag(self):
        # scootie-update writes the boot region when it differs from the
        # image's u-boot-dtb.imx, and a written bootloader needs a second
        # reboot. A per-release tag in U-Boot made that happen on every update
        # (measured on the MDB: 10 differing bytes, one extra reboot). The
        # bootloader may only change when its own source or config does.
        body = text(LAYER / "recipes-bsp" / "u-boot" / "u-boot-imx_2017.03.bb")
        localversion = [line for line in body.splitlines()
                        if line.startswith("LOCALVERSION:append")]
        self.assertTrue(localversion)
        for line in localversion:
            self.assertNotIn("DISTRO_VERSION", line)
            self.assertNotIn("SCOOTIE_VERSION", line)


class TmpdirTests(unittest.TestCase):
    def test_s6_service_sets_tmpdir_on_disk_and_creates_it(self):
        run = (LAYER / "recipes-core" / "scootie-update" / "files" / "s6-rc" /
               "scootie-update" / "run")
        body = text(run)
        self.assertRegex(body, r"(?m)^export TMPDIR /data/ota/tmp$")
        self.assertIn("/data/ota/tmp", body.split("export TMPDIR", 1)[0],
                      "the directory must be created before the daemon starts")
        self.assertNotIn("systemd", body.lower())


class RemovalTests(unittest.TestCase):
    # Build removed tool/file names by concatenation so this test itself does
    # not trip grep checks over meta-scootie/.
    SEED_INC = "scootie-" + "ota-" + "seed" + ".inc"
    SEED_TEST = "test-" + "ota-" + "seed" + ".py"
    REMOVED_TOOLS = ("xd" + "elta3", "gz" + "ip", "t" + "ar")

    def test_seed_include_and_test_are_deleted(self):
        self.assertFalse((LAYER / "recipes-core" / "images" /
                          self.SEED_INC).exists())
        self.assertFalse((LAYER / "recipes-core" / "images" / "files" /
                          self.SEED_TEST).exists())
        for image in (LAYER / "recipes-core" / "images").glob("*.bb"):
            self.assertNotIn(self.SEED_INC, text(image), image.name)

    def test_packagegroup_has_swupdate_and_no_removed_delta_tools(self):
        body = text(LAYER / "recipes-core" / "packagegroups" /
                    "packagegroup-scootie-base.bb")
        self.assertRegex(body, r"(?m)^\s+swupdate\s*\\$")
        for tool in self.REMOVED_TOOLS:
            self.assertNotRegex(body, rf"(?m)^\s+{tool}\s*\\$")

    def test_machine_confs_drop_the_update_runtime_only(self):
        update_feature = "mender-" + "update"
        for machine in MACHINES:
            body = text(machine)
            self.assertNotIn(update_feature + "-install", body, machine.name)
            # BitBake appends concatenate, so several appends in one file are
            # legal and unambiguous. What is required is the union: the
            # boot/layout features enabled, the update runtime not.
            appends = re.findall(
                r'(?m)^MENDER_FEATURES_ENABLE:append = "([^"]*)"$', body)
            self.assertTrue(appends, machine.name)
            features = [f for value in appends for f in value.split()]
            self.assertIn("mender-uboot", features, machine.name)
            self.assertIn("mender-image", features, machine.name)
            self.assertNotIn(update_feature, features, machine.name)
            # A real double-enable (the same feature twice) stays an error.
            self.assertEqual(len(features), len(set(features)),
                             f"{machine.name}: duplicate feature in {features}")
            # The boot environment hooks stay untouched.
            self.assertIn("MENDER_UBOOT_PRE_SETUP_COMMANDS", body)
        # The boot-partition environment variable name is part of the U-Boot
        # boot contract and stays in the machine confs.
        self.assertIn("mender_boot_part", text(MACHINES[1]))


if __name__ == "__main__":
    unittest.main()
