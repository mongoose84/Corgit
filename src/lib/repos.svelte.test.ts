import { invoke } from '@tauri-apps/api/core';
import { beforeEach, describe, expect, it, vi } from 'vitest';

import { notices } from './notices.svelte';
import { RepoStore, bulkProgressText, type RepoStatus } from './repos.svelte';

/*
 * The four `apply*` methods are where an event from Rust becomes state on this
 * side, and they are the one part of this store that does not need a backend
 * to run: synchronous, plain objects in, `$state` out. `vite.config.ts` excuses
 * the stores as "talking to Tauri", which is true of `open`/`write`/`fetchAll`
 * and not of these.
 *
 * What is pinned here is the set of rules that fail *silently*. A dropped
 * stale-root guard shows another folder's rows; a backwards `isNewRoot` moves
 * the selection on every reload; a half-applied statuses/errors swap leaves a
 * repo both broken and fine at once. None of the three throws, and none is
 * visible in a screenshot of the good case.
 */

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

function status(overrides: Partial<RepoStatus> = {}): RepoStatus {
  return {
    branch: 'main',
    head: 'abc1234',
    upstream: 'origin/main',
    ahead: 0,
    behind: 0,
    staged: 0,
    unstaged: 0,
    untracked: 0,
    conflicted: 0,
    changedFiles: 0,
    ...overrides,
  };
}

function rootView(overrides: Partial<Parameters<RepoStore['applyRoot']>[0]> = {}) {
  return {
    path: 'C:/dev/code',
    repos: [
      { id: 'api', name: 'api', path: 'C:/dev/code/api' },
      { id: 'web', name: 'web', path: 'C:/dev/code/web' },
    ],
    statuses: { api: status() },
    errors: {},
    lastFetchAt: {},
    authNeeded: [],
    pins: [],
    lastSelected: null,
    ...overrides,
  };
}

describe('applyRoot', () => {
  it('restores the last selection when the root is genuinely new', () => {
    const store = new RepoStore();

    store.applyRoot(rootView({ lastSelected: 'web' }));

    expect(store.selectedId).toBe('web');
  });

  /* F5 on the folder already open. `open_root` re-sends the same view, and
   * `lastSelected` is whatever was persisted — which is a sweep or a session
   * old. Applying it again would walk the user's selection back to it, so the
   * gate is the difference between a reload and a jump to another repo. */
  it('leaves the in-memory selection alone when the same root is re-sent', () => {
    const store = new RepoStore();
    store.applyRoot(rootView({ lastSelected: 'web' }));
    store.select('api');

    store.applyRoot(rootView({ lastSelected: 'web' }));

    expect(store.selectedId).toBe('api');
  });

  it('drops the selection and the file pane when the root changes', () => {
    const store = new RepoStore();
    store.applyRoot(rootView());
    store.select('api');

    store.applyRoot(rootView({ path: 'C:/dev/other', lastSelected: null }));

    expect(store.selectedId).toBeUndefined();
    expect(store.files).toBeNull();
  });
});

describe('applySweep', () => {
  it('applies results for the root it is showing', () => {
    const store = new RepoStore();
    store.applyRoot(rootView());

    store.applySweep({
      root: 'C:/dev/code',
      statuses: { api: status({ ahead: 3 }) },
      errors: {},
      elapsedMs: 42,
    });

    expect(store.statuses.api.ahead).toBe(3);
    expect(store.lastSweepMs).toBe(42);
  });

  /* A sweep started before File → Open Folder… lands after it. Its statuses
   * are keyed by repo id, and ids from the old root would paint rows that are
   * no longer on screen — or, where the two roots overlap, the right rows with
   * the wrong folder's answers. */
  it('drops results belonging to a root this window has left', () => {
    const store = new RepoStore();
    store.applyRoot(rootView());

    store.applySweep({
      root: 'C:/dev/stale',
      statuses: { api: status({ ahead: 99 }) },
      errors: {},
      elapsedMs: 1,
    });

    expect(store.statuses.api.ahead).toBe(0);
    expect(store.lastSweepMs).toBeNull();
  });
});

