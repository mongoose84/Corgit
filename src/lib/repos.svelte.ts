import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

import { settings } from './settings.svelte';
import { inTauri } from './tauri';
import { notices } from './notices.svelte';
import { filterForNames } from './repoFilter';

/**
 * Repo state (SPEC.md §9.3).
 *
 * Rust owns the truth. This holds no derived git state of its own — it copies
 * what arrives and renders it. Anything computed here would become a second
 * source of truth that has to be reconciled, and the cache in build step 3
 * would make it a third.
 */

export interface Repo {
  /** Canonicalised path; stable across roots that overlap. */
  id: string;
  name: string;
  path: string;
}

export interface RepoStatus {
  /** `null` when HEAD is detached. */
  branch: string | null;
  head: string | null;
  upstream: string | null;
  ahead: number;
  behind: number;
  staged: number;
  unstaged: number;
  untracked: number;
  conflicted: number;
  /** Distinct changed paths — what the row's badge shows. Not the sum of the
   *  four above: a file staged and then edited again is counted on both sides
   *  there, so only the backend, which has the per-path records, can say how
   *  many *files* are involved (§5.1). */
  changedFiles: number;
}

export interface GitInfo {
  available: boolean;
  version: string | null;
  supportsFsmonitor: boolean;
  /** The binary the sweep runs — not always the `git` on PATH. */
  readBinary: string | null;
}

/** One row in the middle pane's file lists (§5.2). */
export interface FileEntry {
  path: string;
  /** Git's own status letter (M/A/D/R/C/T/U/?), rendered as-is. */
  status: string;
}

/** The selected repo's file list — fetched on demand, never for all 77 (§5.2). */
export interface FileChanges {
  staged: FileEntry[];
  stagedTotal: number;
  unstaged: FileEntry[];
  unstagedTotal: number;
  conflicted: FileEntry[];
}

/** What `commit_and_push` rejects with — the one write whose error is not a
 *  plain string, because it is the one that can half succeed. */
interface CommitPushError {
  message: string;
  /** The commit landed and only the push is left to do. */
  committed: boolean;
}

interface RootView {
  path: string;
  repos: Repo[];
  statuses: Record<string, RepoStatus>;
  errors: Record<string, string>;
  lastFetchAt: Record<string, number>;
  authNeeded: string[];
  pins: string[];
  lastSelected: string | null;
}

interface SweepEvent {
  /** Echoed back so results for a replaced root can be dropped. */
  root: string;
  statuses: Record<string, RepoStatus>;
  errors: Record<string, string>;
  elapsedMs: number;
}

/** The background fetch sweep's own event (SPEC.md §6) — separate from the
 *  status sweep's, since fetch and status are different mechanisms. Carries
 *  no status data of its own; a fetch moves refs/remotes/*, and it is the
 *  status sweep that turns that into ahead/behind counts. */
interface FetchSweepEvent {
  root: string;
  lastFetchAt: Record<string, number>;
  authNeeded: string[];
  elapsedMs: number;
}

/** A write started or finished on a repo (§13, *Work in progress*). Emitted
 *  by `write_and_refresh` around every mutating command, so the row that is
 *  about to change can say so — including a repo that is not selected, which
 *  row-level Pull (§5.1) can write to and which no pane-local flag could ever
 *  cover. */
interface WriteBeginEvent {
  repoId: string;
  /** The user's word for the operation — "Switch branch", "Pull". Same string
   *  the error banner would use if this write goes on to fail. */
  operation: string;
}

interface WriteEndEvent {
  repoId: string;
}

/** Emitted after a stage, unstage or commit lands — updates one row and the
 *  middle pane immediately rather than waiting up to 60 s for the next sweep. */
interface RepoStatusEvent {
  root: string;
  repoId: string;
  status: RepoStatus | null;
  error: string | null;
  /** The pane's rows, sent only when this repo is the selected one — the
   *  backend already had them, having read the same `git status` this event's
   *  counts came from (§8.2). `null` for every other repo. */
  files: FileChanges | null;
}

/** Whether the working tree has anything in it at all — the row answers "does
 *  this need me?", and the badge's count answers "how much?" (§5.1). Staged
 *  versus unstaged is still the middle pane's job.
 *
 *  Kept as the sum of the four rather than `changedFiles > 0` so that a status
 *  from anywhere — an older cache, a hand-built fixture — cannot render a repo
 *  holding work as clean. `parse` in `status.rs` guarantees the two agree, and
 *  a test there pins it; this is the direction to be wrong in if they ever
 *  don't. */
/** The blocking state of §13: git stopped mid-merge and will not move on
 *  until someone resolves or aborts. Shared for the same reason `isDirty` is —
 *  the row's `⚠`, the banner, and the commit/push guards must not be able to
 *  disagree about whether this repo is wedged.
 *
 *  Note what it is *not* derived from: any record that a merge failed. A
 *  conflict made in a terminal, or one that outlived a restart, raised no
 *  event inside Corgit and still has to show. Reading the condition itself is
 *  the only version of this that cannot go stale or be dismissed into a lie. */
export function hasConflict(status: RepoStatus): boolean {
  return status.conflicted > 0;
}

export function isDirty(status: RepoStatus): boolean {
  return status.staged + status.unstaged + status.untracked + status.conflicted > 0;
}

/** A branch git cannot plainly `push` (§8.7): the middle pane's Push becomes
 *  "Publish branch", and the row marks its branch name as local-only.
 *
 *  Shared rather than derived in each place so the two can never disagree —
 *  a row promising something the button then doesn't offer is worse than
 *  either signal alone. Detached HEAD is excluded: it has no upstream either,
 *  but there is nothing there to publish, and the row already says so by
 *  showing the oid instead of a name.
 *
 *  Two states qualify, not one. The obvious one is *no upstream at all*. The
 *  second is an upstream whose **branch name differs from the local branch's**
 *  — `feature-x` tracking `origin/main`, say. Under git's default
 *  `push.default = simple` a bare `git push` refuses that outright, so Push is
 *  the one button guaranteed to fail, while Publish (`push -u origin HEAD`)
 *  both succeeds and re-points the upstream at the matching remote branch.
 *  Offering Push there left such a branch permanently stuck in the UI.
 *
 *  Corgit created these itself until `branch.rs` grew `--no-track` (git's
 *  `branch.autoSetupMerge` sets the upstream from a remote-tracking start
 *  point on its own), so any branch cut from `origin/…` by an older build is
 *  in this state and cannot be repaired by that fix — only by a publish.
 *
 *  The cost, accepted: a *deliberately* mismatched upstream — local `feature`
 *  tracking `origin/jk/feature` — is re-pointed by the next publish. That is a
 *  legitimate setup, and this quietly normalises it. Judged the better trade
 *  for a four-verb dashboard, where a button that cannot work is worse than
 *  one that tidies an unusual config. */
