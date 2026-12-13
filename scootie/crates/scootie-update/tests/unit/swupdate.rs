use super::*;

/// A boot environment in memory: the active slot plus the writes it saw.
struct FakeEnv {
    part: String,
    writes: Vec<(String, String)>,
    unreadable: bool,
}

impl FakeEnv {
    fn active(part: &str) -> FakeEnv {
        FakeEnv {
            part: part.to_string(),
            writes: Vec::new(),
            unreadable: false,
        }
    }
}

impl BootEnv for FakeEnv {
    fn get(&mut self, _name: &str) -> Result<String, boot::BootError> {
        if self.unreadable {
            return Err(boot::BootError::BootEnv(
                "fw_printenv: no environment".into(),
            ));
        }
        Ok(self.part.clone())
    }

    fn set(&mut self, name: &str, value: &str) -> Result<(), boot::BootError> {
        self.writes.push((name.to_string(), value.to_string()));
        if name == boot::BOOT_PART_ENV {
            self.part = value.to_string();
        }
        Ok(())
    }
}

type ExecCall = (Vec<String>, Vec<(String, String)>);

/// The runner: records the command and answers with a scripted result.
struct FakeExec {
    exit: i32,
    stdout: String,
    stderr: String,
    calls: Vec<ExecCall>,
}

impl FakeExec {
    fn exits(exit: i32) -> FakeExec {
        FakeExec {
            exit,
            stdout: String::new(),
            stderr: String::new(),
            calls: Vec::new(),
        }
    }
}

impl Executor for FakeExec {
    fn exec(
        &mut self,
        argv: &[String],
        env: &[(String, String)],
    ) -> Result<ExecOutput, SwupdateError> {
        self.calls.push((argv.to_vec(), env.to_vec()));
        Ok(ExecOutput {
            exit: self.exit,
            stdout: self.stdout.clone(),
            stderr: self.stderr.clone(),
        })
    }
}

fn swu() -> std::path::PathBuf {
    std::path::PathBuf::from("/data/ota/mdb/scootie-mdb-v1.2.3.swu")
}

#[test]
fn argv_is_exactly_one_local_install_into_the_named_collection() {
    assert_eq!(
        argv(&swu(), Collection::Copy1),
        vec![
            "-i".to_string(),
            "/data/ota/mdb/scootie-mdb-v1.2.3.swu".to_string(),
            "-e".to_string(),
            "stable,copy1".to_string(),
            "-v".to_string(),
            "-l".to_string(),
            "4".to_string(),
        ]
    );
    assert_eq!(argv(&swu(), Collection::Copy2)[3], "stable,copy2");
    // No `-n`: it is `--dry-run`, which would simulate the install. No batch,
    // no dynamic URL mode.
    assert!(!argv(&swu(), Collection::Copy1).contains(&"-n".to_string()));
    assert_eq!(argv(&swu(), Collection::Copy1).len(), 7);
}

#[test]
fn the_child_runs_with_its_scratch_on_data() {
    assert_eq!(
        environment(),
        vec![("TMPDIR".to_string(), "/data/ota/tmp".to_string())]
    );
}

#[test]
fn an_install_always_targets_the_inactive_collection() {
    // Active copy1 (mender_boot_part=2) -> the install must name copy2.
    let mut env = FakeEnv::active("2");
    let mut exec = FakeExec::exits(0);
    run(&mut exec, &mut env, &swu(), Component::Mdb, SourceKind::Cdn).unwrap();
    let (argv, child_env) = &exec.calls[0];
    assert_eq!(
        argv[3], "stable,copy2",
        "installed into the running slot: {argv:?}"
    );
    assert_eq!(child_env[0].0, "TMPDIR");
    // ... and the reverse.
    let mut env = FakeEnv::active("3");
    let mut exec = FakeExec::exits(0);
    run(&mut exec, &mut env, &swu(), Component::Mdb, SourceKind::Ble).unwrap();
    assert_eq!(exec.calls[0].0[3], "stable,copy1");
    // Starting an install never writes the boot environment itself.
    assert!(env.writes.is_empty(), "install must not flip the env");
}

#[test]
fn the_exit_status_is_reported_verbatim() {
    let mut env = FakeEnv::active("2");
    for exit in [0, 1, 2, 137] {
        let mut exec = FakeExec::exits(exit);
        let outcome = run(
            &mut exec,
            &mut env,
            &swu(),
            Component::Dbc,
            SourceKind::Peer,
        )
        .unwrap();
        assert_eq!(outcome.exit, exit);
        assert_eq!(outcome.succeeded(), exit == 0);
    }
}

