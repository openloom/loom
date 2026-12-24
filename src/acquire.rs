use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flate2::read::MultiGzDecoder;
use sha2::{Digest as Sha2Digest, Sha256};
use tempfile::NamedTempFile;

use crate::blob::BlobStore;
use crate::chunker::chunk_and_store_file;
use crate::error::{LoomError, Result};
use crate::ops::{BuiltIngest, open_file_no_follow};
use crate::recipe::{
    ArtifactRecipe, CompressionOp, RecipeSource, TreeOp, UnpackOp,
};
use crate::wire::{
    ChunkMap, FileDigest, MAX_PATH_BYTES, MapDigest, Tree, TreeDigest, TreeEntry, TreeEntryKind,
    mode_is_executable, validate_tier_a_name, validate_tree_symlinks, validate_wire_symlink_target,
};

pub const DEFAULT_MAX_COMPRESSED_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB
pub const DEFAULT_MAX_UNCOMPRESSED_BYTES: u64 = 16 * 1024 * 1024 * 1024; // 16 GiB
pub const DEFAULT_MAX_EXPANSION_RATIO: f64 = 100.0;
pub const DEFAULT_RATIO_FLOOR_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB
pub const DEFAULT_MAX_ENTRIES: usize = 500_000;
pub const DEFAULT_MAX_PATH_DEPTH: usize = 128;
pub const MAX_HTTP_REDIRECTS: usize = 10;

#[derive(Debug, Clone)]
pub struct AcquisitionLimits {
    pub max_compressed_bytes: u64,
    pub max_uncompressed_bytes: u64,
    pub max_expansion_ratio: f64,
    pub ratio_floor_bytes: u64,
    pub max_entries: usize,
    pub max_path_bytes: usize,
    pub max_path_depth: usize,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    /// Only enabled in test harnesses targeting localhost HTTP fixtures; production CLI sets `false`.
    pub allow_http_for_tests: bool,
}

impl Default for AcquisitionLimits {
    fn default() -> Self {
        Self {
            max_compressed_bytes: DEFAULT_MAX_COMPRESSED_BYTES,
            max_uncompressed_bytes: DEFAULT_MAX_UNCOMPRESSED_BYTES,
            max_expansion_ratio: DEFAULT_MAX_EXPANSION_RATIO,
            ratio_floor_bytes: DEFAULT_RATIO_FLOOR_BYTES,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_path_bytes: MAX_PATH_BYTES,
            max_path_depth: DEFAULT_MAX_PATH_DEPTH,
            connect_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(120),
            allow_http_for_tests: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcquiredSourceDigest {
    pub size: u64,
    pub blake3: String, // "blake3:<64-hex>"
    pub sha256: String, // "sha256:<64-hex>"
}

#[derive(Debug, Clone, Default)]
pub struct ExpectedSource {
    pub size: Option<u64>,
    pub blake3: Option<String>,
    pub sha256: Option<String>,
}

pub(crate) struct AcquiredArtifact {
    pub source_digest: AcquiredSourceDigest,
    pub built: BuiltIngest,
    pub acquisition_cost: f64,
}

struct HashState {
    blake3: blake3::Hasher,
    sha256: Sha256,
    bytes_read: u64,
    limit: u64,
}

#[derive(Clone)]
struct SharedHashState(Arc<Mutex<HashState>>);

impl SharedHashState {
    fn new(limit: u64) -> Self {
        Self(Arc::new(Mutex::new(HashState {
            blake3: blake3::Hasher::new(),
            sha256: Sha256::new(),
            bytes_read: 0,
            limit,
        })))
    }

    fn bytes_read(&self) -> u64 {
        self.0.lock().unwrap().bytes_read
    }

    fn finalize(&self) -> AcquiredSourceDigest {
        let g = self.0.lock().unwrap();
        let b3 = g.blake3.clone().finalize().to_hex().to_string();
        let s2 = crate::wire::encode_hex(&g.sha256.clone().finalize());
        AcquiredSourceDigest {
            size: g.bytes_read,
            blake3: format!("blake3:{b3}"),
            sha256: format!("sha256:{s2}"),
        }
    }
}

struct HashingReader<R: Read> {
    inner: R,
    state: SharedHashState,
}

impl<R: Read> HashingReader<R> {
    fn new(inner: R, state: SharedHashState) -> Self {
        Self { inner, state }
    }

    /// Explicitly drain remaining bytes and reject unexpected trailing data after inner decoding
    /// finishes (RFC 0004 §3: guarantees 100% of acquired bytes are hashed and checked).
    fn assert_exact_eof(&mut self, allow_tar_zero_padding: bool) -> Result<()> {
        let mut buf = [0u8; 8192];
        loop {
            let n = self.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            if allow_tar_zero_padding && buf[..n].iter().all(|&b| b == 0) {
                continue;
            }
            return Err(LoomError::ArchiveViolation {
                reason: format!(
                    "unexpected trailing {n} byte(s) after archive/decompressor end-of-stream"
                ),
                help: Some(
                    "Trailing unconsumed bytes are rejected so source digests cover 100% of acquired bytes."
                        .to_owned(),
                ),
            });
        }
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            let mut st = self.state.0.lock().unwrap();
            let next = st.bytes_read.saturating_add(n as u64);
            if next > st.limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "max_compressed_bytes exceeded (limit {} bytes)",
                        st.limit
                    ),
                ));
            }
            st.bytes_read = next;
            st.blake3.update(&buf[..n]);
            st.sha256.update(&buf[..n]);
        }
        Ok(n)
    }
}

/// Shared monotonic bomb counter guarding both outer decompressors (MultiGzDecoder/zstd, including
/// PAX payloads and trailing zero padding) and logical entry/hardlink expansion.
#[derive(Clone)]
struct SharedBombCounter {
    uncompressed_total: Arc<Mutex<u64>>,
    compressed_state: SharedHashState,
    max_uncompressed_bytes: u64,
    max_expansion_ratio: f64,
    ratio_floor_bytes: u64,
}

impl SharedBombCounter {
    fn new(compressed_state: SharedHashState, limits: &AcquisitionLimits) -> Self {
        Self {
            uncompressed_total: Arc::new(Mutex::new(0)),
            compressed_state,
            max_uncompressed_bytes: limits.max_uncompressed_bytes,
            max_expansion_ratio: limits.max_expansion_ratio,
            ratio_floor_bytes: limits.ratio_floor_bytes,
        }
    }

    fn charge(&self, bytes: u64) -> io::Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        let mut total = self.uncompressed_total.lock().unwrap();
        *total = total.saturating_add(bytes);
        if *total > self.max_uncompressed_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "max_uncompressed_bytes exceeded (limit {} bytes)",
                    self.max_uncompressed_bytes
                ),
            ));
        }
        let comp = self
            .compressed_state
            .bytes_read()
            .max(self.ratio_floor_bytes);
        let ratio = (*total as f64) / (comp as f64);
        if ratio > self.max_expansion_ratio {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "max_expansion_ratio exceeded ({ratio:.1}x > {:.1}x)",
                    self.max_expansion_ratio
                ),
            ));
        }
        Ok(())
    }
}

/// Wrapper that enforces `max_uncompressed_bytes` and `max_expansion_ratio` on every read buffer.
struct BombGuardedReader<R: Read> {
    inner: R,
    counter: SharedBombCounter,
}

