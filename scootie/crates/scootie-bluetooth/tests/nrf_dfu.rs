//! The streamed nRF DFU zip: size and
//! SHA-256 are enforced while the staging file is written, and only a verified
//! image is handed to the serial updater (no hardware here).

use std::path::{Path, PathBuf};

use scootie_bluetooth::ble_cbor::{self, Value};
use scootie_bluetooth::bulk::{encode_data_frame, Ota};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::ota::{self, Component};
use sha2::{Digest, Sha256};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!(
            "scootie-nrf-dfu-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct FakeHost {
    installed: Vec<(Component, PathBuf)>,
}

impl ota::Host for FakeHost {
    fn send_status(&mut self, _payload: &[u8]) {}
    fn set_inhibitor(&mut self) {}
    fn clear_inhibitor(&mut self) {}
    fn installed_version(&mut self, _component: Component) -> String {
        String::new()
    }
    fn supports_component(&mut self, _component: Component) -> bool {
        true
    }
    fn install(&mut self, component: Component, path: &Path) -> Result<(), String> {
        self.installed.push((component, path.to_path_buf()));
        Ok(())
    }
    fn install_error(&mut self, _component: Component) -> Option<String> {
        None
    }
    fn publish_status(&mut self, _status: &ota::Status) {}
}

fn sha(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

fn start(ota: &mut Ota, host: &mut FakeHost, size: usize, sha256: Vec<u8>) -> u32 {
    let response = ota
        .start(
            &ble_cbor::map([
                ("component", Value::Text("nrf".into())),
                ("size", Value::U64(size as u64)),
                ("sha256", Value::Bytes(sha256)),
                ("bundle_id", Value::Text("dfu-test".into())),
            ]),
            0,
            host,
        )
        .expect("ota.start nrf");
    response.u64_field("session").expect("session id") as u32
}

fn stream(ota: &mut Ota, host: &mut FakeHost, session: u32, image: &[u8], chunk: usize) {
    for (index, part) in image.chunks(chunk).enumerate() {
        let frame = encode_data_frame(session, (index * chunk) as u64, part);
        ota.on_data(&frame, 0, host).expect("stream frame");
    }
}

#[test]
fn a_verified_nrf_image_is_staged_and_handed_to_the_serial_updater() {
    let tmp = TempDir::new("ok");
    let mut ota = Ota::new(tmp.path());
    let mut host = FakeHost::default();
    let image = b"not-a-real-dfu-zip-but-the-bytes-are-checked";
    let session = start(&mut ota, &mut host, image.len(), sha(image));
    stream(&mut ota, &mut host, session, image, 8);

    let done = ota
        .complete(
            &ble_cbor::map([("session", Value::U64(session as u64))]),
            0,
            &mut host,
        )
        .expect("complete");
    assert_eq!(done.text_field("status"), Some("installing"));
    let (component, path) = host.installed.first().expect("handoff");
    assert_eq!(*component, Component::Nrf);
    assert_eq!(std::fs::read(path).unwrap(), image, "staged bytes");
    assert!(path.extension().is_some_and(|e| e == "zip"), "{path:?}");
    assert!(
        !tmp.path().join(format!("nrf-dfu-{session}.part")).exists(),
        "the partial is published, not left behind"
    );
}

#[test]
fn a_sha_mismatch_is_refused_and_the_image_discarded() {
    let tmp = TempDir::new("bad");
    let mut ota = Ota::new(tmp.path());
    let mut host = FakeHost::default();
    let image = b"corrupted-on-the-way";
    let session = start(&mut ota, &mut host, image.len(), sha(b"expected-image"));
    stream(&mut ota, &mut host, session, image, 4);

    let failure = ota.complete(
        &ble_cbor::map([("session", Value::U64(session as u64))]),
        0,
        &mut host,
    );
    assert_eq!(failure, Err(E_INTEGRITY));
    assert!(host.installed.is_empty(), "nothing reaches the updater");
    assert!(
        !tmp.path().join(format!("nrf-dfu-{session}.part")).exists(),
        "the rejected image is removed"
    );
}

#[test]
fn a_short_stream_is_refused_at_complete() {
    let tmp = TempDir::new("short");
    let mut ota = Ota::new(tmp.path());
    let mut host = FakeHost::default();
    let image = b"0123456789";
    let session = start(&mut ota, &mut host, image.len(), sha(image));
    stream(&mut ota, &mut host, session, &image[..4], 4);

    let failure = ota.complete(
        &ble_cbor::map([("session", Value::U64(session as u64))]),
        0,
        &mut host,
    );
    assert_eq!(failure, Err(E_INVALID));
    assert!(host.installed.is_empty());
}
