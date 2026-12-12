//! `scootie-harness` CLI — the integration behaviour-scenario runner.
//!
//! ```text
//! scootie-harness [--list] [--record PATH] [--base-dir DIR]
//!                 [--broker-bin PATH] [--self-test] [<scenario-id>...]
//! ```
//!
//! Default: run every **corpus** scenario (self-tests excluded).
//! Exit codes: 0 all passed, 1 a scenario failed, 2 usage error, 3 blocked
//! (environment/hardware prerequisite absent — never a pass).

use std::path::PathBuf;
use std::process::exit;

use scootie_harness::run::{record_text, run_scenario, write_records, Outcome, RunOpts, RunRecord};
use scootie_harness::{default_base_dir, find, scenarios, unique_run_dir};

fn usage() -> ! {
    eprintln!(
        "usage: scootie-harness [--list] [--record PATH]\n\
         \x20                  [--base-dir DIR] [--broker-bin PATH] [--self-test] [<scenario-id>...]\n\
         \n\
         default: every corpus scenario.\n\
         exit: 0 passed, 1 failed, 2 usage, 3 blocked (environment absent)"
    );
    exit(2);
}

fn main() {
    let mut list = false;
    let mut self_test = false;
    let mut record: Option<PathBuf> = None;
    let mut base_dir = default_base_dir();
    let mut broker_bin: Option<PathBuf> = None;
    let mut ids: Vec<String> = Vec::new();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--list" => list = true,
            "--self-test" => self_test = true,
            "--record" if i + 1 < args.len() => {
                record = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--base-dir" if i + 1 < args.len() => {
                base_dir = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--broker-bin" if i + 1 < args.len() => {
                broker_bin = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "-h" | "--help" => usage(),
            other if other.starts_with('-') => {
                eprintln!("unknown flag {other:?}");
                usage();
            }
            other => ids.push(other.to_string()),
        }
        i += 1;
    }

    if list {
        for s in scenarios() {
            println!(
                "{:<26} {:<3} {:<2} {:<9} {}",
                s.id,
                s.layer.as_str(),
                s.hw.as_str(),
                if s.corpus { "corpus" } else { "self-test" },
                s.title
            );
        }
        return;
    }

    let opts = RunOpts {
        // One scratch root per invocation: two harness processes MUST NOT share a
        // per-scenario `bus.sock` (the start-up race that made the corpus flaky).
        base_dir: unique_run_dir(&base_dir),
        broker_bin,
    };

    let selected: Vec<&'static scootie_harness::Scenario> = if !ids.is_empty() {
        let mut v = Vec::new();
        for id in &ids {
            match find(id) {
                Some(s) => v.push(s),
                None => {
                    eprintln!("unknown scenario id {id:?}; try --list");
                    exit(2);
                }
            }
        }
        v
    } else if self_test {
        scenarios().iter().filter(|s| !s.corpus).collect()
    } else {
        scenarios().iter().filter(|s| s.corpus).collect()
    };

    let mut records: Vec<RunRecord> = selected.iter().map(|s| run_scenario(s, &opts)).collect();

    for r in &records {
        print!("{}", record_text(r));
    }

    if let Some(path) = record {
        if let Err(e) = write_records(&path, &records) {
            eprintln!("failed to write record {}: {e}", path.display());
            exit(2);
        }
        eprintln!("record written to {}", path.display());
    }

    let failed = records
        .iter()
        .any(|r| matches!(r.result, Outcome::Failed(_)));
    let blocked = records
        .iter()
        .any(|r| matches!(r.result, Outcome::Blocked(_)));
    records.clear();
    if failed {
        exit(1);
    }
    if blocked {
        exit(3);
    }
    exit(0);
}
