//! The on-target HTTP half of [`crate::device::UpdateTransport`]: the release index and a
//! resumable, checksum-verified artifact download.
//!
//! This is the real implementation the shipped binary composes with its
//! `swupdate` and peer seams; the harness scripted transports stay separate. It
//! is blocking (`ureq` + rustls, no async runtime) because the service drives it
//! from one explicit state machine on a single thread.
//!
//! Supports both the per-board publisher index schema and the channel-keyed
//! JSON index schema (`latest.json` as `{channel: Release}`, `<channel>.json`
//! as `[Release]`, with `tag_name`, `name`, `published_at`, `prerelease`, and
//! `assets[] {name,size,url,sha256}`). The asset for the board variant is
//! selected by exact name.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::device::{DeviceError, Release, ReleaseIndex};

fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

/// True when a WebPKI root CA subject belongs to a compromised/excluded CA
/// hierarchy (eMudhra / emSign / AAA Certificate Services).
fn is_excluded_root(subject: &[u8]) -> bool {
    const EXCLUDED_SUBJECT_TOKENS: [&[u8]; 3] =
        [b"emsign", b"emudhra", b"aaa certificate services"];
    EXCLUDED_SUBJECT_TOKENS
        .iter()
        .any(|token| contains_ascii_case_insensitive(subject, token))
}

fn filtered_root_store() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(
        webpki_roots::TLS_SERVER_ROOTS
            .iter()
            .filter(|anchor| !is_excluded_root(&anchor.subject))
            .cloned(),
    );
    roots
}

/// Build the shared rustls client configuration used by all outbound OTA HTTP
/// agents, explicitly stripping compromised eMudhra / emSign / AAA Certificate
/// Services trust anchors from `webpki-roots`.
pub(crate) fn tls_client_config() -> Arc<rustls::ClientConfig> {
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(filtered_root_store())
        .with_no_client_auth();
    Arc::new(config)
}

/// The release origin plus the variant whose assets are selected.
pub struct HttpTransport {
    base_url: String,
    variant: String,
    agent: ureq::Agent,
    download: Option<DownloadState>,
    /// A 416 resume ended the transfer: the next `download_step` reports it
    /// complete (416 indicates the partial file already holds the whole asset).
    completed: Option<(String, u64)>,
    /// The artifact this transport last wrote, so a digest mismatch discards a
    /// download but never deletes a user-supplied local file.
    downloaded: Option<String>,
}

struct DownloadState {
    url: String,
    dest: String,
    part: String,
    file: File,
    reader: Box<dyn Read + Send + Sync + 'static>,
    done: u64,
    total: u64,
}

