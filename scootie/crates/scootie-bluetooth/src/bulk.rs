//! BULK and OTA sessions.
//!
//! BULK data frames are `u32 session | u64 offset | bytes`. File sessions walk
//! a validated relative path under one of three roots with `O_NOFOLLOW` at every
//! component, resume a matching `.part`, and publish with `renameat2`. OTA is a
//! thin adapter over the existing [`crate::ota::Receiver`]; the wire framing is
//! the new one, the receiver's buffers, sidecar and SHA-256 stay unchanged.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use rustix::fs::{self as rfs, AtFlags, Dir, FileType, Mode, OFlags, RenameFlags};
use sha2::{Digest, Sha256};

use crate::ble_cbor::Value;
use crate::consts::*;
use crate::ota;
use crate::ota::types as otap;

/// Data-frame header: session id and offset.
pub const DATA_HEADER: usize = 12;
/// 4 GiB per file.
pub const MAX_FILE_SIZE: u64 = 4 << 30;
/// Concurrent partial uploads.
pub const MAX_PARTIALS: usize = 32;
const FILE_MODE: Mode = Mode::RUSR.union(Mode::WUSR);

/// `chunk = 4096` when a whole chunk and its header fit one message, else
/// `max_fragment - 12`.
pub fn chunk_size(max_fragment: u16) -> u16 {
    if max_fragment as usize >= MAX_CHUNK + DATA_HEADER {
        MAX_CHUNK as u16
    } else {
        max_fragment.saturating_sub(DATA_HEADER as u16).max(1)
    }
}

/// The preferred chunk: 4096 bytes.
pub const MAX_CHUNK: usize = 4096;

/// Path validation: no leading `/`, no empty/`.`/`..` component, no NUL,
/// each component ≤ 255 bytes, total ≤ 1024 bytes. Empty means the root.
pub fn valid_path(path: &str) -> bool {
    if path.len() > 1024 || path.starts_with('/') || path.contains('\0') {
        return false;
    }
    if path.is_empty() {
        return true;
    }
    path.split('/')
        .all(|c| !c.is_empty() && c != "." && c != ".." && c.len() <= 255)
}

fn encode_path(path: &str) -> Vec<String> {
    if path.is_empty() {
        Vec::new()
    } else {
        path.split('/').map(|c| c.to_string()).collect()
    }
}

/// One filesystem root (`logs`, `inbox`, `data`).
#[derive(Clone, Debug)]
pub struct Root {
    pub name: &'static str,
    pub dir: PathBuf,
    pub writable: bool,
}

/// A file session.
struct FileSession {
    kind: Kind,
    root: &'static str,
    path: String,
    size: u64,
    sha256: [u8; 32],
    intent: Intent,
    /// Bytes transferred so far (write) or read (read).
    offset: u64,
    chunk: u16,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Read,
    Write,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    Create,
    Replace,
}

/// The BULK side: file sessions under the configured roots.
pub struct Bulk {
    roots: BTreeMap<&'static str, Root>,
    sessions: BTreeMap<u32, FileSession>,
    next_session: u32,
    chunk: u16,
}

impl Bulk {
    pub fn new(roots: Vec<Root>, max_fragment: u16) -> Bulk {
        let roots = roots.into_iter().map(|r| (r.name, r)).collect();
        Bulk {
            roots,
            sessions: BTreeMap::new(),
            next_session: 1,
            chunk: chunk_size(max_fragment),
        }
    }

    pub fn set_max_fragment(&mut self, max_fragment: u16) {
        self.chunk = chunk_size(max_fragment);
    }

    pub fn chunk(&self) -> u16 {
        self.chunk
    }

    /// A session is live; OTA refuses to start while it is.
    pub fn busy(&self) -> bool {
        !self.sessions.is_empty()
    }

    pub fn disconnect(&mut self) {
        self.sessions.clear();
    }

    fn root(&self, name: &str) -> Result<Root, u16> {
        self.roots.get(name).cloned().ok_or(E_INVALID)
    }

    /// `files.list`: one page of 32 entries, `next` only when more exist.
    pub fn list(&self, p: &Value) -> Result<Value, u16> {
        let root_name = p.text_field("root").ok_or(E_INVALID)?;
        let path = p.text_field("path").unwrap_or("");
        if !valid_path(path) {
            return Err(E_INVALID);
        }
        let cursor = p.u32_field("cursor").unwrap_or(0);
        let root = self.root(root_name)?;
        let dir_fd = open_dir(&root.dir, &encode_path(path))?;
        let dir = Dir::read_from(&dir_fd).map_err(|_| E_UNAVAILABLE)?;
        let mut entries: Vec<(String, bool, u64, u64)> = Vec::new();
        let mut count = 0usize;
        for entry in dir {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let Ok(name) = name.to_str() else { continue };
            if name == "." || name == ".." || name.ends_with(".part") {
                continue;
            }
            count += 1;
            if count > 4096 {
                break;
            }
            let Ok(stat) = rfs::statat(&dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) else {
                continue;
            };
            let kind = FileType::from_raw_mode(stat.st_mode);
            let is_dir = kind == FileType::Directory;
            if !is_dir && kind != FileType::RegularFile {
                continue;
            }
            entries.push((
                name.to_string(),
                is_dir,
                if is_dir { 0 } else { stat.st_size as u64 },
                stat.st_mtime,
            ));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let start = cursor as usize;
        let page: Vec<Value> = entries
            .iter()
            .skip(start)
            .take(PAGE_MAX)
            .map(|(name, dir, size, mtime)| {
                crate::ble_cbor::map([
                    ("name", Value::Text(name.clone())),
                    ("dir", Value::Bool(*dir)),
                    ("size", Value::U64(*size)),
                    ("mtime", Value::U64(*mtime)),
                ])
            })
            .collect();
        let mut out = vec![(Value::Text("entries".into()), Value::Array(page))];
        if start + PAGE_MAX < entries.len() {
            out.push((
                Value::Text("next".into()),
                Value::U64((start + PAGE_MAX) as u64),
            ));
        }
        Ok(Value::Map(out))
    }

    /// `files.stat`.
    pub fn stat(&self, p: &Value) -> Result<Value, u16> {
        let root_name = p.text_field("root").ok_or(E_INVALID)?;
        let path = p.text_field("path").ok_or(E_INVALID)?;
        if !valid_path(path) || path.is_empty() {
            return Err(E_INVALID);
        }
        let root = self.root(root_name)?;
        let comps = encode_path(path);
        let (dir_fd, name) = open_parent(&root.dir, &comps)?;
        let file = open_file(&dir_fd, &name, OFlags::RDONLY | OFlags::NOFOLLOW)?;
        let stat = rfs::fstat(&file).map_err(|_| E_UNAVAILABLE)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(E_INVALID);
        }
        let sha = hash_file(&file)?;
        Ok(crate::ble_cbor::map([
            ("size", Value::U64(stat.st_size as u64)),
            ("sha256", Value::Bytes(sha.to_vec())),
            ("mtime", Value::U64(stat.st_mtime as u64)),
        ]))
    }

