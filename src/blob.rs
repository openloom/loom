use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::error::{LoomError, Result};
use crate::wire::ChunkDigest;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutOutcome {
    Inserted,
    AlreadyPresent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneOutcome {
    Cloned,
    Unsupported,
}

pub trait BlobStore: Send + Sync {
    /// Stream bytes into the store, verifying `BLAKE3(bytes) == expected`.
    /// Atomic: readers never observe partial or corrupt blobs.
    fn put_if_absent(&self, expected: ChunkDigest, reader: &mut dyn Read) -> Result<PutOutcome>;

    /// Open a bounded streaming reader that verifies the chunk digest on EOF.
    fn open_read(&self, digest: ChunkDigest) -> Result<Box<dyn Read + Send>>;

    /// Fast existence check.
    fn contains(&self, digest: ChunkDigest) -> Result<bool>;

    /// Delete a chunk (only invoked by GC under `LOCK_EX`).
    fn delete(&self, digest: ChunkDigest) -> Result<bool>;

    /// Attempt an OS CoW reflink into `dest_path` (which must not yet exist).
    /// Unsupported CoW returns `Ok(CloneOutcome::Unsupported)` and leaves no file at `dest_path`.
    fn try_clone_into(&self, digest: ChunkDigest, dest_path: &Path) -> Result<CloneOutcome>;

    /// Enumerate all chunk digests currently stored on disk (used by `loom verify` and `loom gc`).
    fn list_all(&self) -> Result<Vec<ChunkDigest>>;
}

pub struct LooseBlobStore {
    chunks_dir: PathBuf,
    tmp_dir: PathBuf,
}

impl LooseBlobStore {
    pub fn new(chunks_dir: PathBuf, tmp_dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&chunks_dir)?;
        fs::create_dir_all(&tmp_dir)?;
        Ok(Self {
            chunks_dir,
            tmp_dir,
        })
    }

    pub fn open_readonly(chunks_dir: PathBuf, tmp_dir: PathBuf) -> Self {
        Self {
            chunks_dir,
            tmp_dir,
        }
    }

    fn blob_path(&self, digest: ChunkDigest) -> (PathBuf, PathBuf) {
        let hex = digest.to_hex();
        let shard = self.chunks_dir.join(&hex[..2]);
        let path = shard.join(&hex);
        (shard, path)
    }
}

impl BlobStore for LooseBlobStore {
    fn put_if_absent(&self, expected: ChunkDigest, reader: &mut dyn Read) -> Result<PutOutcome> {
        let (shard_dir, final_path) = self.blob_path(expected);
        if final_path.exists() {
            return Ok(PutOutcome::AlreadyPresent);
        }

        let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
        let mut hasher = blake3::Hasher::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            tmp.write_all(&buf[..n])?;
        }
        let actual = ChunkDigest(*hasher.finalize().as_bytes());
        if actual != expected {
            return Err(LoomError::DigestMismatch {
                kind: "chunk",
                expected: expected.to_canonical(),
                actual: actual.to_canonical(),
            });
        }

        tmp.as_file().sync_all()?;
        fs::create_dir_all(&shard_dir)?;

        match tmp.persist_noclobber(&final_path) {
            Ok(_) => {
                set_readonly(&final_path)?;
                sync_dir(&shard_dir)?;
                Ok(PutOutcome::Inserted)
            }
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                Ok(PutOutcome::AlreadyPresent)
            }
            Err(e) => Err(LoomError::Io(e.error)),
        }
    }

    fn open_read(&self, digest: ChunkDigest) -> Result<Box<dyn Read + Send>> {
        let (_, path) = self.blob_path(digest);
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(LoomError::BlobNotFound(digest.to_canonical()));
            }
            Err(e) => return Err(LoomError::Io(e)),
        };
        Ok(Box::new(VerifyingReader {
            inner: BufReader::with_capacity(64 * 1024, file),
            expected: digest,
            hasher: blake3::Hasher::new(),
            verified: false,
            failed_msg: None,
        }))
    }

    fn contains(&self, digest: ChunkDigest) -> Result<bool> {
        let (_, path) = self.blob_path(digest);
        Ok(path.exists())
    }

    fn delete(&self, digest: ChunkDigest) -> Result<bool> {
        let (_, path) = self.blob_path(digest);
        if !path.exists() {
            return Ok(false);
        }
        #[cfg(windows)]
        {
            if let Ok(meta) = fs::metadata(&path) {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(&path, perms);
                }
            }
        }
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(LoomError::Io(e)),
        }
    }

    fn try_clone_into(&self, digest: ChunkDigest, dest_path: &Path) -> Result<CloneOutcome> {
        let (_, src_path) = self.blob_path(digest);
        if !src_path.exists() {
            return Err(LoomError::BlobNotFound(digest.to_canonical()));
        }
        match reflink_copy::reflink(&src_path, dest_path) {
            Ok(()) => Ok(CloneOutcome::Cloned),
            Err(e) if is_reflink_unsupported(&e) => {
                // Guarantee no partial destination file remains.
                let _ = fs::remove_file(dest_path);
                Ok(CloneOutcome::Unsupported)
            }
            Err(e) => {
                if e.kind() != io::ErrorKind::AlreadyExists {
                    let _ = fs::remove_file(dest_path);
                }
                Err(LoomError::Io(e))
            }
        }
    }

    fn list_all(&self) -> Result<Vec<ChunkDigest>> {
        let mut out = Vec::new();
        if !self.chunks_dir.exists() {
            return Ok(out);
        }
        for shard_entry in fs::read_dir(&self.chunks_dir)? {
            let shard_entry = shard_entry?;
            let shard_name = shard_entry.file_name();
            let Some(shard_str) = shard_name.to_str() else {
                continue;
            };
            if shard_str.len() != 2 || !shard_entry.file_type()?.is_dir() {
                continue;
            }
            for blob_entry in fs::read_dir(shard_entry.path())? {
                let blob_entry = blob_entry?;
                if !blob_entry.file_type()?.is_file() {
                    continue;
                }
                let name = blob_entry.file_name();
                if let Some(hex) = name.to_str()
                    && hex.len() == 64
                    && hex.starts_with(shard_str)
                    && let Ok(bytes) = crate::wire::decode_hex_32(hex)
                {
                    out.push(ChunkDigest(bytes));
                }
            }
        }
        out.sort();
        Ok(out)
    }
}

