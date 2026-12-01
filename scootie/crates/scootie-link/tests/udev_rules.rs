//! udev re-apply for `usb0`. The rules are the device-side
//! half of the link's self-healing: the DBC re-applies its iface plan on both
//! `add` and `bind` (a gadget re-bind can preserve the netdev), the MDB re-adds
//! its server addresses the same way. These are in-tree text checks with no
//! udev, network, or hardware dependency.

use std::path::PathBuf;

fn repo_root() -> PathBuf {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.pop(); // crates
    root.pop(); // scootie
    root.pop(); // repo root
    root
}

fn read(rel: &str) -> String {
    let path = repo_root().join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

/// The lines udev actually parses: comments and blank lines dropped.
fn active_lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

/// The machine-case branch a recipe line sits in (the nearest `case` above it).
fn branch_of<'a>(lines: &[&'a str], idx: usize) -> &'a str {
    let case = lines[..idx]
        .iter()
        .rposition(|l| l.trim_start().starts_with("case "))
        .expect("the install sits inside a machine case");
    assert!(
        !lines[case + 1..idx].iter().any(|l| l.trim() == "esac"),
        "the install is outside the machine case block:\n{}",
        lines[case..=idx].join("\n")
    );
    lines[case + 1..idx]
        .iter()
        .rev()
        .map(|l| l.trim())
        .find(|l| *l == "*-dbc*)" || *l == "*)")
        .unwrap_or_else(|| panic!("no case branch precedes:\n{}", lines[case..=idx].join("\n")))
}

/// One `FILES:${PN}…` variable's value, joined across its continuation lines.
fn files_value<'a>(lines: &[&'a str], start: usize) -> String {
    let mut out = String::new();
    for l in &lines[start..] {
        out.push_str(l);
        out.push('\n');
        if l.trim_end().ends_with('"') {
            break;
        }
    }
    out
}

#[test]
fn the_dbc_rule_applies_on_add_and_bind_and_never_on_change() {
    let rule = read("meta-scootie/recipes-core/scootie-link/files/udev/90-scootie-usb0.rules");
    let active = active_lines(&rule);

    // The `add` rule first, then the re-bind rule with the same match and
    // command.
    assert_eq!(
        active,
        [
            r#"ACTION=="add", SUBSYSTEM=="net", KERNEL=="usb0", RUN+="/usr/bin/scootie-link netcfg-iface""#,
            r#"ACTION=="bind", SUBSYSTEM=="net", KERNEL=="usb0", RUN+="/usr/bin/scootie-link netcfg-iface""#,
        ],
        "the DBC rule is add + bind, both running the idempotent apply:\n{rule}"
    );
    assert!(
        !rule.contains(r#"ACTION=="change""#),
        "`change` is not matched: it would feed the handler its own output:\n{rule}"
    );
    assert!(
        rule.contains("not matched"),
        "the rule must say why `change` is absent:\n{rule}"
    );
}

#[test]
fn the_mdb_rule_re_applies_its_addresses_on_add_and_bind() {
    let rule = read("meta-scootie/recipes-core/scootie-link/files/udev/91-scootie-usb0-mdb.rules");

    assert_eq!(
        active_lines(&rule),
        [
            r#"ACTION=="add|bind", SUBSYSTEM=="net", KERNEL=="usb0", RUN+="/usr/bin/scootie-link usb0-mdb""#,
        ],
        "the MDB rule is add|bind with the MDB action:\n{rule}"
    );
    assert!(
        !rule.contains(r#"ACTION=="change""#),
        "`change` is not matched: it would feed the handler its own output:\n{rule}"
    );
}

#[test]
fn the_recipe_installs_the_dbc_rule_on_dbc_machines_only() {
    let recipe = read("meta-scootie/recipes-core/scootie-link/scootie-link.bb");
    let lines: Vec<&str> = recipe.lines().collect();

    let dcbc = lines
        .iter()
        .position(|l| l.contains("install -m 0644 ${UNPACKDIR}/udev/90-scootie-usb0.rules"))
        .expect("the recipe installs the DBC rule");
    assert_eq!(
        branch_of(&lines, dcbc),
        "*-dbc*)",
        "the DBC rule must be inside the *-dbc* machine branch"
    );

    let mdb = lines
        .iter()
        .position(|l| l.contains("install -m 0644 ${UNPACKDIR}/udev/91-scootie-usb0-mdb.rules"))
        .expect("the recipe installs the MDB rule");
    assert_eq!(
        branch_of(&lines, mdb),
        "*)",
        "the MDB rule must be in the non-DBC branch"
    );

    // Each rule is installed on exactly one side.
    let mdb_installs = lines
        .iter()
        .filter(|l| l.contains("install -m 0644") && l.contains("91-scootie-usb0-mdb.rules"))
        .count();
    let dbc_installs = lines
        .iter()
        .filter(|l| l.contains("install -m 0644") && l.contains("90-scootie-usb0.rules"))
        .count();
    assert_eq!(mdb_installs, 1, "the MDB rule is installed once:\n{recipe}");
    assert_eq!(dbc_installs, 1, "the DBC rule is installed once:\n{recipe}");
}

#[test]
fn the_recipe_packages_each_rule_for_its_machines() {
    let recipe = read("meta-scootie/recipes-core/scootie-link/scootie-link.bb");
    let lines: Vec<&str> = recipe.lines().collect();

    let base = lines
        .iter()
        .position(|l| l.starts_with("FILES:${PN} ="))
        .expect("the unconditional FILES exists");
    let base = files_value(&lines, base);
    assert!(
        base.contains("${sysconfdir}/udev/rules.d/91-scootie-usb0-mdb.rules"),
        "the MDB rule belongs to the base package:\n{base}"
    );

    // The resolver symlink is unconditional now: both boards ship
    // /etc/resolv.conf -> /run/resolv.conf, and the writer differs (DBC link
    // step, MDB modem). It belongs to the base package, never a machine append.
    assert!(
        base.contains("${sysconfdir}/resolv.conf"),
        "the resolver symlink belongs to the base package:\n{base}"
    );

    // The DBC rule must be packaged for every DBC machine. `scootie-dbc-rpi4`
    // carries the `scootie-rpi4` override, not `scootie-dbc`, so both appends
    // are required.
    for machine in ["scootie-dbc", "scootie-rpi4"] {
        let prefix = format!("FILES:${{PN}}:append:{machine}");
        let i = lines
            .iter()
            .position(|l| l.starts_with(&prefix))
            .unwrap_or_else(|| panic!("the {machine}-scoped FILES append exists"));
        let value = files_value(&lines, i);
        assert!(
            value.contains("${sysconfdir}/udev/rules.d/90-scootie-usb0.rules"),
            "the DBC rule must be in FILES:{prefix}:\n{value}"
        );
        assert!(
            !value.contains("${sysconfdir}/resolv.conf"),
            "the resolver symlink is unconditional, not in FILES:{prefix}:\n{value}"
        );
    }

    // No duplicate ownership: neither rule is unconditional *and* scoped, and
    // the DBC rule is not in the base package.
    assert!(
        !base.contains("${sysconfdir}/udev/rules.d/90-scootie-usb0.rules"),
        "the DBC rule must not be unconditional:\n{base}"
    );
    for l in &lines {
        if l.starts_with("FILES:${PN}:append:") {
            assert!(
                !l.contains("91-scootie-usb0-mdb.rules"),
                "the MDB rule is base-only, not machine-scoped: {l}"
            );
        }
    }
}