export type PublishReason = 'no-upstream' | 'upstream-name-mismatch';

/** Which of the two states applies, for callers that have to *say* which —
 *  the row's tooltip would otherwise tell someone with a mismatched upstream
 *  that they have no upstream. `needsPublish` is this, asked as a yes/no. */
export function publishReason(status: RepoStatus): PublishReason | null {
  if (status.branch === null) return null;
  if (status.upstream === null) return 'no-upstream';
  return upstreamBranch(status.upstream) === status.branch ? null : 'upstream-name-mismatch';
}

export function needsPublish(status: RepoStatus): boolean {
  return publishReason(status) !== null;
}

/** A bulk run's result (§5.1). `succeeded + skipped + failed.length` always
 *  equals `total` — the banner does arithmetic in front of the user, so the
 *  three buckets have to add up. */
interface BulkOutcome {
  operation: string;
  total: number;
  succeeded: number;
  /** Repos *Stop* reached before they started. Not failures: nothing ran. */
  skipped: number;
  failed: { repoId: string; name: string; message: string }[];
}

/** The strip's progress (§5.1). Emitted when a repo starts *and* when it
 *  lands, which is what lets the bar move before anything has finished. */
interface BulkProgressEvent {
  operation: string;
  /** Landed, success or failure — the solid segment. */
  done: number;
  /** Git processes running right now, never more than the backend's bulk cap
   *  of 4 — the dim segment drawn ahead of `done`. */
  running: number;
  total: number;
}

/** One repo's branch names, for both multi-repo dialogs — Create Branch's
 *  duplicate check (§8.3) and Switch & pull's picker (§5.1). The two lists move
 *  together and are exclusive with `error`, and every part is needed: a repo
 *  whose refs could not be read must render as unknown rather than as a repo
 *  with no branches, which would wave through a name that is already there, and
 *  would exclude a row from a switch onto a branch it may well have. */
export interface RepoBranches {
  repoId: string;
  local: string[] | null;
  /** Remote-only membership is a real answer rather than a footnote: it is what
   *  makes a row read `main → develop` with a *new* marker instead of being
   *  excluded for not having the branch. */
  remote: string[] | null;
  error: string | null;
}

/** The banner's past participle per operation — "5 of 7 pulled" (§5.1). A
 *  lookup rather than the ternary this was, because there are three runs now
 *  and the fourth would silently have described itself as "pulled". */
const BULK_VERBS: Record<string, string> = {
  Fetch: 'fetched',
  Pull: 'pulled',
  Branch: 'created',
  // Both spellings of the one run (§5.1). *Pull after switching* decides which,
  // and a run that never pulled must not report itself as having done so.
  'Switch & pull': 'switched and pulled',
  Switch: 'switched',
};

/** The strip's present participle — "Pulling… 4 of 7" (§5.1). Kept next to
 *  `BULK_VERBS` because the two are one table in two tenses: a run added to
 *  only one of them narrates itself wrongly in exactly one place, which is the
 *  hardest kind of wrong to notice. */
const BULK_PROGRESS_VERBS: Record<string, string> = {
  Fetch: 'Fetching',
  Pull: 'Pulling',
  Branch: 'Branching',
  'Switch & pull': 'Switching & pulling',
  Switch: 'Switching',
};

/** The strip's whole line. The count is left off while `total` is 0: almost
 *  always that is the placeholder `runBulk` sets so the click acknowledges
 *  itself before the backend's first event (§13), and "0 of 0" there reads as
 *  a run with nothing to do. The rare run that really has no targets ends in
 *  the same instant, and its banner says so. */
export function bulkProgressText(bulk: BulkProgressEvent): string {
  const verb = BULK_PROGRESS_VERBS[bulk.operation] ?? 'Working';
  return bulk.total === 0 ? `${verb}…` : `${verb}… ${bulk.done} of ${bulk.total}`;
}

/** "a", "a and b", "a, b and c" — then a count, because a banner is one line
 *  above a list whose rows are the point (§14.1) and eleven repo names is a
 *  paragraph. The names that fit are worth more than the ones that don't: the
 *  full set is in the filter box behind *Show the N*, and every one of them
 *  has its own row badge. */
function listNames(names: string[]): string {
  if (names.length <= 2) return names.join(' and ');
  if (names.length === 3) return `${names[0]}, ${names[1]} and ${names[2]}`;
  return `${names[0]}, ${names[1]} and ${names.length - 2} others`;
}

/** A repo Pull can actually act on (§5.1, §8.7): behind its upstream, and not
 *  mid-conflict — `git pull` refuses to start on an unresolved merge, so a
 *  Pull offered there is a button that can only fail.
 *
 *  Shared for the same reason as `needsPublish`: the row's hover-revealed Pull
 *  and the graph's "you are behind, pull now?" prompt after a branch switch
 *  (§8.3) are the same question asked in two places, and they must not be able
 *  to answer it differently. */
export function canPull(status: RepoStatus): boolean {
  return status.behind > 0 && status.conflicted === 0;
}

/** `origin/feature/x` → `feature/x`. Only the first segment is the remote, so
 *  a branch whose own name contains a `/` survives — the same rule, and the
 *  same assumption about remote names, as `branch.rs`'s `local_name`. */
function upstreamBranch(upstream: string): string {
  const slash = upstream.indexOf('/');
  return slash === -1 ? upstream : upstream.slice(slash + 1);
}

/** Exported only so a test can build a throwaway instance; the application has
 *  exactly one store, the `repos` singleton at the foot of this file. A second
 *  live instance would give §9.3's "Rust owns the truth" two claimants on this
 *  side of the IPC boundary, which is the thing this file exists to avoid.
 *  Inert to construct — no constructor, and the event listeners are registered
 *  by `start()`, which returns early outside Tauri. */
