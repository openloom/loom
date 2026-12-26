use std::io::Read;

use fastcdc::v2020::{Normalization, StreamCDC};

use crate::blob::{BlobStore, PutOutcome};
use crate::error::{LoomError, Result};
use crate::wire::{
    ChunkDigest, ChunkEntry, ChunkMap, FileDigest, PROFILE_FASTCDC_V2020_BASELINE,
};

pub const PROFILE1_MIN_SIZE: u32 = 128 * 1024;
pub const PROFILE1_AVG_SIZE: u32 = 512 * 1024;
pub const PROFILE1_MAX_SIZE: u32 = 2048 * 1024;
pub const PROFILE1_SEED: u64 = 0;

/// Parameterized chunking profile (used by default `profile_id = 1` and Stage 2 Gate 1 benchmarks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkProfileParams {
    FastCdcV2020 {
        profile_id: u32,
        min_size: u32,
        avg_size: u32,
        max_size: u32,
        seed: u64,
    },
    /// Whole-file CAS control (no sub-file chunking; rejects files exceeding `u32::MAX`).
    WholeFileControl { profile_id: u32 },
}

impl ChunkProfileParams {
    pub const BASELINE: Self = Self::FastCdcV2020 {
        profile_id: PROFILE_FASTCDC_V2020_BASELINE,
        min_size: PROFILE1_MIN_SIZE,
        avg_size: PROFILE1_AVG_SIZE,
        max_size: PROFILE1_MAX_SIZE,
        seed: PROFILE1_SEED,
    };
}

#[derive(Debug, Clone)]
pub struct ChunkedFile {
    pub file_digest: FileDigest,
    pub size: u64,
    /// `None` for empty files (`size == 0`, exempt from ChunkMap per RFC 0001/0002).
    pub chunk_map: Option<ChunkMap>,
    pub new_chunk_bytes: u64,
    pub reused_chunk_bytes: u64,
    pub new_chunks: u64,
    pub reused_chunks: u64,
}

/// Chunk and store a single file using baseline `profile_id = 1` (`128 / 512 / 2048 KiB`).
pub fn chunk_and_store_file<R: Read>(
    reader: R,
    expected_size: u64,
    store: &dyn BlobStore,
) -> Result<ChunkedFile> {
    chunk_and_store_file_with_profile(reader, expected_size, store, ChunkProfileParams::BASELINE)
}

