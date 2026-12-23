Loom MAP Action Plan

Version: 0.2.0

Phase 1: The Chunker Engine (Ingest)

Goal: Prove we can ingest 1GB+ of binaries at >1GB/s and produce a valid spec.

Step 1.1: Project Skeleton

[ ] cargo new loom

[ ] Configure Cargo.toml with the "Modern Stack" (see Design Spec 3.0).

[ ] Set up miette as the global error handler (main returns miette::Result<()>).

Step 1.2: The Chunker Logic

[ ] Create src/chunker.rs.

[ ] Implement fn chunk_file(path: &Path) -> Vec<ChunkRef>.

Constraint: Use memmap2 only if file size > 1MB.

Constraint: Use fastcdc::v2020::FastCDC (not the default struct).

Params: Min: 64KB, Avg: 256KB, Max: 1MB.

Step 1.3: The Store Writer

[ ] Create src/store.rs.

[ ] Implement fn put_chunk(hash: Hash, data: &[u8]).

Logic: Check existence -> Write to tmp/ -> Rename to chunks/xx/hash.

[ ] Add rayon integration:

Use par_iter on the file list.

Use indicatif::ParallelProgressIterator to bridge the UI.

Step 1.4: Manifest Serialization

[ ] Create src/manifest.rs defining the structs (Manifest, Entry, ChunkRef).

[ ] Implement redb storage:

Table: manifests (u128 -> Bincode).

Table: tags (String -> u128).

Phase 2: The Materializer (Checkout)

Goal: Prove "Instant Checkout" works on Windows DevDrive and macOS APFS.

Step 2.1: The Strategy Engine

[ ] Create src/checkout.rs.

[ ] Implement fn materialize_file(chunk_path: Path, target_path: Path).

Try: copy_on_write::reflink_file.

Catch: If error, try fs::hard_link AND fs::set_permissions(readonly).

Catch: If error, fs::copy and return a Warning enum.

Step 2.2: The CLI Wrapper

[ ] Implement loom checkout <tag> <path>.

[ ] Add cliclack check: If <path> is not empty, ask "Overwrite?".

[ ] Add miette diagnostic reporting:

If Warning returned from 2.1, print help text (e.g., "Use DevDrive for speed").

Phase 3: Garbage Collection & Sync

Goal: Prevent disk bloat.

Step 3.1: Lease Management

[ ] Update checkout to write a LeaseMeta to redb.

[ ] Update checkout to write a hidden .loom-receipt file in the target directory.

Step 3.2: The GC Command

[ ] Implement loom gc.

[ ] Logic: Read Leases -> Verify .loom-receipt exists on disk -> Mark valid chunks -> Delete invalid chunks.

Phase 4: Distribution Polish

Goal: Make it ready for public release.

Step 4.1: Build Artifacts

[ ] Create build.rs.

[ ] Use clap_complete to generate loom.bash, loom.zsh, loom.fish.

[ ] Use clap_mangen to generate man pages.

Step 4.2: CI/CD Prep

[ ] Add clippy configuration (strict mode).

[ ] Write a "Smoke Test" script (bash/powershell) that runs the full ingest/checkout/gc loop on a dummy folder.