export class RepoStore {
  root = $state<string | null>(null);
  repos = $state<Repo[]>([]);
  statuses = $state<Record<string, RepoStatus>>({});
  /** Keyed by repo id. A repo whose status failed is unknown, not clean. */
  errors = $state<Record<string, string>>({});
  /** Unix seconds of each repo's last fetch attempt (§6), keyed by repo id. */
  lastFetchAt = $state<Record<string, number>>({});
  /** Repos whose background fetch most recently failed on what looks like an
   *  auth problem (§8.7, §13) — the background sweep stops retrying these
   *  until a manual fetch. */
  authNeeded = $state<Set<string>>(new Set());
  /** User-pinned repos (§5.1) — the hot set's other half is whichever repo
   *  is selected (§6). Persisted server-side per root. */
  pins = $state<Set<string>>(new Set());
  /** Failures from a row-triggered write (Fetch or Pull from a row's context
   *  menu / hover affordance) — keyed by repo id rather than held as one
   *  value, since the row that failed may not be selected (§5.1, §13: "the row
   *  must be able to carry an error badge").
   *
   *  This is the badge's backing store, not the banner's: the banner is one
   *  announcement of the newest failure (`notices.svelte.ts`), and this is the
   *  per-row record that outlives it. */
  rowErrors = $state<Record<string, string>>({});
  /** Repos with a write running right now, mapped to the operation's name
   *  (§13, *Work in progress*). Backend-owned like `errors` and `authNeeded`,
   *  and for the same reason those are: a write can be running in a repo this
   *  window has not selected, and — once §9.2's second window exists — one it
   *  did not start.
   *
   *  A missed `write:begin` (a reload lands mid-write, say) leaves a row that
   *  never spins; a missed `write:end` would leave one spinning forever. The
   *  backend's marker is a `Drop` guard for exactly that asymmetry, and this
   *  side inherits the safer failure of the two by keying on presence. */
  busyWrites = $state<Record<string, string>>({});
  /** Whichever of `fetchRepo`/`pullRow` most recently failed for a repo, so
   *  the row's "Retry" re-runs the operation that actually failed rather than
   *  guessing. */
  #rowRetry: Record<string, () => Promise<void>> = {};
  /** Which operation each `rowErrors` entry came from, so re-raising the
   *  banner from the badge says "Fetch" rather than something vague. Private
   *  and parallel to `rowErrors` rather than folded into it: that map is read
   *  as a plain message in three places, and widening it to an object to carry
   *  one label would be the bigger change. */
  #rowOperation: Record<string, string> = {};
  /** The raw stderr from the most recent selected-repo write, kept for the one
   *  caller that has to *classify* a failure rather than display it: §8.3's
   *  unmerged-branch refusal, which grows a *Delete anyway* button instead of
   *  a headline. Not the banner's state — that is `notices.svelte.ts` — and
   *  not for display, or the two would be free to disagree. */
  #lastWriteError: string | null = null;

  get lastWriteError(): string | null {
    return this.#lastWriteError;
  }

  git = $state<GitInfo>({
    available: true,
    version: null,
    supportsFsmonitor: false,
    readBinary: null,
  });
  /** A sweep is in flight — the rows are painted but not yet filled in. */
  sweeping = $state(false);
  /** Wall clock for the last sweep, against the 300 ms budget in §1. */
  lastSweepMs = $state<number | null>(null);
  /** Set when opening a folder failed, e.g. a disconnected drive (§9.1). */
  openError = $state<string | null>(null);
  ready = $state(false);

  /** A bulk run in flight (§5.1) — what the strip reads while it counts up.
   *  `null` when nothing is running, which is also what puts the strip back
   *  into its resting state. */
  bulk = $state<BulkProgressEvent | null>(null);
  /** *Stop* has been pressed and the run is winding down. Kept apart from
   *  `bulk` because the strip must keep counting: the repos already in flight
   *  still land, and pretending otherwise would be the dishonesty the Stop
   *  wording exists to avoid. */
  bulkStopping = $state(false);

  /**
   * Selection is a set with a v1 invariant of at most one member (§9.4). It
   * costs nothing now and keeps the v2 "one commit message across N repos"
   * from needing a rewrite.
   */
  selected = $state<Set<string>>(new Set());

  /** The selected repo's file list (§5.2) — fetched on demand, not part of
   *  the sweep. `null` before the first fetch lands or when nothing's selected. */
  files = $state<FileChanges | null>(null);
  loadingFiles = $state(false);
  filesError = $state<string | null>(null);

  get selectedId(): string | undefined {
    return this.selected.values().next().value;
  }

  /** The selected repo itself, not just its id — every pane that names what
   *  it is showing needs this, and a `find` re-derived per consumer is how
   *  two headers end up disagreeing about the same selection. `undefined`
   *  while a selection names a repo the current root no longer lists. */
  get selectedRepo(): Repo | undefined {
    const id = this.selectedId;
    return id === undefined ? undefined : this.repos.find((repo) => repo.id === id);
  }

  select(id: string): void {
    this.selected = new Set([id]);
    void this.loadFiles();
    // Mirrored server-side for §9.5 persistence and the hot-set watchers
    // (§6). Not for the Repository menu any more — that reads `selectedId`
    // straight off this store (§4.1).
    //
    // Guarded like every other command rather than relying on the `.catch()`:
    // outside Tauri `invoke` rejects rather than throwing, so this was already
    // harmless, but "harmless because something downstream swallows it" is not
    // the same as not being called. `start`, `refresh` and `openFolder` all
    // decide this at the top; this one now agrees with them.
    if (inTauri) void invoke('set_selected_repo', { repoId: id }).catch(() => {});
  }

  async togglePin(id: string): Promise<void> {
    try {
      const pins = await invoke<string[]>('toggle_pin', { repoId: id });
      this.pins = new Set(pins);
    } catch (err) {
      console.warn('corgit: could not toggle pin', err);
    }
  }

  /** Pin a repo that may already be pinned, without the toggle's second half.
   *  The multi-repo dialog's opt-in (§5.1) needs exactly this: checking a repo
   *  there adds it to the hot set, and a `togglePin` on one already in the set
   *  would quietly remove it instead. */
  async pin(id: string): Promise<void> {
    if (this.pins.has(id)) return;
    await this.togglePin(id);
  }

