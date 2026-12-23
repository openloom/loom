Loom: The Universal Artifact Store

Status: Comprehensive Architecture (MAP Phase)
Version: 0.4.0

1. Executive Summary

Loom is a filesystem-level package manager acting as a local compression engine for your workspace. It decouples the storage of artifacts from their representation on disk.

Unlike Git (optimized for source code history) or Docker (optimized for container runtimes), Loom is optimized for large binary artifact management. It allows a user to have 50 versions of a 2GB build artifact "checked out" in different folders while consuming only ~2.1GB of actual disk space, with switching times measured in milliseconds.

The "Minimum Awesome Product" (MAP)

The MAP, codenamed "The Universal Linker", is a standalone CLI tool that proves the core loop without requiring a background daemon or network service.

Core Capabilities:

Ingest: Turn any directory, URL, or archive into a Content-Addressable Manifest via an Adapter interface.

Store: Deduplicate data into a local, sharded chunk store using fastcdc v2020 (normalized chunking).

Materialize: Instantly reconstruct a directory from a manifest using OS-native Copy-on-Write (Reflinking), with graceful fallbacks.

Sync: Atomically swap a directory into the store and back, "zipping" it in-place while keeping it accessible.

2. Architecture & Filesystem Layout
2.1 The Store Layout (~/.loom/store)

The store is the "source of truth." It must be append-only and concurrent-safe.

~/.loom/store/
├── v1/
│   ├── chunks/                 # CAS Blob Store
│   │   ├── af/                 # Sharded by 1st byte (2 hex chars) of BLAKE3 hash
│   │   │   └── af1234...       # Raw binary chunk. Filename = Hash.
│   │   └── ...
│   ├── db.redb                 # The Manifest Index (Embedded DB)
│   ├── tmp/                    # Staging area for incoming chunks (atomic rename)
│   └── lock                    # Process lock for safety



2.2 Database Schema (redb)

Rationale: We use redb (v2.1+) because it is pure Rust, actively maintained, and provides ACID guarantees without the C-binding complexity of LMDB or the instability of sled.

Tables:

| Table Name | Key | Value | Notes |
| manifests | Hash (BLAKE3) | Vec<u8> (Bincode) | The Manifest struct serialized. Key is content-addressable. |
| tags | String (Name) | Hash (BLAKE3) | Pointer to specific manifest hashes (e.g., "latest"). |
| leases | String (AbsPath) | LeaseMeta (Bincode) | GC Root. Records active checkouts. |

2.3 Data Models (Wire Format)

We use bincode for serialization.
Architectural Change: The Manifest ID is now a Content-Addressable Hash (CAS).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 256-bit BLAKE3 Hash
pub type Hash = [u8; 32];