impl HttpTransport {
    pub fn new(base_url: impl Into<String>, variant: impl Into<String>) -> HttpTransport {
        let agent = ureq::AgentBuilder::new()
            .tls_config(tls_client_config())
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(30))
            .timeout_write(Duration::from_secs(30))
            .build();
        HttpTransport {
            base_url: base_url.into(),
            variant: variant.into(),
            agent,
            download: None,
            completed: None,
            downloaded: None,
        }
    }

    /// Update the release-index base URL at runtime (e.g. from `updates.<c>.releases-url`).
    pub fn set_base_url(&mut self, base_url: impl Into<String>) {
        let url = base_url.into();
        if !url.is_empty() && self.base_url != url {
            self.base_url = url;
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

impl HttpTransport {
    /// Fetch `latest.json` plus each present channel's `<channel>.json`.
    ///
    /// Supports both the `tools/release-publish.py` per-board schema
    /// (`{"version": "...", "board": "...", "assets": {"swu": {...}, "zck": {...}}}`)
    /// with relative URL resolution AND the channel-keyed release-list schema
    /// (`{"stable": Release, ...}` / `[Release]`).
    pub fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        let latest = self.fetch_json("latest.json")?;
        let obj = latest
            .as_object()
            .ok_or_else(|| DeviceError::Network("latest.json: expected a JSON object".into()))?;
        if is_publisher_index(obj) {
            return self.release_index_publisher(&latest);
        }
        let mut names: Vec<String> = obj.keys().cloned().collect();
        names.sort();
        let mut index = ReleaseIndex::default();
        let collect_dbc_peer = variant_matches(&self.variant, "mdb");
        for channel in names {
            if obj[&channel]
                .get("tag_name")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty())
            {
                index.channels.insert(channel.clone());
            }
            if let Some(release) = self.release_from(&channel, &obj[&channel]) {
                index.latest.push(release);
            }
            if collect_dbc_peer {
                if let Some(dbc_rel) = self.release_from_variant(&channel, &obj[&channel], "dbc") {
                    index.peer_latest.push(dbc_rel);
                }
            }
            // The per-channel list is what a channel switch is resolved from. A
            // channel with no document (pruned, or a manifest-only index)
            // carries no list; any other failure is a real index failure.
            match self.fetch_json(&format!("{channel}.json")) {
                Ok(value) => {
                    let Some(list) = value.as_array() else {
                        return Err(DeviceError::Network(format!(
                            "{channel}.json: expected an array of releases"
                        )));
                    };
                    let releases: Vec<Release> = list
                        .iter()
                        .filter_map(|release| self.release_from(&channel, release))
                        .collect();
                    if !releases.is_empty() {
                        index.per_channel.insert(channel, releases);
                    }
                }
                Err(DeviceError::Missing(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(index)
    }

    /// Parse a `tools/release-publish.py` per-board tree (`latest.json` plus
    /// any present `{stable,testing,nightly}.json` documents).
    fn release_index_publisher(
        &self,
        latest: &serde_json::Value,
    ) -> Result<ReleaseIndex, DeviceError> {
        let mut index = ReleaseIndex::default();
        let mut seen_channels = std::collections::BTreeSet::new();
        let collect_dbc_peer = variant_matches(&self.variant, "mdb");
        for channel in ["stable", "testing", "nightly"] {
            match self.fetch_json(&format!("{channel}.json")) {
                Ok(value) => {
                    index.channels.insert(channel.to_string());
                    if let Some(release) = self.publisher_release_from(channel, &value) {
                        seen_channels.insert(channel.to_string());
                        index.latest.push(release.clone());
                        index.per_channel.insert(channel.to_string(), vec![release]);
                    }
                    if collect_dbc_peer {
                        if let Some(dbc_rel) =
                            self.publisher_release_for_variant(channel, &value, "dbc")
                        {
                            index.peer_latest.push(dbc_rel);
                        }
                    }
                }
                Err(DeviceError::Missing(_)) => {}
                Err(e) => return Err(e),
            }
        }
        if let Some(version) = latest.get("version").and_then(|v| v.as_str()) {
            let channel = crate::config::infer_channel_from_version(version)
                .map(|c| c.wire())
                .unwrap_or("stable");
            index.channels.insert(channel.to_string());
            if !seen_channels.contains(channel) {
                if let Some(release) = self.publisher_release_from(channel, latest) {
                    index.latest.push(release);
                }
            }
            if collect_dbc_peer && !index.peer_latest.iter().any(|r| r.channel == channel) {
                if let Some(dbc_rel) = self.publisher_release_for_variant(channel, latest, "dbc") {
                    index.peer_latest.push(dbc_rel);
                }
            }
        }
        Ok(index)
    }

    /// Decode one `tools/release-publish.py` release document:
    /// `{"version": "...", "board": "mdb"|"dbc", "assets": {"swu": {...}, "zck": {...}}}`.
    fn publisher_release_from(&self, channel: &str, value: &serde_json::Value) -> Option<Release> {
        self.publisher_release_for_variant(channel, value, &self.variant)
    }

    fn publisher_release_for_variant(
        &self,
        channel: &str,
        value: &serde_json::Value,
        variant: &str,
    ) -> Option<Release> {
        let tag = value.get("version")?.as_str()?.trim().to_string();
        if tag.is_empty() {
            return None;
        }
        let board = value.get("board")?.as_str()?.trim();
        if !variant_matches(board, variant) {
            return None;
        }
        let swu = value.get("assets")?.as_object()?.get("swu")?.as_object()?;
        let raw_url = swu.get("url")?.as_str()?.trim();
        if raw_url.is_empty() {
            return None;
        }
        let asset_url = resolve_url(&self.base_url, raw_url);
        let asset_name = raw_url
            .split('?')
            .next()
            .unwrap_or(raw_url)
            .rsplit('/')
            .next()
            .unwrap_or(raw_url)
            .to_string();
        let size = swu.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        let sha256 = swu
            .get("sha256")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        Some(Release {
            channel: channel.to_string(),
            tag,
            variant: board.to_string(),
            asset_name,
            asset_url,
            size,
            sha256,
        })
    }
    /// Open (or resume) a download; returns the artifact's total size.
    pub fn download_open(
        &mut self,
        url: &str,
        dest: &str,
        resume_from: u64,
    ) -> Result<u64, DeviceError> {
        let part = format!("{dest}.part");
        if let Some(parent) = Path::new(dest).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| DeviceError::Network(format!("{dest}: {e}")))?;
            }
        }
        self.download = None;
        self.completed = None;

        // The service opens at zero; an interrupted transfer still resumes
        // because the transport discovers the `.part` from the previous run.
        let mut offset = resume_from;
        if offset == 0 {
            if let Ok(meta) = std::fs::metadata(&part) {
                if meta.is_file() {
                    offset = meta.len();
                }
            }
        } else if !Path::new(&part).exists() {
            offset = 0;
        }

        let mut request = self.agent.get(url);
        if offset > 0 {
            request = request.set("Range", &format!("bytes={offset}-"));
        }
        let response = match request.call() {
            Ok(response) => response,
            // A range at/past the end means the partial was already whole:
            // finalize it rather than failing.
            Err(ureq::Error::Status(416, _)) if offset > 0 => {
                if Path::new(&part).exists() {
                    std::fs::rename(&part, dest)
                        .map_err(|e| DeviceError::Network(format!("{dest}: finalize: {e}")))?;
                }
                // Track this as a downloaded file so a digest mismatch discards it.
                self.downloaded = Some(dest.to_string());
                self.completed = Some((url.to_string(), offset));
                return Ok(offset);
            }
            Err(e) => return Err(http_error(url, e)),
        };

        let status = response.status();
        if status == 200 && offset > 0 {
            // The server ignored the Range header: restart from zero rather
            // than appending a full body to a partial.
            offset = 0;
        } else if status != 200 && status != 206 {
            return Err(DeviceError::Network(format!(
                "{url}: unexpected HTTP {status}"
            )));
        }
        let length = response
            .header("Content-Length")
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let total = if status == 206 {
            offset + length
        } else {
            length
        };

        let file = if offset > 0 {
            OpenOptions::new().append(true).open(&part)
        } else {
            File::create(&part)
        }
        .map_err(|e| DeviceError::Network(format!("{part}: {e}")))?;

        self.download = Some(DownloadState {
            url: url.to_string(),
            dest: dest.to_string(),
            part,
            file,
            reader: response.into_reader(),
            done: offset,
            total,
        });
        Ok(total)
    }

    /// One bounded read/append step: `(bytes done, complete)`.
    pub fn download_step(&mut self, url: &str, max_bytes: u64) -> Result<(u64, bool), DeviceError> {
        if let Some((completed_url, done)) = self.completed.clone() {
            if completed_url == url {
                self.completed = None;
                return Ok((done, true));
            }
        }
        let Some(mut state) = self.download.take() else {
            return Err(DeviceError::Network(format!("{url}: no download open")));
        };
        if state.url != url {
            self.download = Some(state);
            return Err(DeviceError::Network(format!(
                "{url}: download not open for this URL"
            )));
        }
        let n = io::copy(&mut state.reader.by_ref().take(max_bytes), &mut state.file)
            .map_err(|e| DeviceError::Network(format!("{url}: read: {e}")))?;
        state.done += n;
        // With a known total the last byte decides; without one, a short read
        // is EOF (a full-budget read may or may not be the end).
        let complete = if state.total > 0 {
            state.done >= state.total
        } else {
            n < max_bytes
        };
        if complete {
            let done = state.done;
            let _ = state.file.flush();
            drop(state.file);
            std::fs::rename(&state.part, &state.dest)
                .map_err(|e| DeviceError::Network(format!("{}: finalize: {e}", state.dest)))?;
            self.downloaded = Some(state.dest);
            return Ok((done, true));
        }
        let done = state.done;
        self.download = Some(state);
        Ok((done, false))
    }

    /// Streaming SHA-256; a mismatched artifact this transport wrote is removed.
    pub fn verify_sha256(&mut self, path: &str, expected: &str) -> Result<(), DeviceError> {
        let expected = expected.strip_prefix("sha256:").unwrap_or(expected);
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(DeviceError::Missing(format!("{path}: {e}")));
            }
            Err(e) => return Err(DeviceError::Network(format!("{path}: {e}"))),
        };
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let n = file
                .read(&mut buffer)
                .map_err(|e| DeviceError::Network(format!("{path}: read: {e}")))?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
        }
        let actual: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if actual != expected.to_ascii_lowercase() {
            // Removing the file prevents a bad artifact left in place from
            // turning every retry into the same mismatch. Only a file this
            // transport downloaded is removed, never a user's local
            // `update-from-file` source.
            if self.downloaded.as_deref() == Some(path) {
                let _ = std::fs::remove_file(path);
                self.downloaded = None;
            }
            return Err(DeviceError::ChecksumMismatch(format!(
                "{path}: expected {expected}, got {actual}"
            )));
        }
        Ok(())
    }

    fn fetch_json(&self, name: &str) -> Result<serde_json::Value, DeviceError> {
        let url = format!("{}/{}", self.base_url.trim_end_matches('/'), name);
        let response = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| http_error(&url, e))?;
        let body = response
            .into_string()
            .map_err(|e| DeviceError::Network(format!("{url}: read: {e}")))?;
        serde_json::from_str(&body)
            .map_err(|e| DeviceError::Network(format!("{url}: invalid JSON: {e}")))
    }

    fn release_from(&self, channel: &str, value: &serde_json::Value) -> Option<Release> {
        self.release_from_variant(channel, value, &self.variant)
    }

    fn release_from_variant(
        &self,
        channel: &str,
        value: &serde_json::Value,
        variant: &str,
    ) -> Option<Release> {
        let tag = value.get("tag_name")?.as_str()?.to_string();
        let assets = value.get("assets")?.as_array()?;
        // The release's own SWU carries the detached zchunk header.
        let (asset_name, raw_url, size, sha256) = select_asset(assets, variant, &tag, ".swu")?;
        let asset_url = resolve_url(&self.base_url, raw_url);
        Some(Release {
            channel: channel.to_string(),
            tag,
            variant: variant.to_string(),
            asset_name: asset_name.to_string(),
            asset_url,
            size,
            sha256,
        })
    }
}