  /** The pinned repos, in the list's own order (§5.1). The dialog, its title
   *  and the menu item's count are all this one set — three filters derived
   *  separately are three answers that can disagree about what "pinned" means
   *  the moment one of them forgets the filter box exists. */
  get pinnedRepos(): Repo[] {
    return this.repos.filter((repo) => this.pins.has(repo.id));
  }

  /** The *All* section, in the list's own order (§5.1) — everything not pinned.
   *
   *  Blind to the filter box, like `pinnedRepos` above and for the same reason:
   *  the band's dialog lists every repository it would touch with a checkbox on
   *  each, so it is the whole section that is offered and the ticked set that
   *  is the consent. A dialog that quietly shrank to match a filter typed a
   *  minute ago is how a run misses the twelve repos it was meant to cover.
   *
   *  When nothing is pinned this is every repo in the root, which is exactly
   *  what the band then says it is. */
  get unpinnedRepos(): Repo[] {
    return this.repos.filter((repo) => !this.pins.has(repo.id));
  }

  /** Empty the hot set (§5.1) — one backend call rather than a loop of
   *  `togglePin`, so it is one file write and one watcher resync. */
  async clearPins(): Promise<void> {
    try {
      const pins = await invoke<string[]>('clear_pins');
      this.pins = new Set(pins);
    } catch (err) {
      console.warn('corgit: could not clear pins', err);
    }
  }

  status(id: string): RepoStatus | undefined {
    return this.statuses[id];
  }

  /**
   * Every repository clean, in sync, and known to be so — the payoff state the
   * *content* mascot reports (SPEC §14.1, docs/mascot.md §5). Deliberately
   * strict: a sweep in flight, a repo whose status failed, or one not yet
   * swept all count as not-yet-known rather than clean, because claiming
   * "all in sync" over stale or missing data is the one way this state can
   * lie to the user.
   */
  get allClean(): boolean {
    if (this.sweeping || this.repos.length === 0) return false;
    return this.repos.every((repo) => {
      if (this.errors[repo.id]) return false;
      const status = this.statuses[repo.id];
      return status !== undefined && !isDirty(status) && status.ahead === 0 && status.behind === 0;
    });
  }

  error(id: string): string | undefined {
    return this.errors[id];
  }

  /** Whether a write is running on this repo (§13). Shared rather than
   *  re-derived at each call site, the same reasoning as `isDirty` and
   *  `needsPublish`: the row's spinner, the graph pane's label and any control
   *  that disables itself must not be able to disagree about whether this repo
   *  is busy. */
  isBusy(id: string): boolean {
    return this.busyWrites[id] !== undefined;
  }

  /** What that write is, for the tooltip — the row has no space to print it.
   *  `undefined` when nothing is running. */
  busyOperation(id: string): string | undefined {
    return this.busyWrites[id];
  }

  /** Re-fetch the selected repo's file list — after selecting a repo, and
   *  after any stage/unstage/commit attempt so the pane reflects reality. */
  async loadFiles(): Promise<void> {
    const id = this.selectedId;
    if (!id) {
      this.files = null;
      this.filesError = null;
      return;
    }

    // No backend, so there are no files — as opposed to a failure to read
    // them. Without this the rejected `invoke` lands in the `catch` below and
    // `filesError` becomes "ReferenceError: window is not defined", which is
    // the store inventing git data it cannot have (see `tauri.ts`).
    if (!inTauri) {
      this.files = null;
      this.filesError = null;
      return;
    }

    this.loadingFiles = true;
    try {
      const files = await invoke<FileChanges>('repo_files', { repoId: id });
      // The selection moved on while this was in flight.
      if (this.selectedId !== id) return;
      this.files = files;
      this.filesError = null;
    } catch (err) {
      if (this.selectedId !== id) return;
      this.files = null;
      this.filesError = String(err);
    } finally {
      if (this.selectedId === id) this.loadingFiles = false;
    }
  }

  async stagePaths(paths: string[]): Promise<boolean> {
    return this.write('stage_paths', { paths }, 'Stage');
  }

  async unstagePaths(paths: string[]): Promise<boolean> {
    return this.write('unstage_paths', { paths }, 'Unstage');
  }

  /** Throw away the *unstaged* changes to these paths (§5.2, §8.6) — the one
   *  write in the app that destroys work rather than moving it between the
   *  index and the working tree, which is why the pane confirms it first.
   *
   *  Untracked paths must never reach here: git has nothing to restore them
   *  from, so the command would fail on the pathspec — and because git rejects
   *  a pathspec list wholesale rather than per path, one stray untracked entry
   *  would take a whole multi-file discard down with it. `ChangesList` is what
   *  keeps them out. */
  async discardPaths(paths: string[]): Promise<boolean> {
    return this.write('discard_paths', { paths }, 'Discard');
  }

  /** Delete these untracked paths from disk (§5.2, §8.6) — `git clean`, and
   *  the only thing in Corgit that git cannot undo at all. A discarded change
   *  came from the index and an amended commit is still in the reflog; an
   *  untracked file has never been in the index, so nothing git holds has a
   *  copy. That is why this one is confirmed by a modal that says *deleted*
   *  rather than *discarded*.
   *
   *  **Tracked paths must never reach here.** `git clean` would skip them
   *  rather than delete them, which is deliberate belt-and-braces in
   *  `commit::delete_untracked` — but a menu entry that silently did nothing
   *  to half a selection is its own bug. `ChangesList` filters to `?` rows, the
   *  exact mirror of what it does for `discardPaths`. */
  async deletePaths(paths: string[]): Promise<boolean> {
    return this.write('delete_paths', { paths }, 'Delete');
  }

  /** Append lines to the selected repo's root `.gitignore` (§5.2) — the one
   *  write here that runs no git at all, and the only one whose argument is
   *  not a path list: `ignorePatterns.ts` turns the row into both the menu
   *  label and the line, so the backend appends what it is given rather than
   *  re-deriving a pattern the label never promised.
   *
   *  Tracked paths must never reach here. Git keeps tracking what it already
   *  tracks, so a `.gitignore` line for one changes nothing at all — the row
   *  stays exactly where it was, and the menu entry that produced it lied.
   *  `ChangesList` is what keeps them out, the same way it keeps untracked
   *  paths out of `discardPaths`. */
  async ignorePatterns(patterns: string[]): Promise<boolean> {
    return this.write('append_gitignore', { patterns }, 'Ignore');
  }

