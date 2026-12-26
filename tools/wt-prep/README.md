# `wt-prep` — Cold Git Worktree Hydrator (Loom Dogfooding Prototype)

Standalone prototype built on Stage 3 `loom` (`0001`–`0006`) for checking store
warmth and hydrating independent artifact checkouts into fresh Git worktrees
(such as Glade Board / Workbench delegated attempts).

## Usage

Create a small project-owned mapping file `wt-prep.json` in your repository
root (or pass `--map <artifact>=<rel-path>` on the command line):

```json
{
  "schema": 1,
  "targets": {
    "llvm": ".tools/llvm",
    "fixtures": "tests/fixtures/corpus"
  }
}
```

Check whether a worktree can be hydrated offline (strictly read-only, never
creates `~/.loom/store` if absent):

```sh
node tools/wt-prep/wt-prep.ts check ../my-worktree --json
```

Hydrate all mapped artifacts offline (or pass `--allow-fetch` to warm cold
stores via `loom fetch --frozen`):

```sh
node tools/wt-prep/wt-prep.ts hydrate ../my-worktree --json
node tools/wt-prep/wt-prep.ts hydrate ../my-worktree --allow-fetch --verify --json
```

## Dogfooding Observations (Pressure on Loom's Primitives)

Building `wt-prep` directly on Loom's CLI surfaced two crisp signals:

1. **`loom status --json` worked cleanly on the first try** for non-creating
   warmth checks (`store.state`, `drift_state`, `cached.value`,
   `locked_tree_digest`) — zero screen-scraping needed.
2. **Idempotent re-hydration gap — now closed by RFC 0007 (`loom diff`):**
   Initially, once a destination directory existed (`non_empty_existing`),
   `wt-prep` had to refuse blindly because Loom lacked a read-only
   stored-vs-live comparison. With RFC 0007's `loom diff lock:<name> path:<dir>
   --stat --json`, `wt-prep` now verifies existing directories read-only:
   clean matches (`already_hydrated`) are skipped idempotently, while local
   edits or non-canonical entries (`dirty_existing`) refuse to clobber and
   surface the exact changed paths.
