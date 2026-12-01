"""Build-host checks for the shipped PPP service and generated boot bundle."""
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

RECIPE = Path(__file__).resolve().parents[1]
IMAGES = RECIPE.parent / "images"


class PppServiceTests(unittest.TestCase):
    def test_ppp_is_packaged_on_both_boards_but_not_started_by_boot_bundle(self):
        recipe = (RECIPE / "scootie-link.bb").read_text()
        # PPP's service must be in the unconditional package files, not one
        # machine append; otherwise MDB/DBC images behave differently.
        files = recipe.split('FILES:${PN} = "', 1)[1].split('"', 1)[0]
        self.assertIn("${sysconfdir}/s6-rc/source/scootie-ppp", files)
        source = (IMAGES / "scootie-s6-rc.inc").read_text()
        function = source[source.index("scootie_s6_rc_compile() {"):]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            services = root / "etc/s6-rc/source"
            services.mkdir(parents=True)
            for name in ("scootie-ppp", "scootie-link"):
                shutil.copytree(RECIPE / "files/s6-rc" / name, services / name)
            # Isolate the actual fragment's external bus dependency.
            bus = services / "scootie-bus-ready"
            bus.mkdir()
            (bus / "type").write_text("oneshot\n")
            (bus / "up").write_text("/bin/true\n")
            default = services / "default"
            default.mkdir()
            (default / "type").write_text("bundle\n")
            function = function.replace("${IMAGE_ROOTFS}", tmp).replace("${sysconfdir}", "/etc")
            subprocess.run(["sh", "-ec", "bbfatal() { echo \"$*\" >&2; exit 1; }\n" + function + "\nscootie_s6_rc_compile"], check=True)
            contents = (default / "contents").read_text().splitlines()
            self.assertIn("scootie-link", contents)
            self.assertNotIn("scootie-ppp", contents)
            kind = subprocess.check_output(["s6-rc-db", "-c", str(root / "etc/s6-rc/compiled"), "type", "scootie-ppp"], text=True)
            self.assertEqual(kind.strip(), "longrun")
            self.assertTrue((services / "scootie-ppp/run").stat().st_mode & 0o111)
            self.assertTrue((services / "scootie-ppp/finish").stat().st_mode & 0o111)


if __name__ == "__main__":
    unittest.main()
