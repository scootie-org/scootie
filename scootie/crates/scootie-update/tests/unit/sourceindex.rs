use std::process::Command;

use crate::zckplan;

use super::*;

/// One newc member: the 110-byte header, the NUL-terminated name, 4-byte
/// padding on both name and data. The same layout `tools/release-publish.py`
/// writes for a published `.swu`.
fn newc(name: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let field = |out: &mut Vec<u8>, value: usize| {
        out.extend_from_slice(format!("{value:08x}").as_bytes());
    };
    out.extend_from_slice(b"070701");
    for _ in 0..6 {
        field(&mut out, 0); // ino, mode, uid, gid, nlink, mtime
    }
    field(&mut out, data.len());
    field(&mut out, 0); // devmajor
    field(&mut out, 0); // devminor
    field(&mut out, 0); // rdevmajor
    field(&mut out, 0); // rdevminor
    field(&mut out, name.len() + 1);
    field(&mut out, 0); // check
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out
}

fn swu(tag: &str, members: &[(&str, &[u8])]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ota-sourceindex-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    // Each test gets its own file: the tests run in parallel in one process.
    let path = dir.join(format!("{tag}.swu"));
    let mut bytes = Vec::new();
    for (name, data) in members {
        bytes.extend_from_slice(&newc(name, data));
    }
    bytes.extend_from_slice(&newc("TRAILER!!!", &[]));
    fs::write(&path, bytes).unwrap();
    path
}

#[test]
fn returns_the_slot_ext4_member_and_skips_the_description() {
    let description = b"software = { };";
    let header = b"\0ZHR1not really a header";
    let path = swu(
        "delta",
        &[("sw-description", description), ("slot.ext4", header)],
    );
    assert_eq!(
        header_from_swu(&path).unwrap().as_deref(),
        Some(&header[..])
    );
    fs::remove_file(path).unwrap();
}

#[test]
fn a_full_swu_has_a_compressed_image_not_a_header_member_name() {
    // The full SWU's member is `slot.ext4.zst`; asking for the header must
    // report absence rather than hand back the compressed image.
    let path = swu(
        "full",
        &[
            ("sw-description", b"software = { };"),
            ("slot.ext4.zst", b"zstd"),
        ],
    );
    assert_eq!(header_from_swu(&path).unwrap(), None);
    fs::remove_file(path).unwrap();
}

