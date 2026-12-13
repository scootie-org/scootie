//! MDB root password hashing, `/data` persistence, and in-memory `/run/shadow` update.
//!
//! Uses standard Ulrich Drepper SHA-512 crypt (`$6$`, 5000 rounds) implemented
//! directly over `sha2::Sha512` so Dropbear SSH and BusyBox `login` can verify
//! the password via glibc `crypt()` with zero external tools or crates, and
//! without modifying the read-only squashfs rootfs.

use std::fmt;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha512};

/// Typed error for MDB root-password validation and persistence.
#[derive(Debug)]
pub enum RootPasswordError {
    InvalidPassword(&'static str),
    Entropy(io::Error),
    Io {
        op: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    RestartSsh(String),
}

impl fmt::Display for RootPasswordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPassword(msg) => f.write_str(msg),
            Self::Entropy(err) => write!(f, "read /dev/urandom: {err}"),
            Self::Io { op, path, source } => write!(f, "{op} {}: {source}", path.display()),
            Self::RestartSsh(msg) => write!(f, "restart scootie-ssh: {msg}"),
        }
    }
}

impl std::error::Error for RootPasswordError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Entropy(err) | Self::Io { source: err, .. } => Some(err),
            Self::InvalidPassword(_) | Self::RestartSsh(_) => None,
        }
    }
}

/// Persistent hash path on the MDB's writable `/data` partition.
pub const DEFAULT_HASH_PATH: &str = "/data/scootie/root-password.hash";
/// Pristine shadow template baked into the read-only squashfs.
pub const DEFAULT_SHADOW_TEMPLATE: &str = "/etc/shadow.default";
/// Tmpfs shadow file symlinked or bind-mounted from `/etc/shadow`.
pub const DEFAULT_RUNTIME_SHADOW: &str = "/run/shadow";

/// Configurable paths and SSH restart hook for [`set_root_password_with_paths`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootPasswordPaths {
    pub hash_path: PathBuf,
    pub shadow_template: PathBuf,
    pub runtime_shadow: PathBuf,
    pub restart_ssh: bool,
}

impl Default for RootPasswordPaths {
    fn default() -> Self {
        RootPasswordPaths {
            hash_path: PathBuf::from(DEFAULT_HASH_PATH),
            shadow_template: PathBuf::from(DEFAULT_SHADOW_TEMPLATE),
            runtime_shadow: PathBuf::from(DEFAULT_RUNTIME_SHADOW),
            restart_ssh: true,
        }
    }
}

const MIN_PASSWORD_LEN: usize = 4;
const MAX_PASSWORD_LEN: usize = 128;
const SHA512_ROUNDS: usize = 5000;
const SALT_LEN: usize = 16;
const CRYPT_B64: &[u8; 64] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Validate a plaintext root password before hashing.
pub fn validate_password(password: &str) -> Result<(), RootPasswordError> {
    let bytes = password.as_bytes();
    if bytes.len() < MIN_PASSWORD_LEN || bytes.len() > MAX_PASSWORD_LEN {
        return Err(RootPasswordError::InvalidPassword(
            "password length must be between 4 and 128 bytes",
        ));
    }
    if bytes.iter().any(|&b| b < 0x20 || b == 0x7f) {
        return Err(RootPasswordError::InvalidPassword(
            "password must not contain control characters",
        ));
    }
    Ok(())
}

/// Generate a 16-character crypt-base64 salt from `/dev/urandom`.
fn generate_salt() -> Result<String, RootPasswordError> {
    let mut raw = [0u8; SALT_LEN];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut raw))
        .map_err(RootPasswordError::Entropy)?;
    let mut salt = String::with_capacity(SALT_LEN);
    for b in raw {
        salt.push(CRYPT_B64[(b & 0x3f) as usize] as char);
    }
    Ok(salt)
}

fn crypt_b64_encode(dst: &mut String, b2: u8, b1: u8, b0: u8, n: usize) {
    let mut w = ((b2 as u32) << 16) | ((b1 as u32) << 8) | (b0 as u32);
    for _ in 0..n {
        dst.push(CRYPT_B64[(w & 0x3f) as usize] as char);
        w >>= 6;
    }
}