  async stageAll(): Promise<boolean> {
    return this.write('stage_all', {}, 'Stage all');
  }

  async unstageAll(): Promise<boolean> {
    return this.write('unstage_all', {}, 'Unstage all');
  }

  async commit(message: string): Promise<boolean> {
    return this.write('commit_repo', { message }, 'Commit');
  }

  /** Manual, user-triggered fetch — unlike the background sweep, this one is
   *  allowed to prompt for credentials (§8.7). */
  async fetch(): Promise<boolean> {
    return this.write('fetch_repo', {}, 'Fetch');
  }

  async pull(): Promise<boolean> {
    return this.write('pull_repo', {}, 'Pull');
  }

  /**
   * How many repos the strip's *Pull all* would act on (§5.1).
   *
   * Through `canPull`, which is the whole point: `pull_all_behind` picks its
   * targets with `status::can_pull` on the Rust side, and the count the user
   * presses has to be the amount of work that happens. A repo that is behind
   * *and* conflicted is in neither — `git pull` refuses to start there, so
   * counting it would promise a pull that could only fail.
   *
   * Blind to the filter box, deliberately (§5.1): the strip is a root-level
   * readout sitting above the filter, not a control the filter scopes.
   */
  get behindCount(): number {
    return this.repos.filter((repo) => {
      const status = this.statuses[repo.id];
      return status !== undefined && canPull(status);
    }).length;
  }

  /** Every repo with a remote, fetched at [`BULK_CONCURRENCY`] at a time
   *  (§5.1's *Fetch all*). Non-interactive on the backend — see `BulkOp` for
   *  why seventy-seven credential prompts is not a fetch. */
  async fetchAll(): Promise<void> {
    await this.runBulk('fetch_all', 'Fetch');
  }

  /** §5.1's *Pull all*. */
  async pullAllBehind(): Promise<void> {
    await this.runBulk('pull_all_behind', 'Pull');
  }

  /**
   * §5.1's *Branch…* — one branch name, cut in every repo the dialog listed.
   *
   * The dialog closes on the click rather than waiting for this: the strip is
   * where a bulk run reports itself, and a modal sitting over the list it is
   * narrating would cover the rows whose branch names are the result (§14.1).
   * Failures arrive in the run's own banner like *Pull all*'s.
   */
  async branchAll(repoIds: string[], name: string, checkout: boolean): Promise<void> {
    await this.runBulk('branch_all', 'Branch', { repoIds, name, checkout });
  }

  /**
   * §5.1's *Switch & pull* — one existing branch, checked out across the repos
   * the dialog listed and then brought up to date.
   *
   * The operation word swings on `pull` because it is what the busy row, the
   * strip and the banner all print, and the backend's `BulkOp::label` makes
   * the same swing on the same bool: a run that was never going to pull must
   * not narrate itself as "Switching & pulling…" or report a repo as having
   * failed to switch *and pull*.
   *
   * Closes-on-click like `branchAll`, for the same reason (§14.1).
   */
  async switchPullAll(repoIds: string[], name: string, pull: boolean): Promise<void> {
    await this.runBulk('switch_pull_all', pull ? 'Switch & pull' : 'Switch', {
      repoIds,
      name,
      pull,
    });
  }

  /**
   * Shared by every bulk command. The `bulk` field is cleared in a `finally`
   * rather than on the result, because the strip is the only thing telling the
   * user a run is happening — an error thrown out of `invoke` would otherwise
   * leave "Pulling… 4 of 7" on screen for the rest of the session.
   *
   * `operation` is passed rather than derived from `command`: it is the word
   * the strip, the busy row and the banner all show, the backend's `BulkOp`
   * label has to match it, and a mapping table on this side is one more place
   * for the two to drift.
   */
  private async runBulk(
    command: 'fetch_all' | 'pull_all_behind' | 'branch_all' | 'switch_pull_all',
    operation: string,
    args?: Record<string, unknown>,
  ): Promise<void> {
    if (!inTauri || this.bulk !== null) return;
    this.bulkStopping = false;
    // Set before the first progress event rather than waiting for it: the
    // click has to acknowledge itself immediately (§13), and the backend's
    // 0-of-n event has an IPC round trip in front of it.
    this.bulk = { operation, done: 0, running: 0, total: 0 };

    try {
      const outcome = await invoke<BulkOutcome>(command, args);
      this.reportBulk(outcome);
    } catch (err) {
      notices.raise(null, operation, String(err));
    } finally {
      this.bulk = null;
      this.bulkStopping = false;
    }
  }

  /**
   * Local branch names for each repo, for the multi-repo dialog's duplicate
   * check (§8.3). Read once when the dialog opens — the check itself then runs
   * on every keystroke against this, never against git.
   */
  async repoBranches(repoIds: string[]): Promise<RepoBranches[]> {
    if (!inTauri || repoIds.length === 0) return [];
    try {
      return await invoke<RepoBranches[]>('repo_branches', { repoIds });
    } catch (err) {
      // Every repo carries the failure rather than the call returning nothing:
      // a dialog that could not read any branch names must not conclude that
      // no name collides, which is the one wrong answer that costs the user a
      // failed run.
      return repoIds.map((repoId) => ({ repoId, local: null, remote: null, error: String(err) }));
    }
  }

  /** §5.1's *Stop*: stops the run starting anything further. The repos already
   *  in flight finish — a `git pull` cannot be abandoned mid-merge without
   *  leaving a tree to repair by hand — so this changes the label rather than
   *  the count. */
  stopBulk(): void {
    if (this.bulk === null) return;
    this.bulkStopping = true;
    if (inTauri) void invoke('stop_bulk');
  }