    /// `files.open_read`.
    pub fn open_read(&mut self, p: &Value) -> Result<Value, u16> {
        let root_name = p.text_field("root").ok_or(E_INVALID)?;
        let path = p.text_field("path").ok_or(E_INVALID)?;
        if !valid_path(path) || path.is_empty() {
            return Err(E_INVALID);
        }
        let root = self.root(root_name)?;
        // `data` reads are refused while another session writes a `.part`.
        if root_name == "data"
            && self
                .sessions
                .values()
                .any(|s| s.kind == Kind::Write && s.root == "data" && s.path == path)
        {
            return Err(E_CONFLICT);
        }
        let comps = encode_path(path);
        let (dir_fd, name) = open_parent(&root.dir, &comps)?;
        let file = open_file(&dir_fd, &name, OFlags::RDONLY | OFlags::NOFOLLOW)?;
        let stat = rfs::fstat(&file).map_err(|_| E_UNAVAILABLE)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(E_INVALID);
        }
        let sha = hash_file(&file)?;
        let id = self.alloc_session();
        self.sessions.insert(
            id,
            FileSession {
                kind: Kind::Read,
                root: root.name,
                path: path.to_string(),
                size: stat.st_size as u64,
                sha256: sha,
                intent: Intent::Replace,
                offset: 0,
                chunk: self.chunk,
            },
        );
        Ok(crate::ble_cbor::map([
            ("session", Value::U64(id as u64)),
            ("size", Value::U64(stat.st_size as u64)),
            ("sha256", Value::Bytes(sha.to_vec())),
            ("chunk", Value::U64(self.chunk as u64)),
        ]))
    }

    /// `files.open_write`, resuming a matching `.part`.
    pub fn open_write(&mut self, p: &Value) -> Result<Value, u16> {
        let root_name = p.text_field("root").ok_or(E_INVALID)?;
        let path = p.text_field("path").ok_or(E_INVALID)?;
        let size = p.u64_field("size").ok_or(E_INVALID)?;
        let sha = p.bytes_field("sha256").ok_or(E_INVALID)?;
        let intent = match p.text_field("intent") {
            Some("create") => Intent::Create,
            Some("replace") => Intent::Replace,
            _ => return Err(E_INVALID),
        };
        if size > MAX_FILE_SIZE || sha.len() != 32 || !valid_path(path) || path.is_empty() {
            return Err(E_INVALID);
        }
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(sha);
        let root = self.root(root_name)?;
        if !root.writable {
            return Err(E_DENIED);
        }
        if self
            .sessions
            .values()
            .filter(|s| s.kind == Kind::Write)
            .count()
            >= MAX_PARTIALS
        {
            return Err(E_NO_SPACE);
        }
        let comps = encode_path(path);
        let (dir_fd, name) = open_parent(&root.dir, &comps)?;
        // A symlink at the target name is refused outright; it is never
        // followed and never replaced.
        if let Ok(stat) = rfs::statat(&dir_fd, &name, AtFlags::SYMLINK_NOFOLLOW) {
            if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink {
                return Err(E_DENIED);
            }
            // `create` over an existing target is a conflict up front.
            if intent == Intent::Create {
                return Err(E_CONFLICT);
            }
        }
        let part = format!("{name}.part");
        let sidecar = format!("{name}.part.json");
        let identity = identity(size, &sha256);
        // The sidecar sits next to the part in the resolved directory.
        let resume = open_file(&dir_fd, &sidecar, OFlags::RDONLY | OFlags::NOFOLLOW)
            .ok()
            .map(|mut f| {
                let mut text = String::new();
                f.read_to_string(&mut text).is_ok() && text == identity
            })
            .unwrap_or(false);
        let mut offset = 0u64;
        if resume {
            if let Ok(stat) = rfs::statat(&dir_fd, &part, AtFlags::SYMLINK_NOFOLLOW) {
                offset = (stat.st_size as u64).min(size);
                offset -= offset % self.chunk as u64;
            }
        }
        let flags = if resume {
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW
        } else {
            OFlags::RDWR | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW
        };
        let mut file = open_file(&dir_fd, &part, flags)?;
        file.set_len(offset).map_err(|_| E_UNAVAILABLE)?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| E_UNAVAILABLE)?;
        // Persist the identity next to the part.
        let mut sc = open_file(
            &dir_fd,
            &sidecar,
            OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW,
        )?;
        sc.write_all(identity.as_bytes())
            .map_err(|_| E_UNAVAILABLE)?;
        sc.sync_all().map_err(|_| E_UNAVAILABLE)?;
        drop(sc);
        let id = self.alloc_session();
        self.sessions.insert(
            id,
            FileSession {
                kind: Kind::Write,
                root: root.name,
                path: path.to_string(),
                size,
                sha256,
                intent,
                offset,
                chunk: self.chunk,
            },
        );
        Ok(crate::ble_cbor::map([
            ("session", Value::U64(id as u64)),
            ("offset", Value::U64(offset)),
            ("chunk", Value::U64(self.chunk as u64)),
        ]))
    }

    /// Write one data frame.
    pub fn write_data(&mut self, session: u32, offset: u64, data: &[u8]) -> Result<(), u16> {
        let Some(sess) = self.sessions.get(&session) else {
            return Err(E_SESSION);
        };
        if sess.kind != Kind::Write {
            return Err(E_INVALID);
        }
        if offset.saturating_add(data.len() as u64) > sess.size {
            return Err(E_INVALID);
        }
        let (root_name, path) = (sess.root, sess.path.clone());
        let root = self.root(root_name)?;
        let comps = encode_path(&path);
        let (dir_fd, name) = open_parent(&root.dir, &comps)?;
        let part = format!("{name}.part");
        let file = open_file(&dir_fd, &part, OFlags::RDWR | OFlags::NOFOLLOW)?;
        use std::os::unix::fs::FileExt;
        file.write_all_at(data, offset).map_err(|_| E_UNAVAILABLE)?;
        if let Some(sess) = self.sessions.get_mut(&session) {
            sess.offset = sess.offset.max(offset + data.len() as u64);
        }
        Ok(())
    }

    /// First active read session id, if any.
    pub fn active_read_session(&self) -> Option<u32> {
        self.sessions
            .iter()
            .find(|(_, s)| s.kind == Kind::Read)
            .map(|(id, _)| *id)
    }

    /// True when `session` is a read session whose cursor has reached EOF.
    pub fn read_at_eof(&self, session: u32) -> bool {
        self.sessions
            .get(&session)
            .is_some_and(|s| s.kind == Kind::Read && s.offset >= s.size)
    }

    /// Read the next chunk of a read session, removing the session and
    /// returning `Ok(None)` once EOF is reached.
    pub fn read_chunk(&mut self, session: u32) -> Result<Option<(u64, Vec<u8>)>, u16> {
        let Some(sess) = self.sessions.get(&session) else {
            return Err(E_SESSION);
        };
        if sess.kind != Kind::Read {
            return Err(E_INVALID);
        }
        if sess.offset >= sess.size {
            self.sessions.remove(&session);
            return Ok(None);
        }
        let (root_name, path, offset, want) = (
            sess.root,
            sess.path.clone(),
            sess.offset,
            sess.chunk as usize,
        );
        let root = self.root(root_name)?;
        let comps = encode_path(&path);
        let (dir_fd, name) = open_parent(&root.dir, &comps)?;
        let mut file = open_file(&dir_fd, &name, OFlags::RDONLY | OFlags::NOFOLLOW)?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| E_UNAVAILABLE)?;
        let mut buf = vec![0u8; want];
        let n = file.read(&mut buf).map_err(|_| E_UNAVAILABLE)?;
        if n == 0 {
            self.sessions.remove(&session);
            return Ok(None);
        }
        buf.truncate(n);
        if let Some(sess) = self.sessions.get_mut(&session) {
            sess.offset += n as u64;
        }
        Ok(Some((offset, buf)))
    }

    /// `files.close`: verify size and SHA-256, then publish.
    pub fn close(&mut self, session: u32) -> Result<Value, u16> {
        let Some(sess) = self.sessions.get(&session) else {
            return Err(E_SESSION);
        };
        if sess.kind != Kind::Write {
            return Err(E_INVALID);
        }
        let (root_name, path, size, want_sha, intent) = (
            sess.root,
            sess.path.clone(),
            sess.size,
            sess.sha256,
            sess.intent,
        );
        let root = self.root(root_name)?;
        let comps = encode_path(&path);
        let (dir_fd, name) = open_parent(&root.dir, &comps)?;
        let part = format!("{name}.part");
        let sidecar = format!("{name}.part.json");
        let file = open_file(&dir_fd, &part, OFlags::RDONLY | OFlags::NOFOLLOW)?;
        let stat = rfs::fstat(&file).map_err(|_| E_UNAVAILABLE)?;
        if stat.st_size as u64 != size {
            let _ = rfs::unlinkat(&dir_fd, &part, AtFlags::empty());
            let _ = rfs::unlinkat(&dir_fd, &sidecar, AtFlags::empty());
            self.sessions.remove(&session);
            return Err(E_INTEGRITY);
        }
        let got = hash_file(&file)?;
        if got != want_sha {
            let _ = rfs::unlinkat(&dir_fd, &part, AtFlags::empty());
            let _ = rfs::unlinkat(&dir_fd, &sidecar, AtFlags::empty());
            self.sessions.remove(&session);
            return Err(E_INTEGRITY);
        }
        let flags = match intent {
            Intent::Create => RenameFlags::NOREPLACE,
            Intent::Replace => RenameFlags::empty(),
        };
        match rfs::renameat_with(&dir_fd, part.as_str(), &dir_fd, name.as_str(), flags) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => return Err(E_CONFLICT),
            Err(_) => return Err(E_UNAVAILABLE),
        }
        let _ = rfs::unlinkat(&dir_fd, &sidecar, AtFlags::empty());
        self.sessions.remove(&session);
        Ok(crate::ble_cbor::map([(
            "sha256",
            Value::Bytes(want_sha.to_vec()),
        )]))
    }

    /// `files.abort`: discard the part.
    pub fn abort(&mut self, session: u32) -> Result<(), u16> {
        let Some(sess) = self.sessions.remove(&session) else {
            return Err(E_SESSION);
        };
        if sess.kind != Kind::Write {
            return Ok(());
        }
        if let Ok(root) = self.root(sess.root) {
            let comps = encode_path(&sess.path);
            if let Ok((dir_fd, name)) = open_parent(&root.dir, &comps) {
                let _ = rfs::unlinkat(&dir_fd, format!("{name}.part"), AtFlags::empty());
                let _ = rfs::unlinkat(&dir_fd, format!("{name}.part.json"), AtFlags::empty());
            }
        }
        Ok(())
    }

    fn alloc_session(&mut self) -> u32 {
        let id = self.next_session;
        self.next_session = self.next_session.wrapping_add(1).max(1);
        id
    }
}