/// Standard glibc SHA-512 crypt (`$6$<salt>$<digest>`, 5000 rounds).
///
/// Follows Ulrich Drepper's "Unix crypt using SHA-256 and SHA-512" rev 0.6.
pub fn sha512_crypt(password: &str, salt: &str) -> String {
    let key = password.as_bytes();
    let salt_bytes = &salt.as_bytes()[..salt.len().min(SALT_LEN)];

    // Step 1-8: compute digest B = SHA512(key + salt + key)
    let mut b_ctx = Sha512::new();
    b_ctx.update(key);
    b_ctx.update(salt_bytes);
    b_ctx.update(key);
    let digest_b = b_ctx.finalize();

    // Step 1-12: compute digest A
    let mut a_ctx = Sha512::new();
    a_ctx.update(key);
    a_ctx.update(salt_bytes);
    let mut rem = key.len();
    while rem > 64 {
        a_ctx.update(digest_b);
        rem -= 64;
    }
    a_ctx.update(&digest_b[..rem]);

    let mut cnt = key.len();
    while cnt > 0 {
        if cnt & 1 != 0 {
            a_ctx.update(digest_b);
        } else {
            a_ctx.update(key);
        }
        cnt >>= 1;
    }
    let mut digest_a: [u8; 64] = a_ctx.finalize().into();

    // Step 13-15: compute DP = SHA512(key * key.len()) and produce P of length key.len()
    let mut dp_ctx = Sha512::new();
    for _ in 0..key.len() {
        dp_ctx.update(key);
    }
    let digest_dp: [u8; 64] = dp_ctx.finalize().into();
    let mut p_bytes = Vec::with_capacity(key.len());
    let mut r = key.len();
    while r > 64 {
        p_bytes.extend_from_slice(&digest_dp);
        r -= 64;
    }
    p_bytes.extend_from_slice(&digest_dp[..r]);

    // Step 17-20: compute DS = SHA512(salt * (16 + A[0])) and produce S of length salt.len()
    let mut ds_ctx = Sha512::new();
    for _ in 0..(16 + digest_a[0] as usize) {
        ds_ctx.update(salt_bytes);
    }
    let digest_ds: [u8; 64] = ds_ctx.finalize().into();
    let s_bytes = &digest_ds[..salt_bytes.len()];

    // Step 21: 5000 rounds
    for round in 0..SHA512_ROUNDS {
        let mut c_ctx = Sha512::new();
        if round & 1 != 0 {
            c_ctx.update(&p_bytes);
        } else {
            c_ctx.update(digest_a);
        }
        if round % 3 != 0 {
            c_ctx.update(s_bytes);
        }
        if round % 7 != 0 {
            c_ctx.update(&p_bytes);
        }
        if round & 1 != 0 {
            c_ctx.update(digest_a);
        } else {
            c_ctx.update(&p_bytes);
        }
        digest_a = c_ctx.finalize().into();
    }

    // Step 22: base64-encode permuted digest bytes
    let salt_str = std::str::from_utf8(salt_bytes).unwrap_or("");
    let mut out = String::with_capacity(4 + salt_str.len() + 86);
    out.push_str("$6$");
    out.push_str(salt_str);
    out.push('$');

    let d = &digest_a;
    crypt_b64_encode(&mut out, d[0], d[21], d[42], 4);
    crypt_b64_encode(&mut out, d[22], d[43], d[1], 4);
    crypt_b64_encode(&mut out, d[44], d[2], d[23], 4);
    crypt_b64_encode(&mut out, d[3], d[24], d[45], 4);
    crypt_b64_encode(&mut out, d[25], d[46], d[4], 4);
    crypt_b64_encode(&mut out, d[47], d[5], d[26], 4);
    crypt_b64_encode(&mut out, d[6], d[27], d[48], 4);
    crypt_b64_encode(&mut out, d[28], d[49], d[7], 4);
    crypt_b64_encode(&mut out, d[50], d[8], d[29], 4);
    crypt_b64_encode(&mut out, d[9], d[30], d[51], 4);
    crypt_b64_encode(&mut out, d[31], d[52], d[10], 4);
    crypt_b64_encode(&mut out, d[53], d[11], d[32], 4);
    crypt_b64_encode(&mut out, d[12], d[33], d[54], 4);
    crypt_b64_encode(&mut out, d[34], d[55], d[13], 4);
    crypt_b64_encode(&mut out, d[56], d[14], d[35], 4);
    crypt_b64_encode(&mut out, d[15], d[36], d[57], 4);
    crypt_b64_encode(&mut out, d[37], d[58], d[16], 4);
    crypt_b64_encode(&mut out, d[59], d[17], d[38], 4);
    crypt_b64_encode(&mut out, d[18], d[39], d[60], 4);
    crypt_b64_encode(&mut out, d[40], d[61], d[19], 4);
    crypt_b64_encode(&mut out, d[62], d[20], d[41], 4);
    crypt_b64_encode(&mut out, 0, 0, d[63], 2);

    out
}