impl<R: Read> Read for BombGuardedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.counter.charge(n as u64)?;
        }
        Ok(n)
    }
}

/// Acquire, verify, decode, validate trust boundaries, and chunk a declarative recipe into `blob_store`.
pub(crate) fn acquire_and_ingest_recipe(
    recipe: &ArtifactRecipe,
    project_dir: &Path,
    store_tmp_dir: &Path,
    blob_store: &dyn BlobStore,
    expected: &ExpectedSource,
    limits: &AcquisitionLimits,
) -> Result<AcquiredArtifact> {
    let is_network = matches!(recipe.source, RecipeSource::Https { .. });

    // Merge optional declared `sha256` from `loom.toml` into `expected`.
    let mut effective_expected = expected.clone();
    if effective_expected.sha256.is_none()
        && let RecipeSource::Https {
            sha256: Some(ref s),
            ..
        } = recipe.source
    {
        effective_expected.sha256 = Some(s.clone());
    }

    let (source_digest, built) = match (&recipe.source, &recipe.pipeline.unpack) {
        (RecipeSource::Path { rel_path }, UnpackOp::Unzip) => {
            let abs = resolve_local_source(project_dir, rel_path)?;
            let (mut file, pre_id, digest) =
                hash_local_file_checked(&abs, &effective_expected, limits)?;
            file.seek(SeekFrom::Start(0))?;
            let state = SharedHashState::new(limits.max_compressed_bytes);
            state.0.lock().unwrap().bytes_read = digest.size;
            let built = decode_zip_into_sink(
                &mut file,
                state,
                &recipe.pipeline.tree_ops,
                blob_store,
                limits,
            )?;
            // Stat-stability check (RFC 0004 §3): ensure local ZIP was not modified while reading!
            let post_id = crate::fs_meta::file_identity_from_meta(&file.metadata()?);
            if post_id != pre_id {
                return Err(LoomError::ArchiveViolation {
                    reason: format!(
                        "local ZIP source `{}` changed on disk between hashing and unpacking",
                        abs.display()
                    ),
                    help: None,
                });
            }
            (digest, built)
        }
        (RecipeSource::Https { url, .. }, UnpackOp::Unzip) => {
            let spool_dir = resolve_zip_spool_dir(store_tmp_dir);
            fs::create_dir_all(&spool_dir)?;
            let (mut spool_file, digest) =
                spool_http_to_temp(url, &spool_dir, &effective_expected, limits)?;
            spool_file.seek(SeekFrom::Start(0))?;
            let state = SharedHashState::new(limits.max_compressed_bytes);
            state.0.lock().unwrap().bytes_read = digest.size;
            let built = decode_zip_into_sink(
                spool_file,
                state,
                &recipe.pipeline.tree_ops,
                blob_store,
                limits,
            )?;
            (digest, built)
        }
        (RecipeSource::Path { rel_path }, _) => {
            let abs = resolve_local_source(project_dir, rel_path)?;
            let file = open_regular_local_file(&abs, &effective_expected, limits)?;
            let state = SharedHashState::new(limits.max_compressed_bytes);
            let mut hr = HashingReader::new(BufReader::with_capacity(64 * 1024, file), state.clone());
            let built = decode_streaming_into_sink(
                &mut hr,
                state.clone(),
                recipe.pipeline.compression,
                &recipe.pipeline.unpack,
                &recipe.pipeline.tree_ops,
                blob_store,
                limits,
            )?;
            let digest = state.finalize();
            verify_expected_source(&digest, &effective_expected)?;
            (digest, built)
        }
        (RecipeSource::Https { url, .. }, _) => {
            let body_reader = open_http_stream(url, &effective_expected, limits)?;
            let state = SharedHashState::new(limits.max_compressed_bytes);
            let mut hr = HashingReader::new(body_reader, state.clone());
            let built = decode_streaming_into_sink(
                &mut hr,
                state.clone(),
                recipe.pipeline.compression,
                &recipe.pipeline.unpack,
                &recipe.pipeline.tree_ops,
                blob_store,
                limits,
            )?;
            let digest = state.finalize();
            verify_expected_source(&digest, &effective_expected)?;
            (digest, built)
        }
    };

    // Acquisition cost weight for GDSF (compressed bytes + network overhead for remote recipes).
    let acquisition_cost = if is_network {
        (source_digest.size as f64) + 16.0 * 1024.0 * 1024.0
    } else {
        (source_digest.size as f64).max(1.0)
    };

    Ok(AcquiredArtifact {
        source_digest,
        built,
        acquisition_cost,
    })
}

fn resolve_zip_spool_dir(store_tmp_dir: &Path) -> PathBuf {
    if let Ok(env_dir) = std::env::var("LOOM_TMPDIR")
        && !env_dir.trim().is_empty()
    {
        return PathBuf::from(env_dir);
    }
    store_tmp_dir.to_path_buf()
}

fn resolve_local_source(project_dir: &Path, rel_path: &str) -> Result<PathBuf> {
    let joined = project_dir.join(rel_path);
    let canon_proj = fs::canonicalize(project_dir)?;
    let canon_file = fs::canonicalize(&joined).map_err(|e| LoomError::ArchiveViolation {
        reason: format!("cannot open local source `{}`: {e}", joined.display()),
        help: None,
    })?;
    if !canon_file.starts_with(&canon_proj) {
        return Err(LoomError::ArchiveViolation {
            reason: format!(
                "local source `{rel_path}` resolves outside project root `{}`",
                canon_proj.display()
            ),
            help: None,
        });
    }
    Ok(canon_file)
}

fn open_regular_local_file(
    abs_path: &Path,
    expected: &ExpectedSource,
    limits: &AcquisitionLimits,
) -> Result<File> {
    let meta = fs::symlink_metadata(abs_path)?;
    if !meta.file_type().is_file() {
        return Err(LoomError::ArchiveViolation {
            reason: format!("local source `{}` must be a regular file", abs_path.display()),
            help: None,
        });
    }
    let len = meta.len();
    if len > limits.max_compressed_bytes {
        return Err(LoomError::ArchiveViolation {
            reason: format!(
                "local source `{}` size ({len} B) exceeds max_compressed_bytes ({} B)",
                abs_path.display(),
                limits.max_compressed_bytes
            ),
            help: None,
        });
    }
    if let Some(exp_size) = expected.size
        && len != exp_size
    {
        return Err(LoomError::ArchiveViolation {
            reason: format!(
                "local source `{}` size mismatch: expected {exp_size} B, got {len} B",
                abs_path.display()
            ),
            help: None,
        });
    }
    Ok(open_file_no_follow(abs_path)?)
}

fn hash_local_file_checked(
    abs_path: &Path,
    expected: &ExpectedSource,
    limits: &AcquisitionLimits,
) -> Result<(File, crate::fs_meta::FileIdentity, AcquiredSourceDigest)> {
    let mut file = open_regular_local_file(abs_path, expected, limits)?;
    let pre_id = crate::fs_meta::file_identity_from_meta(&file.metadata()?);
    let state = SharedHashState::new(limits.max_compressed_bytes);
    let mut hr = HashingReader::new(&mut file, state.clone());
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = hr.read(&mut buf)?;
        if n == 0 {
            break;
        }
    }
    let digest = state.finalize();
    verify_expected_source(&digest, expected)?;
    Ok((file, pre_id, digest))
}