/// `BULK` frame: `u32 session LE | u64 offset LE | bytes`.
pub fn decode_data_frame(frame: &[u8]) -> Result<(u32, u64, &[u8]), u16> {
    if frame.len() < DATA_HEADER {
        return Err(E_INVALID);
    }
    let session_bytes: [u8; 4] = frame
        .get(0..4)
        .and_then(|s| s.try_into().ok())
        .ok_or(E_INVALID)?;
    let offset_bytes: [u8; 8] = frame
        .get(4..12)
        .and_then(|s| s.try_into().ok())
        .ok_or(E_INVALID)?;
    let session = u32::from_le_bytes(session_bytes);
    let offset = u64::from_le_bytes(offset_bytes);
    Ok((session, offset, &frame[12..]))
}

pub fn encode_data_frame(session: u32, offset: u64, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(DATA_HEADER + data.len());
    out.extend_from_slice(&session.to_le_bytes());
    out.extend_from_slice(&offset.to_le_bytes());
    out.extend_from_slice(data);
    out
}

// ------------------------------------------------------------------ OTA

/// The OTA adapter: new CBOR methods, the receiver's unchanged engine.
pub struct Ota {
    pub receiver: ota::Receiver,
    session: Option<u32>,
    range_session: Option<u32>,
    next_session: u32,
    /// Where a streamed nRF DFU zip lands before the serial update.
    staging_dir: PathBuf,
    /// The live nRF DFU stream (`component: "nrf"`).
    nrf: Option<NrfStage>,
}

