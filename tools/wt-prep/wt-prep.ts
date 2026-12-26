#!/usr/bin/env node
/**
 * wt-prep — Standalone cold Git worktree hydrator built on Loom's Stage 3 CLI.
 *
 * Dogfooding prototype for RFC idea `preparing-independent-project-workspaces.md`.
 * Uses strictly public Loom commands (`loom status --json`, `loom fetch --frozen`,
 * `loom checkout --offline --frozen`) with zero external dependencies.
 */

import { spawnSync } from 'node:child_process';
import { existsSync, lstatSync, mkdirSync, readdirSync, readFileSync } from 'node:fs';
import { isAbsolute, join, normalize, relative, resolve } from 'node:path';
import process from 'node:process';
import { pathToFileURL } from 'node:url';

export interface LoomObservation<T> {
  status: 'observed' | 'estimated' | 'unreadable' | 'skipped' | 'not_tested';
  value?: T;
  reason?: string;
  source?: string;
}

export interface LoomWorkspaceArtifact {
  name: string;
  drift_state:
    | 'synced'
    | 'unregistered'
    | 'not_cached'
    | 'lockfile_drifted'
    | 'unlocked'
    | 'stale_in_lockfile'
    | 'lockfile_only';
  declared_in_manifest: boolean;
  locked_tree_digest: string | null;
  recipe_drifted: boolean | null;
  registered_in_store: LoomObservation<boolean>;
  cached: LoomObservation<boolean>;
  logical_bytes: number | null;
  distinct_chunk_bytes: number | null;
}

export interface LoomStatusEnvelope {
  schema_version: number;
  ok: boolean;
  command: string;
  data: {
    scope: 'workspace' | 'store_summary' | 'global';
    store: {
      root: string;
      state: string;
      state_detail: string | null;
      schema_version: number | null;
      open_mode: string | null;
      cache_budget_bytes: number;
    };
    workspace: {
      root_dir: string;
      manifest_path: string | null;
      lockfile_path: string | null;
      manifest_status: string;
      lockfile_status: string;
      artifacts: LoomWorkspaceArtifact[];
    } | null;
  } | null;
  warnings: Array<{ code: string; message: string }>;
  error: { code: string; category: string; message: string; help?: string } | null;
}

export interface LoomDiffChange {
  path: string;
  kind:
    | 'added'
    | 'removed'
    | 'modified_content'
    | 'modified_executable'
    | 'modified_symlink'
    | 'type_changed'
    | 'executable_unobservable'
    | 'non_canonical';
  non_canonical_reason?: string;
  detail?: string;
}

export interface LoomDiffEnvelope {
  schema_version: number;
  ok: boolean;
  command: string;
  data: {
    left: {
      kind: 'stored' | 'live_directory';
      executable_bits: LoomObservation<boolean>;
    };
    right: {
      kind: 'stored' | 'live_directory';
      executable_bits: LoomObservation<boolean>;
    };
    identical: boolean;
    content_identical: boolean;
    changes: LoomDiffChange[];
  } | null;
  warnings: Array<{ code: string; message: string }>;
  error: { code: string; category: string; message: string; help?: string } | null;
}

export type WorktreeDestState =
  | 'absent'
  | 'empty_dir'
  | 'already_hydrated'
  | 'dirty_existing'
  | 'non_empty_existing';

export interface CheckArtifactEntry {
  name: string;
  dest: string;
  locked_tree_digest: string | null;
  drift_state: string;
  cached: boolean;
  worktree_state: WorktreeDestState;
  dirty_paths?: string[];
  ready_offline: boolean;
  blocker: string | null;
}

export interface CheckReport {
  schema_version: 1;
  command: 'check';
  worktree_dir: string;
  store_root: string;
  store_state: string;
  ready_offline: boolean;
  needs_fetch: string[];
  drifted_or_missing: string[];
  blocked_destinations: string[];
  artifacts: CheckArtifactEntry[];
}

export interface HydrateArtifactReceipt {
  name: string;
  dest: string;
  tree_digest: string;
  fetched: boolean;
  skipped_already_hydrated: boolean;
  elapsed_ms: number;
}

export interface HydrateReport {
  schema_version: 1;
  command: 'hydrate';
  worktree_dir: string;
  store_root: string;
  offline: boolean;
  artifacts: HydrateArtifactReceipt[];
  total_elapsed_ms: number;
}

export interface WtPrepOptions {
  worktreeDir: string;
  loomBin: string;
  store?: string;
  maps: Record<string, string>;
  allowFetch: boolean;
  verify: boolean;
  json: boolean;
}