fn verify_expected_source(
    actual: &AcquiredSourceDigest,
    expected: &ExpectedSource,
) -> Result<()> {
    if let Some(exp_size) = expected.size
        && actual.size != exp_size
    {
        return Err(LoomError::ArchiveViolation {
            reason: format!(
                "source byte length mismatch: expected {exp_size} B, got {} B",
                actual.size
            ),
            help: Some("Verify upstream archive integrity or re-run `loom lock`.".to_owned()),
        });
    }
    if let Some(ref exp_b3) = expected.blake3
        && &actual.blake3 != exp_b3
    {
        return Err(LoomError::DigestMismatch {
            kind: "recipe source (BLAKE3)",
            expected: exp_b3.clone(),
            actual: actual.blake3.clone(),
        });
    }
    if let Some(ref exp_s2) = expected.sha256
        && &actual.sha256 != exp_s2
    {
        return Err(LoomError::DigestMismatch {
            kind: "recipe source (SHA-256)",
            expected: exp_s2.clone(),
            actual: actual.sha256.clone(),
        });
    }
    Ok(())
}

fn split_scheme(url: &str) -> Option<(String, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    Some((scheme.to_ascii_lowercase(), rest))
}

/// Extract `(scheme, authority)` origin tuple for cross-origin redirect credential stripping.
fn url_origin(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = split_scheme(url)?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    Some((scheme, authority.to_ascii_lowercase()))
}

/// RFC 3986 redirect `Location` resolver handling case-insensitive absolute URLs,
/// protocol-relative `//host/path`, root-relative `/path`, and relative paths against base URLs
/// with or without query/fragment/trailing-slash.
pub fn resolve_redirect_url(current: &str, location: &str) -> Result<String> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err(LoomError::Network {
            url: current.to_owned(),
            reason: "empty redirect Location header".to_owned(),
        });
    }
    if let Some((loc_scheme, loc_rest)) = split_scheme(loc) {
        return Ok(format!("{loc_scheme}://{loc_rest}"));
    }
    let (base_scheme, base_rest) = split_scheme(current).ok_or_else(|| LoomError::Network {
        url: current.to_owned(),
        reason: "malformed base URL".to_owned(),
    })?;
    if let Some(net_path) = loc.strip_prefix("//") {
        return Ok(format!("{base_scheme}://{net_path}"));
    }
    // Strip query and fragment from base before inspecting authority & path.
    let base_no_qf = base_rest.split(['?', '#']).next().unwrap_or(base_rest);
    let (authority, base_path) = match base_no_qf.split_once('/') {
        Some((auth, p)) => (auth, format!("/{p}")),
        None => (base_no_qf, String::new()),
    };
    if loc.starts_with('/') {
        return Ok(format!("{base_scheme}://{authority}{loc}"));
    }
    if loc.starts_with('?') {
        let p = if base_path.is_empty() { "/" } else { &base_path };
        return Ok(format!("{base_scheme}://{authority}{p}{loc}"));
    }
    // Relative path: drop everything after the last `/` in `base_path` (or start at `/` if empty).
    let dir_prefix = match base_path.rfind('/') {
        Some(idx) => &base_path[..=idx],
        None => "/",
    };
    Ok(format!("{base_scheme}://{authority}{dir_prefix}{loc}"))
}

fn is_allowed_http_scheme(url: &str, allow_http_for_tests: bool) -> bool {
    match split_scheme(url) {
        Some((scheme, _)) if scheme == "https" => true,
        Some((scheme, _)) if allow_http_for_tests && scheme == "http" => true,
        _ => false,
    }
}

/// Open a verified streaming HTTP/HTTPS response using `ureq` with manual redirect handling so we
/// strictly block HTTPS->HTTP downgrades and strip `Authorization` across origin boundaries.
fn open_http_stream(
    initial_url: &str,
    expected: &ExpectedSource,
    limits: &AcquisitionLimits,
) -> Result<Box<dyn Read + Send>> {
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(limits.connect_timeout))
        .timeout_recv_body(Some(limits.read_timeout))
        .max_redirects(0)
        .http_status_as_error(false)
        .build();
    let agent = ureq::Agent::new_with_config(config);

    let mut current_url = initial_url.to_owned();
    let initial_origin = url_origin(initial_url);
    let mut auth_header = std::env::var("LOOM_HTTP_AUTH_BEARER")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|tok| format!("Bearer {tok}"));

    for hop in 0..=MAX_HTTP_REDIRECTS {
        if !is_allowed_http_scheme(&current_url, limits.allow_http_for_tests) {
            return Err(LoomError::Network {
                url: current_url,
                reason: "refusing non-HTTPS URL (or HTTPS->HTTP downgrade)".to_owned(),
            });
        }

        let mut req = agent.get(&current_url);
        if let Some(ref auth) = auth_header {
            req = req.header("Authorization", auth);
        }

        let resp = req.call().map_err(|e| LoomError::Network {
            url: current_url.clone(),
            reason: e.to_string(),
        })?;
        let status = resp.status().as_u16();

        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_HTTP_REDIRECTS {
                return Err(LoomError::Network {
                    url: current_url,
                    reason: format!("exceeded maximum redirect count ({MAX_HTTP_REDIRECTS})"),
                });
            }
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| LoomError::Network {
                    url: current_url.clone(),
                    reason: format!("HTTP {status} redirect missing Location header"),
                })?;
            let next_url = resolve_redirect_url(&current_url, loc)?;
            // Reject HTTPS -> HTTP downgrade unconditionally (case-insensitive)!
            let cur_is_https = split_scheme(&current_url).is_some_and(|(s, _)| s == "https");
            let next_is_http = split_scheme(&next_url).is_some_and(|(s, _)| s == "http");
            if cur_is_https && next_is_http {
                return Err(LoomError::Network {
                    url: next_url,
                    reason: "refusing HTTPS-to-HTTP redirect downgrade".to_owned(),
                });
            }
            // Strip Authorization header on cross-origin redirect!
            if url_origin(&next_url) != initial_origin {
                auth_header = None;
            }
            current_url = next_url;
            continue;
        }

        if status != 200 {
            return Err(LoomError::Network {
                url: current_url,
                reason: format!("unexpected HTTP status {status}"),
            });
        }

        if let Some(cl_val) = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            && let Ok(cl) = cl_val.parse::<u64>()
        {
            if cl > limits.max_compressed_bytes {
                return Err(LoomError::ArchiveViolation {
                    reason: format!(
                        "Content-Length ({cl} B) exceeds max_compressed_bytes ({} B)",
                        limits.max_compressed_bytes
                    ),
                    help: None,
                });
            }
            if let Some(exp_size) = expected.size
                && cl != exp_size
            {
                return Err(LoomError::ArchiveViolation {
                    reason: format!(
                        "Content-Length ({cl} B) disagrees with locked source size ({exp_size} B)"
                    ),
                    help: None,
                });
            }
        }

        let reader = resp.into_body().into_reader();
        return Ok(Box::new(reader));
    }

    unreachable!()
}