/// A DFU zip streaming into the staging directory. Bytes are checked against
/// the declared size and SHA-256 before the serial updater sees the file.
struct NrfStage {
    session: u32,
    part: PathBuf,
    total: u64,
    sha256: [u8; 32],
    received: u64,
    file: File,
}

impl Ota {
    pub fn new(staging_dir: impl Into<PathBuf>) -> Ota {
        let staging_dir = staging_dir.into();
        Ota {
            receiver: ota::Receiver::new(&staging_dir),
            session: None,
            range_session: None,
            next_session: 1,
            staging_dir,
            nrf: None,
        }
    }

    pub fn busy(&self) -> bool {
        self.receiver.busy() || self.nrf.is_some()
    }

    /// Drop any active bulk, nRF DFU, and range sessions (disconnect/shutdown).
    pub fn disconnect(&mut self, host: &mut dyn ota::Host) {
        if let Some(nrf) = self.nrf.take() {
            drop(nrf.file);
            let _ = std::fs::remove_file(&nrf.part);
        }
        self.session = None;
        self.range_session = None;
        self.receiver.disconnect(host);
    }

    /// `ota.start`: component `mdb`/`dbc` feed the receiver; `nrf` stages the
    /// DFU zip for the serial updater.
    pub fn start(
        &mut self,
        p: &Value,
        now_ms: u64,
        host: &mut dyn ota::Host,
    ) -> Result<Value, u16> {
        let component = p.text_field("component").ok_or(E_INVALID)?;
        let size = p.u64_field("size").ok_or(E_INVALID)?;
        let sha = p.bytes_field("sha256").ok_or(E_INVALID)?;
        let bundle_id = p.text_field("bundle_id").ok_or(E_INVALID)?;
        if sha.len() != 32 || size == 0 || !otap::valid_bundle_id(bundle_id) {
            return Err(E_INVALID);
        }
        // A component image above 4 GiB is refused; nothing we ship is near it.
        if size > u32::MAX as u64 {
            return Err(E_INVALID);
        }
        let comp = match component {
            "mdb" => otap::Component::Mdb,
            "dbc" => otap::Component::Dbc,
            "nrf" => {
                // One OTA session at a time; a restart must abort the old one.
                if self.nrf.is_some() || self.receiver.busy() {
                    return Err(E_UNAVAILABLE);
                }
                let id = self.alloc();
                let part = self.staging_dir.join(format!("nrf-dfu-{id}.part"));
                let file = File::create(&part).map_err(|e| {
                    log::warn!("creating the nRF DFU staging file failed: {e}");
                    E_NO_SPACE
                })?;
                let mut sha256 = [0u8; 32];
                sha256.copy_from_slice(sha);
                self.nrf = Some(NrfStage {
                    session: id,
                    part,
                    total: size,
                    sha256,
                    received: 0,
                    file,
                });
                self.session = Some(id);
                return Ok(crate::ble_cbor::map([
                    ("session", Value::U64(id as u64)),
                    ("offset", Value::U64(0)),
                    ("chunk", Value::U64(otap::MAX_CHUNK_SIZE as u64)),
                ]));
            }
            // Map updates use the range-session path, never a bundled START.
            "map" => return Err(E_INVALID),
            _ => return Err(E_INVALID),
        };
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(sha);
        let start = otap::Start {
            version: 1,
            component: comp,
            chunk_size: otap::MAX_CHUNK_SIZE,
            total_size: size as u32,
            sha256,
            bundle_id: bundle_id.to_string(),
        };
        let mut capture = CaptureHost {
            inner: host,
            last: Vec::new(),
        };
        self.receiver
            .control(ota::Control::Start(start), now_ms, &mut capture);
        let Some(ack) = capture
            .last
            .iter()
            .rev()
            .find(|s| s.first() == Some(&otap::OP_START_ACK))
        else {
            return Err(E_INTERNAL);
        };
        if ack.len() < 11 {
            return Err(E_INTERNAL);
        }
        let status = ack[1];
        if status != otap::START_NEW && status != otap::START_RESUME {
            return Err(match status {
                otap::START_NO_SPACE => E_NO_SPACE,
                otap::START_BUSY | otap::START_INSTALLING => E_UNAVAILABLE,
                otap::START_ALREADY_INSTALLED => E_CONFLICT,
                _ => E_INVALID,
            });
        }
        let offset = u32::from_le_bytes([ack[2], ack[3], ack[4], ack[5]]) as u64;
        let id = self.alloc();
        self.session = Some(id);
        Ok(crate::ble_cbor::map([
            ("session", Value::U64(id as u64)),
            ("offset", Value::U64(offset)),
            ("chunk", Value::U64(otap::MAX_CHUNK_SIZE as u64)),
        ]))
    }

