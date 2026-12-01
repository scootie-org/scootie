use super::*;

/// A minimal transport that relies on trait defaults: every defaulted method
/// must fall through honestly, never returning a fabricated success.
struct BareTransport;

impl UpdateTransport for BareTransport {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        Ok(ReleaseIndex::default())
    }
    fn local_file_size(&mut self, _path: &str) -> Result<Option<u64>, DeviceError> {
        Ok(None)
    }
    fn download_open(&mut self, _u: &str, _d: &str, _r: u64) -> Result<u64, DeviceError> {
        unreachable!()
    }
    fn download_step(&mut self, _u: &str, _m: u64) -> Result<(u64, bool), DeviceError> {
        unreachable!()
    }
    fn verify_sha256(&mut self, _p: &str, _e: &str) -> Result<(), DeviceError> {
        unreachable!()
    }
    fn install(&mut self, _a: &str, _s: crate::swupdate::SourceKind) -> Result<(), DeviceError> {
        unreachable!()
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        Ok(UpdateState::default())
    }
    fn commit(&mut self, _v: &str) -> Result<(), DeviceError> {
        unreachable!()
    }
    fn rollback(&mut self) -> Result<(), DeviceError> {
        unreachable!()
    }
    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        Ok(true)
    }
    fn boot_write(&mut self) -> Result<(), DeviceError> {
        unreachable!()
    }
}

fn assert_missing(err: DeviceError, method: &str) {
    match err {
        DeviceError::Missing(m) if m.starts_with(method) => {}
        other => panic!("{method}: want honest Missing, got {other:?}"),
    }
}

#[test]
fn new_seam_defaults_refuse_honestly() {
    let mut t = BareTransport;
    assert_missing(t.list_staged("/data/ota/mdb").unwrap_err(), "list_staged");
    assert_missing(t.observe_install().unwrap_err(), "observe_install");
    assert_missing(t.read_boot_id().unwrap_err(), "read_boot_id");
    assert_missing(
        t.probe_gate(&crate::config::ServiceConfig::default())
            .unwrap_err(),
        "probe_gate",
    );
}