  /**
   * The run's one banner (§13). Silence on a clean run is deliberate: the
   * badges are gone and the strip has fallen back to its resting line, which
   * *is* the report — a success toast here would be chrome congratulating
   * itself over the rows it is covering (§14.1).
   */
  private reportBulk(outcome: BulkOutcome): void {
    if (outcome.failed.length === 0) return;

    const names = outcome.failed.map((failure) => failure.name);
    const verb = BULK_VERBS[outcome.operation] ?? 'completed';
    // "5 of 7 pulled" counts what succeeded against what was *attempted*, not
    // against the total: after a Stop those are different numbers, and
    // measuring against the total would report the repos the user chose to
    // skip as though they had gone wrong.
    const attempted = outcome.total - outcome.skipped;
    const headline = `${outcome.succeeded} of ${attempted} ${verb}`;
    const stopped = outcome.skipped > 0 ? `, ${outcome.skipped} not started` : '';

    notices.raiseRunSummary(
      outcome.operation,
      `${headline}${stopped} — ${listNames(names)} failed`,
      // Every failure's raw stderr, kept whole and labelled by repo: §13 does
      // not truncate stderr at the boundary, and with several repos in one
      // notice the name is the only thing that says which text is whose.
      outcome.failed.map((failure) => `${failure.name}:\n${failure.message}`).join('\n\n'),
      // The way in to the failures, and the reason the filter box learned to
      // match a list (§5.1). Offered as a button rather than applied on the
      // user's behalf: a run that failed must not also silently rearrange the
      // list they were looking at. Writing the names into the box they already
      // know means the way back is the one they already know too — clear it.
      filterForNames(names),
    );
  }

  /** Set when a bulk banner's *Show the N* is pressed, and consumed by
   *  `RepoList` (§5.1). A one-shot signal rather than shared state: the list
   *  owns the box's value, and a store that wrote it directly would fight the
   *  user's next keystroke. */
  filterRequest = $state<string | null>(null);

  /** Puts a bulk run's failures in the filter box. */
  requestFilter(value: string): void {
    this.filterRequest = value;
  }

  /** Consumed by `RepoList` once applied, so re-selecting a repo or a later
   *  sweep cannot re-apply a filter the user has since cleared. */
  clearFilterRequest(): void {
    this.filterRequest = null;
  }

  /** `git push`, or "Publish branch" (`push -u origin <branch>`) when the
   *  selected repo's current status has no upstream (§8.7) — the caller
   *  decides which button to show; both land here as one command each. */
  async push(): Promise<boolean> {
    return this.write('push_repo', {}, 'Push');
  }

  async publish(): Promise<boolean> {
    return this.write('publish_branch', {}, 'Publish branch');
  }

  /** §13's merge-conflict banner "Abort merge" — the selected repo only,
   *  same as commit/push; the row-level conflict badge is driven purely by
   *  status and needs no store method of its own. */
  async mergeAbort(): Promise<boolean> {
    return this.write('merge_abort', {}, 'Abort merge');
  }

  /** Two operations behind one button, so not a plain `write()`: when it
   *  fails, *Retry* has to know which half is left. Once the commit exists,
   *  committing again would take whatever has been staged since and put it
   *  under this message — so from there on Retry only pushes (§13).
   *
   *  Returns whether the **commit** landed, not whether everything did: that is
   *  what the compose box clears on, and a message already in the history is
   *  one the box must not offer again.
   *
   *  `id` is a parameter only for *Retry*, as in `write()`. */
  async commitAndPush(message: string, id: string | undefined = this.selectedId): Promise<boolean> {
    if (!id) return false;

    this.#lastWriteError = null;
    try {
      await invoke('commit_and_push', { repoId: id, message });
      return true;
    } catch (err) {
      const failure = err as CommitPushError;
      this.#lastWriteError = failure.message;
      notices.raise(id, 'Commit + Push', failure.message, () => {
        if (failure.committed) void this.pushOrPublish(id);
        else void this.commitAndPush(message, id);
      });
      return failure.committed;
    }
  }

  /** The push half of a *Commit + Push*, run on its own. Which of the two is
   *  read from the status when *Retry* is pressed, not when the push failed: a
   *  publish that timed out may still have set the upstream. */
  private async pushOrPublish(id: string): Promise<void> {
    const status = this.statuses[id];
    if (status !== undefined && needsPublish(status)) {
      await this.write('publish_branch', {}, 'Publish branch', id);
    } else {
      await this.write('push_repo', {}, 'Push', id);
    }
  }

  /** Branch switching from the graph (§8.3, §8.4) — `kind` mirrors the ref
   *  badge that was double-clicked or picked from its context menu. */
  async switchBranch(name: string, kind: 'local' | 'remote'): Promise<boolean> {
    return this.write('switch_branch', { name, kind }, 'Switch branch');
  }

  /** Branch creation from the graph (§8.3) — `startPoint` is the ref badge or
   *  commit hash that was right-clicked, so the new branch starts there rather
   *  than at HEAD. */
  async createBranch(name: string, startPoint: string, checkout: boolean): Promise<boolean> {
    return this.write('create_branch', { name, startPoint, checkout }, 'Create branch');
  }

  /** Merging a branch into the checked-out one (§8.3) — `name` is the ref
   *  badge that was right-clicked; the destination is always HEAD, so there is
   *  nothing else to pass. A conflict comes back as a failed write whose
   *  status refresh raises §13's conflict banner, which is where the way out
   *  of it lives. */
  async mergeBranch(name: string): Promise<boolean> {
    return this.write('merge_branch', { name }, 'Merge');
  }

  /** Deleting a local branch from the graph (§8.3) — `name` is the local ref
   *  badge that was right-clicked. `force` is `git branch -D`, and only the
   *  delete dialog's second step ever passes it: the first attempt is always
   *  the safe `-d`, so the unsafe one is reachable only through git's own
   *  "not fully merged" refusal on screen. */
  async deleteBranch(name: string, force: boolean): Promise<boolean> {
    return this.write('delete_branch', { name, force }, 'Delete branch');
  }