    pub fn complete(
        &mut self,
        p: &Value,
        now_ms: u64,
        host: &mut dyn ota::Host,
    ) -> Result<Value, u16> {
        let _ = self.session_of(p)?;
        if let Some(nrf) = self.nrf.take() {
            let NrfStage {
                session: _,
                part,
                total,
                sha256,
                received,
                file,
            } = nrf;
            if received != total {
                let _ = std::fs::remove_file(&part);
                log::warn!("nRF DFU image is {received} of {total} bytes at complete");
                self.session = None;
                return Err(E_INVALID);
            }
            drop(file);
            let staged = part.with_extension("zip");
            let sum = hash_path(&part).map_err(|e| {
                log::error!("hashing the staged nRF DFU image failed: {e}");
                E_INTERNAL
            })?;
            if sum != sha256 {
                let _ = std::fs::remove_file(&part);
                log::warn!("nRF DFU image failed its SHA-256 check");
                self.session = None;
                return Err(E_INTEGRITY);
            }
            if let Err(e) = std::fs::rename(&part, &staged) {
                log::error!("publishing the staged nRF DFU image failed: {e}");
                let _ = std::fs::remove_file(&part);
                self.session = None;
                return Err(E_INTERNAL);
            }
            if let Err(e) = host.install(ota::Component::Nrf, &staged) {
                log::error!("queueing the nRF serial DFU failed: {e}");
                self.session = None;
                return Err(E_UNAVAILABLE);
            }
            log::info!(
                "nRF DFU image staged at {}; serial flash queued",
                staged.display()
            );
            self.session = None;
            return Ok(crate::ble_cbor::map([(
                "status",
                Value::Text("installing".into()),
            )]));
        }
        self.receiver.control(ota::Control::Complete, now_ms, host);
        let status = match self.receiver.state() {
            ota::State::Installing => "installing",
            ota::State::Receiving => "receiving",
            ota::State::Idle => "idle",
        };
        self.session = None;
        Ok(crate::ble_cbor::map([(
            "status",
            Value::Text(status.into()),
        )]))
    }

    pub fn abort(&mut self, p: &Value, now_ms: u64, host: &mut dyn ota::Host) -> Result<(), u16> {
        let id = p.u32_field("session").ok_or(E_INVALID)?;
        if Some(id) == self.session {
            if let Some(nrf) = self.nrf.take() {
                drop(nrf.file);
                let _ = std::fs::remove_file(&nrf.part);
            } else {
                self.receiver.control(ota::Control::Abort, now_ms, host);
                self.range_session = None;
            }
            self.session = None;
            return Ok(());
        }
        if Some(id) == self.range_session {
            self.receiver.control(ota::Control::Abort, now_ms, host);
            self.range_session = None;
            return Ok(());
        }
        Err(E_SESSION)
    }

    pub fn status(&self) -> Value {
        if let Some(nrf) = self.nrf.as_ref() {
            let pct = nrf
                .received
                .saturating_mul(100)
                .checked_div(nrf.total)
                .unwrap_or(0);
            return crate::ble_cbor::map([
                ("phase", Value::Text("transfer".into())),
                ("pct", Value::U64(pct)),
                ("detail", Value::Text("nrf".into())),
            ]);
        }
        let phase = match self.receiver.state() {
            ota::State::Idle => "idle",
            ota::State::Receiving => "transfer",
            ota::State::Installing => "installing",
        };
        crate::ble_cbor::map([
            ("phase", Value::Text(phase.into())),
            ("pct", Value::U64(self.receiver.last_phase() as u64)),
            ("detail", Value::Text(String::new())),
        ])
    }

    /// One OTA-channel data frame: `u32 session | u64 offset | bytes`.
    pub fn on_data(
        &mut self,
        frame: &[u8],
        now_ms: u64,
        host: &mut dyn ota::Host,
    ) -> Result<(), u16> {
        let (session, offset, data) = decode_data_frame(frame)?;
        if let Some(nrf) = self.nrf.as_mut() {
            if session != nrf.session {
                return Err(E_SESSION);
            }
            if offset != nrf.received {
                return Err(E_SESSION);
            }
            if nrf.received + data.len() as u64 > nrf.total {
                return Err(E_INVALID);
            }
            nrf.file.write_all(data).map_err(|e| {
                log::error!("writing the nRF DFU staging file failed: {e}");
                E_NO_SPACE
            })?;
            nrf.received += data.len() as u64;
            return Ok(());
        }
        if Some(session) == self.session {
            if offset > u32::MAX as u64 {
                return Err(E_INVALID);
            }
            self.receiver.data(offset as u32, data, now_ms, host);
            return Ok(());
        }
        if Some(session) == self.range_session {
            self.receiver.range_data(offset, data, now_ms, host);
            return Ok(());
        }
        Err(E_SESSION)
    }