/// Chunk and store a single file under an explicit `ChunkProfileParams` without `mmap`.
pub fn chunk_and_store_file_with_profile<R: Read>(
    mut reader: R,
    expected_size: u64,
    store: &dyn BlobStore,
    profile: ChunkProfileParams,
) -> Result<ChunkedFile> {
    if expected_size == 0 {
        let mut probe = [0u8; 1];
        if reader.read(&mut probe)? != 0 {
            return Err(LoomError::Wire(
                "file grew during read (expected 0 bytes)".to_owned(),
            ));
        }
        return Ok(ChunkedFile {
            file_digest: FileDigest::EMPTY,
            size: 0,
            chunk_map: None,
            new_chunk_bytes: 0,
            reused_chunk_bytes: 0,
            new_chunks: 0,
            reused_chunks: 0,
        });
    }

    let (profile_id, single_chunk_threshold, cdc_bounds) = match profile {
        ChunkProfileParams::FastCdcV2020 {
            profile_id,
            min_size,
            avg_size,
            max_size,
            seed,
        } => (profile_id, u64::from(min_size), Some((min_size, avg_size, max_size, seed))),
        ChunkProfileParams::WholeFileControl { profile_id } => (profile_id, u64::from(u32::MAX), None),
    };

    // Single-chunk fast path (for FastCDC files `<= min_size` OR WholeFileControl).
    if expected_size <= single_chunk_threshold {
        let cap = usize::try_from(expected_size)
            .ok()
            .and_then(|n| n.checked_add(1))
            .ok_or_else(|| {
                LoomError::Wire(format!(
                    "single-chunk size {expected_size} exceeds addressable memory"
                ))
            })?;
        let mut buf = Vec::with_capacity(cap);
        let mut limited = reader.take(expected_size.saturating_add(1));
        limited.read_to_end(&mut buf)?;
        if buf.len() as u64 != expected_size {
            return Err(LoomError::Wire(format!(
                "file size changed during read: expected {expected_size} bytes, read {}",
                buf.len()
            )));
        }
        let chunk_digest = ChunkDigest::of_bytes(&buf);
        let file_digest = chunk_digest.as_file_digest();
        let len = buf.len() as u32;
        let outcome = store.put_if_absent(chunk_digest, &mut buf.as_slice())?;
        let (new_bytes, reused_bytes, new_c, reused_c) = match outcome {
            PutOutcome::Inserted => (u64::from(len), 0, 1, 0),
            PutOutcome::AlreadyPresent => (0, u64::from(len), 0, 1),
        };
        let chunk_map = ChunkMap {
            file_digest,
            size: expected_size,
            profile_id,
            chunks: vec![ChunkEntry {
                length: len,
                chunk_digest,
            }],
        };
        chunk_map.validate()?;
        return Ok(ChunkedFile {
            file_digest,
            size: expected_size,
            chunk_map: Some(chunk_map),
            new_chunk_bytes: new_bytes,
            reused_chunk_bytes: reused_bytes,
            new_chunks: new_c,
            reused_chunks: reused_c,
        });
    }

    let (min_size, avg_size, max_size, seed) = cdc_bounds.ok_or_else(|| {
        LoomError::Wire("whole-file control exceeded u32::MAX single-chunk size".to_owned())
    })?;

    // Streaming FastCDC v2020 path (bounded reads, single pass for whole-file + per-chunk BLAKE3).
    let chunker = StreamCDC::with_level_and_seed(
        reader,
        min_size as usize,
        avg_size as usize,
        max_size as usize,
        Normalization::Level1,
        seed,
    );

    let mut whole_hasher = blake3::Hasher::new();
    let mut chunks = Vec::new();
    let mut total_read: u64 = 0;
    let mut new_chunk_bytes: u64 = 0;
    let mut reused_chunk_bytes: u64 = 0;
    let mut new_chunks: u64 = 0;
    let mut reused_chunks: u64 = 0;

    for chunk_res in chunker {
        let chunk = chunk_res.map_err(|e| LoomError::Wire(format!("fastcdc error: {e}")))?;
        let len = u32::try_from(chunk.data.len())
            .map_err(|_| LoomError::Wire("chunk length exceeds u32::MAX".to_owned()))?;
        if len == 0 {
            continue;
        }
        whole_hasher.update(&chunk.data);
        let chunk_digest = ChunkDigest::of_bytes(&chunk.data);
        let outcome = store.put_if_absent(chunk_digest, &mut chunk.data.as_slice())?;
        match outcome {
            PutOutcome::Inserted => {
                new_chunk_bytes += u64::from(len);
                new_chunks += 1;
            }
            PutOutcome::AlreadyPresent => {
                reused_chunk_bytes += u64::from(len);
                reused_chunks += 1;
            }
        }
        total_read = total_read
            .checked_add(u64::from(len))
            .ok_or_else(|| LoomError::Wire("file length overflow".to_owned()))?;
        chunks.push(ChunkEntry {
            length: len,
            chunk_digest,
        });
    }

    if total_read != expected_size {
        return Err(LoomError::Wire(format!(
            "file size changed during read: expected {expected_size} bytes, read {total_read}"
        )));
    }

    let file_digest = FileDigest(*whole_hasher.finalize().as_bytes());
    let chunk_map = ChunkMap {
        file_digest,
        size: total_read,
        profile_id,
        chunks,
    };
    chunk_map.validate()?;

    Ok(ChunkedFile {
        file_digest,
        size: total_read,
        chunk_map: Some(chunk_map),
        new_chunk_bytes,
        reused_chunk_bytes,
        new_chunks,
        reused_chunks,
    })
}