/// Replace the `root:` password field in a shadow file body, preserving all
/// other users and fields. Appends a `root:` entry if none was present.
pub fn render_shadow_with_root_hash(template: &str, hash: &str) -> String {
    let mut out = String::with_capacity(template.len() + hash.len() + 32);
    let mut saw_root = false;
    for line in template.lines() {
        let mut fields: Vec<&str> = line.split(':').collect();
        if fields.first().copied() == Some("root") && fields.len() >= 2 {
            fields[1] = hash;
            saw_root = true;
            out.push_str(&fields.join(":"));
            out.push('\n');
        } else if !line.is_empty() {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !saw_root {
        out.push_str("root:");
        out.push_str(hash);
        out.push_str(":0:0:99999:7:::\n");
    }
    out
}

fn write_secret_atomic(path: &Path, content: &str) -> Result<(), RootPasswordError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|source| RootPasswordError::Io {
                op: "mkdir",
                path: parent.to_path_buf(),
                source,
            })?;
        }
    }
    let tmp = path.with_extension("tmp");
    match fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(source) => {
            return Err(RootPasswordError::Io {
                op: "unlink",
                path: tmp,
                source,
            })
        }
    }
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|source| RootPasswordError::Io {
            op: "open",
            path: tmp.clone(),
            source,
        })?;
    f.set_permissions(Permissions::from_mode(0o600))
        .map_err(|source| RootPasswordError::Io {
            op: "chmod",
            path: tmp.clone(),
            source,
        })?;
    f.write_all(content.as_bytes())
        .map_err(|source| RootPasswordError::Io {
            op: "write",
            path: tmp.clone(),
            source,
        })?;
    f.sync_all().map_err(|source| RootPasswordError::Io {
        op: "sync",
        path: tmp.clone(),
        source,
    })?;
    drop(f);
    fs::rename(&tmp, path).map_err(|source| RootPasswordError::Io {
        op: "rename",
        path: path.to_path_buf(),
        source,
    })?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|source| RootPasswordError::Io {
            op: "sync dir",
            path: dir.to_path_buf(),
            source,
        })?;
    Ok(())
}

/// Update `path` atomically when `/etc/shadow` is a symlink (the standard image
/// layout `/etc/shadow -> /run/shadow`), so `/run/shadow` is never truncated to
/// 0 bytes while Dropbear inspects it. Falls back to in-place update only when
/// `/etc/shadow` is an existing non-symlink regular file (bind-mount fallback).
fn write_runtime_shadow(path: &Path, content: &str) -> Result<(), RootPasswordError> {
    write_runtime_shadow_for(path, content, Path::new("/etc/shadow"))
}