fn spool_http_to_temp(
    url: &str,
    spool_dir: &Path,
    expected: &ExpectedSource,
    limits: &AcquisitionLimits,
) -> Result<(NamedTempFile, AcquiredSourceDigest)> {
    let stream = open_http_stream(url, expected, limits)?;
    let state = SharedHashState::new(limits.max_compressed_bytes);
    let mut hr = HashingReader::new(stream, state.clone());
    let mut tmp = NamedTempFile::new_in(spool_dir)?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = hr.read(&mut buf)?;
        if n == 0 {
            break;
        }
        tmp.write_all(&buf[..n])?;
    }
    tmp.flush()?;
    let digest = state.finalize();
    verify_expected_source(&digest, expected)?;
    Ok((tmp, digest))
}

// ============================================================================
// Stage B & C: Format decoders + Trust-Boundary Archive Ingest Sink
// ============================================================================

#[derive(Debug, Clone)]
enum SinkEntry {
    Directory,
    File {
        executable: bool,
        size: u64,
        file_digest: FileDigest,
        map_digest: Option<MapDigest>,
    },
    Symlink {
        target: String,
    },
}

struct ArchiveIngestSink<'a> {
    blob_store: &'a dyn BlobStore,
    limits: &'a AcquisitionLimits,
    bomb: SharedBombCounter,
    /// True when the outer decompressed stream is already wrapped in `BombGuardedReader`, so
    /// `visit_file` doesn't double-charge bytes (hardlinks still charge logical expansion).
    stream_already_guarded: bool,
    strip_prefixes: Vec<Vec<String>>,
    subpaths: Vec<Vec<String>>,
    /// Post-`strip_prefix`, pre-`subpath` entries (allows backward TAR hardlinks to resolve
    /// after `strip_prefix` and before `subpath` per RFC 0004 §4!).
    entries: BTreeMap<Vec<String>, SinkEntry>,
    maps_by_digest: BTreeMap<MapDigest, (ChunkMap, Vec<u8>)>,
    entry_count: usize,
    new_chunk_bytes: u64,
    reused_chunk_bytes: u64,
}

impl<'a> ArchiveIngestSink<'a> {
    fn new(
        blob_store: &'a dyn BlobStore,
        tree_ops: &[TreeOp],
        limits: &'a AcquisitionLimits,
        bomb: SharedBombCounter,
        stream_already_guarded: bool,
    ) -> Self {
        let mut strip_prefixes = Vec::new();
        let mut subpaths = Vec::new();
        for op in tree_ops {
            match op {
                TreeOp::StripPrefix(p) => strip_prefixes.push(p.clone()),
                TreeOp::Subpath(p) => subpaths.push(p.clone()),
            }
        }
        Self {
            blob_store,
            limits,
            bomb,
            stream_already_guarded,
            strip_prefixes,
            subpaths,
            entries: BTreeMap::new(),
            maps_by_digest: BTreeMap::new(),
            entry_count: 0,
            new_chunk_bytes: 0,
            reused_chunk_bytes: 0,
        }
    }

    fn bump_entry_count(&mut self) -> Result<()> {
        self.entry_count += 1;
        if self.entry_count > self.limits.max_entries {
            return Err(LoomError::ArchiveViolation {
                reason: format!(
                    "archive entry count exceeds max_entries ({})",
                    self.limits.max_entries
                ),
                help: None,
            });
        }
        Ok(())
    }

    /// Normalize raw archive path, applying leading `./` removal, root `.`/`./` virtual root,
    /// Tier A validation, and `strip_prefix` ancestor allowance (RFC 0004 §4).
    /// Returns `Ok(None)` when the path represents the virtual root directory itself.
    fn normalize_and_strip(&self, raw_path: &str, is_dir: bool) -> Result<Option<Vec<String>>> {
        if raw_path.is_empty() {
            return Err(LoomError::ArchiveViolation {
                reason: "archive contains empty entry path".to_owned(),
                help: None,
            });
        }
        if raw_path.len() > self.limits.max_path_bytes {
            return Err(LoomError::ArchiveViolation {
                reason: format!(
                    "archive path `{raw_path}` exceeds max_path_bytes ({})",
                    self.limits.max_path_bytes
                ),
                help: None,
            });
        }
        if raw_path.contains('\0') || raw_path.contains('\\') {
            return Err(LoomError::ArchiveViolation {
                reason: format!("archive path `{raw_path}` contains forbidden NUL or `\\`"),
                help: None,
            });
        }
        if raw_path.starts_with('/') {
            return Err(LoomError::ArchiveViolation {
                reason: format!("archive path `{raw_path}` is absolute"),
                help: None,
            });
        }
        let b = raw_path.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return Err(LoomError::ArchiveViolation {
                reason: format!("archive path `{raw_path}` contains Windows drive prefix"),
                help: None,
            });
        }

        // Benign leading `./` wrapper removal + standalone `.` / `./` as virtual root.
        let mut s = raw_path;
        if s == "." || s == "./" {
            if !is_dir {
                return Err(LoomError::ArchiveViolation {
                    reason: format!("non-directory entry at archive root `{raw_path}`"),
                    help: None,
                });
            }
            return Ok(None);
        }
        if let Some(rest) = s.strip_prefix("./") {
            s = rest;
        }
        if is_dir && let Some(rest) = s.strip_suffix('/') {
            s = rest;
        }
        if s.is_empty() || s == "." {
            if !is_dir {
                return Err(LoomError::ArchiveViolation {
                    reason: format!("non-directory entry at archive root `{raw_path}`"),
                    help: None,
                });
            }
            return Ok(None);
        }

        let mut segs = Vec::new();
        for seg in s.split('/') {
            validate_tier_a_name(seg).map_err(|e| LoomError::ArchiveViolation {
                reason: format!("invalid archive path `{raw_path}`: {e}"),
                help: None,
            })?;
            segs.push(seg.to_owned());
        }
        if segs.len() > self.limits.max_path_depth {
            return Err(LoomError::ArchiveViolation {
                reason: format!(
                    "archive path `{raw_path}` exceeds max_path_depth ({})",
                    self.limits.max_path_depth
                ),
                help: None,
            });
        }

        // Apply ordered `strip_prefix` transforms (RFC 0004 §4):
        // Allow ancestor directory entries (`a/`, `a/b/`) for `strip_prefix = "a/b"` as virtual root;
        // reject non-directories at ancestors and any path outside `<prefix>` fail-closed!
        for prefix in &self.strip_prefixes {
            if segs.len() <= prefix.len() {
                if prefix[..segs.len()] == segs[..] {
                    if !is_dir {
                        return Err(LoomError::ArchiveViolation {
                            reason: format!(
                                "non-directory entry `{raw_path}` conflicts with strip_prefix `{}`",
                                prefix.join("/")
                            ),
                            help: None,
                        });
                    }
                    return Ok(None);
                }
                return Err(LoomError::ArchiveViolation {
                    reason: format!(
                        "archive entry `{raw_path}` does not match strip_prefix `{}`",
                        prefix.join("/")
                    ),
                    help: None,
                });
            }
            if segs[..prefix.len()] != prefix[..] {
                return Err(LoomError::ArchiveViolation {
                    reason: format!(
                        "archive entry `{raw_path}` does not match strip_prefix `{}`",
                        prefix.join("/")
                    ),
                    help: None,
                });
            }
            segs = segs.split_off(prefix.len());
        }

