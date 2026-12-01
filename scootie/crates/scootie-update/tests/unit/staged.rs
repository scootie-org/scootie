use super::*;

struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "scootie-staged-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        Scratch(dir)
    }

    fn dir(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn swus(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|p| p.to_string()).collect()
}

#[test]
fn listing_keeps_installable_swus_only() {
    let scratch = Scratch::new("list");
    for name in [
        "scootie-mdb-v1.2.3.swu",
        "scootie-mdb-v1.2.4.full.swu",
        "scootie-mdb-v1.2.5.swu.part",
        "notes.txt",
        "scootie-mdb-v1.2.3.img.zck",
    ] {
        fs::write(scratch.0.join(name), b"x").expect("write");
    }
    fs::create_dir(scratch.0.join("nested.swu")).expect("dir");
    let dir = scratch.dir();
    assert_eq!(
        list(&dir).unwrap(),
        swus(&[
            &format!("{dir}/scootie-mdb-v1.2.3.swu"),
            &format!("{dir}/scootie-mdb-v1.2.4.full.swu"),
        ])
    );
    // A dir that does not exist yet is empty, never an error.
    assert_eq!(list("/nonexistent/scootie-ota").unwrap(), Vec::<String>::new());
}

#[test]
fn nothing_newer_is_a_noop() {
    let staged = swus(&[
        "/ota/scootie-mdb-v1.2.3.swu",
        "/ota/scootie-mdb-v1.2.2.swu",
    ]);
    assert_eq!(plan("v1.2.3", &staged).unwrap(), StagedPlan::Noop);
    // A running version alone (nothing staged) is the same Noop.
    assert_eq!(plan("v1.2.3", &[]).unwrap(), StagedPlan::Noop);
}

#[test]
fn exactly_one_newer_swu_is_installed_with_its_tag() {
    let staged = swus(&[
        "/ota/scootie-mdb-v1.2.3.swu",
        "/ota/scootie-mdb-v1.2.4.full.swu",
    ]);
    assert_eq!(
        plan("v1.2.3", &staged).unwrap(),
        StagedPlan::Full {
            artifact: "/ota/scootie-mdb-v1.2.4.full.swu".into(),
            version: "v1.2.4".into(),
        }
    );
    // The tag, not the filename, is what the install publishes.
    assert_eq!(
        plan("1.2.3", &swus(&["/ota/scootie-mdb-v2.0.0.swu"])).unwrap(),
        StagedPlan::Full {
            artifact: "/ota/scootie-mdb-v2.0.0.swu".into(),
            version: "v2.0.0".into(),
        }
    );
}

#[test]
fn two_newer_images_refuse_the_whole_set() {
    let staged = swus(&[
        "/ota/scootie-mdb-v1.2.4.swu",
        "/ota/scootie-mdb-v1.2.5.full.swu",
    ]);
    let err = plan("v1.2.3", &staged).unwrap_err();
    assert_eq!(err.code(), "staged-updates-refused");
    assert!(err.to_string().contains("ambiguous"), "{err}");
}

#[test]
fn other_channels_and_unparsable_names_are_ignored() {
    let staged = swus(&[
        "/ota/scootie-mdb-v1.2.4.swu",
        "/ota/scootie-mdb-nightly-20260101-a.swu",
        "/ota/bootstrap.swu",
    ]);
    assert_eq!(
        plan("v1.2.3", &staged).unwrap(),
        StagedPlan::Full {
            artifact: "/ota/scootie-mdb-v1.2.4.swu".into(),
            version: "v1.2.4".into(),
        }
    );
    // A foreign image can never be the only thing installed.
    assert_eq!(
        plan("v1.2.3", &swus(&["/ota/scootie-mdb-nightly-20260101-a.swu"])).unwrap(),
        StagedPlan::Noop
    );
}

#[test]
fn an_unknown_running_version_refuses() {
    let err = plan("  ", &swus(&["/ota/scootie-mdb-v1.2.4.swu"])).unwrap_err();
    assert_eq!(err.code(), "no-running-version");
    assert_eq!(
        plan("", &[]).unwrap_err().code(),
        "no-running-version"
    );
}