struct VerifyingReader<R: Read> {
    inner: R,
    expected: ChunkDigest,
    hasher: blake3::Hasher,
    verified: bool,
    failed_msg: Option<String>,
}

impl<R: Read> Read for VerifyingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(ref msg) = self.failed_msg {
            return Err(io::Error::new(io::ErrorKind::InvalidData, msg.clone()));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
        } else if !self.verified {
            self.verified = true;
            let actual = ChunkDigest(*self.hasher.finalize().as_bytes());
            if actual != self.expected {
                let msg = format!(
                    "chunk digest mismatch: expected {}, got {}",
                    self.expected, actual
                );
                self.failed_msg = Some(msg.clone());
                return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
            }
        }
        Ok(n)
    }
}

fn is_reflink_unsupported(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = err.raw_os_error() {
        return matches!(
            code,
            libc::EXDEV | libc::ENOTSUP | libc::ENOSYS | libc::EINVAL
        ) || code == libc::EOPNOTSUPP;
    }
    #[cfg(windows)]
    if let Some(code) = err.raw_os_error() {
        // ERROR_INVALID_FUNCTION (1), ERROR_NOT_SAME_DEVICE (17), ERROR_NOT_SUPPORTED (50)
        return matches!(code, 1 | 17 | 50);
    }
    false
}

fn set_readonly(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o444))
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_readonly(true);
        fs::set_permissions(path, perms)
    }
}

pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let f = File::open(dir)?;
        f.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_store_put_read_verify_and_apfs_clone_isolation() {
        let tmp = tempfile::tempdir().unwrap();
        let store = LooseBlobStore::new(tmp.path().join("chunks"), tmp.path().join("tmp")).unwrap();
        let payload = b"hello copy-on-write world from loom!";
        let dig = ChunkDigest::of_bytes(payload);

        assert_eq!(
            store.put_if_absent(dig, &mut payload.as_slice()).unwrap(),
            PutOutcome::Inserted
        );
        assert_eq!(
            store.put_if_absent(dig, &mut payload.as_slice()).unwrap(),
            PutOutcome::AlreadyPresent
        );

        // Wrong digest rejected atomically
        let bad_dig = ChunkDigest::of_bytes(b"something else");
        assert!(matches!(
            store.put_if_absent(bad_dig, &mut payload.as_slice()),
            Err(LoomError::DigestMismatch { .. })
        ));
        assert!(!store.contains(bad_dig).unwrap());

        // Reflink clone test (on macOS APFS this should succeed with Cloned)
        let cloned_path = tmp.path().join("cloned.bin");
        let outcome = store.try_clone_into(dig, &cloned_path).unwrap();
        #[cfg(target_os = "macos")]
        assert_eq!(outcome, CloneOutcome::Cloned);

        if outcome == CloneOutcome::Cloned {
            // Make cloned file writable and mutate it; store blob MUST remain untouched!
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&cloned_path, fs::Permissions::from_mode(0o644)).unwrap();
            }
            fs::write(&cloned_path, b"MUTATED WORKSPACE COPY").unwrap();

            let mut read_back = Vec::new();
            store.open_read(dig).unwrap().read_to_end(&mut read_back).unwrap();
            assert_eq!(read_back, payload);
        }

        // Zero-length buffer read on valid chunk must NOT trigger premature EOF error!
        let mut r = store.open_read(dig).unwrap();
        assert_eq!(r.read(&mut []).unwrap(), 0);
        let mut all = Vec::new();
        r.read_to_end(&mut all).unwrap();
        assert_eq!(all, payload);

        // Corrupt a blob on disk and ensure open_read catches it (and keeps failing on re-read!)
        let (_, blob_path) = store.blob_path(dig);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&blob_path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        fs::write(&blob_path, b"corrupted bytes!!!!!!!!!!!!!!!!!!!!!").unwrap();
        let mut corrupt_reader = store.open_read(dig).unwrap();
        let mut buf = Vec::new();
        let err = corrupt_reader.read_to_end(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let err2 = corrupt_reader.read(&mut [0u8; 8]).unwrap_err();
        assert_eq!(err2.kind(), io::ErrorKind::InvalidData);
    }
}
