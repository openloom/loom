Product Requirement Document (PRD): Loom

Product: Loom
Codename: The Universal Linker
Phase: Minimum Awesome Product (MAP)
Status: Approved

1. Product Vision

Loom is the "Git Checkout" for your binaries.

Developers today struggle with managing large artifacts (build outputs, AI models, datasets, Docker layers). Git LFS is slow and bloated. Docker is opaque and daemon-heavy. Copying files is wasteful.

Loom creates a high-performance, deduplicated layer between your filesystem and your artifacts. It turns your node_modules, your target/ directory, or your 10GB model weights into lightweight pointers that materialize instantly.

The "Awesome" Promise:

"Switch between two 10GB build artifacts in 0.1 seconds, using 0 extra disk space."

2. Target Audience

Rust/C++/Go Developers: People with massive target/ directories who want to snapshot builds locally without eating disk space.

ML Engineers: People juggling 20 versions of a .pth model file who need to switch contexts instantly.

CI/CD Pipeline Architects: Builders who want to cache and restore artifacts across pipeline steps without network overhead.

3. User Stories (MAP)
Story 1: The "Snapshot"

As a developer, I want to save my current build state so I can experiment destructively, knowing I can restore the exact binary state instantly.

Workflow: loom ingest ./build --name build-v1 -> (Mess up build) -> loom checkout build-v1 ./build

Story 2: The "Disk Saver"

As a user with limited SSD space, I want to store 50 different versions of a large dataset without storing duplicate data.

Workflow: loom sync ./dataset-v1 -> loom sync ./dataset-v2. (Loom detects they are 90% similar and only stores the delta chunks).

Story 3: The "Windows Gamer"

As a Windows user on a Dev Drive, I want the same instant-linking performance as Linux/Mac users.

Requirement: Loom must natively support ReFS Block Cloning.

4. Functional Requirements
4.1 CLI User Experience

The CLI must feel "Modern" (2025 Standard).

Progress: Smooth spinners for hashing, precise bars for data transfer.

Errors: No stack traces. Use miette to provide "Help" and "Suggestions".

Interactive: Use cliclack for dangerous operations.

4.2 Core Commands

loom ingest <SOURCE> [--name <TAG>]: Ingests a directory/URL. Prints dedup stats.

loom checkout <TAG/HASH> <TARGET>: Materializes the artifact. Auto-detects best linking strategy.

loom sync <PATH>: In-place atomic swap (Ingest + Materialize).

loom detach <PATH>: "Explodes" links back into real files.

loom list: Shows manifests and active leases.

loom gc: Prunes chunks not referenced by active leases.

4.3 Performance Requirements

Ingest Throughput: >1GB/s on NVMe SSDs.

Materialize Latency: <500ms for a 10GB directory (on CoW filesystems).

Startup Time: <20ms.

5. Non-Functional Requirements

Portability: Single binary, no external dependencies.

Safety: Store must be immutable. Read-Only Hardlinks for legacy FS.

Availability: Linux (Ext4/Btrfs), macOS (APFS), Windows (NTFS/ReFS).

6. Roadmap

| Phase | Feature | Description |
| MAP | Local Core | Ingest, Store, Materialize, Sync. Local only. |
| Phase 2 | Remote | loom push/pull to S3/R2. Registry logic. |
| Phase 3 | Synthesizer | "Legacy Bridge" for docker pull. Server-side tarball generation. |
| Phase 4 | Daemon | Virtual Filesystem (NFS/FUSE) for zero-copy remote mounting. |