//! Binary smoke: the shipped binary composes the real HTTP transport
//! before it reaches the broker, and exits honestly when the broker socket is
//! absent. No network is touched (the socket is a local, missing path).

#[test]
fn bin_composes_the_http_transport_before_connecting() {
    let socket = std::env::temp_dir().join(format!(
        "scootie-update-l2-bin-{}-missing.sock",
        std::process::id()
    ));
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_scootie-update"))
        .arg("--socket")
        .arg(&socket)
        .output()
        .expect("run scootie-update");
    assert!(
        !output.status.success(),
        "a missing broker socket must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("connect"), "unexpected stderr: {stderr}");
}