  /** The dirty-tree checkout failure's other half (§8.3) — not routed through
   *  `write()`, since it never mutates repo state and has nothing to refresh.
   *  Defaults to the selected repo; the row context menu (§5.1) passes an
   *  explicit id for a row that may not be selected.
   *
   *  `file` opens one file alongside the repo (§5.4). The repo is opened
   *  either way: a file on its own gives a VS Code window with no source
   *  control and no search around it, which is most of what made offering
   *  VS Code worth doing. */
  async openInVSCode(id?: string, file?: { path: string; line?: number }): Promise<void> {
    const target = id ?? this.selectedId;
    if (!target) return;
    try {
      await invoke('open_in_vscode', {
        repoId: target,
        file: file?.path ?? null,
        line: file?.line ?? null,
      });
    } catch (err) {
      // Not a git write, but it is the recovery §13 offers when git has
      // failed — so a launcher that itself fails must say so somewhere, or
      // *Open in VS Code* silently does nothing and the user is stranded,
      // which is the exact outcome §13's rule exists to forbid.
      notices.raise(target, 'Open in VS Code', String(err));
    }
  }

  /** Right-click → Open in Terminal (§5.1). Fire-and-forget, like
   *  `openInVSCode` — nothing in Corgit's own state changes because of it — and
   *  like it, a failure is raised: on Linux "no terminal found" is an ordinary
   *  answer, and a console warning is a click that did nothing (§13). */
  async openInTerminal(id: string): Promise<void> {
    try {
      await invoke('open_in_terminal', { repoId: id });
    } catch (err) {
      notices.raise(id, 'Open in Terminal', String(err));
    }
  }

  /** A file row's right-click ▸ Reveal in File Manager (§5.2). Always the
   *  selected repo — the file lists only ever show that one — and
   *  fire-and-forget like `openInTerminal`, whose failure it shares too: a
   *  desktop with nothing to open a folder is an ordinary answer on Linux, and
   *  the banner is the only place it can be given (§10, §13). */
  async revealInFileManager(path: string): Promise<void> {
    const id = this.selectedId;
    if (!id) return;
    try {
      await invoke('reveal_in_file_manager', { repoId: id, path });
    } catch (err) {
      notices.raise(id, 'Reveal in File Manager', String(err));
    }
  }

  /** Right-click → Fetch on a row that may not be the selected repo (§5.1).
   *  Goes through the same write queue as every other write; failures badge
   *  the row as well as raising the banner, since the row that failed is not
   *  necessarily the one currently shown. */
  async fetchRepo(id: string): Promise<void> {
    await this.rowWrite(id, 'fetch_repo', 'Fetch', () => this.fetchRepo(id));
  }

  /** Row-level Pull (§5.1) — the dashboard's whole thesis is acting without
   *  navigating, so a behind row gets its own hover-revealed Pull rather than
   *  forcing a select-then-cross-the-window trip. Same `rowErrors` reasoning
   *  as `fetchRepo`. */
  async pullRow(id: string): Promise<void> {
    await this.rowWrite(id, 'pull_repo', 'Pull', () => this.pullRow(id));
  }

  /** The row error's "Retry" (§13's `index.lock` case) — re-runs whichever of
   *  `fetchRepo`/`pullRow` most recently failed for this repo. */
  async retryRow(id: string): Promise<void> {
    await this.#rowRetry[id]?.();
  }

  /** Right-click ▸ Dismiss on a row carrying an error badge (§13).
   *
   *  This is the *only* badge that may be dismissed, and the reason is in
   *  where it lives rather than in what it says: `rowErrors` is owned outright
   *  by the frontend and nothing regenerates it until the operation is tried
   *  again. `errors` and `authNeeded` are replaced wholesale from sweep events
   *  (see `applySweep`), so dismissing either would be a lie the next tick
   *  contradicts — §13's rule that an event may be dismissed and a state may
   *  not, read off the code rather than imposed on it. */
  dismissRowError(id: string): void {
    const { [id]: _removed, ...rest } = this.rowErrors;
    this.rowErrors = rest;
    delete this.#rowOperation[id];
  }

  /** What the row's error badge is about. `undefined` when the badge is being
   *  drawn for a failed *status read* instead, which belongs to no operation
   *  the user asked for. */
  rowOperation(id: string): string | undefined {
    return this.#rowOperation[id];
  }

  private async rowWrite(
    id: string,
    command: string,
    operation: string,
    retry: () => Promise<void>,
  ): Promise<void> {
    delete this.rowErrors[id];
    this.#rowRetry[id] = retry;
    try {
      await invoke(command, { repoId: id });
      delete this.#rowRetry[id];
    } catch (err) {
      // Both, and they are not redundant (§13): the badge is this row's
      // durable record that something failed here, the banner is the one
      // announcement — and the banner may be suppressed or replaced by a newer
      // failure, at which point the badge is all that is left pointing at it.
      this.rowErrors = { ...this.rowErrors, [id]: String(err) };
      this.#rowOperation[id] = operation;
      notices.raise(id, operation, String(err), () => void retry());
    }
  }

  /** Every mutating command shares this shape: resolve the selected repo,
   *  invoke, raise a banner on failure (§13). Both the row *and* the file
   *  list update themselves from the `status:repo` event (§7), which the
   *  backend emits before the command returns — including after a failure,
   *  since a failed stage can still have moved the index.
   *
   *  That event is why there is no `loadFiles()` here any more. There used to
   *  be, and it made every stage, unstage, discard and commit read the same
   *  repo's status twice: once in `write_and_refresh`, once again for the
   *  paths. Returns whether it succeeded, so e.g. the commit box only clears
   *  on success.
   *
   *  `id` is a parameter only for *Retry*. The banner outlives a change of
   *  selection, so a retry that looked the selected repo up again would run
   *  this operation in whichever repo is on screen by then — and Discard and
   *  Delete were confirmed for the first one only. */
  private async write(
    command: string,
    args: Record<string, unknown>,
    operation: string,
    id: string | undefined = this.selectedId,
  ): Promise<boolean> {
    if (!id) return false;

    this.#lastWriteError = null;
    try {
      await invoke(command, { repoId: id, ...args });
      return true;
    } catch (err) {
      this.#lastWriteError = String(err);
      // §13: one surface, chosen by tier rather than by which pane called
      // this. The compose pane used to render its own copy inline, which is
      // how the same push rejection came to look like two different failures
      // depending on whether it was started from the row or the button.
      notices.raise(id, operation, String(err), () => void this.write(command, args, operation, id));
      return false;
    }
  }

