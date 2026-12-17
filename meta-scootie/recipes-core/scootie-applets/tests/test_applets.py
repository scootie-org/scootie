"""Run on the build host: python3 -m unittest discover -s tests -v.

Static consistency between the one applet manifest (`scootie/applets.toml`),
the multicall recipe, the Rust workspace and the per-service supervision
recipes. Stdlib only, no network, no bitbake: the manifest shape is fixed and
tiny, so a line reader is the whole parser (the build host's python may be
3.10, where `tomllib` does not exist).
"""
import re
from pathlib import Path
import unittest


RECIPE = Path(__file__).resolve().parents[1]
LAYER = RECIPE.parents[1]
REPO = LAYER.parent
MANIFEST = REPO / "scootie" / "applets.toml"
MULTICALL_BB = RECIPE / "scootie-applets.bb"

DBC_ONLY_EXCLUSIONS = (
    "modem", "telemetry", "vehicle", "battery", "motion",
    "ecu", "keycard", "alarm", "pm", "bluetooth",
)


def parse_manifest(text):
    """{presets: {board: [names]}, applets: {name: {key: value}}}."""
    presets = {}
    applets = {}
    section = None
    for raw in text.splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        if line.startswith("[") and line.endswith("]"):
            section = line[1:-1].strip()
            if section.startswith("applets."):
                applets[section[len("applets."):]] = {}
            continue
        if "=" not in line:
            continue
        key, _, value = line.partition("=")
        key = key.strip()
        value = value.strip()
        if section == "presets":
            presets[key] = re.findall(r'"([^"]*)"', value)
        elif section and section.startswith("applets."):
            applets[section[len("applets."):]][key] = value.strip().strip('"')
    return presets, applets


def recipe_pn(path):
    """The implicit PN (file stem) or the explicit `PN = "..."`."""
    text = path.read_text(encoding="utf-8")
    match = re.search(r'^PN\s*=\s*"([^"]+)"', text, re.M)
    return match.group(1) if match else path.stem


def machine_overrides(path):
    tokens = set()
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.split("#", 1)[0]
        if not line.startswith("MACHINEOVERRIDES"):
            continue
        for quoted in re.findall(r'"([^"]*)"', line):
            tokens.update(token for token in quoted.split(":") if token)
    return tokens


class ManifestTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = MANIFEST.read_text(encoding="utf-8")
        cls.presets, cls.applets = parse_manifest(cls.text)
        cls.bb_text = MULTICALL_BB.read_text(encoding="utf-8")
        cls.recipes = {
            path.stem: path for path in LAYER.glob("recipes-core/*/*.bb")
        }

    def test_presets_are_the_multicall_defaults(self):
        declared = {
            match.group(1): match.group(2).split()
            for match in re.finditer(
                r'^SCOOTIE_APPLETS:(mdb|dbc)\s*\?=\s*"([^"]*)"',
                self.bb_text, re.M)
        }
        self.assertEqual(set(declared), {"mdb", "dbc"},
                         "scootie-applets.bb must declare both :mdb and :dbc defaults")
        self.assertEqual(self.presets, declared,
                         "applets.toml presets disagree with the recipe defaults")

    def test_applet_set_is_exactly_the_preset_union(self):
        for board, names in self.presets.items():
            self.assertEqual(len(names), len(set(names)),
                             f"{board}: a preset lists the same applet twice")
            for name in names:
                self.assertIn(name, self.applets,
                              f"{board}: preset names unknown applet {name}")
        union = {name for names in self.presets.values() for name in names}
        self.assertEqual(union, set(self.applets),
                         "an applet is in no preset, or a preset names an unknown one")

    def test_features_follow_the_applet_name(self):
        for name, meta in self.applets.items():
            self.assertEqual(meta.get("feature"), "applet-" + name,
                             f"{name}: feature must be applet-{name}")
            self.assertIn("crate", meta, f"{name}: missing crate")
            self.assertIn("package", meta, f"{name}: missing package")

    def test_crates_are_workspace_members(self):
        workspace = (REPO / "scootie" / "Cargo.toml").read_text(encoding="utf-8")
        match = re.search(r"^members\s*=\s*\[(.*?)\]", workspace, re.M | re.S)
        self.assertIsNotNone(match, "scootie/Cargo.toml has no members list")
        members = re.findall(r'"([^"]+)"', match.group(1))
        member_names = {}
        for member in members:
            manifest = REPO / "scootie" / member / "Cargo.toml"
            self.assertTrue(manifest.is_file(), f"workspace member {member} has no Cargo.toml")
            name = re.search(r'^name\s*=\s*"([^"]+)"',
                             manifest.read_text(encoding="utf-8"), re.M)
            self.assertIsNotNone(name, f"{member}/Cargo.toml has no package name")
            member_names[name.group(1)] = manifest
        for applet, meta in self.applets.items():
            self.assertIn(meta["crate"], member_names,
                          f"{applet}: crate {meta['crate']} is not a workspace member package")

    def test_cli_has_no_service_and_ships_in_the_multicall_package(self):
        cli = self.applets["cli"]
        self.assertNotIn("s6", cli, "cli must not name an s6 fragment")
        self.assertEqual(cli["package"], "scootie-applets",
                         "cli's runtime package is the multicall package")
        self.assertNotIn("scootie-cli", self.recipes,
                         "no scootie-cli OE recipe should exist")

    def test_mapstore_names_its_service_recipe(self):
        mapstore = self.applets["mapstore"]
        self.assertEqual(mapstore["package"], "scootie-mapstore",
                         "mapstore's service recipe owns its s6 fragment")
        self.assertEqual(mapstore["s6"], "scootie-mapstore",
                         "mapstore must name its s6 fragment")
        self.assertIn("mapstore", self.presets["dbc"])
        self.assertNotIn("mapstore", self.presets["mdb"])

    def test_every_package_names_an_existing_recipe(self):
        for applet, meta in self.applets.items():
            package = meta["package"]
            self.assertIn(package, self.recipes,
                          f"{applet}: no recipe provides package {package}")
            self.assertEqual(recipe_pn(self.recipes[package]), package,
                             f"{applet}: recipe {package} declares a different PN")

    def fragment_dirs(self):
        """{fragment-name: [(recipe-name, path-under-files/s6-rc), ...]}."""
        found = {}
        for s6_dir in LAYER.glob("recipes-core/*/files/s6-rc"):
            house = s6_dir.parents[1].name
            for path in s6_dir.rglob("*"):
                if path.is_dir():
                    found.setdefault(path.name, []).append(
                        (house, path.relative_to(s6_dir)))
        return found

    def test_every_s6_value_has_a_fragment(self):
        fragments = self.fragment_dirs()
        for applet, meta in self.applets.items():
            if "s6" in meta:
                self.assertIn(meta["s6"], fragments,
                              f"{applet}: s6={meta['s6']} has no fragment dir "
                              f"under recipes-core/*/files/s6-rc/")

    def test_s6_fragment_lives_in_its_package_recipe(self):
        fragments = self.fragment_dirs()
        for applet, meta in self.applets.items():
            if "s6" not in meta:
                continue
            package = meta["package"]
            self.assertIn(package, self.recipes,
                          f"{applet}: no recipe provides package {package}")
            self.assertEqual(recipe_pn(self.recipes[package]), package,
                             f"{applet}: recipe {package} declares a different PN")
            houses = fragments[meta["s6"]]
            if applet == "broker":
                # broker is the one shared-tree case: the supervisor installs
                # the whole `s6-rc/source/` tree (`cp -a ${S}/s6-rc/source/.`)
                # because the bus's boot sequencing is the supervisor's, while
                # scootie-bus ships only the settings schema.
                self.assertIn(("scootie-supervisor", Path("source") / meta["s6"]),
                              houses,
                              "broker's s6 fragment must live in the "
                              "supervisor's shared source/ tree")
            else:
                self.assertTrue(
                    any(house == package for house, _ in houses),
                    f"{applet}: s6={meta['s6']} is not under "
                    f"{package}/files/s6-rc/ (found {sorted(houses)})")

    def test_delta_layout_script_covers_every_applet_crate(self):
        import importlib.util
        script = RECIPE / "files" / "scootie-delta-layout.py"
        spec = importlib.util.spec_from_file_location("scootie_delta_layout", script)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        rendered = module.render(self.text, ["scootie_ui_components"])
        self.assertIn(".text : {", rendered)
        self.assertIn(".text.applet : {", rendered)
        tail = rendered.split(".text.applet : {", 1)[1].split("}", 1)[0]
        excludes = next(
            line for line in rendered.splitlines()
            if line.lstrip().startswith("*(EXCLUDE_FILE(")
        )
        for meta in self.applets.values():
            lib = meta["crate"].replace("-", "_")
            self.assertIn(f"*{lib}-*.rcgu.o(.text*)", tail)
            self.assertIn(f"*{lib}-*.rcgu.o", excludes)
        self.assertIn("*scootie_ui_components-*.rcgu.o(.text*)", tail)
        self.assertLess(
            tail.index("*scootie_ui_components-*.rcgu.o(.text*)"),
            tail.index("*scootie_ui-*.rcgu.o(.text*)"),
        )

    def test_board_exclusions(self):
        self.assertNotIn("ui", self.presets["mdb"], "MDB must not select ui")
        self.assertNotIn("router", self.presets["mdb"], "MDB must not select router")
        self.assertNotIn("mapstore", self.presets["mdb"], "MDB must not select mapstore")
        for name in DBC_ONLY_EXCLUSIONS:
            self.assertNotIn(name, self.presets["dbc"],
                             f"DBC must not select {name}")

    def test_machines_carry_their_role_override(self):
        machines = LAYER / "conf" / "machine"
        expected = {
            "scootie-mdb.conf": "mdb",
            "scootie-dbc.conf": "dbc",
        }
        for filename, role in expected.items():
            path = machines / filename
            self.assertTrue(path.is_file(), f"missing machine conf {filename}")
            self.assertIn(role, machine_overrides(path),
                          f"{filename}: MACHINEOVERRIDES has no {role}: token")


if __name__ == "__main__":
    unittest.main()
