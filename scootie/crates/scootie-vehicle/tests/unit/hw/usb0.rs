use super::*;

#[derive(Default)]
struct FakeRunner {
    calls: Vec<(String, Vec<String>)>,
    fail: bool,
}

impl CommandRunner for FakeRunner {
    fn run(&mut self, program: &str, args: &[&str]) -> Result<(), HwError> {
        self.calls.push((
            program.to_string(),
            args.iter().map(|a| a.to_string()).collect(),
        ));
        if self.fail {
            Err(HwError::LineFailed)
        } else {
            Ok(())
        }
    }
}

#[test]
fn missing_interface_reports_failure_without_a_child_process() {
    assert_eq!(set_link_up("scootie-none", true), Err(HwError::LineFailed));
}

#[test]
fn builds_exactly_the_ip_command_for_each_direction() {
    let mut runner = FakeRunner::default();
    assert_eq!(set_usb0(&mut runner, true), Ok(()));
    assert_eq!(set_usb0(&mut runner, false), Ok(()));
    assert_eq!(
        runner.calls,
        [
            (
                "ip".to_string(),
                ["link", "set", "usb0", "up"].map(str::to_string).to_vec()
            ),
            (
                "ip".to_string(),
                ["link", "set", "usb0", "down"].map(str::to_string).to_vec()
            ),
        ]
    );
}

#[test]
fn non_zero_exit_is_line_failed() {
    let mut runner = FakeRunner {
        fail: true,
        ..FakeRunner::default()
    };
    assert_eq!(set_usb0(&mut runner, true), Err(HwError::LineFailed));
    assert_eq!(runner.calls.len(), 1);
}

#[test]
fn missing_binary_is_line_failed() {
    let mut runner = SystemRunner;
    // A program that does not exist must not panic.
    assert_eq!(
        runner.run("scootie-no-such-command-xyz", &["a"]),
        Err(HwError::LineFailed)
    );
    // `/bin/true` succeeds through the same path.
    assert_eq!(runner.run("true", &[]), Ok(()));
}
