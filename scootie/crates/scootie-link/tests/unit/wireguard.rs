use super::*;

fn names(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|s| s.to_string()).collect()
}

#[test]
fn every_config_is_brought_up_at_boot() {
    // Boot: the kernel holds no WireGuard interface yet.
    assert_eq!(
        plan(&names(&["home", "office"]), &[]),
        vec![Action::Up("home".into()), Action::Up("office".into())]
    );
}

#[test]
fn a_config_whose_interface_is_up_is_reapplied() {
    assert_eq!(
        plan(&names(&["office"]), &names(&["office"])),
        vec![Action::Refresh("office".into())]
    );
}

#[test]
fn an_interface_whose_config_is_gone_is_removed() {
    assert_eq!(
        plan(&names(&["office"]), &names(&["home", "office"])),
        vec![
            Action::Refresh("office".into()),
            Action::Delete("home".into())
        ]
    );
}

#[test]
fn nothing_present_and_nothing_up_is_no_work() {
    assert!(plan(&[], &[]).is_empty());
}

#[test]
fn nothing_up_is_never_removed() {
    // An absent `wg` reads as "nothing is up": no interface may be removed.
    assert_eq!(
        plan(&names(&["office"]), &[]),
        vec![Action::Up("office".into())]
    );
}

#[test]
fn config_names_reads_conf_stems_sorted_and_ignores_the_rest() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("scootie-wg-test-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("office.conf"), "[Interface]\n").unwrap();
    std::fs::write(dir.join("home.conf"), "[Interface]\n").unwrap();
    std::fs::write(dir.join("notes.txt"), "not a config").unwrap();
    std::fs::write(dir.join(".conf"), "empty stem").unwrap();
    assert_eq!(config_names(&dir), names(&["home", "office"]));
    assert_eq!(config_names(&dir.join("absent")), Vec::<String>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}