/// Pure in-memory FastCDC chunking with zero writes to `BlobStore` (used by read-only
/// `loom diff --chunks` on modified live local files, RFC 0007 §4).
pub fn chunk_file_readonly<R: Read>(
    mut reader: R,
    expected_size: u64,
    profile: ChunkProfileParams,
) -> Result<Option<ChunkMap>> {
    if expected_size == 0 {
        let mut probe = [0u8; 1];
        if reader.read(&mut probe)? != 0 {
            return Err(LoomError::Wire(
                "file grew during read (expected 0 bytes)".to_owned(),
            ));
        }
        return Ok(None);
    }

    let (profile_id, single_chunk_threshold, cdc_bounds) = match profile {
        ChunkProfileParams::FastCdcV2020 {
            profile_id,
            min_size,
            avg_size,
            max_size,
            seed,
        } => (
            profile_id,
            u64::from(min_size),
            Some((min_size, avg_size, max_size, seed)),
        ),
        ChunkProfileParams::WholeFileControl { profile_id } => {
            (profile_id, u64::from(u32::MAX), None)
        }
    };

    if expected_size <= single_chunk_threshold {
        let cap = usize::try_from(expected_size)
            .ok()
            .and_then(|n| n.checked_add(1))
            .ok_or_else(|| {
                LoomError::Wire(format!(
                    "single-chunk size {expected_size} exceeds addressable memory"
                ))
            })?;
        let mut buf = Vec::with_capacity(cap);
        let mut limited = reader.take(expected_size.saturating_add(1));
        limited.read_to_end(&mut buf)?;
        if buf.len() as u64 != expected_size {
            return Err(LoomError::Wire(format!(
                "file size changed during read: expected {expected_size} bytes, read {}",
                buf.len()
            )));
        }
        let chunk_digest = ChunkDigest::of_bytes(&buf);
        let file_digest = chunk_digest.as_file_digest();
        let len = buf.len() as u32;
        let chunk_map = ChunkMap {
            file_digest,
            size: expected_size,
            profile_id,
            chunks: vec![ChunkEntry {
                length: len,
                chunk_digest,
            }],
        };
        chunk_map.validate()?;
        return Ok(Some(chunk_map));
    }

    let (min_size, avg_size, max_size, seed) = cdc_bounds.ok_or_else(|| {
        LoomError::Wire("whole-file control exceeded u32::MAX single-chunk size".to_owned())
    })?;

    let chunker = StreamCDC::with_level_and_seed(
        reader,
        min_size as usize,
        avg_size as usize,
        max_size as usize,
        Normalization::Level1,
        seed,
    );

    let mut whole_hasher = blake3::Hasher::new();
    let mut chunks = Vec::new();
    let mut total_read: u64 = 0;

    for chunk_res in chunker {
        let chunk = chunk_res.map_err(|e| LoomError::Wire(format!("fastcdc error: {e}")))?;
        let len = u32::try_from(chunk.data.len())
            .map_err(|_| LoomError::Wire("chunk length exceeds u32::MAX".to_owned()))?;
        if len == 0 {
            continue;
        }
        whole_hasher.update(&chunk.data);
        let chunk_digest = ChunkDigest::of_bytes(&chunk.data);
        total_read = total_read
            .checked_add(u64::from(len))
            .ok_or_else(|| LoomError::Wire("file length overflow".to_owned()))?;
        chunks.push(ChunkEntry {
            length: len,
            chunk_digest,
        });
    }

    if total_read != expected_size {
        return Err(LoomError::Wire(format!(
            "file size changed during read: expected {expected_size} bytes, read {total_read}"
        )));
    }

    let file_digest = FileDigest(*whole_hasher.finalize().as_bytes());
    let chunk_map = ChunkMap {
        file_digest,
        size: total_read,
        profile_id,
        chunks,
    };
    chunk_map.validate()?;
    Ok(Some(chunk_map))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blob::LooseBlobStore;

    fn pseudo_random_bytes(len: usize, seed: u64) -> Vec<u8> {
        let mut x = seed;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            out.push((x >> 33) as u8);
        }
        out
    }

    #[test]
    fn boundary_sizes_chunk_and_reassemble_identically() {
        let tmp = tempfile::tempdir().unwrap();
        let store = LooseBlobStore::new(tmp.path().join("chunks"), tmp.path().join("tmp")).unwrap();

        for &size in &[
            0usize,
            1,
            4096,
            PROFILE1_MIN_SIZE as usize,
            PROFILE1_MIN_SIZE as usize + 1,
            (2 * 1024 * 1024) + 7,
        ] {
            let data = pseudo_random_bytes(size, 0xdeadbeef_u64.wrapping_add(size as u64));
            let res = chunk_and_store_file(data.as_slice(), size as u64, &store).unwrap();
            assert_eq!(res.file_digest, FileDigest::of_bytes(&data));
            assert_eq!(res.size, size as u64);

            if size == 0 {
                assert!(res.chunk_map.is_none());
                continue;
            }
            let map = res.chunk_map.unwrap();
            if size <= PROFILE1_MIN_SIZE as usize {
                assert_eq!(map.chunks.len(), 1);
                assert_eq!(map.chunks[0].chunk_digest.as_file_digest(), res.file_digest);
            }
            // Reassemble and verify bit-for-bit equality
            let mut reconstructed = Vec::with_capacity(size);
            for entry in &map.chunks {
                let mut r = store.open_read(entry.chunk_digest).unwrap();
                r.read_to_end(&mut reconstructed).unwrap();
            }
            assert_eq!(reconstructed, data);
        }
    }

    #[test]
    fn fastcdc_profile_1_golden_cut_points_are_deterministic() {
        let tmp = tempfile::tempdir().unwrap();
        let store = LooseBlobStore::new(tmp.path().join("chunks"), tmp.path().join("tmp")).unwrap();
        let data = pseudo_random_bytes(2 * 1024 * 1024, 0x0123_4567_89ab_cdef);
        let res1 = chunk_and_store_file(data.as_slice(), data.len() as u64, &store).unwrap();
        let map1 = res1.chunk_map.unwrap();
        let lengths: Vec<u32> = map1.chunks.iter().map(|c| c.length).collect();
        assert!(lengths.len() >= 2);
        assert_eq!(
            lengths.iter().map(|&l| u64::from(l)).sum::<u64>(),
            2 * 1024 * 1024
        );
        let res2 = chunk_and_store_file(data.as_slice(), data.len() as u64, &store).unwrap();
        assert_eq!(
            map1.digest().unwrap(),
            res2.chunk_map.unwrap().digest().unwrap()
        );
    }
}