fn is_publisher_index(obj: &serde_json::Map<String, serde_json::Value>) -> bool {
    obj.get("version").is_some_and(|v| v.is_string())
        && obj.get("assets").is_some_and(|v| v.is_object())
}

/// Match board/variant tokens across `"mdb"` vs `"scootie-mdb"` (the OS release
/// `VARIANT_ID` carries `${MACHINE}` while `release-publish.py` emits `"mdb"`/`"dbc"`).
pub(crate) fn variant_matches(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> &str {
        let t = s.trim();
        t.strip_prefix("scootie-").unwrap_or(t)
    }
    norm(a) == norm(b)
}

/// Resolve an asset URL (absolute `http(s)://...`, origin-relative `/...`, or
/// index-relative `scootie-mdb-....swu`) against the index `base_url`.
pub(crate) fn resolve_url(base_url: &str, href: &str) -> String {
    if href.starts_with("http://") || href.starts_with("https://") {
        return href.to_string();
    }
    if href.starts_with('/') {
        if let Some(scheme_end) = base_url.find("://") {
            let after_scheme = &base_url[scheme_end + 3..];
            let authority_end = after_scheme
                .find('/')
                .map(|i| scheme_end + 3 + i)
                .unwrap_or(base_url.len());
            return format!("{}{}", &base_url[..authority_end], href);
        }
    }
    let rel = href.strip_prefix("./").unwrap_or(href);
    format!("{}/{}", base_url.trim_end_matches('/'), rel)
}