describe('applyFetchSweep', () => {
  it('applies fetch times and auth failures for the current root', () => {
    const store = new RepoStore();
    store.applyRoot(rootView());

    store.applyFetchSweep({
      root: 'C:/dev/code',
      lastFetchAt: { api: 1_700_000_000 },
      authNeeded: ['web'],
      elapsedMs: 7,
    });

    expect(store.lastFetchAt.api).toBe(1_700_000_000);
    expect(store.authNeeded.has('web')).toBe(true);
  });

  it('drops a fetch sweep belonging to another root', () => {
    const store = new RepoStore();
    store.applyRoot(rootView());

    store.applyFetchSweep({
      root: 'C:/dev/stale',
      lastFetchAt: { api: 1_700_000_000 },
      authNeeded: ['web'],
      elapsedMs: 7,
    });

    expect(store.lastFetchAt.api).toBeUndefined();
    expect(store.authNeeded.size).toBe(0);
  });
});

describe('applyRepoStatus', () => {
  /* A repo is either readable or it is not, and the row renders the two
   * differently — a status present alongside a stale error would paint a
   * healthy row carrying an error badge. Both directions, because the swap is
   * written as two independent `delete` branches and either can be dropped on
   * its own. */
  it('a fresh status clears the error that repo was carrying', () => {
    const store = new RepoStore();
    store.applyRoot(rootView({ statuses: {}, errors: { api: 'could not read' } }));

    store.applyRepoStatus({
      root: 'C:/dev/code',
      repoId: 'api',
      status: status({ ahead: 1 }),
      error: null,
      files: null,
    });

    expect(store.statuses.api.ahead).toBe(1);
    expect('api' in store.errors).toBe(false);
  });

  it('a fresh error clears the status that repo was carrying', () => {
    const store = new RepoStore();
    store.applyRoot(rootView());

    store.applyRepoStatus({
      root: 'C:/dev/code',
      repoId: 'api',
      status: null,
      error: 'index.lock exists',
      files: null,
    });

    expect(store.errors.api).toBe('index.lock exists');
    expect('api' in store.statuses).toBe(false);
  });

  it('drops an event belonging to another root', () => {
    const store = new RepoStore();
    store.applyRoot(rootView());

    store.applyRepoStatus({
      root: 'C:/dev/stale',
      repoId: 'api',
      status: null,
      error: 'index.lock exists',
      files: null,
    });

    expect('api' in store.errors).toBe(false);
    expect(store.statuses.api.ahead).toBe(0);
  });

  /* The files ride along on the event to save a second `git status` spawn, so
   * they are addressed to whichever repo the *backend* thought was selected.
   * If the selection moved while the event was in flight, painting them would
   * show one repo's rows under another repo's name. */
  it('keeps the carried file list only while it matches the selection', () => {
    const store = new RepoStore();
    store.applyRoot(rootView());
    store.select('api');
    const files = {
      staged: [{ path: 'a.txt', status: 'M' }],
      stagedTotal: 1,
      unstaged: [],
      unstagedTotal: 0,
      conflicted: [],
    };

    store.applyRepoStatus({
      root: 'C:/dev/code',
      repoId: 'web',
      status: status(),
      error: null,
      files,
    });

    expect(store.files).toBeNull();

    store.applyRepoStatus({
      root: 'C:/dev/code',
      repoId: 'api',
      status: status(),
      error: null,
      files,
    });

    expect(store.files?.staged[0].path).toBe('a.txt');
  });
});

/*
 * The one place here that mocks IPC. Which repo a command is sent to is the
 * whole assertion, and getting it wrong is silent: a *Retry* that follows the
 * selection succeeds, in a repo the user never confirmed anything for — and
 * for Discard and Delete there is no undoing that.
 */