        Ok(Some(segs))
    }

    fn ensure_parent_dirs(&mut self, segs: &[String]) -> Result<()> {
        for len in 1..segs.len() {
            let parent = segs[..len].to_vec();
            match self.entries.get(&parent) {
                Some(SinkEntry::Directory) => {}
                Some(_) => {
                    return Err(LoomError::ArchiveViolation {
                        reason: format!(
                            "path conflict: `{}` is both a directory and a non-directory entry",
                            parent.join("/")
                        ),
                        help: None,
                    });
                }
                None => {
                    self.entries.insert(parent, SinkEntry::Directory);
                }
            }
        }
        Ok(())
    }

    fn visit_dir(&mut self, raw_path: &str) -> Result<()> {
        self.bump_entry_count()?;
        let Some(segs) = self.normalize_and_strip(raw_path, true)? else {
            return Ok(());
        };
        self.ensure_parent_dirs(&segs)?;
        match self.entries.get(&segs) {
            Some(SinkEntry::Directory) => Ok(()),
            Some(_) => Err(LoomError::ArchiveViolation {
                reason: format!(
                    "path conflict: directory `{}` collides with existing non-directory entry",
                    segs.join("/")
                ),
                help: None,
            }),
            None => {
                self.entries.insert(segs, SinkEntry::Directory);
                Ok(())
            }
        }
    }

    fn visit_file<R: Read>(
        &mut self,
        raw_path: &str,
        executable: bool,
        expected_size: u64,
        reader: R,
    ) -> Result<()> {
        self.bump_entry_count()?;
        let Some(segs) = self.normalize_and_strip(raw_path, false)? else {
            return Err(LoomError::ArchiveViolation {
                reason: format!("file `{raw_path}` cannot occupy virtual root"),
                help: None,
            });
        };
        if self.entries.contains_key(&segs) {
            return Err(LoomError::ArchiveViolation {
                reason: format!("duplicate archive entry `{}`", segs.join("/")),
                help: None,
            });
        }
        self.ensure_parent_dirs(&segs)?;

        let chunked = if self.stream_already_guarded {
            chunk_and_store_file(reader, expected_size, self.blob_store)
        } else {
            let guarded = BombGuardedReader {
                inner: reader,
                counter: self.bomb.clone(),
            };
            chunk_and_store_file(guarded, expected_size, self.blob_store)
        }
        .map_err(|e| match e {
            LoomError::Io(io_e) if io_e.kind() == io::ErrorKind::InvalidData => {
                LoomError::ArchiveViolation {
                    reason: io_e.to_string(),
                    help: None,
                }
            }
            other => other,
        })?;

        self.new_chunk_bytes = self.new_chunk_bytes.saturating_add(chunked.new_chunk_bytes);
        self.reused_chunk_bytes = self
            .reused_chunk_bytes
            .saturating_add(chunked.reused_chunk_bytes);

        let map_digest = if let Some(cmap) = chunked.chunk_map {
            let (md, bytes) = cmap.encode_with_digest()?;
            self.maps_by_digest.entry(md).or_insert((cmap, bytes));
            Some(md)
        } else {
            None
        };

        self.entries.insert(
            segs,
            SinkEntry::File {
                executable,
                size: chunked.size,
                file_digest: chunked.file_digest,
                map_digest,
            },
        );
        Ok(())
    }

    fn visit_symlink(&mut self, raw_path: &str, raw_target: &str) -> Result<()> {
        self.bump_entry_count()?;
        let Some(segs) = self.normalize_and_strip(raw_path, false)? else {
            return Err(LoomError::ArchiveViolation {
                reason: format!("symlink `{raw_path}` cannot occupy virtual root"),
                help: None,
            });
        };
        if self.entries.contains_key(&segs) {
            return Err(LoomError::ArchiveViolation {
                reason: format!("duplicate archive entry `{}`", segs.join("/")),
                help: None,
            });
        }
        if raw_target.len() > self.limits.max_path_bytes {
            return Err(LoomError::ArchiveViolation {
                reason: format!(
                    "symlink target on `{}` exceeds max_path_bytes ({})",
                    segs.join("/"),
                    self.limits.max_path_bytes
                ),
                help: None,
            });
        }
        validate_wire_symlink_target(raw_target).map_err(|e| LoomError::ArchiveViolation {
            reason: format!("invalid symlink target on `{}`: {e}", segs.join("/")),
            help: None,
        })?;
        self.ensure_parent_dirs(&segs)?;
        self.entries.insert(
            segs,
            SinkEntry::Symlink {
                target: raw_target.to_owned(),
            },
        );
        Ok(())
    }

    /// Resolve a backward-referencing TAR internal hardlink (`EntryType::Link`) after `strip_prefix`
    /// and before `subpath`, emitting an independent RFC 0001 File entry sharing `(file_digest, map_digest)`.
    fn visit_tar_hardlink(&mut self, raw_path: &str, raw_link_target: &str) -> Result<()> {
        self.bump_entry_count()?;
        let Some(segs) = self.normalize_and_strip(raw_path, false)? else {
            return Err(LoomError::ArchiveViolation {
                reason: format!("hardlink `{raw_path}` cannot occupy virtual root"),
                help: None,
            });
        };
        let Some(target_segs) = self.normalize_and_strip(raw_link_target, false)? else {
            return Err(LoomError::ArchiveViolation {
                reason: format!("hardlink `{raw_path}` target `{raw_link_target}` is invalid"),
                help: None,
            });
        };
        if segs == target_segs {
            return Err(LoomError::ArchiveViolation {
                reason: format!("self-referencing TAR hardlink `{}`", segs.join("/")),
                help: None,
            });
        }
        if self.entries.contains_key(&segs) {
            return Err(LoomError::ArchiveViolation {
                reason: format!("duplicate archive entry `{}`", segs.join("/")),
                help: None,
            });
        }
        let cloned_file = match self.entries.get(&target_segs) {
            Some(SinkEntry::File {
                executable,
                size,
                file_digest,
                map_digest,
            }) => (*executable, *size, *file_digest, *map_digest),
            Some(_) => {
                return Err(LoomError::ArchiveViolation {
                    reason: format!(
                        "TAR hardlink `{}` targets non-regular entry `{}`",
                        segs.join("/"),
                        target_segs.join("/")
                    ),
                    help: None,
                });
            }
            None => {
                return Err(LoomError::ArchiveViolation {
                    reason: format!(
                        "forward-referencing or external TAR hardlink `{}` -> `{}` is not allowed",
                        segs.join("/"),
                        target_segs.join("/")
                    ),
                    help: None,
                });
            }
        };

        // Account resolved hardlink bytes toward logical expansion ceilings (checkout bomb defense).
        let (executable, size, file_digest, map_digest) = cloned_file;
        self.bomb.charge(size).map_err(map_bomb_io)?;

        self.ensure_parent_dirs(&segs)?;
        self.entries.insert(
            segs,
            SinkEntry::File {
                executable,
                size,
                file_digest,
                map_digest,
            },
        );
        Ok(())
    }

    /// Apply any configured `subpath` projections, build canonical RFC 0001 Merkle `Tree` DAG
    /// bottom-up, and enforce post-transform symlink-chain containment.
    fn finish(self) -> Result<BuiltIngest> {
        // Apply ordered `subpath` transforms.
        let mut active_entries = self.entries;
        for sub in &self.subpaths {
            match active_entries.get(sub) {
                Some(SinkEntry::Directory) => {}
                Some(_) => {
                    return Err(LoomError::ArchiveViolation {
                        reason: format!("subpath `{}` is not a directory", sub.join("/")),
                        help: None,
                    });
                }
                None => {
                    return Err(LoomError::ArchiveViolation {
                        reason: format!(
                            "subpath `{}` does not exist in unpacked archive",
                            sub.join("/")
                        ),
                        help: None,
                    });
                }
            }
            let mut next = BTreeMap::new();
            for (path, entry) in active_entries {
                if path.len() > sub.len() && path[..sub.len()] == sub[..] {
                    next.insert(path[sub.len()..].to_vec(), entry);
                }
            }
            active_entries = next;
        }

        // Collect all directories (including root `[]`) and build bottom-up.
        let mut dir_children: BTreeMap<Vec<String>, Vec<(String, SinkEntry)>> = BTreeMap::new();
        dir_children.insert(Vec::new(), Vec::new());

        let mut used_maps: BTreeMap<FileDigest, MapDigest> = BTreeMap::new();
        let mut files_count: u64 = 0;
        let mut symlinks_count: u64 = 0;
        let mut logical_bytes: u64 = 0;

        for (path, entry) in active_entries {
            if matches!(entry, SinkEntry::Directory) {
                dir_children.entry(path.clone()).or_default();
            }
            if let Some((name, parent)) = path.split_last() {
                dir_children
                    .entry(parent.to_vec())
                    .or_default()
                    .push((name.clone(), entry));
            }
        }

        let mut dir_paths: Vec<Vec<String>> = dir_children.keys().cloned().collect();
        dir_paths.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

        let mut dir_digests: HashMap<Vec<String>, TreeDigest> = HashMap::new();
        let mut trees_by_digest: BTreeMap<TreeDigest, (Tree, Vec<u8>)> = BTreeMap::new();

        for rel_dir in dir_paths {
            let children = dir_children.remove(&rel_dir).unwrap_or_default();
            let mut tree_entries = Vec::with_capacity(children.len());
            for (name, entry) in children {
                match entry {
                    SinkEntry::Directory => {
                        let mut child_path = rel_dir.clone();
                        child_path.push(name.clone());
                        let child_dig = dir_digests[&child_path];
                        tree_entries.push(TreeEntry {
                            name,
                            kind: TreeEntryKind::Directory {
                                tree_digest: child_dig,
                            },
                        });
                    }
                    SinkEntry::File {
                        executable,
                        size,
                        file_digest,
                        map_digest,
                    } => {
                        files_count += 1;
                        logical_bytes = logical_bytes.saturating_add(size);
                        if let Some(md) = map_digest {
                            used_maps.entry(file_digest).or_insert(md);
                        }
                        tree_entries.push(TreeEntry {
                            name,
                            kind: TreeEntryKind::File {
                                executable,
                                size,
                                file_digest,
                            },
                        });
                    }
                    SinkEntry::Symlink { target } => {
                        symlinks_count += 1;
                        tree_entries.push(TreeEntry {
                            name,
                            kind: TreeEntryKind::Symlink { target },
                        });
                    }
                }
            }
            let tree = Tree::new_canonical(tree_entries)?;
            let (td, bytes) = tree.encode_with_digest()?;
            dir_digests.insert(rel_dir, td);
            trees_by_digest.entry(td).or_insert((tree, bytes));
        }

        let root_tree_digest = dir_digests[&Vec::<String>::new()];

        // Enforce post-transform symlink-chain & cycle containment!
        validate_tree_symlinks(root_tree_digest, |td| {
            trees_by_digest
                .get(&td)
                .map(|(t, _)| t.clone())
                .ok_or_else(|| LoomError::NotFound(td.to_canonical()))
        })?;

        // Retain only ChunkMaps actually referenced after `subpath` projection.
        let mut final_maps = Vec::new();
        let mut seen_md = std::collections::HashSet::new();
        for &md in used_maps.values() {
            if seen_md.insert(md)
                && let Some((cmap, bytes)) = self.maps_by_digest.get(&md)
            {
                final_maps.push((md, cmap.clone(), bytes.clone()));
            }
        }

        Ok(BuiltIngest {
            root_tree_digest,
            trees: trees_by_digest
                .into_iter()
                .map(|(d, (t, b))| (d, t, b))
                .collect(),
            maps: final_maps,
            snapshot_maps: used_maps.into_iter().collect(),
            files: files_count,
            directories: dir_digests.len() as u64,
            symlinks: symlinks_count,
            logical_bytes,
            new_chunk_bytes: self.new_chunk_bytes,
            reused_chunk_bytes: self.reused_chunk_bytes,
        })
    }
}

