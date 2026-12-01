use super::*;

fn a(xs: &[&str]) -> Args {
    Args::parse(&xs.iter().map(|s| s.to_string()).collect::<Vec<_>>())
}

#[test]
fn flags_take_the_next_argument_and_bools_do_not() {
    let args = a(&[
        "manage",
        "--role",
        "mdb",
        "--socket",
        "/run/x.sock",
        "--once",
    ]);
    assert_eq!(args.opt("role").as_deref(), Some("mdb"));
    assert_eq!(args.opt("socket").as_deref(), Some("/run/x.sock"));
    assert!(args.flag("once"));
    assert_eq!(args.positional, vec!["manage"]);
}

#[test]
fn equals_form_and_defaults() {
    let args = a(&["netcfg", "--role=dbc", "--interval-ms=200"]);
    assert_eq!(
        args.role(&Paths::new(None, PathBuf::from("/"))),
        Some(Role::Dbc)
    );
    assert_eq!(args.num("interval-ms", 8000), 200);
    assert_eq!(args.num("missing", 8000), 8000);
}

#[test]
fn positional_arguments_survive_for_the_ppp_hook() {
    let args = a(&[
        "link-route",
        "up",
        "ppp0",
        "x",
        "x",
        "192.168.8.2",
        "192.168.8.1",
    ]);
    assert_eq!(args.positional[1], "up");
    // $1 iface, $4 local, $5 remote — positional fallbacks.
    assert_eq!(args.positional[2], "ppp0");
    assert_eq!(args.positional[5], "192.168.8.2");
    assert_eq!(args.positional[6], "192.168.8.1");
}