function validateRelativeTarget(worktreeDir: string, rawDest: string): string {
  const trimmed = rawDest.trim();
  if (!trimmed || trimmed.includes('\0') || isAbsolute(trimmed)) {
    throw new Error(`Invalid target path "${rawDest}": must be a relative path inside the worktree.`);
  }
  if (/^[a-zA-Z]:/.test(trimmed)) {
    throw new Error(`Invalid target path "${rawDest}": drive-letter paths are not allowed.`);
  }
  const normalized = normalize(trimmed).replaceAll('\\', '/').replace(/\/+$/, '');
  if (
    !normalized ||
    normalized === '.' ||
    normalized === '..' ||
    normalized.startsWith('../') ||
    normalized === '.git' ||
    normalized.startsWith('.git/')
  ) {
    throw new Error(`Invalid target path "${rawDest}": escapes worktree or targets .git.`);
  }
  const abs = resolve(worktreeDir, normalized);
  const rel = relative(resolve(worktreeDir), abs);
  if (rel.startsWith('..') || isAbsolute(rel)) {
    throw new Error(`Invalid target path "${rawDest}": resolves outside worktree.`);
  }
  return normalized;
}

export function loadTargetMap(worktreeDir: string, cliMaps: Record<string, string>): Record<string, string> {
  const targets: Record<string, string> = {};
  const configPath = join(worktreeDir, 'wt-prep.json');
  if (existsSync(configPath)) {
    const raw = JSON.parse(readFileSync(configPath, 'utf8')) as {
      schema?: number;
      targets?: Record<string, string>;
    };
    if (raw.schema !== 1 || !raw.targets || typeof raw.targets !== 'object') {
      throw new Error(`Invalid ${configPath}: expected { "schema": 1, "targets": { "<artifact>": "<rel-path>" } }.`);
    }
    for (const [name, dest] of Object.entries(raw.targets)) {
      targets[name] = validateRelativeTarget(worktreeDir, dest);
    }
  }
  for (const [name, dest] of Object.entries(cliMaps)) {
    targets[name] = validateRelativeTarget(worktreeDir, dest);
  }
  if (Object.keys(targets).length === 0) {
    throw new Error(
      `No artifact targets configured in "${worktreeDir}". Add wt-prep.json or pass --map <artifact>=<rel-path>.`,
    );
  }
  return targets;
}

function inspectDestState(worktreeDir: string, relDest: string): {
  state: 'absent' | 'empty_dir' | 'non_empty_dir' | 'symlink' | 'non_dir';
  abs: string;
} {
  const abs = join(worktreeDir, relDest);
  let st;
  try {
    st = lstatSync(abs);
  } catch (err) {
    if ((err as NodeJS.ErrnoException)?.code === 'ENOENT') {
      return { state: 'absent', abs };
    }
    throw err;
  }
  if (st.isSymbolicLink()) {
    return { state: 'symlink', abs };
  }
  if (!st.isDirectory()) {
    return { state: 'non_dir', abs };
  }
  const entries = readdirSync(abs);
  return { state: entries.length === 0 ? 'empty_dir' : 'non_empty_dir', abs };
}

export function runLoomDiffAgainstLive(
  loomBin: string,
  store: string | undefined,
  worktreeDir: string,
  artifactName: string,
  absDest: string,
): LoomDiffEnvelope {
  const res = runLoom(loomBin, store, worktreeDir, [
    'diff',
    `lock:${artifactName}`,
    `path:${absDest}`,
    '--stat',
    '--json',
  ]);
  let env: LoomDiffEnvelope;
  try {
    env = JSON.parse(res.stdout.trim()) as LoomDiffEnvelope;
  } catch (e) {
    throw new Error(
      `loom diff --json did not return valid JSON (exit ${res.code}): ${res.stderr || res.stdout} (${String(e)})`,
    );
  }
  if (env.schema_version !== 1) {
    throw new Error(`Unsupported loom JSON schema_version ${env.schema_version} (expected 1).`);
  }
  if (!env.ok || !env.data) {
    const detail = env.error ? `${env.error.code}: ${env.error.message}` : `exit ${res.code}`;
    throw new Error(`loom diff failed (${detail})`);
  }
  return env;
}