fn decode_streaming_into_sink<R: Read>(
    hr: &mut HashingReader<R>,
    state: SharedHashState,
    compression: CompressionOp,
    unpack: &UnpackOp,
    tree_ops: &[TreeOp],
    blob_store: &dyn BlobStore,
    limits: &AcquisitionLimits,
) -> Result<BuiltIngest> {
    let bomb = SharedBombCounter::new(state, limits);
    let outer_guarded = matches!(
        (compression, unpack),
        (CompressionOp::Gunzip | CompressionOp::Unzstd, UnpackOp::Untar)
            | (CompressionOp::None, UnpackOp::Untar)
    );
    let mut sink = ArchiveIngestSink::new(blob_store, tree_ops, limits, bomb.clone(), outer_guarded);

    match (compression, unpack) {
        (CompressionOp::None, UnpackOp::Raw { filename, executable }) => {
            decode_raw_into_sink(&mut *hr, filename, *executable, &mut sink)?;
            hr.assert_exact_eof(false)?;
        }
        (CompressionOp::Gunzip, UnpackOp::Raw { filename, executable }) => {
            let mut dec = MultiGzDecoder::new(&mut *hr);
            decode_raw_into_sink(&mut dec, filename, *executable, &mut sink)?;
            drop(dec);
            hr.assert_exact_eof(false)?;
        }
        (CompressionOp::Unzstd, UnpackOp::Raw { filename, executable }) => {
            let mut dec = zstd::stream::read::Decoder::new(&mut *hr).map_err(|e| {
                LoomError::ArchiveViolation {
                    reason: format!("invalid zstd stream: {e}"),
                    help: None,
                }
            })?;
            decode_raw_into_sink(&mut dec, filename, *executable, &mut sink)?;
            drop(dec);
            hr.assert_exact_eof(false)?;
        }
        (CompressionOp::None, UnpackOp::Untar) => {
            let mut guarded = BombGuardedReader {
                inner: &mut *hr,
                counter: bomb,
            };
            decode_tar_into_sink(&mut guarded, &mut sink)?;
            drain_zero_padding(&mut guarded)?;
            drop(guarded);
            hr.assert_exact_eof(true)?;
        }
        (CompressionOp::Gunzip, UnpackOp::Untar) => {
            let dec = MultiGzDecoder::new(&mut *hr);
            let mut guarded = BombGuardedReader {
                inner: dec,
                counter: bomb,
            };
            decode_tar_into_sink(&mut guarded, &mut sink)?;
            // Drain trailing tar zero padding INSIDE the bomb-guarded decompressor so zero-bombs
            // fail closed immediately AND MultiGzDecoder verifies the gzip CRC/ISIZE trailer!
            drain_zero_padding(&mut guarded)?;
            drop(guarded);
            hr.assert_exact_eof(false)?;
        }
        (CompressionOp::Unzstd, UnpackOp::Untar) => {
            let dec = zstd::stream::read::Decoder::new(&mut *hr).map_err(|e| {
                LoomError::ArchiveViolation {
                    reason: format!("invalid zstd stream: {e}"),
                    help: None,
                }
            })?;
            let mut guarded = BombGuardedReader {
                inner: dec,
                counter: bomb,
            };
            decode_tar_into_sink(&mut guarded, &mut sink)?;
            drain_zero_padding(&mut guarded)?;
            drop(guarded);
            hr.assert_exact_eof(false)?;
        }
        (_, UnpackOp::Unzip) => {
            return Err(LoomError::Wire(
                "internal error: unzip must use seekable path".to_owned(),
            ));
        }
    }

    sink.finish()
}