    pub fn poll(&mut self, now_ms: u64, host: &mut dyn ota::Host) {
        self.receiver.poll(now_ms, host);
    }

    pub fn range_open(
        &mut self,
        p: &Value,
        now_ms: u64,
        host: &mut dyn ota::Host,
    ) -> Result<Value, u16> {
        let component = match p.get("component") {
            None | Some(Value::Null) => otap::Component::Mdb,
            Some(Value::Text(s)) if s == "mdb" => otap::Component::Mdb,
            Some(Value::Text(s)) if s == "dbc" => otap::Component::Dbc,
            Some(Value::Text(s)) if s == "map" => otap::Component::Map,
            Some(_) => return Err(E_INVALID),
        };
        let tag = p.text_field("tag").ok_or(E_INVALID)?;
        let size = p.u64_field("size").ok_or(E_INVALID)?;
        let sha = p.bytes_field("sha256").ok_or(E_INVALID)?;
        if sha.len() != 32 || tag.is_empty() || tag.len() > otap::MAX_TAG_LEN {
            return Err(E_INVALID);
        }
        let mut zck = [0u8; 32];
        zck.copy_from_slice(sha);
        let open = otap::RangeOpen {
            component,
            tag: tag.to_string(),
            image_size: size,
            zck_sha256: zck,
        };
        let was_open = self.receiver.range_session().is_some();
        let mut capture = CaptureHost {
            inner: host,
            last: Vec::new(),
        };
        self.receiver
            .control(ota::Control::RangeOpen(open), now_ms, &mut capture);
        let Some(ack) = capture
            .last
            .iter()
            .rev()
            .find(|s| s.first() == Some(&otap::OP_RANGE_OPEN_ACK))
        else {
            return Err(E_INTERNAL);
        };
        if ack.len() < 3 {
            return Err(E_INTERNAL);
        }
        if ack[1] != otap::RANGE_OK {
            return Err(match ack[1] {
                otap::RANGE_NO_SPACE => E_NO_SPACE,
                otap::RANGE_BUSY | otap::RANGE_INSTALLING => E_UNAVAILABLE,
                otap::RANGE_ALREADY_INSTALLED => E_CONFLICT,
                _ => E_INVALID,
            });
        }
        let id = if was_open {
            self.range_session.unwrap_or_else(|| {
                let id = self.alloc();
                self.range_session = Some(id);
                id
            })
        } else {
            let id = self.alloc();
            self.range_session = Some(id);
            id
        };
        Ok(crate::ble_cbor::map([("session", Value::U64(id as u64))]))
    }

    pub fn range_req(
        &mut self,
        p: &Value,
        now_ms: u64,
        host: &mut dyn ota::Host,
    ) -> Result<(), u16> {
        let _ = self.range_session_of(p)?;
        let offset = p.u64_field("offset").ok_or(E_INVALID)?;
        let length = p.u32_field("length").ok_or(E_INVALID)?;
        if length == 0 || length > otap::MAX_RANGE_LEN {
            return Err(E_INVALID);
        }
        let req = otap::RangeReq {
            offset,
            len: length,
        };
        self.receiver
            .control(ota::Control::RangeReq(req), now_ms, host);
        Ok(())
    }

    pub fn range_end(
        &mut self,
        p: &Value,
        now_ms: u64,
        host: &mut dyn ota::Host,
    ) -> Result<Value, u16> {
        self.range_session_of(p)?;
        let mut capture = CaptureHost {
            inner: host,
            last: Vec::new(),
        };
        self.receiver
            .control(ota::Control::RangeEnd, now_ms, &mut capture);
        self.range_session = None;
        let (fetched, reused) = capture
            .last
            .iter()
            .rev()
            .find(|s| s.first() == Some(&otap::OP_RANGE_END_ACK) && s.len() >= 17)
            .and_then(|ack| {
                let fetched_bytes: [u8; 8] = ack.get(1..9)?.try_into().ok()?;
                let reused_bytes: [u8; 8] = ack.get(9..17)?.try_into().ok()?;
                Some((
                    u64::from_le_bytes(fetched_bytes),
                    u64::from_le_bytes(reused_bytes),
                ))
            })
            .unwrap_or((0, 0));
        Ok(crate::ble_cbor::map([
            ("fetched", Value::U64(fetched)),
            ("reused", Value::U64(reused)),
        ]))
    }

    fn session_of(&self, p: &Value) -> Result<u32, u16> {
        let id = p.u32_field("session").ok_or(E_INVALID)?;
        if Some(id) != self.session {
            return Err(E_SESSION);
        }
        Ok(id)
    }

    fn range_session_of(&self, p: &Value) -> Result<u32, u16> {
        let id = p.u32_field("session").ok_or(E_INVALID)?;
        if Some(id) != self.range_session {
            return Err(E_SESSION);
        }
        Ok(id)
    }

    fn alloc(&mut self) -> u32 {
        let id = self.next_session;
        self.next_session = self.next_session.wrapping_add(1).max(1);
        id
    }
}

