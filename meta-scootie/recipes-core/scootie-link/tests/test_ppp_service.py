"""Build-host checks for the shipped PPP service and generated boot bundle."""
import os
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
        has_s6_rc = bool(shutil.which("s6-rc-compile") and shutil.which("s6-rc-db"))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            services = root / "etc/s6-rc/source"
            services.mkdir(parents=True)
            for name in ("scootie-ppp", "scootie-link"):
                shutil.copytree(RECIPE / "files/s6-rc" / name, services / name)
            # Also add a bare longrun without a custom finish to verify synthesis.
            bare = services / "bare-longrun"
            bare.mkdir()
            (bare / "type").write_text("longrun\n")
            (bare / "run").write_text("#!/bin/sh\nexec /bin/true\n")
            # Isolate the actual fragment's external bus dependency.
            bus = services / "scootie-bus-ready"
            bus.mkdir()
            (bus / "type").write_text("oneshot\n")
            (bus / "up").write_text("/bin/true\n")
            default = services / "default"
            default.mkdir()
            (default / "type").write_text("bundle\n")
            function = function.replace("${IMAGE_ROOTFS}", tmp).replace("${sysconfdir}", "/etc")
            env = os.environ.copy()
            if not has_s6_rc:
                stub_bin = root / "stub-bin"
                stub_bin.mkdir()
                stub = stub_bin / "s6-rc-compile"
                stub.write_text("#!/bin/sh\nmkdir -p \"$3\"\n")
                stub.chmod(0o755)
                env["PATH"] = f"{stub_bin}:{env.get('PATH', '')}"
            subprocess.run(
                ["sh", "-ec", "bbfatal() { echo \"$*\" >&2; exit 1; }\n" + function + "\nscootie_s6_rc_compile"],
                check=True,
                env=env,
            )
            contents = (default / "contents").read_text().splitlines()
            self.assertIn("scootie-link", contents)
            self.assertIn("bare-longrun", contents)
            self.assertNotIn("scootie-ppp", contents)
            self.assertTrue((services / "scootie-ppp/run").stat().st_mode & 0o111)
            self.assertTrue((services / "scootie-ppp/finish").stat().st_mode & 0o111)
            self.assertEqual(
                (bare / "finish").read_text(),
                '#!/bin/sh\nexec /usr/bin/scootie-restart-delay "$@"\n',
            )
            self.assertTrue((bare / "finish").stat().st_mode & 0o111)
            if has_s6_rc:
                kind = subprocess.check_output(
                    ["s6-rc-db", "-c", str(root / "etc/s6-rc/compiled"), "type", "scootie-ppp"],
                    text=True,
                )
                self.assertEqual(kind.strip(), "longrun")


if __name__ == "__main__":
    unittest.main()
