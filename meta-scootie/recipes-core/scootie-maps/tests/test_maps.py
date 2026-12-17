"""Host tests for the map active-view resolver, installer wrapper and recipes."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


RECIPE = Path(__file__).resolve().parents[1]
LAYER = RECIPE.parents[1]
MOUNT = RECIPE / "files/bin/scootie-maps-mount"
INSTALL = RECIPE / "files/bin/scootie-map-install"
LEGACY_ROUTER = "val" + "halla"


def write_stub(path, body):
    path.write_text("#!/bin/sh\n" + body)
    path.chmod(0o755)


class ScriptSyntaxTests(unittest.TestCase):
    def test_scripts_parse(self):
        for script in (MOUNT, INSTALL):
            with self.subTest(script=script.name):
                result = subprocess.run(
                    ["sh", "-n", str(script)], capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_scripts_drop_squashfs_and_legacy_router(self):
        for script in (MOUNT, INSTALL):
            text = script.read_text(encoding="utf-8").lower()
            with self.subTest(script=script.name):
                self.assertNotIn("squashfs", text)
                self.assertNotIn("mount -t", text)
                self.assertNotIn(LEGACY_ROUTER, text)

    def test_meta_scootie_has_no_legacy_router_references(self):
        for path in LAYER.rglob("*"):
            if not path.is_file() or "__pycache__" in path.parts:
                continue
            data = path.read_bytes()
            if b"\0" in data:
                continue
            text = data.decode("utf-8", "ignore").lower()
            with self.subTest(path=str(path.relative_to(LAYER))):
                self.assertNotIn(LEGACY_ROUTER, text)


class MountTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.active = self.root / "data/maps/active/current"
        self.mount = self.root / "run/maps"
        self.env = dict(os.environ,
                        SCOOTIE_MAP_ACTIVE=str(self.active),
                        SCOOTIE_MAP_MOUNT=str(self.mount))

    def run_mount(self):
        return subprocess.run(
            ["sh", str(MOUNT)], env=self.env, capture_output=True, text=True)

    def test_absent_active_exits_cleanly_without_link(self):
        result = self.run_mount()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("no active map", result.stderr)
        self.assertFalse(self.mount.exists())
        self.assertFalse(self.mount.is_symlink())

    def test_links_mountpoint_to_active_current(self):
        self.active.mkdir(parents=True)
        (self.active / "map.mbtiles").write_bytes(b"tiles")
        result = self.run_mount()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(self.mount.is_symlink())
        self.assertEqual(os.readlink(self.mount), str(self.active))
        self.assertEqual((self.mount / "map.mbtiles").read_bytes(), b"tiles")

        self.mount.parent.mkdir(parents=True, exist_ok=True)
        second = self.run_mount()
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(os.readlink(self.mount), str(self.active))
        self.assertEqual(second.stderr, "")

    def test_replaces_empty_directory(self):
        self.active.mkdir(parents=True)
        self.mount.mkdir(parents=True)
        result = self.run_mount()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(self.mount.is_symlink())
        self.assertEqual(os.readlink(self.mount), str(self.active))

    def test_leaves_nonempty_directory_unchanged(self):
        self.active.mkdir(parents=True)
        self.mount.mkdir(parents=True)
        (self.mount / "keep").write_text("x")
        result = self.run_mount()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.mount.is_symlink())
        self.assertEqual((self.mount / "keep").read_text(), "x")


class InstallTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.calls = self.root / "calls"
        self.mapstore = self.root / "scootie-mapstore"
        write_stub(
            self.mapstore,
            'echo "mapstore $*" >> "$TEST_CALLS"\n'
            '[ "${TEST_MAPSTORE_FAIL:-0}" = 0 ]\n')
        self.mount_stub = self.root / "scootie-maps-mount"
        write_stub(
            self.mount_stub,
            'echo "mount $*" >> "$TEST_CALLS"\n')
        self.s6_svc = self.root / "s6-svc"
        write_stub(self.s6_svc, 'echo "s6-svc $*" >> "$TEST_CALLS"\n')
        self.service_dir = self.root / "run/service"
        self.router_svc = self.service_dir / "scootie-router"
        self.ui_svc = self.service_dir / "scootie-ui"
        self.router_svc.mkdir(parents=True)
        self.ui_svc.mkdir(parents=True)
        script = INSTALL.read_text(encoding="utf-8")
        script = script.replace("/run/service", str(self.service_dir))
        self.script = self.root / "scootie-map-install"
        self.script.write_text(script)
        self.script.chmod(0o755)
        self.bundle = self.root / "region.scootiemap"
        self.bundle.write_bytes(b"SCMAP03\0test")
        self.env = dict(
            os.environ,
            PATH=f"{self.root}:{os.environ['PATH']}",
            SCOOTIE_MAPSTORE=str(self.mapstore),
            SCOOTIE_MAPS_MOUNT=str(self.mount_stub),
            TEST_CALLS=str(self.calls),
        )

    def run_install(self, *args):
        return subprocess.run(
            ["sh", str(self.script), *args],
            env=self.env, capture_output=True, text=True)

    def test_usage_requires_one_argument(self):
        result = self.run_install()
        self.assertEqual(result.returncode, 2)
        self.assertIn("Usage:", result.stderr)

    def test_rejects_missing_or_empty_bundle(self):
        missing = self.run_install(str(self.root / "absent.scootiemap"))
        self.assertNotEqual(missing.returncode, 0)
        self.assertFalse(self.calls.exists())

        empty = self.root / "empty.scootiemap"
        empty.write_bytes(b"")
        result = self.run_install(str(empty))
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.calls.exists())

    def test_installs_through_mapstore_and_restarts_services(self):
        result = self.run_install(str(self.bundle))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("activated", result.stdout)
        calls = self.calls.read_text().splitlines()
        self.assertEqual(calls[0], f"mapstore install {self.bundle}")
        self.assertEqual(calls[1], "mount ")
        self.assertIn(f"s6-svc -d {self.router_svc}", calls)
        self.assertIn(f"s6-svc -u {self.router_svc}", calls)
        self.assertIn(f"s6-svc -t {self.ui_svc}", calls)

    def test_mapstore_failure_stops_before_service_restart(self):
        self.env["TEST_MAPSTORE_FAIL"] = "1"
        result = self.run_install(str(self.bundle))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("failed to install", result.stderr)
        calls = self.calls.read_text().splitlines()
        self.assertEqual(calls, [f"mapstore install {self.bundle}"])


class PackagingTests(unittest.TestCase):
    def test_dbc_image_installs_maps_router_and_mapstore(self):
        text = (LAYER / "recipes-core/images/scootie-dbc-image.bb").read_text()
        self.assertIn("scootie-maps", text)
        self.assertIn("scootie-router", text)
        self.assertIn("scootie-mapstore", text)
        self.assertNotIn(LEGACY_ROUTER, text.lower())

    def test_maps_recipe_ships_mapstore_via_multicall(self):
        text = (LAYER / "recipes-core/scootie-maps/scootie-maps.bb").read_text()
        self.assertIn("scootie-applets", text)

    def test_mapstore_service_recipe_and_fragment(self):
        recipe = (LAYER / "recipes-core/scootie-mapstore/scootie-mapstore.bb").read_text()
        fragment = LAYER / "recipes-core/scootie-mapstore/files/s6-rc/scootie-mapstore"
        self.assertIn("inherit scootie_s6_service", recipe)
        self.assertIn("scootie-maps", recipe)
        self.assertEqual((fragment / "type").read_text().strip(), "longrun")
        deps = (fragment / "dependencies").read_text().split()
        self.assertIn("scootie-bus-ready", deps)
        self.assertIn("scootie-maps", deps)
        run = (fragment / "run").read_text()
        self.assertIn("/usr/bin/scootie-run-limits", run)
        self.assertIn("/usr/bin/scootie-mapstore service --socket /run/scootie/bus.sock", run)
        self.assertIn("/run/log/scootie-mapstore", run)

    def test_boot_order_gates_ui_router_and_mapstore_on_maps(self):
        ui_deps = (LAYER / "recipes-core/scootie-ui/files/s6-rc/scootie-ui/dependencies").read_text()
        router_deps = (LAYER / "recipes-core/scootie-router/files/s6-rc/scootie-router/dependencies").read_text()
        mapstore_deps = (LAYER / "recipes-core/scootie-mapstore/files/s6-rc/scootie-mapstore/dependencies").read_text()
        maps_deps = (LAYER / "recipes-core/scootie-maps/files/s6-rc/scootie-maps/dependencies").read_text()
        self.assertIn("scootie-maps", ui_deps)
        self.assertIn("scootie-maps", router_deps)
        self.assertIn("scootie-maps", mapstore_deps)
        self.assertIn("scootie-early", maps_deps)


if __name__ == "__main__":
    unittest.main()