/// SHA-256 of a file, read from the beginning.
fn hash_path(path: &Path) -> std::io::Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// Forwards to the real host and records the status payloads the receiver
/// emits, so a CBOR method can report the START_ACK's resume offset.
struct CaptureHost<'a> {
    inner: &'a mut dyn ota::Host,
    last: Vec<Vec<u8>>,
}

impl ota::Host for CaptureHost<'_> {
    fn send_status(&mut self, payload: &[u8]) {
        self.last.push(payload.to_vec());
        self.inner.send_status(payload);
    }
    fn set_inhibitor(&mut self) {
        self.inner.set_inhibitor();
    }
    fn clear_inhibitor(&mut self) {
        self.inner.clear_inhibitor();
    }
    fn installed_version(&mut self, component: otap::Component) -> String {
        self.inner.installed_version(component)
    }
    fn supports_component(&mut self, component: otap::Component) -> bool {
        self.inner.supports_component(component)
    }
    fn install(&mut self, component: otap::Component, path: &Path) -> Result<(), String> {
        self.inner.install(component, path)
    }
    fn install_error(&mut self, component: otap::Component) -> Option<String> {
        self.inner.install_error(component)
    }
    fn publish_status(&mut self, status: &ota::Status) {
        self.inner.publish_status(status);
    }
    fn file_transfer_busy(&mut self) -> bool {
        self.inner.file_transfer_busy()
    }
    fn expected_update_version(&mut self, component: otap::Component) -> Option<String> {
        self.inner.expected_update_version(component)
    }
    fn publish_range_session(
        &mut self,
        component: otap::Component,
        session: Option<&otap::RangeOpen>,
    ) {
        self.inner.publish_range_session(component, session);
    }
    fn range_stats(&mut self, component: otap::Component) -> (u64, u64) {
        self.inner.range_stats(component)
    }
    fn notify_range(&mut self, component: otap::Component, request: &str) {
        self.inner.notify_range(component, request);
    }
    fn range_data(&mut self, component: otap::Component, offset: u64, data: &[u8]) {
        self.inner.range_data(component, offset, data);
    }
    fn clear_range_capability(&mut self) {
        self.inner.clear_range_capability();
    }
}

// ------------------------------------------------------------------ helpers

fn open_root(dir: &Path) -> Result<OwnedFd, u16> {
    rfs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| match e {
        rustix::io::Errno::NOENT => E_NOT_FOUND,
        _ => E_UNAVAILABLE,
    })
}

fn open_dir(root: &Path, comps: &[String]) -> Result<OwnedFd, u16> {
    let mut fd = open_root(root)?;
    for comp in comps {
        fd = rfs::openat(
            &fd,
            comp.as_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| match e {
            rustix::io::Errno::NOENT => E_NOT_FOUND,
            rustix::io::Errno::LOOP => E_DENIED,
            _ => E_UNAVAILABLE,
        })?;
    }
    Ok(fd)
}

fn open_parent(root: &Path, comps: &[String]) -> Result<(OwnedFd, String), u16> {
    let Some((name, parents)) = comps.split_last() else {
        return Err(E_INVALID);
    };
    let dir = open_dir(root, parents)?;
    Ok((dir, name.clone()))
}

fn open_file(dir: &OwnedFd, name: &str, flags: OFlags) -> Result<File, u16> {
    rfs::openat(dir, name, flags | OFlags::CLOEXEC, FILE_MODE)
        .map(File::from)
        .map_err(|e| match e {
            rustix::io::Errno::NOENT => E_NOT_FOUND,
            rustix::io::Errno::LOOP => E_DENIED,
            _ => E_UNAVAILABLE,
        })
}

fn hash_file(file: &File) -> Result<[u8; 32], u16> {
    let mut f = file.try_clone().map_err(|_| E_UNAVAILABLE)?;
    f.seek(SeekFrom::Start(0)).map_err(|_| E_UNAVAILABLE)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|_| E_UNAVAILABLE)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