function runLoom(
  loomBin: string,
  store: string | undefined,
  cwd: string,
  args: string[],
): { code: number; stdout: string; stderr: string } {
  const fullArgs = store ? ['--store', store, ...args] : args;
  const res = spawnSync(loomBin, fullArgs, {
    cwd,
    encoding: 'utf8',
    env: process.env,
  });
  if (res.error) {
    throw new Error(`Failed to spawn "${loomBin}": ${res.error.message}`);
  }
  return {
    code: res.status ?? 1,
    stdout: res.stdout ?? '',
    stderr: res.stderr ?? '',
  };
}

export function runLoomStatus(
  loomBin: string,
  store: string | undefined,
  worktreeDir: string,
): LoomStatusEnvelope {
  const res = runLoom(loomBin, store, worktreeDir, ['status', '--json']);
  let env: LoomStatusEnvelope;
  try {
    env = JSON.parse(res.stdout.trim()) as LoomStatusEnvelope;
  } catch (e) {
    throw new Error(
      `loom status --json did not return valid JSON (exit ${res.code}): ${res.stderr || res.stdout} (${String(e)})`,
    );
  }
  if (env.schema_version !== 1) {
    throw new Error(`Unsupported loom JSON schema_version ${env.schema_version} (expected 1).`);
  }
  if (!env.ok || !env.data) {
    const detail = env.error ? `${env.error.code}: ${env.error.message}` : `exit ${res.code}`;
    throw new Error(`loom status failed (${detail})`);
  }
  if (env.data.scope !== 'workspace' || !env.data.workspace) {
    throw new Error(
      `No loom.toml or loom.lock workspace found for "${worktreeDir}" (loom status scope=${env.data.scope}).`,
    );
  }
  return env;
}

export function checkWorktree(opts: WtPrepOptions): CheckReport {
  const worktreeDir = resolve(opts.worktreeDir);
  const targets = loadTargetMap(worktreeDir, opts.maps);
  const statusEnv = runLoomStatus(opts.loomBin, opts.store, worktreeDir);
  const data = statusEnv.data!;
  const ws = data.workspace!;

  const byName = new Map<string, LoomWorkspaceArtifact>();
  for (const a of ws.artifacts) {
    byName.set(a.name, a);
  }

  const artifacts: CheckArtifactEntry[] = [];
  const needsFetch: string[] = [];
  const driftedOrMissing: string[] = [];
  const blockedDestinations: string[] = [];

  for (const [name, dest] of Object.entries(targets)) {
    const art = byName.get(name);
    const destInfo = inspectDestState(worktreeDir, dest);

    if (!art) {
      const worktreeState: WorktreeDestState =
        destInfo.state === 'absent'
          ? 'absent'
          : destInfo.state === 'empty_dir'
            ? 'empty_dir'
            : 'non_empty_existing';
      driftedOrMissing.push(name);
      artifacts.push({
        name,
        dest,
        locked_tree_digest: null,
        drift_state: 'missing_from_manifest',
        cached: false,
        worktree_state: worktreeState,
        ready_offline: false,
        blocker: `artifact "${name}" is not declared in loom.toml or loom.lock`,
      });
      continue;
    }

    const cached = art.cached.status === 'observed' && art.cached.value === true;
    let blocker: string | null = null;
    const isDrifted =
      art.drift_state === 'lockfile_drifted' ||
      art.drift_state === 'unlocked' ||
      art.drift_state === 'stale_in_lockfile';

    if (isDrifted) {
      driftedOrMissing.push(name);
      blocker = `artifact "${name}" has drift_state=${art.drift_state} (run \`loom lock\` first)`;
    } else if (!cached) {
      needsFetch.push(name);
      blocker = `artifact "${name}" is not cached in local store (run \`loom fetch --frozen\` or pass --allow-fetch)`;
    }

    let worktreeState: WorktreeDestState;
    let dirtyPaths: string[] | undefined;

    if (destInfo.state === 'absent') {
      worktreeState = 'absent';
    } else if (destInfo.state === 'empty_dir') {
      worktreeState = 'empty_dir';
    } else if (destInfo.state === 'symlink') {
      worktreeState = 'non_empty_existing';
      blockedDestinations.push(dest);
      blocker = blocker
        ? `${blocker}; destination "${dest}" is a symlink (refusing to traverse or overwrite)`
        : `destination "${dest}" is a symlink (refusing to traverse or overwrite)`;
    } else if (destInfo.state === 'non_dir') {
      worktreeState = 'non_empty_existing';
      blockedDestinations.push(dest);
      blocker = blocker
        ? `${blocker}; destination "${dest}" exists and is not a directory`
        : `destination "${dest}" exists and is not a directory`;
    } else if (cached && !isDrifted) {
      // Verify whether the existing non-empty directory already matches `lock:<name>` cleanly!
      const diffEnv = runLoomDiffAgainstLive(
        opts.loomBin,
        opts.store,
        worktreeDir,
        name,
        destInfo.abs,
      );
      const diff = diffEnv.data!;
      const cleanMatch =
        diff.identical ||
        (diff.content_identical && diff.right.executable_bits.status === 'not_tested');
      if (cleanMatch) {
        worktreeState = 'already_hydrated';
      } else {
        worktreeState = 'dirty_existing';
        dirtyPaths = diff.changes
          .filter((c) => c.kind !== 'executable_unobservable')
          .map((c) => c.path);
        blockedDestinations.push(dest);
        const preview = dirtyPaths.slice(0, 5).join(', ');
        const suffix = dirtyPaths.length > 5 ? ` (+${dirtyPaths.length - 5} more)` : '';
        blocker = `destination "${dest}" has local changes (${preview}${suffix})`;
      }
    } else {
      worktreeState = 'non_empty_existing';
      blockedDestinations.push(dest);
      blocker = blocker
        ? `${blocker}; destination "${dest}" already exists and is non-empty`
        : `destination "${dest}" already exists and is non-empty`;
    }

    artifacts.push({
      name,
      dest,
      locked_tree_digest: art.locked_tree_digest,
      drift_state: art.drift_state,
      cached,
      worktree_state: worktreeState,
      ...(dirtyPaths ? { dirty_paths: dirtyPaths } : {}),
      ready_offline: blocker === null,
      blocker,
    });
  }

  return {
    schema_version: 1,
    command: 'check',
    worktree_dir: worktreeDir,
    store_root: data.store.root,
    store_state: data.store.state,
    ready_offline:
      needsFetch.length === 0 &&
      driftedOrMissing.length === 0 &&
      blockedDestinations.length === 0,
    needs_fetch: needsFetch,
    drifted_or_missing: driftedOrMissing,
    blocked_destinations: blockedDestinations,
    artifacts,
  };
}