fn drain_zero_padding<R: Read>(reader: &mut R) -> Result<()> {
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf).map_err(map_bomb_io)?;
        if n == 0 {
            return Ok(());
        }
        if !buf[..n].iter().all(|&b| b == 0) {
            return Err(LoomError::ArchiveViolation {
                reason: "unexpected non-zero trailing bytes after tar end-of-archive".to_owned(),
                help: None,
            });
        }
    }
}

fn decode_raw_into_sink<R: Read>(
    reader: &mut R,
    filename: &str,
    executable: bool,
    sink: &mut ArchiveIngestSink<'_>,
) -> Result<()> {
    // Raw streams may not know uncompressed size upfront (e.g. gunzip/unzstd); stream through
    // FastCDC directly via `chunk_unknown_size_reader`.
    sink.bump_entry_count()?;
    validate_tier_a_name(filename)?;
    let guarded = BombGuardedReader {
        inner: reader,
        counter: sink.bomb.clone(),
    };
    let chunked = chunk_unknown_size_reader(guarded, sink.blob_store)?;
    sink.new_chunk_bytes = sink.new_chunk_bytes.saturating_add(chunked.new_chunk_bytes);
    sink.reused_chunk_bytes = sink
        .reused_chunk_bytes
        .saturating_add(chunked.reused_chunk_bytes);
    let map_digest = if let Some(cmap) = chunked.chunk_map {
        let (md, bytes) = cmap.encode_with_digest()?;
        sink.maps_by_digest.entry(md).or_insert((cmap, bytes));
        Some(md)
    } else {
        None
    };
    sink.entries.insert(
        vec![filename.to_owned()],
        SinkEntry::File {
            executable,
            size: chunked.size,
            file_digest: chunked.file_digest,
            map_digest,
        },
    );
    Ok(())
}

/// Chunk a stream whose uncompressed length isn't known upfront (used for `raw` + `gunzip`/`unzstd`).
fn chunk_unknown_size_reader<R: Read>(
    mut reader: R,
    blob_store: &dyn BlobStore,
) -> Result<crate::chunker::ChunkedFile> {
    // Peek up to `PROFILE1_MIN_SIZE + 1` bytes to preserve single-chunk fast path for small files!
    let threshold = crate::chunker::PROFILE1_MIN_SIZE as usize;
    let mut head = Vec::new();
    {
        let mut limited = (&mut reader).take((threshold + 1) as u64);
        limited.read_to_end(&mut head).map_err(map_bomb_io)?;
    }
    if head.len() <= threshold {
        return chunk_and_store_file(head.as_slice(), head.len() as u64, blob_store);
    }

    // Larger than `PROFILE1_MIN_SIZE`: chain `head` + remaining `reader` through `StreamCDC`.
    let chained = io::Cursor::new(head).chain(reader);
    let chunker = fastcdc::v2020::StreamCDC::with_level_and_seed(
        chained,
        crate::chunker::PROFILE1_MIN_SIZE as usize,
        crate::chunker::PROFILE1_AVG_SIZE as usize,
        crate::chunker::PROFILE1_MAX_SIZE as usize,
        fastcdc::v2020::Normalization::Level1,
        crate::chunker::PROFILE1_SEED,
    );
    let mut whole_hasher = blake3::Hasher::new();
    let mut chunks = Vec::new();
    let mut total: u64 = 0;
    let mut new_bytes: u64 = 0;
    let mut reused_bytes: u64 = 0;
    let mut new_c: u64 = 0;
    let mut reused_c: u64 = 0;

    for chunk_res in chunker {
        let chunk = chunk_res.map_err(|e| LoomError::ArchiveViolation {
            reason: format!("stream chunking failed: {e}"),
            help: None,
        })?;
        let len = u32::try_from(chunk.data.len())
            .map_err(|_| LoomError::Wire("chunk len exceeds u32".to_owned()))?;
        if len == 0 {
            continue;
        }
        whole_hasher.update(&chunk.data);
        let cdig = crate::wire::ChunkDigest::of_bytes(&chunk.data);
        match blob_store.put_if_absent(cdig, &mut chunk.data.as_slice())? {
            crate::blob::PutOutcome::Inserted => {
                new_bytes += u64::from(len);
                new_c += 1;
            }
            crate::blob::PutOutcome::AlreadyPresent => {
                reused_bytes += u64::from(len);
                reused_c += 1;
            }
        }
        total = total
            .checked_add(u64::from(len))
            .ok_or_else(|| LoomError::Wire("file size overflow".to_owned()))?;
        chunks.push(crate::wire::ChunkEntry {
            length: len,
            chunk_digest: cdig,
        });
    }

    let file_digest = FileDigest(*whole_hasher.finalize().as_bytes());
    let cmap = ChunkMap {
        file_digest,
        size: total,
        profile_id: crate::wire::PROFILE_FASTCDC_V2020_BASELINE,
        chunks,
    };
    cmap.validate()?;
    Ok(crate::chunker::ChunkedFile {
        file_digest,
        size: total,
        chunk_map: Some(cmap),
        new_chunk_bytes: new_bytes,
        reused_chunk_bytes: reused_bytes,
        new_chunks: new_c,
        reused_chunks: reused_c,
    })
}

fn map_bomb_io(e: io::Error) -> LoomError {
    if e.kind() == io::ErrorKind::InvalidData {
        LoomError::ArchiveViolation {
            reason: e.to_string(),
            help: None,
        }
    } else {
        LoomError::Io(e)
    }
}