fn identity(size: u64, hash: &[u8; 32]) -> String {
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    format!("{size}:{hex}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct Temp(PathBuf);
    impl Temp {
        fn new(tag: &str) -> Temp {
            let p = std::env::temp_dir().join(format!(
                "scootie-bulk-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Temp(p)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn bulk(tag: &str) -> (Temp, Bulk) {
        let dir = Temp::new(tag);
        let inbox = dir.0.join("inbox");
        let data = dir.0.join("data");
        let logs = dir.0.join("logs");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        let bulk = Bulk::new(
            vec![
                Root {
                    name: "logs",
                    dir: logs,
                    writable: false,
                },
                Root {
                    name: "inbox",
                    dir: inbox,
                    writable: true,
                },
                Root {
                    name: "data",
                    dir: data,
                    writable: true,
                },
            ],
            4110,
        );
        (dir, bulk)
    }

    fn sha(bytes: &[u8]) -> [u8; 32] {
        Sha256::digest(bytes).into()
    }

    fn write_all(bulk: &mut Bulk, path: &str, bytes: &[u8], intent: &str) -> Result<u32, u16> {
        let open = bulk.open_write(&crate::ble_cbor::map([
            ("root", Value::Text("inbox".into())),
            ("path", Value::Text(path.into())),
            ("size", Value::U64(bytes.len() as u64)),
            ("sha256", Value::Bytes(sha(bytes).to_vec())),
            ("intent", Value::Text(intent.into())),
        ]))?;
        let session = open.u64_field("session").unwrap() as u32;
        let offset = open.u64_field("offset").unwrap();
        assert_eq!(offset, 0);
        bulk.write_data(session, 0, bytes)?;
        Ok(session)
    }

    #[test]
    fn files_upload_with_a_torn_connection_resumes_at_a_chunk_boundary() {
        let (_dir, mut bulk) = bulk("resume");
        let data: Vec<u8> = (0..10_000u32).map(|i| i as u8).collect();
        let open = bulk
            .open_write(&crate::ble_cbor::map([
                ("root", Value::Text("inbox".into())),
                ("path", Value::Text("big.bin".into())),
                ("size", Value::U64(data.len() as u64)),
                ("sha256", Value::Bytes(sha(&data).to_vec())),
                ("intent", Value::Text("create".into())),
            ]))
            .unwrap();
        let session = open.u64_field("session").unwrap() as u32;
        // Send the first 4096 bytes, then drop the session (torn connection).
        bulk.write_data(session, 0, &data[..4096]).unwrap();
        bulk.disconnect();
        // Reopen: the matching .part resumes at the 4096-byte boundary.
        let again = bulk
            .open_write(&crate::ble_cbor::map([
                ("root", Value::Text("inbox".into())),
                ("path", Value::Text("big.bin".into())),
                ("size", Value::U64(data.len() as u64)),
                ("sha256", Value::Bytes(sha(&data).to_vec())),
                ("intent", Value::Text("create".into())),
            ]))
            .unwrap();
        assert_eq!(again.u64_field("offset"), Some(4096));
        let session = again.u64_field("session").unwrap() as u32;
        bulk.write_data(session, 4096, &data[4096..]).unwrap();
        bulk.close(session).unwrap();
        assert_eq!(std::fs::read(_dir.0.join("inbox/big.bin")).unwrap(), data);
    }

    #[test]
    fn files_close_rejects_a_sha_mismatch() {
        let (_dir, mut bulk) = bulk("sha");
        let data = b"hello world";
        let open = bulk
            .open_write(&crate::ble_cbor::map([
                ("root", Value::Text("inbox".into())),
                ("path", Value::Text("x.bin".into())),
                ("size", Value::U64(data.len() as u64)),
                ("sha256", Value::Bytes(vec![0u8; 32])),
                ("intent", Value::Text("create".into())),
            ]))
            .unwrap();
        let session = open.u64_field("session").unwrap() as u32;
        bulk.write_data(session, 0, data).unwrap();
        assert_eq!(bulk.close(session), Err(E_INTEGRITY));
        assert!(!_dir.0.join("inbox/x.bin").exists());
    }

    #[test]
    fn files_create_over_an_existing_path_fails_but_replace_succeeds() {
        let (dir, mut bulk) = bulk("conflict");
        std::fs::write(dir.0.join("inbox/x.bin"), b"old").unwrap();
        let open = bulk.open_write(&crate::ble_cbor::map([
            ("root", Value::Text("inbox".into())),
            ("path", Value::Text("x.bin".into())),
            ("size", Value::U64(3)),
            ("sha256", Value::Bytes(sha(b"new").to_vec())),
            ("intent", Value::Text("create".into())),
        ]));
        assert_eq!(open, Err(E_CONFLICT));
        let session = write_all(&mut bulk, "x.bin", b"new", "replace").unwrap();
        bulk.close(session).unwrap();
        assert_eq!(std::fs::read(dir.0.join("inbox/x.bin")).unwrap(), b"new");
        // `create` now targets a fresh name and succeeds.
        let session = write_all(&mut bulk, "y.bin", b"new", "create").unwrap();
        bulk.close(session).unwrap();
    }

    #[test]
    fn files_refuse_a_symlink_under_data() {
        let (dir, mut bulk) = bulk("symlink");
        std::fs::write(dir.0.join("data/target"), b"secret").unwrap();
        symlink(dir.0.join("data/target"), dir.0.join("data/link")).unwrap();
        let open = bulk.open_read(&crate::ble_cbor::map([
            ("root", Value::Text("data".into())),
            ("path", Value::Text("link".into())),
        ]));
        assert_eq!(open, Err(E_DENIED));
        // The same refusal on the write path.
        let open = bulk.open_write(&crate::ble_cbor::map([
            ("root", Value::Text("data".into())),
            ("path", Value::Text("link".into())),
            ("size", Value::U64(1)),
            ("sha256", Value::Bytes(vec![0u8; 32])),
            ("intent", Value::Text("replace".into())),
        ]));
        assert!(open.is_err(), "symlink must never be followed");
    }

    #[test]
    fn files_listing_of_100_returns_32_and_pages_to_completion() {
        let (dir, bulk) = bulk("list");
        for i in 0..100 {
            std::fs::write(dir.0.join(format!("inbox/f{i:03}")), b"x").unwrap();
        }
        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let mut p = vec![
                (Value::Text("root".into()), Value::Text("inbox".into())),
                (Value::Text("path".into()), Value::Text(String::new())),
            ];
            if let Some(c) = cursor {
                p.push((Value::Text("cursor".into()), Value::U64(c as u64)));
            }
            let page = bulk.list(&Value::Map(p)).unwrap();
            let entries = match page.get("entries") {
                Some(Value::Array(e)) => e.clone(),
                _ => panic!("entries"),
            };
            seen.extend(
                entries
                    .iter()
                    .map(|e| e.text_field("name").unwrap().to_string()),
            );
            cursor = page.u64_field("next").map(|n| n as u32);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(seen.len(), 100);
        assert_eq!(seen.first().map(String::as_str), Some("f000"));
        assert_eq!(seen.last().map(String::as_str), Some("f099"));
    }

    #[test]
    fn paths_are_validated() {
        for bad in ["/etc/passwd", "a/../b", "a//b", "a/.", "a\0b"] {
            assert!(!valid_path(bad), "{bad}");
        }
        for good in ["", "a", "a/b", "logs.tar.gz"] {
            assert!(valid_path(good), "{good}");
        }
        assert_eq!(chunk_size(244), 232);
        assert_eq!(chunk_size(4110), 4096);
    }
}