#[test]
fn progress_tokens_are_parsed_and_other_lines_are_kept() {
    let mut exec = FakeExec::exits(0);
    exec.stdout = "Installing copy2\r42%\r100%\nInstalled from : /data/ota/mdb/x.swu\n".into();
    exec.stderr = "warning: range retry\n".into();
    let mut env = FakeEnv::active("2");
    let outcome = run(&mut exec, &mut env, &swu(), Component::Mdb, SourceKind::Cdn).unwrap();
    assert_eq!(
        outcome.phase_log,
        vec![
            Phase {
                line: "Installing copy2".into()
            },
            Phase { line: "42%".into() },
            Phase {
                line: "100%".into()
            },
            Phase {
                line: "Installed from : /data/ota/mdb/x.swu".into(),
            },
            Phase {
                line: "warning: range retry".into()
            },
        ]
    );
}

#[test]
fn an_unreadable_boot_environment_refuses_before_running_anything() {
    let mut env = FakeEnv::active("2");
    env.unreadable = true;
    let mut exec = FakeExec::exits(0);
    let err = run(&mut exec, &mut env, &swu(), Component::Mdb, SourceKind::Cdn).unwrap_err();
    assert!(matches!(err, SwupdateError::BootEnvironment(_)), "{err:?}");
    assert!(exec.calls.is_empty(), "swupdate ran without a known slot");
}

#[test]
fn a_non_zero_exit_never_flips_the_boot_environment() {
    let mut env = FakeEnv::active("2");
    let failed = Outcome {
        exit: 1,
        phase_log: Vec::new(),
        target: Some(Collection::Copy2),
    };
    assert!(!flip_if_success(&failed, &mut env).unwrap());
    assert!(
        env.writes.is_empty(),
        "a failed install flipped the env: {:?}",
        env.writes
    );
    assert_eq!(env.part, "2");

    // Exit 0 is the one and only trigger, flipping to the exact target written.
    let ok = Outcome {
        exit: 0,
        phase_log: Vec::new(),
        target: Some(Collection::Copy2),
    };
    assert!(flip_if_success(&ok, &mut env).unwrap());
    assert_eq!(
        env.writes,
        vec![
            (boot::BOOT_PART_HEX_ENV.to_string(), "3".to_string()),
            (boot::BOOT_PART_ENV.to_string(), "3".to_string()),
            (boot::BOOTCOUNT_ENV.to_string(), "0".to_string()),
            (boot::UPGRADE_AVAILABLE_ENV.to_string(), "1".to_string()),
        ]
    );
    assert_eq!(env.part, "3");
}

#[test]
fn exec_to_log_streams_output_to_disk_and_bounds_in_memory_summary() {
    let dir = std::env::temp_dir().join(format!("scootie-swupdate-log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log_path = dir.join("swupdate.log");
    // Emit 200 KiB of noisy lines plus one error line.
    let script = "i=0; while [ $i -lt 4000 ]; do echo \"chunk line $i padding padding padding padding\"; i=$((i+1)); done; echo \"ERROR: hash mismatch on slot\" >&2; exit 1";
    let out = exec_to_log(
        "/bin/sh",
        &["-c".to_string(), script.to_string()],
        &[],
        &log_path,
    )
    .expect("exec_to_log");
    assert_eq!(out.exit, 1);
    let full_size = std::fs::metadata(&log_path).expect("log file").len();
    assert!(
        full_size > 150_000,
        "full log should be on disk: {full_size}"
    );
    assert!(
        out.stdout.len() <= MAX_LOG_DIAG_BYTES,
        "in-memory summary must be bounded: {}",
        out.stdout.len()
    );
    assert!(
        out.stdout.contains("ERROR: hash mismatch on slot"),
        "interesting diagnostic line must survive bounding: {}",
        out.stdout
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_error_messages_are_non_empty() {
    for err in [
        SwupdateError::BootEnvironment("x".into()),
        SwupdateError::Missing("x".into()),
        SwupdateError::Spawn("x".into()),
        SwupdateError::Activate("x".into()),
    ] {
        assert!(!err.to_string().is_empty());
    }
}

#[test]
fn read_bounded_log_truncates_multibyte_utf8_at_char_boundary() {
    let dir = std::env::temp_dir().join(format!(
        "scootie-swupdate-utf8-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("swupdate.log");
    // 511 ASCII bytes + a 3-byte UTF-8 char puts byte 512 inside the character.
    let mut payload = vec![b'a'; 511];
    payload.extend_from_slice("€".as_bytes());
    payload.push(b'\n');
    // Also include invalid bytes that `from_utf8_lossy` turns into 3-byte U+FFFD.
    payload.extend_from_slice(&vec![b'b'; 511]);
    payload.push(0xFF);
    payload.push(b'\n');
    std::fs::write(&log, &payload).unwrap();

    let diag = read_bounded_log(&log);
    assert!(!diag.is_empty());
    for line in diag.lines() {
        assert!(
            line.len() <= 512,
            "truncated line exceeded 512 bytes: {}",
            line.len()
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