export function hydrateWorktree(opts: WtPrepOptions): HydrateReport {
  const startedAll = Date.now();
  const report = checkWorktree(opts);

  if (report.drifted_or_missing.length > 0) {
    throw new Error(
      `Refusing to hydrate due to lockfile drift or missing artifacts: ${report.drifted_or_missing.join(', ')}. Run \`loom lock\` first.`,
    );
  }
  if (report.blocked_destinations.length > 0) {
    const details = report.artifacts
      .filter((a) => report.blocked_destinations.includes(a.dest))
      .map((a) => a.blocker ?? a.dest)
      .join('; ');
    throw new Error(`Refusing to overwrite non-empty destination(s): ${details}.`);
  }
  if (report.needs_fetch.length > 0 && !opts.allowFetch) {
    throw new Error(
      `Cold store miss for: ${report.needs_fetch.join(', ')}. Pass --allow-fetch or pre-warm with \`loom fetch --frozen\`.`,
    );
  }

  const receipts: HydrateArtifactReceipt[] = [];
  for (const item of report.artifacts) {
    const t0 = Date.now();
    if (item.worktree_state === 'already_hydrated') {
      receipts.push({
        name: item.name,
        dest: item.dest,
        tree_digest: item.locked_tree_digest ?? '',
        fetched: false,
        skipped_already_hydrated: true,
        elapsed_ms: Date.now() - t0,
      });
      continue;
    }

    let fetched = false;

    if (!item.cached) {
      const fetchRes = runLoom(opts.loomBin, opts.store, report.worktree_dir, [
        'fetch',
        '--frozen',
        '--artifact',
        item.name,
      ]);
      if (fetchRes.code !== 0) {
        throw new Error(
          `loom fetch --frozen --artifact ${item.name} failed (exit ${fetchRes.code}): ${fetchRes.stderr || fetchRes.stdout}`,
        );
      }
      fetched = true;
    }

    const parentDir = resolve(report.worktree_dir, item.dest, '..');
    mkdirSync(parentDir, { recursive: true });

    const checkoutArgs = ['checkout', '--offline', '--frozen'];
    if (opts.verify) {
      checkoutArgs.push('--verify');
    }
    checkoutArgs.push(`lock:${item.name}`, item.dest);

    const coRes = runLoom(opts.loomBin, opts.store, report.worktree_dir, checkoutArgs);
    if (coRes.code !== 0) {
      throw new Error(
        `loom checkout lock:${item.name} -> ${item.dest} failed (exit ${coRes.code}): ${coRes.stderr || coRes.stdout}`,
      );
    }

    receipts.push({
      name: item.name,
      dest: item.dest,
      tree_digest: item.locked_tree_digest ?? '',
      fetched,
      skipped_already_hydrated: false,
      elapsed_ms: Date.now() - t0,
    });
  }

  return {
    schema_version: 1,
    command: 'hydrate',
    worktree_dir: report.worktree_dir,
    store_root: report.store_root,
    offline: !opts.allowFetch,
    artifacts: receipts,
    total_elapsed_ms: Date.now() - startedAll,
  };
}

