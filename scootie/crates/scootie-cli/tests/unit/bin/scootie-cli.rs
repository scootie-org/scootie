use super::*;

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn leading_socket_is_consumed_and_the_rest_is_unchanged() {
    let mut args = argv(&["--socket", "/tmp/cli.sock", "get", "vehicle"]);
    assert_eq!(
        take_socket(&mut args),
        Ok(Some(PathBuf::from("/tmp/cli.sock")))
    );
    assert_eq!(args, argv(&["get", "vehicle"]));

    let mut args = argv(&["get", "vehicle"]);
    assert_eq!(take_socket(&mut args), Ok(None));
    assert_eq!(args, argv(&["get", "vehicle"]));

    // A valueless flag reaches the caller's usage(), with argv untouched.
    let mut args = argv(&["--socket"]);
    assert_eq!(take_socket(&mut args), Err(()));
    assert_eq!(args, argv(&["--socket"]));

    // Only a leading flag is special: later ones are command arguments.
    let mut args = argv(&["get", "--socket", "/tmp/x"]);
    assert_eq!(take_socket(&mut args), Ok(None));
    assert_eq!(args, argv(&["get", "--socket", "/tmp/x"]));
}
