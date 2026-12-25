import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';

import { checkWorktree, hydrateWorktree } from './wt-prep.ts';

function run(cmd: string, args: string[], cwd: string): string {
  return execFileSync(cmd, args, { cwd, encoding: 'utf8' });
}

test('wt-prep checks warmth and hydrates independent Git worktrees offline via Loom', () => {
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
    run('loom', ['--store', warmStore, 'lock'], mainRepo);
    run('git', ['add', '.'], mainRepo);
    run('git', ['commit', '-m', 'initial commit with loom.toml + loom.lock + wt-prep.json'], mainRepo);

    // Create a cold detached Git worktree (simulating Glade Board `worktree materialize`).
    run('git', ['worktree', 'add', '--detach', wtBranch, 'HEAD'], mainRepo);

    // 1. On `coldStore` (store absent): `wt-prep check` is strictly non-creating and reports needs_fetch.
    const coldCheck = checkWorktree({
      worktreeDir: wtBranch,
      loomBin: 'loom',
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
      loomBin: 'loom',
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
      loomBin: 'loom',
      store: warmStore,
      maps: {},
      allowFetch: false,
      verify: true,
      json: true,
    });
    assert.equal(receipt.offline, true);
    assert.equal(receipt.artifacts.length, 1);
    assert.equal(receipt.artifacts[0]?.fetched, false);
    assert.match(receipt.artifacts[0]?.tree_digest ?? '', /^blake3:[0-9a-f]{64}$/);
    assert.equal(
      readFileSync(join(wtBranch, '.tools', 'sdk', 'sdk.bin'), 'utf8'),
      'original-sdk-v1-bytes\n',
    );

    // 3. Hydrating `mainRepo` too produces an independent writable copy (editing wtBranch doesn't touch mainRepo).
    hydrateWorktree({
      worktreeDir: mainRepo,
      loomBin: 'loom',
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

    // 4. Re-running hydrate against an already-populated destination refuses cleanly (never clobbers edits).
    assert.throws(
      () =>
        hydrateWorktree({
          worktreeDir: wtBranch,
          loomBin: 'loom',
          store: warmStore,
          maps: {},
          allowFetch: false,
          verify: false,
          json: true,
        }),
      /Refusing to overwrite non-empty destination/,
    );

    // 5. CLI smoke check via child process (`--allow-fetch` warms coldStore + hydrates fresh worktree).
    const wtCold = join(scratch, 'repo-wt-cold');
    run('git', ['worktree', 'add', '--detach', wtCold, 'HEAD'], mainRepo);
    const cliRes = spawnSync(
      process.execPath,
      [
        join(process.cwd(), 'tools', 'wt-prep', 'wt-prep.ts'),
        'hydrate',
        wtCold,
        '--store',
        coldStore,
        '--allow-fetch',
        '--json',
      ],
      { encoding: 'utf8' },
    );
    assert.equal(cliRes.status, 0, cliRes.stderr || cliRes.stdout);
    const parsed = JSON.parse(cliRes.stdout.trim()) as {
      artifacts: Array<{ name: string; fetched: boolean }>;
    };
    assert.equal(parsed.artifacts[0]?.name, 'sdk');
    assert.equal(parsed.artifacts[0]?.fetched, true);
    assert.equal(
      readFileSync(join(wtCold, '.tools', 'sdk', 'sdk.bin'), 'utf8'),
      'original-sdk-v1-bytes\n',
    );
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }
});