fn decode_tar_into_sink<R: Read>(
    reader: &mut R,
    sink: &mut ArchiveIngestSink<'_>,
) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    let entries = archive.entries().map_err(|e| LoomError::ArchiveViolation {
        reason: format!("failed to read tar archive: {e}"),
        help: None,
    })?;

    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| LoomError::ArchiveViolation {
            reason: format!("corrupt tar entry: {e}"),
            help: None,
        })?;
        let etype = entry.header().entry_type();

        // Allow and safely skip POSIX PAX global extended headers (`git archive`, RFC 0004 §4),
        // while still counting them against `max_entries` to block PAX header floods!
        if etype == tar::EntryType::XGlobalHeader || etype == tar::EntryType::XHeader {
            sink.bump_entry_count()?;
            continue;
        }

        // Inspect PAX extended headers fail-closed and reject any `GNU.sparse.*` key!
        let pax_opt = entry.pax_extensions().map_err(|e| LoomError::ArchiveViolation {
            reason: format!("malformed PAX extension header: {e}"),
            help: None,
        })?;
        if let Some(pax) = pax_opt {
            for ext_res in pax {
                let ext = ext_res.map_err(|e| LoomError::ArchiveViolation {
                    reason: format!("invalid PAX extension: {e}"),
                    help: None,
                })?;
                if let Ok(key) = ext.key()
                    && key.starts_with("GNU.sparse.")
                {
                    return Err(LoomError::ArchiveViolation {
                        reason: format!("PAX sparse tar entry (`{key}`) is unsupported in v1"),
                        help: None,
                    });
                }
            }
        }

        let raw_path_bytes = entry.path_bytes();
        let raw_path = std::str::from_utf8(raw_path_bytes.as_ref())
            .map_err(|_| LoomError::ArchiveViolation {
                reason: "tar entry path is not valid UTF-8".to_owned(),
                help: None,
            })?
            .to_owned();

        let mode = entry.header().mode().map_err(|e| LoomError::ArchiveViolation {
            reason: format!("invalid tar entry mode on `{raw_path}`: {e}"),
            help: None,
        })?;
        // Use `entry.size()` (honors PAX `size` overrides, unlike `entry.header().size()`!).
        let size = entry.size();

        match etype {
            tar::EntryType::Directory => {
                sink.visit_dir(&raw_path)?;
            }
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                let executable = mode_is_executable(mode);
                sink.visit_file(&raw_path, executable, size, entry)?;
            }
            tar::EntryType::Symlink => {
                let link_bytes = entry.link_name_bytes().ok_or_else(|| {
                    LoomError::ArchiveViolation {
                        reason: format!("tar symlink `{raw_path}` missing link_name"),
                        help: None,
                    }
                })?;
                let target = std::str::from_utf8(link_bytes.as_ref())
                    .map_err(|_| LoomError::ArchiveViolation {
                        reason: format!("tar symlink `{raw_path}` target is not valid UTF-8"),
                        help: None,
                    })?
                    .to_owned();
                sink.visit_symlink(&raw_path, &target)?;
            }
            tar::EntryType::Link => {
                let link_bytes = entry.link_name_bytes().ok_or_else(|| {
                    LoomError::ArchiveViolation {
                        reason: format!("tar hardlink `{raw_path}` missing link_name"),
                        help: None,
                    }
                })?;
                let link_target = std::str::from_utf8(link_bytes.as_ref())
                    .map_err(|_| LoomError::ArchiveViolation {
                        reason: format!("tar hardlink `{raw_path}` target is not valid UTF-8"),
                        help: None,
                    })?
                    .to_owned();
                sink.visit_tar_hardlink(&raw_path, &link_target)?;
            }
            other => {
                return Err(LoomError::ArchiveViolation {
                    reason: format!(
                        "unsupported tar entry type `{other:?}` at `{raw_path}`"
                    ),
                    help: None,
                });
            }
        }
    }

    Ok(())
}

fn decode_zip_into_sink<R: Read + Seek>(
    reader: R,
    state: SharedHashState,
    tree_ops: &[TreeOp],
    blob_store: &dyn BlobStore,
    limits: &AcquisitionLimits,
) -> Result<BuiltIngest> {
    let mut archive = zip::ZipArchive::new(reader).map_err(|e| LoomError::ArchiveViolation {
        reason: format!("invalid ZIP archive: {e}"),
        help: None,
    })?;

    if archive.len() > limits.max_entries {
        return Err(LoomError::ArchiveViolation {
            reason: format!(
                "ZIP entry count ({}) exceeds max_entries ({})",
                archive.len(),
                limits.max_entries
            ),
            help: None,
        });
    }

    // RFC 0004 §3: Strictly validate Central Directory vs. Local File Header consistency!
    archive
        .validate_header_consistency()
        .map_err(|e| LoomError::ArchiveViolation {
            reason: format!("ZIP Central Directory / Local File Header inconsistency: {e}"),
            help: None,
        })?;

    let bomb = SharedBombCounter::new(state, limits);
    let mut sink = ArchiveIngestSink::new(blob_store, tree_ops, limits, bomb, false);

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| LoomError::ArchiveViolation {
            reason: format!("failed to read ZIP entry #{i}: {e}"),
            help: None,
        })?;

        // Enforce strict UTF-8 on raw entry bytes (`entry.name()` silently falls back to CP437!).
        let raw_name = std::str::from_utf8(entry.name_raw())
            .map_err(|_| LoomError::ArchiveViolation {
                reason: format!("non-UTF-8 ZIP entry name at index #{i}"),
                help: None,
            })?
            .to_owned();

        if entry.encrypted() {
            return Err(LoomError::ArchiveViolation {
                reason: format!("encrypted ZIP entry `{raw_name}` is forbidden in v1"),
                help: None,
            });
        }
        // RFC 0004 §3: Only permit standard `Stored` and `Deflated` in v1.
        match entry.compression() {
            zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated => {}
            other => {
                return Err(LoomError::ArchiveViolation {
                    reason: format!(
                        "unsupported ZIP compression method `{other:?}` on `{raw_name}`"
                    ),
                    help: None,
                });
            }
        }

        let unix_mode = entry.unix_mode();
        let file_type_bits = unix_mode.map(|m| m & 0o170000);

        if entry.is_dir() || file_type_bits == Some(0o040000) {
            sink.visit_dir(&raw_name)?;
        } else if file_type_bits == Some(0o120000) {
            // Symlink in ZIP: bound target read by `max_path_bytes + 1` BEFORE buffering!
            let max_read = (limits.max_path_bytes + 1) as u64;
            let mut target_bytes = Vec::new();
            (&mut entry).take(max_read).read_to_end(&mut target_bytes)?;
            if target_bytes.len() > limits.max_path_bytes {
                return Err(LoomError::ArchiveViolation {
                    reason: format!(
                        "ZIP symlink target for `{raw_name}` exceeds max_path_bytes ({})",
                        limits.max_path_bytes
                    ),
                    help: None,
                });
            }
            let target = String::from_utf8(target_bytes).map_err(|_| LoomError::ArchiveViolation {
                reason: format!("ZIP symlink `{raw_name}` target is not valid UTF-8"),
                help: None,
            })?;
            sink.visit_symlink(&raw_name, &target)?;
        } else if let Some(ft) = file_type_bits
            && ft != 0
            && ft != 0o100000
        {
            return Err(LoomError::ArchiveViolation {
                reason: format!("unsupported ZIP Unix file type 0o{ft:o} on `{raw_name}`"),
                help: None,
            });
        } else {
            let executable = unix_mode.is_some_and(mode_is_executable);
            let expected_size = entry.size();
            sink.visit_file(&raw_name, executable, expected_size, entry)?;
        }
    }

    sink.finish()
}