#[derive(Serialize, Deserialize, Debug)]
pub struct Manifest {
    // ID is derived from hash(self), not stored explicitly
    pub created_at: u64, // Unix Timestamp
    pub root: Directory, // The root of the file tree
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Directory {
    pub entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Entry {
    pub name: String,
    pub mode: u32,       // Unix permissions (e.g., 0o755)
    pub kind: EntryKind,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum EntryKind {
    File {
        size: u64,
        /// List of chunks that make up this file.
        chunks: Vec<ChunkRef>,
    },
    Symlink {
        target: PathBuf,
    },
    Directory(Directory),
}

#[derive(Serialize, Deserialize, Debug)]
pub struct ChunkRef {
    pub hash: Hash,
    pub offset: u64, // Byte offset in original file
    pub length: u32, // Length of this chunk
}

#[derive(Serialize, Deserialize, Debug)]
pub struct LeaseMeta {
    pub manifest_hash: Hash,
    pub last_verified: u64,
}



2.4 Ingest Architecture (Adapter Pattern)

To satisfy the "Universal Ingest" requirement, Ingest is defined via a trait.

pub trait IngestSource {
    /// Returns a stream of file entries and their data streams
    fn stream(&self) -> impl Iterator<Item = IngestEntry>;
}
// Initial Implementation: DirectorySource
// Future Implementations: TarballSource, UrlSource, OciLayerSource



3. The Tech Stack (2025 Standard)

This stack is selected to maximize Parallelism, UX, and Cross-Platform Compatibility.

[dependencies]
# --- Core Logic ---
fastcdc = "3.1"           # v2020 algorithm (Normalized chunking)
blake3 = { version = "1.5", features = ["mmap", "rayon"] }
redb = "2.1"
copy_on_write = "0.3"     # Cross-platform Reflink

# --- CLI Experience ---
clap = { version = "4.5", features = ["derive", "env", "wrap_help"] }
anstyle = "1.0"
miette = { version = "7.2", features = ["fancy"] }
thiserror = "2.0"
cliclack = "0.3"
indicatif = { version = "0.17", features = ["rayon"] }

# --- High-Performance I/O ---
memmap2 = "0.9"
walkdir = "2.4"
rayon = "1.10"
bincode = "1.3"

[build-dependencies]
clap = { version = "4.5", features = ["derive"] }
clap_complete = "4.5"
clap_mangen = "0.2"



4. Key Algorithms & Logic
4.1 Ingest (The Chunker)

Goal: Maximize throughput (~2GB/s on SSD) while minimizing index bloat.
Configuration: FastCDC::v2020 with Min=64KB, Avg=256KB, Max=1MB.

Logic Flow:

Walk: Recursive scan via IngestSource.

Parallel Loop (rayon):

Mmap: If > 1MB.

Chunk: FastCDC.

Hash: BLAKE3.

Dedup: Atomic write-and-rename.

Commit: Write Manifest to redb.

4.2 Materialize (The Linker)

Goal: Instant workspace creation ("Reification").

Logic Flow (loom checkout <tag> <path>):

Lookup: Fetch Manifest.

Verify Path: Prompt if not empty.

Iterate Entries:

Strategy 1: Reflink (CoW) - Preferred.

Strategy 2: Hardlink - Fallback. Must set readonly (0o444).

Strategy 3: Copy - Sad Path. Warn user via miette.

Lease: Write to redb.

4.3 Symmetric Sync (The "In-Place" Swap)

Goal: Transparently back a directory with the store.
Command: loom sync <path>

Logic:

Ingest: Run standard Ingest.

Verify: Ensure chunks safe.

Atomic Swap: Reify to tmp -> Rename original -> Rename tmp -> Delete original.

4.4 Detach (The "Explode" Command)

Goal: Convert a Loom-managed directory back into independent files.
Command: loom detach <path>

Logic:

Identify active lease.

Walk directory.

For each file: "Copy-up" (Replace link with physical copy).

Remove Lease.

5. Platform Specific Implementation Notes
Windows DevDrive Support

We use copy_on_write to detect Block Cloning support.

UX: Warn user if falling back to Copy on NTFS.

Unix Permissions

Reify: Restore st_mode.

Constraint: If using Strategy 2 (Hardlink), override to Read-Only (0o444) to protect store integrity.

Appendix A: Project Mandate & Vision
A.1 Core Philosophy

Design the simplest, end-to-end, portable artifact system. Prioritize "disk-first" mechanics.

A.2 The MAP Mandate

Ubiquitous Portability: Works everywhere.

Universal Ingest: Any directory/URL via Adapter.

Efficient Reification: Reflink first. Hardlink fallback.

Declarative Roots: Rebuildable manifests.

Symmetric Sync: In-place optimization.

A.3 Future Roadmap

Userspace Mapping: Reflink/Hardlink farms.

R2 Remote Backends: loom push/pull.

The Synthesizer Gateway: A server-side component that allows legacy Docker clients (docker pull) to fetch Loom artifacts by synthesizing standard tarballs on the fly from the chunk store.

X-Ray Security: Semantic fingerprinting (Bloom filters) during ingest to allow O(1) secret scanning across the entire registry.