fn write_runtime_shadow_for(
    path: &Path,
    content: &str,
    etc_shadow: &Path,
) -> Result<(), RootPasswordError> {
    let etc_is_symlink = fs::symlink_metadata(etc_shadow)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(true);
    if etc_is_symlink {
        return write_secret_atomic(path, content);
    }
    match OpenOptions::new().write(true).truncate(true).open(path) {
        Ok(mut f) => {
            f.set_permissions(Permissions::from_mode(0o600))
                .map_err(|source| RootPasswordError::Io {
                    op: "chmod",
                    path: path.to_path_buf(),
                    source,
                })?;
            f.write_all(content.as_bytes())
                .map_err(|source| RootPasswordError::Io {
                    op: "write",
                    path: path.to_path_buf(),
                    source,
                })?;
            f.sync_all().map_err(|source| RootPasswordError::Io {
                op: "sync",
                path: path.to_path_buf(),
                source,
            })?;
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => write_secret_atomic(path, content),
        Err(source) => Err(RootPasswordError::Io {
            op: "open",
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Hash `password`, persist the hash to `hash_path`, and immediately apply it
/// to the in-memory runtime shadow file `runtime_shadow`.
pub fn set_root_password_at(
    password: &str,
    hash_path: &Path,
    shadow_template: &Path,
    runtime_shadow: &Path,
) -> Result<String, RootPasswordError> {
    validate_password(password)?;
    let salt = generate_salt()?;
    let hash = sha512_crypt(password, &salt);

    write_secret_atomic(hash_path, &format!("{hash}\n"))?;

    let template = fs::read_to_string(shadow_template)
        .or_else(|_| fs::read_to_string(runtime_shadow))
        .unwrap_or_else(|_| "root::0:0:99999:7:::\n".to_string());
    let rendered = render_shadow_with_root_hash(&template, &hash);
    write_runtime_shadow(runtime_shadow, &rendered)?;
    Ok(hash)
}

fn restart_ssh_with(program: &str, args: &[&str]) -> Result<(), RootPasswordError> {
    match Command::new(program).args(args).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => {
            log::error!("{program} {} failed with {status}", args.join(" "));
            Err(RootPasswordError::RestartSsh(format!(
                "{program} exited with {status}"
            )))
        }
        Err(e) => {
            log::error!("failed to spawn {program} {}: {e}", args.join(" "));
            Err(RootPasswordError::RestartSsh(format!(
                "spawn {program}: {e}"
            )))
        }
    }
}

/// Hash `password`, persist it using `paths`, and restart `scootie-ssh` when
/// `paths.restart_ssh` is enabled so Dropbear drops `-B`.
pub fn set_root_password_with_paths(
    password: &str,
    paths: &RootPasswordPaths,
) -> Result<String, RootPasswordError> {
    let hash = set_root_password_at(
        password,
        &paths.hash_path,
        &paths.shadow_template,
        &paths.runtime_shadow,
    )?;
    if paths.restart_ssh {
        restart_ssh_with("s6-svc", &["-r", "/run/service/scootie-ssh"])?;
    }
    Ok(hash)
}

/// Set the MDB root password using the production paths.
pub fn set_default(password: &str) -> Result<(), RootPasswordError> {
    set_root_password_with_paths(password, &RootPasswordPaths::default()).map(|_| ())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    #[test]
    fn sha512_crypt_matches_drepper_reference_vectors() {
        // Official Ulrich Drepper SHA-crypt test vectors (5000 rounds).
        assert_eq!(
            sha512_crypt("Hello world!", "saltstring"),
            "$6$saltstring$svn8UoSVapNtMuq1ukKS4tPQd8iKwSMHWjl/O817G3uBnIFNjnQJuesI68u4OTLiBFdcbYEdFCoEOfaS35inz1"
        );
        assert_eq!(
            sha512_crypt("a very much longer text to encrypt.  This one even stretches over morethan one line.", "anotherlongsaltstring"),
            "$6$anotherlongsalts$zCB2J77iwc/56nB80mcnR6gCDELuiqcwDzPCm3OZnzRQyxT9pVMJ2vfOf0YI0AvrvfVu.AqASga4nxwhEPO7Z0"
        );
    }

    #[test]
    fn validate_password_rejects_short_and_control_chars() {
        assert!(validate_password("").is_err());
        assert!(validate_password("abc").is_err());
        assert!(validate_password("good\npass").is_err());
        assert!(validate_password("good\0pass").is_err());
        assert!(validate_password("scootie123").is_ok());
    }

    #[test]
    fn set_root_password_persists_hash_and_updates_runtime_shadow() {
        let dir = std::env::temp_dir().join(format!("scootie-pw-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let hash_path = dir.join("root-password.hash");
        let tpl_path = dir.join("shadow.default");
        let rt_path = dir.join("shadow");
        fs::write(&tpl_path, "root::0:0:99999:7:::\ndaemon:!:0:0:99999:7:::\n").unwrap();

        let hash = set_root_password_at("my-scooter-pass", &hash_path, &tpl_path, &rt_path)
            .expect("set root password");
        assert!(hash.starts_with("$6$"));
        assert_eq!(fs::read_to_string(&hash_path).unwrap().trim(), hash);
        assert_eq!(fs::metadata(&hash_path).unwrap().mode() & 0o777, 0o600);

        let rt = fs::read_to_string(&rt_path).unwrap();
        assert!(rt.contains(&format!("root:{hash}:0:0:99999:7:::")));
        assert!(rt.contains("daemon:!:0:0:99999:7:::"));
        assert_eq!(fs::metadata(&rt_path).unwrap().mode() & 0o777, 0o600);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_runtime_shadow_preserves_existing_inode_and_tightens_mode() {
        let dir =
            std::env::temp_dir().join(format!("scootie-pw-inode-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let hash_path = dir.join("root-password.hash");
        let tpl_path = dir.join("shadow.default");
        let rt_path = dir.join("shadow");
        fs::write(&tpl_path, "root::0:0:99999:7:::\ndaemon:!:0:0:99999:7:::\n").unwrap();
        fs::write(&rt_path, "root::0:0:99999:7:::\ndaemon:!:0:0:99999:7:::\n").unwrap();
        fs::set_permissions(&rt_path, Permissions::from_mode(0o644)).unwrap();

        let original_ino = fs::metadata(&rt_path).unwrap().ino();

        // Direct in-place update keeps the inode and tightens permissions to 0o600.
        write_runtime_shadow(&rt_path, "root:$6$first:0:0:99999:7:::\n").unwrap();
        let after_direct = fs::metadata(&rt_path).unwrap();
        assert_eq!(after_direct.ino(), original_ino, "inode must be preserved");
        assert_eq!(after_direct.mode() & 0o777, 0o600);

        // Full set_root_password_with_paths also preserves the inode.
        let paths = RootPasswordPaths {
            hash_path: hash_path.clone(),
            shadow_template: tpl_path,
            runtime_shadow: rt_path.clone(),
            restart_ssh: false,
        };
        let hash = set_root_password_with_paths("new-scooter-pass", &paths).unwrap();
        let after_set = fs::metadata(&rt_path).unwrap();
        assert_eq!(
            after_set.ino(),
            original_ino,
            "inode must survive password set"
        );
        assert_eq!(after_set.mode() & 0o777, 0o600);
        assert!(fs::read_to_string(&rt_path)
            .unwrap()
            .contains(&format!("root:{hash}:0:0:99999:7:::")));
        assert_eq!(fs::read_to_string(&hash_path).unwrap().trim(), hash);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_runtime_shadow_replaces_atomically_when_etc_shadow_is_symlink() {
        let dir =
            std::env::temp_dir().join(format!("scootie-pw-atomic-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let rt_path = dir.join("run-shadow");
        let etc_link = dir.join("etc-shadow");
        fs::write(&rt_path, "root::0:0:99999:7:::\n").unwrap();
        fs::set_permissions(&rt_path, Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&rt_path, &etc_link).unwrap();

        let original_ino = fs::metadata(&rt_path).unwrap().ino();
        let updated = "root:$6$atomic:0:0:99999:7:::\n";
        write_runtime_shadow_for(&rt_path, updated, &etc_link).unwrap();

        let after = fs::metadata(&rt_path).unwrap();
        assert_ne!(
            after.ino(),
            original_ino,
            "symlink layout must atomically rename a new inode rather than truncating in-place"
        );
        assert_eq!(after.mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&rt_path).unwrap(), updated);
        assert_eq!(fs::read_to_string(&etc_link).unwrap(), updated);
        assert!(!rt_path.with_extension("tmp").exists());

        // Absent `/etc/shadow` also defaults to atomic replacement.
        let missing_etc = dir.join("missing-etc-shadow");
        let ino_before = after.ino();
        let updated2 = "root:$6$atomic2:0:0:99999:7:::\n";
        write_runtime_shadow_for(&rt_path, updated2, &missing_etc).unwrap();
        let after2 = fs::metadata(&rt_path).unwrap();
        assert_ne!(after2.ino(), ino_before);
        assert_eq!(after2.mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&rt_path).unwrap(), updated2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restart_ssh_reports_spawn_and_nonzero_exit_errors() {
        assert!(matches!(
            restart_ssh_with("/nonexistent/scootie-s6-svc-missing", &["-r"]),
            Err(RootPasswordError::RestartSsh(_))
        ));
        assert!(matches!(
            restart_ssh_with("/bin/sh", &["-c", "exit 7"]),
            Err(RootPasswordError::RestartSsh(msg)) if msg.contains("exited")
        ));
        assert!(restart_ssh_with("/bin/sh", &["-c", "exit 0"]).is_ok());
    }
}