  /**
   * Startup (§9.1): reopen the last root if it still exists, otherwise leave
   * `root` null so the welcome screen shows. Never an empty repo list.
   */
  async start(): Promise<void> {
    if (!inTauri) {
      this.ready = true;
      return;
    }

    try {
      // Deliberately not awaited. `git_info` waits on a process spawn, which
      // is the one startup cost with no bound worth trusting, and none of the
      // work below depends on the answer — the field starts optimistic
      // (`available: true`) precisely so the welcome screen can be drawn
      // before it lands. Waiting for it here held `ready` false, and `ready`
      // false is a blank window.
      void invoke<GitInfo>('git_info').then((info) => {
        this.git = info;
      });

      await listen<SweepEvent>('status:sweep', (event) => this.applySweep(event.payload));
      await listen<RepoStatusEvent>('status:repo', (event) => this.applyRepoStatus(event.payload));
      await listen<FetchSweepEvent>('fetch:sweep', (event) => this.applyFetchSweep(event.payload));
      await listen<BulkProgressEvent>('bulk:progress', (event) => {
        // Guarded on `bulk` still being set: the run's own `finally` clears it
        // the moment `invoke` resolves, and a last progress event arriving
        // behind that would otherwise put the strip back into a run that has
        // already reported.
        if (this.bulk === null) return;
        this.bulk = event.payload;
      });
      await listen<WriteBeginEvent>('write:begin', (event) => {
        const { repoId, operation } = event.payload;
        this.busyWrites = { ...this.busyWrites, [repoId]: operation };
      });
      await listen<WriteEndEvent>('write:end', (event) => {
        const { [event.payload.repoId]: _done, ...rest } = this.busyWrites;
        this.busyWrites = rest;
      });

      // A reload lands here with the backend's root still open; reuse it
      // rather than sweeping again.
      const current = await invoke<RootView | null>('current_root');
      if (current) {
        this.applyRoot(current);
      } else {
        const initial = await invoke<string | null>('initial_root');
        if (initial) await this.open(initial);
      }
    } catch (err) {
      console.warn('corgit: could not restore the last folder', err);
    } finally {
      this.ready = true;
    }
  }

  /** File → Open Folder…, which replaces the root in this window (§9.1). */
  async openFolder(): Promise<void> {
    if (!inTauri) {
      this.openError = 'Opening a folder needs the desktop app — run `npm run tauri:dev`.';
      return;
    }

    const picked = await invoke<string | null>('pick_root');
    if (picked) await this.open(picked);
  }

  async open(path: string): Promise<void> {
    this.openError = null;
    try {
      const view = await invoke<RootView>('open_root', { path });
      this.applyRoot(view);
      // open_root appended to the backend's recent-roots list; the welcome
      // screen renders that list, so our snapshot of it is now stale.
      void settings.reload();
      // Discovery returns before git runs, so the list paints now and the
      // sweep fills it in (§1).
      this.sweeping = view.repos.length > 0;
    } catch (err) {
      this.openError = String(err);
      this.root = null;
      this.repos = [];
      this.statuses = {};
      this.errors = {};
    }
  }

  async refresh(): Promise<void> {
    if (!inTauri || !this.root) return;
    this.sweeping = true;
    try {
      // Discovery runs again: a repo may have been cloned or deleted since
      // the folder was opened.
      this.applyRoot(await invoke<RootView>('refresh_root'));
    } catch (err) {
      this.sweeping = false;
      console.warn('corgit: refresh failed', err);
    }
  }

  /* The four `apply*` methods below are the only places an event from Rust
   * becomes state on this side, and they are public rather than private for
   * one reason: they are the seam worth testing. Each is synchronous, takes a
   * plain object, and touches nothing but `$state` — no DOM, no IPC, no mock —
   * while the invariants they carry (statuses XOR errors, `isNewRoot`, the
   * stale-root drop) fail silently when they fail at all. `repos.svelte.test.ts`
   * pins them. Nothing outside this file and that test may call them: events
   * arrive through the listeners `start()` registers. */

  applyRoot(view: RootView): void {
    // A selection is meaningless once the repo it names may be gone.
    const isNewRoot = view.path !== this.root;
    if (isNewRoot) {
      this.selected = new Set();
      this.files = null;
      this.filesError = null;
    }
    this.root = view.path;
    this.repos = view.repos;
    this.statuses = view.statuses;
    this.errors = view.errors;
    this.lastFetchAt = view.lastFetchAt;
    this.authNeeded = new Set(view.authNeeded);
    this.pins = new Set(view.pins);

    // Restores where a relaunch left off (§9.5) — only on a genuinely new
    // root; a reload of the one already open must not fight the frontend's
    // own in-memory selection.
    if (isNewRoot && view.lastSelected) this.select(view.lastSelected);
  }

  applySweep(event: SweepEvent): void {
    // Results for a folder this window no longer shows.
    if (event.root !== this.root) return;

    this.statuses = event.statuses;
    this.errors = event.errors;
    this.lastSweepMs = event.elapsedMs;
    this.sweeping = false;
  }

  applyFetchSweep(event: FetchSweepEvent): void {
    if (event.root !== this.root) return;

    this.lastFetchAt = event.lastFetchAt;
    this.authNeeded = new Set(event.authNeeded);
  }

  applyRepoStatus(event: RepoStatusEvent): void {
    if (event.root !== this.root) return;

    // Carried on the event rather than fetched: `repo_files` would re-run the
    // very `git status` this event was built from, and on the bench machine
    // that second spawn costs 60–340 ms of which almost all is process
    // creation. Guarded on the selection anyway — the backend decides using
    // the selection it knows about, and this one is the truth the pane is
    // painted from, so a selection that moved while the event was in flight
    // drops it here rather than showing another repo's files.
    if (event.files && event.repoId === this.selectedId) {
      this.files = event.files;
      this.filesError = null;
      this.loadingFiles = false;
    }

    if (event.status) {
      this.statuses = { ...this.statuses, [event.repoId]: event.status };
      if (event.repoId in this.errors) {
        const { [event.repoId]: _removed, ...rest } = this.errors;
        this.errors = rest;
      }
    } else if (event.error) {
      this.errors = { ...this.errors, [event.repoId]: event.error };
      if (event.repoId in this.statuses) {
        const { [event.repoId]: _removed, ...rest } = this.statuses;
        this.statuses = rest;
      }
    }
  }
}

export const repos = new RepoStore();
