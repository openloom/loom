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

Building `wt-prep` directly on Loom's Stage 3 CLI surfaced two crisp signals for
[`ideas/preparing-independent-project-workspaces.md`](../../docs/rfcs/ideas/preparing-independent-project-workspaces.md):

1. **`loom status --json` worked cleanly on the first try** for non-creating
   warmth checks (`store.state`, `drift_state`, `cached.value`,
   `locked_tree_digest`) — zero screen-scraping needed.
2. **Idempotent re-hydration gap to watch in daily use:** Once a destination
   directory already exists (`non_empty_existing`), `wt-prep` refuses cleanly
   rather than overwriting. Because Loom does not yet expose a fast read-only
   `loom tree-hash <dir>` or `loom diff lock:<name> <dir>` command, a wrapper
   cannot tell whether an existing `.tools/llvm` directory already matches
   `locked_tree_digest` cleanly vs. has local edits — strong motivation for
   [`ideas/browsing-and-comparing-artifact-trees.md`](../../docs/rfcs/ideas/browsing-and-comparing-artifact-trees.md).