/// Select the asset for `variant`: **exact name only**. The image build names
/// artifacts `scootie-<MACHINE>-<tag><ext>`, where `<ext>` is `.swu` or
/// `.full.swu`. Substring matching is unsafe here — a bootstrap image
/// `scootie-<variant>-bootstrap-<tag>.swu` contains `-<variant>-` too, and
/// picking it would install a bootstrap image — so a release that carries only
/// such a sibling has no asset for this variant.
fn select_asset<'a>(
    assets: &'a [serde_json::Value],
    variant: &str,
    tag: &str,
    ext: &str,
) -> Option<(&'a str, &'a str, u64, String)> {
    let want = format!("scootie-{variant}-{tag}{ext}");
    for asset in assets {
        let Some(name) = asset.get("name").and_then(|value| value.as_str()) else {
            continue;
        };
        if name != want {
            continue;
        }
        let Some(url) = asset.get("url").and_then(|value| value.as_str()) else {
            continue;
        };
        let size = asset
            .get("size")
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        let sha256 = asset
            .get("sha256")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string();
        return Some((name, url, size, sha256));
    }
    None
}

/// A 404/410 is "gone" (`Missing`), everything else is a network failure.
fn http_error(url: &str, err: ureq::Error) -> DeviceError {
    match err {
        ureq::Error::Status(code, _) if code == 404 || code == 410 => {
            DeviceError::Missing(format!("{url}: HTTP {code}"))
        }
        ureq::Error::Status(code, _) => DeviceError::Network(format!("{url}: HTTP {code}")),
        ureq::Error::Transport(transport) => DeviceError::Network(format!("{url}: {transport}")),
    }
}

#[cfg(test)]
#[path = "../tests/unit/http.rs"]
mod tests;
