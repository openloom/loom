import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';

import { checkWorktree, hydrateWorktree } from './wt-prep.ts';

function run(cmd: string, args: string[], cwd: string): string {
  return execFileSync(cmd, args, { cwd, encoding: 'utf8' });
}

function resolveLoomBin(): string {
  if (process.env.LOOM_BIN) {
    return process.env.LOOM_BIN;
  }
  const exe = process.platform === 'win32' ? 'loom.exe' : 'loom';
  try {
    const meta = JSON.parse(
      execFileSync('cargo', ['metadata', '--format-version', '1', '--no-deps'], {
        cwd: process.cwd(),
        encoding: 'utf8',
      }),
    ) as { target_directory?: string };
    if (meta.target_directory) {
      const bin = join(meta.target_directory, 'debug', exe);
      if (existsSync(bin)) {
        return bin;
      }
    }
  } catch {
    // Fall back to local target/ or PATH.
  }
  const debugBin = join(process.cwd(), 'target', 'debug', exe);
  if (existsSync(debugBin)) {
    return debugBin;
  }
  return 'loom';
}

test('wt-prep checks warmth, hydrates independent Git worktrees offline, and re-runs idempotently via loom diff', () => {
  const loomBin = resolveLoomBin();
  const scratch = mkdtempSync(join(tmpdir(), 'wt-prep-e2e-'));
  try {
    const warmStore = join(scratch, 'warm-store');
    const coldStore = join(scratch, 'cold-store');
    const mainRepo = join(scratch, 'repo-main');
    const wtBranch = join(scratch, 'repo-wt-feature');

    mkdirSync(join(mainRepo, 'vendor'), { recursive: true });
    writeFileSync(join(mainRepo, 'vendor', 'sdk.bin'), 'original-sdk-v1-bytes\n');
    writeFileSync(
      join(mainRepo, 'loom.toml'),
      `schema = 1

[artifacts.sdk]
platforms = ["linux", "macos", "windows"]
source = { path = "vendor/sdk.bin" }
transforms = [{ op = "raw", filename = "sdk.bin" }]
`,
    );
    writeFileSync(
      join(mainRepo, 'wt-prep.json'),
      JSON.stringify({ schema: 1, targets: { sdk: '.tools/sdk' } }, null, 2),
    );
    writeFileSync(join(mainRepo, '.gitignore'), '.tools/\n');

    // Initialize a real Git repo and lock the artifact in `warmStore`.
    run('git', ['init', '-b', 'main'], mainRepo);
    run('git', ['config', 'user.email', 'test@example.com'], mainRepo);
    run('git', ['config', 'user.name', 'Test User'], mainRepo);
    run(loomBin, ['--store', warmStore, 'lock'], mainRepo);
    run('git', ['add', '.'], mainRepo);
    run('git', ['commit', '-m', 'initial commit with loom.toml + loom.lock + wt-prep.json'], mainRepo);

    // Create a cold detached Git worktree (simulating Glade Board `worktree materialize`).
    run('git', ['worktree', 'add', '--detach', wtBranch, 'HEAD'], mainRepo);

    // 1. On `coldStore` (store absent): `wt-prep check` is strictly non-creating and reports needs_fetch.
    const coldCheck = checkWorktree({
      worktreeDir: wtBranch,
      loomBin,
      store: coldStore,
      maps: {},
      allowFetch: false,
      verify: false,
      json: true,
    });
    assert.equal(coldCheck.store_state, 'absent');
    assert.equal(coldCheck.ready_offline, false);
    assert.deepEqual(coldCheck.needs_fetch, ['sdk']);
    assert.equal(existsSync(coldStore), false, 'wt-prep check must never create an absent store');

    // 2. On `warmStore`: `wt-prep check` reports `ready_offline: true` and `hydrate` materializes offline!
    const warmCheck = checkWorktree({
      worktreeDir: wtBranch,
      loomBin,
      store: warmStore,
      maps: {},
      allowFetch: false,
      verify: false,
      json: true,
    });
    assert.equal(warmCheck.store_state, 'ready');
    assert.equal(warmCheck.ready_offline, true);
    assert.equal(warmCheck.artifacts[0]?.cached, true);

    const receipt = hydrateWorktree({
      worktreeDir: wtBranch,
      loomBin,
      store: warmStore,
      maps: {},
      allowFetch: false,
      verify: true,
      json: true,
    });
    assert.equal(receipt.offline, true);
    assert.equal(receipt.artifacts.length, 1);
    assert.equal(receipt.artifacts[0]?.fetched, false);
    assert.equal(receipt.artifacts[0]?.skipped_already_hydrated, false);
    assert.match(receipt.artifacts[0]?.tree_digest ?? '', /^blake3:[0-9a-f]{64}$/);
    assert.equal(
      readFileSync(join(wtBranch, '.tools', 'sdk', 'sdk.bin'), 'utf8'),
      'original-sdk-v1-bytes\n',
    );

    // 3. Re-running `check` & `hydrate` on clean already-hydrated worktree is an idempotent no-op!
    const cleanRecheck = checkWorktree({
      worktreeDir: wtBranch,
      loomBin,
      store: warmStore,
      maps: {},
      allowFetch: false,
      verify: false,
      json: true,
    });
    assert.equal(cleanRecheck.ready_offline, true);
    assert.equal(cleanRecheck.artifacts[0]?.worktree_state, 'already_hydrated');

    const rerunReceipt = hydrateWorktree({
      worktreeDir: wtBranch,
      loomBin,
      store: warmStore,
      maps: {},
      allowFetch: false,
      verify: false,
      json: true,
    });
    assert.equal(rerunReceipt.artifacts[0]?.skipped_already_hydrated, true);

    // 4. Hydrating `mainRepo` too produces an independent writable copy (editing wtBranch doesn't touch mainRepo).
    hydrateWorktree({
      worktreeDir: mainRepo,
      loomBin,
      store: warmStore,
      maps: {},
      allowFetch: false,
      verify: false,
      json: true,
    });
    writeFileSync(join(wtBranch, '.tools', 'sdk', 'sdk.bin'), 'mutated-in-feature-wt\n');
    assert.equal(
      readFileSync(join(mainRepo, '.tools', 'sdk', 'sdk.bin'), 'utf8'),
      'original-sdk-v1-bytes\n',
    );

    // 5. Dirty existing destination reports exact dirty paths and refuses to clobber edits!
    const dirtyCheck = checkWorktree({
      worktreeDir: wtBranch,
      loomBin,
      store: warmStore,
      maps: {},
      allowFetch: false,
      verify: false,
      json: true,
    });
    assert.equal(dirtyCheck.ready_offline, false);
    assert.equal(dirtyCheck.artifacts[0]?.worktree_state, 'dirty_existing');
    assert.deepEqual(dirtyCheck.artifacts[0]?.dirty_paths, ['sdk.bin']);

    assert.throws(
      () =>
        hydrateWorktree({
          worktreeDir: wtBranch,
          loomBin,
          store: warmStore,
          maps: {},
          allowFetch: false,
          verify: false,
          json: true,
        }),
      /has local changes \(sdk\.bin\)/,
    );

    // 6. Non-canonical entry (escaping symlink) inside clean mainRepo checkout is reported cleanly too.
    if (process.platform !== 'win32') {
      symlinkSync('/etc/hosts', join(mainRepo, '.tools', 'sdk', 'escape-link'));
      const nonCanonCheck = checkWorktree({
        worktreeDir: mainRepo,
        loomBin,
        store: warmStore,
        maps: {},
        allowFetch: false,
        verify: false,
        json: true,
      });
      assert.equal(nonCanonCheck.ready_offline, false);
      assert.equal(nonCanonCheck.artifacts[0]?.worktree_state, 'dirty_existing');
      assert.deepEqual(nonCanonCheck.artifacts[0]?.dirty_paths, ['escape-link']);

      // 6b. Dangling symlink and directory symlink at destination are blocked cleanly via lstat (no crash).
      const wtSym = join(scratch, 'repo-wt-symlink');
      run('git', ['worktree', 'add', '--detach', wtSym, 'HEAD'], mainRepo);
      mkdirSync(join(wtSym, '.tools'), { recursive: true });
      symlinkSync('/nonexistent/dangling/target', join(wtSym, '.tools', 'sdk'));
      const danglingCheck = checkWorktree({
        worktreeDir: wtSym,
        loomBin,
        store: warmStore,
        maps: {},
        allowFetch: false,
        verify: false,
        json: true,
      });
      assert.equal(danglingCheck.ready_offline, false);
      assert.equal(danglingCheck.artifacts[0]?.worktree_state, 'non_empty_existing');
      assert.match(danglingCheck.artifacts[0]?.blocker ?? '', /is a symlink/);
    }

    // 7. CLI smoke check via child process (`--allow-fetch` warms coldStore + hydrates fresh worktree).
    const wtCold = join(scratch, 'repo-wt-cold');
    run('git', ['worktree', 'add', '--detach', wtCold, 'HEAD'], mainRepo);
    const cliRes = spawnSync(
      process.execPath,
      [
        join(process.cwd(), 'tools', 'wt-prep', 'wt-prep.ts'),
        'hydrate',
        wtCold,
        '--loom-bin',
        loomBin,
        '--store',
        coldStore,
        '--allow-fetch',
        '--json',
      ],
      { encoding: 'utf8' },
    );
    assert.equal(cliRes.status, 0, cliRes.stderr || cliRes.stdout);
    const parsed = JSON.parse(cliRes.stdout.trim()) as {
      artifacts: Array<{ name: string; fetched: boolean; skipped_already_hydrated: boolean }>;
    };
    assert.equal(parsed.artifacts[0]?.name, 'sdk');
    assert.equal(parsed.artifacts[0]?.fetched, true);
    assert.equal(parsed.artifacts[0]?.skipped_already_hydrated, false);
    assert.equal(
      readFileSync(join(wtCold, '.tools', 'sdk', 'sdk.bin'), 'utf8'),
      'original-sdk-v1-bytes\n',
    );
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }
});