function parseCliArgs(argv: string[]): { subcommand: 'check' | 'hydrate'; opts: WtPrepOptions } {
  const args = [...argv];
  const sub = args.shift();
  if (sub !== 'check' && sub !== 'hydrate') {
    throw new Error(
      'Usage: wt-prep <check|hydrate> [worktree-dir] [--store <path>] [--loom-bin <bin>] [--map <name>=<rel-path>]... [--allow-fetch] [--verify] [--json]',
    );
  }

  let worktreeDir = process.cwd();
  let store: string | undefined;
  let loomBin = process.env.LOOM_BIN || 'loom';
  const maps: Record<string, string> = {};
  let allowFetch = false;
  let verify = false;
  let json = false;
  let sawPositional = false;

  while (args.length > 0) {
    const tok = args.shift()!;
    if (tok === '--store') {
      store = args.shift();
      if (!store) throw new Error('--store requires a path');
    } else if (tok === '--loom-bin') {
      loomBin = args.shift() ?? '';
      if (!loomBin) throw new Error('--loom-bin requires a binary path');
    } else if (tok === '--map') {
      const pair = args.shift() ?? '';
      const eq = pair.indexOf('=');
      if (eq <= 0 || eq === pair.length - 1) {
        throw new Error(`--map expects <artifact>=<rel-path>, got "${pair}"`);
      }
      maps[pair.slice(0, eq)] = pair.slice(eq + 1);
    } else if (tok === '--allow-fetch') {
      allowFetch = true;
    } else if (tok === '--verify') {
      verify = true;
    } else if (tok === '--json') {
      json = true;
    } else if (!tok.startsWith('-') && !sawPositional) {
      worktreeDir = tok;
      sawPositional = true;
    } else {
      throw new Error(`Unknown argument: ${tok}`);
    }
  }

  return {
    subcommand: sub,
    opts: { worktreeDir, loomBin, store, maps, allowFetch, verify, json },
  };
}

function main(): void {
  let jsonMode = process.argv.includes('--json');
  try {
    const { subcommand, opts } = parseCliArgs(process.argv.slice(2));
    jsonMode = opts.json;
    if (subcommand === 'check') {
      const report = checkWorktree(opts);
      if (opts.json) {
        process.stdout.write(`${JSON.stringify(report)}\n`);
      } else {
        console.log(`Worktree: ${report.worktree_dir}`);
        console.log(`Store:    ${report.store_root} (${report.store_state})`);
        console.log(`Offline ready: ${report.ready_offline ? 'yes' : 'no'}`);
        for (const a of report.artifacts) {
          const state = a.ready_offline ? 'ready' : `blocked (${a.blocker})`;
          console.log(`  ${a.name.padEnd(18)} -> ${a.dest.padEnd(24)} [${a.drift_state}] ${state}`);
        }
      }
      process.exitCode = report.ready_offline ? 0 : 2;
    } else {
      const receipt = hydrateWorktree(opts);
      if (opts.json) {
        process.stdout.write(`${JSON.stringify(receipt)}\n`);
      } else {
        console.log(
          `Hydrated ${receipt.artifacts.length} artifact(s) into ${receipt.worktree_dir} in ${receipt.total_elapsed_ms} ms:`,
        );
        for (const a of receipt.artifacts) {
          const modeNote = a.skipped_already_hydrated
            ? ' [clean — skipped]'
            : a.fetched
              ? ' [fetched]'
              : ' [offline]';
          console.log(`  ${a.name.padEnd(18)} -> ${a.dest.padEnd(24)} ${a.tree_digest.slice(0, 18)}… (${a.elapsed_ms} ms)${modeNote}`);
        }
      }
      process.exitCode = 0;
    }
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    if (jsonMode) {
      process.stdout.write(
        `${JSON.stringify({ schema_version: 1, ok: false, error: message })}\n`,
      );
    } else {
      console.error(`wt-prep: ${message}`);
    }
    process.exitCode = 2;
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  main();
}
