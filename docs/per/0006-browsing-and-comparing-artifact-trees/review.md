# PER 0006 Review: Browsing and Comparing Artifact Trees (RFC 0007)

## Independent Review (`per-0006-reviewer`)

An independent `code-review` agent examined all PER 0006 changes against
[RFC 0007](../../rfcs/0007-browsing-and-comparing-artifact-trees.md) and
[PER 0006 plan](./plan.md), surfacing **5 Must-Fix** and **3 Should-Fix**
findings. All 8 findings were resolved and covered by regression tests before
committing.

### Must-Fix Findings (All Resolved)

1. **Empty directories silently omitted from `DiffCollector` (`src/tree_inspect.rs`):**
   - *Finding:* Added or removed empty directories emitted no `DiffChange`, causing `identical: true` / `content_identical: true` even when canonical `TreeDigest`s differed.
   - *Resolution:* Emit explicit `Added`/`Removed` `DiffChange` records with `right_kind: Some("dir")` / `left_kind: Some("dir")` for empty directories and render `(empty dir)` in human diff output (`src/main.rs`). Covered by `per_0006_review_regressions_empty_dirs_type_changed_chunks_broken_manifest_and_symlink_root`.

2. **`--chunks` omitted `TypeChanged` live files and swallowed `CatalogIntegrity` errors (`src/tree_inspect.rs`):**
   - *Finding:* Stored-vs-live and live-vs-stored `--chunks` relied on leaf `chunk_items` paths and used `if let Ok(...)` on `lookup_file_chunk_map_ro`, dropping files inside directories introduced/replaced via `TypeChanged` and masking catalog corruption.
   - *Resolution:* Introduced `collect_stored_file_digests` + `collect_live_chunks_against_stored` so every live file whose `file_digest` is in the stored side queries `lookup_file_chunk_map_ro(...)?` (propagating `CatalogIntegrity` errors) while every other live file — including `Added`, `ModifiedContent`, and `TypeChanged` files/directories — is chunked in memory. Verified with exact byte assertions in both stored→live and live→stored `TypeChanged` regression tests.

3. **TOCTOU quiescence & symlink-race hardening (`src/tree_inspect.rs`):**
   - *Finding:* `executable` was read before opening the file handle; pass-2 `--chunks` did not verify `(size, file_digest)` matched pass 1; Unix `ELOOP` and `read_link` `NotFound` fell through to `LoomError::Io`; Windows `open_regular_file_nofollow` lacked `FILE_FLAG_OPEN_REPARSE_POINT`.
   - *Resolution:* Captured `executable` from `pre_meta` on the open handle inside `hash_live_file_with_quiescence`; verified `expected_size` and `expected_digest` inside `chunk_live_file_with_quiescence`; mapped `NotFound`, Unix `ELOOP`, and Windows reparse points (`FILE_FLAG_OPEN_REPARSE_POINT` + `FILE_ATTRIBUTE_REPARSE_POINT`) to `LoomError::DiffQuiescenceViolation`.

4. **`wt-prep` destination symlink handling (`tools/wt-prep/wt-prep.ts`):**
   - *Finding:* `existsSync`/`statSync` dereferenced symlinks (classifying dangling symlinks as `absent` and crashing `wt-prep check` when a directory symlink hit `loom diff`), and `validateRelativeTarget` left trailing slashes intact.
   - *Resolution:* Switched `inspectDestState` to `lstatSync` (blocking symlinks with a clear diagnostic without calling `loom diff`) and stripped trailing slashes in `validateRelativeTarget`. Covered in `tools/wt-prep/wt-prep.test.ts`.

5. **Windows relative symlink normalization in `build_live_tree_readonly` (`src/tree_inspect.rs`):**
   - *Finding:* `create_platform_symlink` writes Windows relative symlinks with `\`, which `validate_wire_symlink_target` rejected as `non_canonical`.
   - *Resolution:* Added `normalize_live_symlink_target` on `#[cfg(windows)]` to convert relative `\` separators to `/` (after rejecting absolute/UNC/drive targets) before `validate_wire_symlink_target`.

### Should-Fix Findings (All Resolved)

6. **Broken `loom.toml` blocking unrelated Tier 1 pins (`src/tree_inspect.rs`):**
   - *Resolution:* Check `loom.lock` first in `resolve_workspace_lock_artifact` and degrade unreadable `loom.toml` to `LockfileOnly` so unrelated Tier 1 pins and valid `loom.lock` refs still resolve cleanly. Covered by regression test.

7. **Trailing-slash symlink bypass & `DiffOptions::start_dir` (`src/tree_inspect.rs`):**
   - *Resolution:* Added `strip_trailing_separators` before `fs::symlink_metadata` on live diff roots and added `build_live_tree_readonly_from(root, start_dir)` so `DiffOptions::start_dir` governs relative live paths. Both verified by regression tests.

8. **`loom config schema` and `validate_lockfile_details` parity (`src/config_cmd.rs`):**
   - *Resolution:* Tightened Draft 2020-12 patterns (`raw.filename`, `normalizedTreePath`, `relativePosixPath`) to reject `"."` / `".."` / `"./."`, tightened `validate_lockfile_details` to require lowercase 64-hex digests plus non-empty unique `platforms` and non-empty `pipeline.steps`, and added schema constraint assertions.

## Verification

- `cargo clippy --all-targets -- -D warnings`: **0 warnings**
- `cargo test`: **40/40 tests passing** (10 unit + 30 integration tests across `accounting_and_previews`, `inspection_and_json`, `recipes_and_retention`, `tree_inspection_and_diff`, `vertical_slice`)
- `node --test tools/wt-prep/wt-prep.test.ts`: **pass** (cold check, offline hydrate, idempotent clean re-run via `loom diff`, dirty edit reporting, escaping symlink reporting, dangling symlink refusal, and `--allow-fetch` CLI flow)