#[test]
fn a_truncated_archive_is_an_error_not_an_empty_answer() {
    let dir = std::env::temp_dir().join(format!("ota-sourceindex-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("truncated.swu");
    // A header that promises 64 bytes of data, cut off inside that data.
    let mut bytes = newc("slot.ext4", &[7u8; 64]);
    bytes.truncate(bytes.len() - 16);
    fs::write(&path, bytes).unwrap();
    assert!(header_from_swu(&path).is_err());
    fs::remove_file(path).unwrap();
}

/// `$ZCK`, the zchunk build under `/tmp`, or `zck` on `PATH` — the same
/// discovery `tests/real_zck.rs` uses.
fn zck_binary() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("ZCK") {
        return Some(PathBuf::from(path));
    }
    let candidate = PathBuf::from("/tmp/zchunk-build/prefix/bin/zck");
    if candidate.is_file() {
        return Some(candidate);
    }
    Command::new("zck")
        .arg("--version")
        .output()
        .ok()
        .map(|_| PathBuf::from("zck"))
}

#[test]
fn indexes_a_slot_into_a_detached_header() {
    let Some(zck) = zck_binary() else {
        panic!("SKIP-REASON: no zchunk `zck` binary (checked $ZCK, /tmp/zchunk-build/prefix/bin/zck and PATH)");
    };
    // The indexer must use the same tool as the publisher; this test points it
    // at the one that was found (including its sibling `lib/` dir for libzck).
    std::env::set_var(
        "PATH",
        format!(
            "{}:{}",
            zck.parent().unwrap().display(),
            std::env::var("PATH").unwrap_or_default()
        ),
    );
    if let Some(lib) = zck.parent().and_then(|p| p.parent()).map(|p| p.join("lib")) {
        if lib.is_dir() {
            let existing = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
            let next = if existing.is_empty() {
                lib.display().to_string()
            } else {
                format!("{}:{existing}", lib.display())
            };
            std::env::set_var("LD_LIBRARY_PATH", next);
        }
    }
    let dir = std::env::temp_dir().join(format!("ota-sourceindex-ensure-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let slot = dir.join("slot.ext4");
    // 1 MiB of non-repeating content: enough for several chunks.
    let mut state = 0x1234_5678_9abc_def0u64;
    let mut bytes = Vec::with_capacity(1 << 20);
    while bytes.len() < (1 << 20) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    fs::write(&slot, &bytes).unwrap();
    let index = dir.join("source.zhr");
    let scratch = dir.join("source.zck.tmp");

    let tool = zck_binary().expect("zck");
    let tool = tool.to_str().unwrap().to_string();

    let idle = std::sync::atomic::AtomicBool::new(false);
    assert!(ensure_at(&tool, &index, &scratch, &slot, &idle).unwrap());

    // The reference: the same tool with the indexer's own flags, whose header the
    // index must be byte for byte (bar the detached lead, which is this file's
    // whole point). Uncompressed chunks: on the MDB zstd costs minutes for data
    // that is thrown away.
    let reference = dir.join("reference.zck");
    let status = Command::new(&tool)
        .args([
            "-u",
            "--chunk-hash-type",
            "sha256",
            "--compression-format=none",
            "-o",
        ])
        .arg(&reference)
        .arg(&slot)
        .status()
        .expect("run zck");
    assert!(status.success());
    // `header_len_of`, not `Plan::open`: the latter refuses a non-zstd body,
    // which is exactly what an uncompressed source index is.
    let reference_len = zckplan::header_len_of(&reference).expect("reference header");
    let reference_bytes = fs::read(&reference).unwrap();
    let expected = &reference_bytes[..reference_len as usize];

    let header = fs::read(&index).unwrap();
    assert_eq!(
        &header[..5],
        b"\0ZHR1",
        "a detached-header lead is required"
    );
    assert_eq!(
        &header[5..],
        &expected[5..],
        "not the zck header of this slot"
    );
    assert!(expected.len() > 1024, "expected a real header");
    assert!(!scratch.exists(), "the scratch .zck must be removed");
    // Second call is a no-op and keeps the file.
    let before = fs::metadata(&index).unwrap().modified().unwrap();
    assert!(ensure_at(&tool, &index, &scratch, &slot, &idle).unwrap());
    assert_eq!(before, fs::metadata(&index).unwrap().modified().unwrap());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_index_tool_is_not_an_error() {
    // No `zck` on PATH is the "image without zchunk-bin" case: the install
    // indexes the source itself, and the service must not fail.
    let dir = std::env::temp_dir().join(format!("ota-sourceindex-notool-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let slot = dir.join("slot.ext4");
    fs::write(&slot, b"not really a slot").unwrap();
    let index = dir.join("source.zhr");
    let scratch = dir.join("source.zck.tmp");
    let idle = std::sync::atomic::AtomicBool::new(false);
    // An absolute path that cannot exist: no PATH games (tests share the env).
    let result = ensure_at("/nonexistent/zck", &index, &scratch, &slot, &idle);
    assert!(!result.unwrap());
    assert!(!index.exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_install_makes_the_indexer_stand_down() {
    // A tool that would take seconds: the install flag must kill it, leave no
    // scratch behind and report "no index" rather than an error.
    let dir = std::env::temp_dir().join(format!("ota-sourceindex-cancel-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let tool = dir.join("slow-zck");
    fs::write(&tool, "#!/bin/sh\nsleep 30\nexit 0\n").unwrap();
    std::process::Command::new("chmod")
        .args(["+x", tool.to_str().unwrap()])
        .status()
        .unwrap();
    let slot = dir.join("slot.ext4");
    fs::write(&slot, b"whatever").unwrap();
    let index = dir.join("source.zhr");
    let scratch = dir.join("source.zck.tmp");
    fs::write(&scratch, b"partial").unwrap();

    let busy = std::sync::atomic::AtomicBool::new(true);
    let started = std::time::Instant::now();
    let result = ensure_at(tool.to_str().unwrap(), &index, &scratch, &slot, &busy).unwrap();
    assert!(!result);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert!(!index.exists());
    assert!(
        !scratch.exists(),
        "the abandoned scratch file must be removed"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// The index is published only once the slot is proven running: `store_at`
/// writes exactly those bytes and `clear_at` removes them (and tolerates an
/// absent file). The service calls `clear_at` at install success and `store_at`
/// at commit, so this is the byte-level half of that contract.
#[test]
fn publish_and_drop_use_the_given_path() {
    let dir = std::env::temp_dir().join(format!("ota-index-publish-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let index = dir.join("source.zhr");
    let header: Vec<u8> = (0..64u8).collect();

    store_at(&index, &header).unwrap();
    assert_eq!(fs::read(&index).unwrap(), header);

    // Writing replaces, never appends.
    store_at(&index, &[0xAA; 8]).unwrap();
    assert_eq!(fs::read(&index).unwrap(), vec![0xAA; 8]);

    clear_at(&index);
    assert!(!index.exists(), "clear_at must remove the index");
    clear_at(&index); // absent is not an error

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn is_delta_swu_distinguishes_delta_and_raw_descriptions() {
    let delta = swu(
        "delta-desc",
        &[
            (
                "sw-description",
                b"software = {\n  images: ({ type = \"delta\"; url = \"http://127.0.0.1:9180/current.zck\"; });\n};\n",
            ),
            ("slot.ext4", b"\0ZHR1header"),
        ],
    );
    assert!(is_delta_swu(&delta));
    fs::remove_file(delta).unwrap();

    let raw = swu(
        "raw-desc",
        &[
            (
                "sw-description",
                b"software = {\n  images: ({ type = \"raw\"; compressed = \"zstd\"; });\n};\n",
            ),
            ("slot.ext4.zst", b"zstd"),
        ],
    );
    assert!(!is_delta_swu(&raw));
    fs::remove_file(raw).unwrap();
}

#[test]
fn pending_index_persists_promotes_and_clears_atomically() {
    let dir = std::env::temp_dir().join(format!("ota-index-pending-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let index = dir.join("source.zhr");
    let header = b"\0ZHR1persisted-across-reboot";

    store_pending_at(&index, header).unwrap();
    assert!(!index.exists());
    assert!(pending_path(&index).is_file());

    assert!(promote_pending_at(&index).unwrap());
    assert!(!pending_path(&index).exists());
    assert_eq!(fs::read(&index).unwrap(), header);

    // Second promote is a no-op returning false.
    assert!(!promote_pending_at(&index).unwrap());

    // clear_pending_at removes pending without touching active source.zhr.
    store_pending_at(&index, b"next").unwrap();
    clear_pending_at(&index);
    assert!(!pending_path(&index).exists());
    assert_eq!(fs::read(&index).unwrap(), header);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ensure_at_does_not_resurrect_index_cleared_mid_run() {
    let dir = std::env::temp_dir().join(format!("ota-index-race-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    // A fake zck that sleeps briefly, then exits 0 after writing a minimal ZCK1 header.
    let tool = dir.join("race-zck");
    let script = "#!/bin/sh\nsleep 0.4\nexit 0\n";
    fs::write(&tool, script).unwrap();
    Command::new("chmod")
        .args(["+x", tool.to_str().unwrap()])
        .status()
        .unwrap();
    let slot = dir.join("slot.ext4");
    fs::write(&slot, b"slot").unwrap();
    let index = dir.join("source.zhr");
    let scratch = dir.join("source.zck.tmp");
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    let index_bg = index.clone();
    let active_bg = std::sync::Arc::clone(&active);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        clear_at(&index_bg);
        let _ = active_bg;
    });
    let res = ensure_at(tool.to_str().unwrap(), &index, &scratch, &slot, &active).unwrap();
    handle.join().unwrap();
    assert!(!res, "ensure_at must abort when clear_at ran mid-indexing");
    assert!(!index.exists(), "cleared index must not be resurrected");
    let _ = fs::remove_dir_all(&dir);
}