describe('Retry on a failed write', () => {
  const LOCKED = "fatal: Unable to create 'C:/dev/code/api/.git/index.lock': File exists.";

  beforeEach(() => {
    vi.mocked(invoke).mockReset();
    notices.dismiss();
  });

  it('goes to the repo that failed, not the one selected since', async () => {
    const store = new RepoStore();
    store.applyRoot(rootView());
    store.select('api');
    vi.mocked(invoke).mockRejectedValue(LOCKED);
    await store.discardPaths(['a.txt']);
    const retry = notices.raised?.retry;

    store.select('web');
    vi.mocked(invoke).mockClear();
    retry?.();

    expect(vi.mocked(invoke).mock.calls).toEqual([['discard_paths', { repoId: 'api', paths: ['a.txt'] }]]);
  });

  // A retry that fails raises a banner of its own, and its Retry is a new one.
  it('still goes there when the retry itself has to be retried', async () => {
    const store = new RepoStore();
    store.applyRoot(rootView());
    store.select('api');
    vi.mocked(invoke).mockRejectedValue(LOCKED);
    await store.discardPaths(['a.txt']);

    store.select('web');
    const first = notices.raised;
    first?.retry?.();
    await vi.waitFor(() => expect(notices.raised).not.toBe(first));
    vi.mocked(invoke).mockClear();
    notices.raised?.retry?.();

    expect(notices.raised?.repoId).toBe('api');
    expect(vi.mocked(invoke).mock.calls).toEqual([['discard_paths', { repoId: 'api', paths: ['a.txt'] }]]);
  });
});

/*
 * Commit + Push can fail with its commit already made. Committing again would
 * take whatever has been staged since, under the old message.
 */
describe('Retry on a failed Commit + Push', () => {
  const TIMED_OUT = 'git push timed out after 120 s';

  async function failThenRetry(committed: boolean, upstream: string | null) {
    const store = new RepoStore();
    store.applyRoot(rootView({ statuses: { api: status({ upstream }) } }));
    store.select('api');
    vi.mocked(invoke).mockRejectedValueOnce({ message: TIMED_OUT, committed });
    const landed = await store.commitAndPush('fix: it');

    // The banner outlives a change of selection, here as for any other write.
    store.select('web');
    vi.mocked(invoke).mockClear();
    notices.raised?.retry?.();
    return { landed, calls: vi.mocked(invoke).mock.calls };
  }

  beforeEach(() => {
    vi.mocked(invoke).mockReset();
    notices.dismiss();
  });

  it('only pushes once the commit has landed', async () => {
    const { landed, calls } = await failThenRetry(true, 'origin/main');

    expect(calls).toEqual([['push_repo', { repoId: 'api' }]]);
    // What clears the compose box: the message is already in the history.
    expect(landed).toBe(true);
  });

  it('publishes instead when the branch still has no upstream', async () => {
    const { calls } = await failThenRetry(true, null);

    expect(calls).toEqual([['publish_branch', { repoId: 'api' }]]);
  });

  it('runs both steps again when the commit itself failed', async () => {
    const { landed, calls } = await failThenRetry(false, 'origin/main');

    expect(calls).toEqual([['commit_and_push', { repoId: 'api', message: 'fix: it' }]]);
    expect(landed).toBe(false);
  });
});

describe('bulkProgressText', () => {
  // The count is dropped only for the placeholder `runBulk` paints before the
  // backend's first event — never once a real total has arrived, including
  // the start of a run when nothing has landed yet.
  it('leaves the count off before the first progress event', () => {
    expect(bulkProgressText({ operation: 'Pull', done: 0, running: 0, total: 0 })).toBe('Pulling…');
  });

  it('shows the count from the first real event on, zero done included', () => {
    expect(bulkProgressText({ operation: 'Pull', done: 0, running: 4, total: 7 })).toBe('Pulling… 0 of 7');
    expect(bulkProgressText({ operation: 'Fetch', done: 4, running: 3, total: 7 })).toBe('Fetching… 4 of 7');
  });
});
