//! The status sweep (SPEC.md §6) — the reconciliation pass behind the repo
//! list, and the per-repo status publish every other part of the app refreshes
//! through.
//!
//! Split out of `lib.rs` because the sweep owns a mechanism, not just a
//! function: a re-entrancy gate, a generation counter, a patience budget, and
//! a straggler hand-off that keeps the gate held after the event has already
//! gone out. Those four only make sense read together, and interleaved with
//! the command handlers they were four unrelated-looking pieces of `AppState`.
//!
//! The ordering rule that everything here serves: **a sweep never starts while
//! one is in flight** (§6). `SweepGate` is what enforces it, and the reason it
//! is not simply released when `sweep` returns is `finish_stragglers` —
//! publishing early moved the *event*, not the end of the sweep.
//!
//! What is deliberately *not* here: the tickers and the focus gating that
//! decide *when* to sweep. They start the fetch sweep too, so they belong to
//! neither mechanism (§6: "these are different mechanisms and must not be
//! conflated") and stay in `lib.rs` as wiring.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::discovery::Repo;
use crate::status::{self, FileChanges, RepoStatus};
use crate::writequeue::WriteQueues;
use crate::{persist_cache, AppState};

/// A full sweep landed; every row in the list is refreshed from it.
pub(crate) const SWEEP_EVENT: &str = "status:sweep";
/// One repo's status arrived on its own — a watcher fired, a write landed, or
/// a straggler finished after the batch had already gone out.
pub(crate) const REPO_STATUS_EVENT: &str = "status:repo";

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SweepEvent {
    /// Echoed back so a window can ignore results for a root it no longer shows.
    root: PathBuf,
    statuses: HashMap<String, RepoStatus>,
    errors: HashMap<String, String>,
    /// Measured against the 300 ms budget in §1. It is the number the whole
    /// project is justified by, so it is reported, not guessed at.
    elapsed_ms: u64,
}

/// Emitted after a stage, unstage or commit lands, so the row and middle pane
/// update immediately rather than waiting up to 60 s for the next sweep tick.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RepoStatusEvent {
    root: PathBuf,
    repo_id: String,
    status: Option<RepoStatus>,
    error: Option<String>,
    /// The pane's rows, carried only when this repo is the selected one —
    /// `None` for every other repo, which is what keeps the §1 memory budget
    /// to counts alone for the other 76.
    ///
    /// This is what lets the frontend stop calling `repo_files` after every
    /// write: that call re-ran the same `git status` this event was already
    /// built from (§8.2). It also closes a staleness gap that had nothing to
    /// do with speed — a stage done in the user's terminal reaches here
    /// through `watch.rs`, and used to refresh the row's badge while leaving
    /// the pane underneath it showing the pre-stage list until the repo was
    /// reselected.
    files: Option<FileChanges>,
}

/// Which repos a sweep covers, and what it is for (§6). The watchers made the
/// question worth asking: where they cover the working tree, most ticks only
/// owe something to the repos nothing is watching.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// Every repo — the reconciliation pass. Repairs whatever the watchers
    /// could have missed: a dropped-event overflow, a change made while the
    /// window was blurred and the watchers were down.
    All,
    /// Only repos with no working watcher, which is usually none of them and
    /// therefore usually free.
    Unwatched,
    /// Every repo, on the short interval a platform without working-tree
    /// watches needs (`watch::WATCH_WORKING_TREE`). Here the sweep *is* the
    /// refresh mechanism, so it runs every few seconds — and publishes only
    /// what moved, because publishing is not free on the other side: a
    /// `status:repo` reloads the graph from its first page, and doing that
    /// every tick would throw a user out of the history they had scrolled to.
    Poll,
}

/// Whether a sweep reports what it found or only what is different.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Publish {
    Always,
    IfChanged,
}

/// Sweep the currently open root, if any — a no-op with no root open. Shared
/// by the focus-gained handler and the periodic ticker, both of which sweep
/// whatever is open rather than a fixed repo list captured at start time.
pub(crate) fn trigger_sweep<R: Runtime>(app: &AppHandle<R>, scope: Scope) {
    let state = app.state::<AppState>();
    let current = state.root.lock().expect("root mutex poisoned");
    let Some(root) = current.as_ref() else { return };
    let generation = root.generation;
    let repos: Vec<Repo> = match scope {
        Scope::All | Scope::Poll => root.repos.clone(),
        Scope::Unwatched => root
            .repos
            .iter()
            .filter(|repo| root.unwatched.contains(&repo.id))
            .cloned()
            .collect(),
    };
    drop(current);

    // Not merely wasteful — `sweep` publishes an event and rewrites the cache
    // on every run, so an empty sweep would repaint the list every 60 s to say
    // nothing. The common case with everything watched is exactly this.
    if repos.is_empty() {
        return;
    }

    // A poll turned away is skipped like any partial tick: the next is seconds
    // off and asks the same question.
    let publish = if scope == Scope::Poll { Publish::IfChanged } else { Publish::Always };
    spawn_sweep(app, generation, repos, scope == Scope::All, publish);
}

/// A full sweep of a root someone has just opened or rescanned — always
/// queued if one is already running, because the rows it fills in have no
/// other way to arrive (§6).
pub(crate) fn start_sweep<R: Runtime>(app: &AppHandle<R>, generation: u64, repos: Vec<Repo>) {
    spawn_sweep(app, generation, repos, true, Publish::Always);
}

fn spawn_sweep<R: Runtime>(app: &AppHandle<R>, generation: u64, repos: Vec<Repo>, queue: bool, publish: Publish) {
    if !app.state::<AppState>().sweep_gate.begin(queue) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move { sweep(app, generation, repos, publish).await });
}

/// The re-entrancy guard (§6), and the one request it remembers.
///
/// Two flags behind one mutex rather than two atomics, because the hand-off is
/// the whole point and two atomics cannot make it atomic. With a `running`
/// bool and a separate `pending` one, a request can find `running` set, the
/// sweep can clear it and check `pending` in between, and *then* the request
/// sets `pending` — leaving a request nobody will serve, which is the bug this
/// exists to fix arriving by a narrower door. Under one lock, `finish` either
/// sees the request and keeps the guard for the rerun, or lets go before the
/// request looks and the request runs itself.
///
/// At most one queued sweep, however many were turned away: the rerun reads
/// the root as it is when it starts, so it answers every request made before
/// it, and a second rerun would only ask git the same question again.
#[derive(Default)]
pub(crate) struct SweepGate {
    state: std::sync::Mutex<GateState>,
}

#[derive(Default)]
struct GateState {
    running: bool,
    pending: bool,
}

impl SweepGate {
    /// `true` when the caller now holds the guard and must run the sweep.
    ///
    /// `queue` is whether a refusal should be remembered. A partial tick
    /// passes `false` — skipped, not queued, since the next tick asks again in
    /// a minute. A full sweep passes `true`: it is the answer to an open, a
    /// refresh or a focus, and dropping it leaves those rows on the cache
    /// until the next reconcile, five minutes away.
    pub(crate) fn begin(&self, queue: bool) -> bool {
        let mut gate = self.state.lock().expect("sweep gate mutex poisoned");
        if gate.running {
            gate.pending |= queue;
            return false;
        }
        gate.running = true;
        true
    }

    /// `true` when a sweep was queued while this one ran: the caller keeps the
    /// guard and must run it. `false` means the guard is released.
    fn finish(&self) -> bool {
        let mut gate = self.state.lock().expect("sweep gate mutex poisoned");
        if gate.pending {
            gate.pending = false;
            return true;
        }
        gate.running = false;
        false
    }
}

/// Ends a sweep: lets the guard go, or runs the sweep that was queued behind
/// this one over whatever root is open *now*.
///
/// Every place a sweep ends comes through here — a batch with nothing still
/// reading, the last straggler, results for a root that was replaced or
/// closed — so a queued request cannot be dropped by whichever of those
/// happened to be the last thing the sweep did. That last one was the bug:
/// `finish_stragglers` used to clear a bare flag on finding its root
/// replaced, and the new root's own sweep, turned away moments earlier, was
/// simply gone.
///
/// Reading the root here rather than remembering what was asked for is what
/// makes one queued sweep enough. A replaced root, a rescan that found a new
/// clone, a focus gain: each is answered by sweeping the root as it now is.
fn release<R: Runtime>(app: &AppHandle<R>) {
    let state = app.state::<AppState>();
    while state.sweep_gate.finish() {
        let next = {
            let current = state.root.lock().expect("root mutex poisoned");
            current.as_ref().map(|root| (root.generation, root.repos.clone()))
        };
        if let Some((generation, repos)) = next {
            let app = app.clone();
            // `Always`: only full sweeps queue, and somebody is waiting on each.
            tauri::async_runtime::spawn(async move { sweep(app, generation, repos, Publish::Always).await });
            return;
        }
        // The root closed while the request waited: nothing to sweep, so go
        // round again — which releases the guard, or serves a request that
        // arrived in the meantime.
    }
}

/// Runs one sweep. The caller already holds `SweepGate`, and every path out of
/// here ends with `release`, directly or through `finish_stragglers`.
async fn sweep<R: Runtime>(app: AppHandle<R>, generation: u64, repos: Vec<Repo>, publish: Publish) {
    let (write_queues, reconcile) = {
        let state = app.state::<AppState>();

        // Which repo this sweep owes a *full* republish to when it lands, if
        // it is covering that repo at all. Taken here because `collect` below
        // consumes the list, and because the answer is only interesting for
        // the one repo whose paths anybody is looking at.
        let reconcile = {
            let current = state.root.lock().expect("root mutex poisoned");
            current.as_ref().and_then(|root| {
                let id = root.selected.as_ref()?;
                let repo = repos.iter().find(|repo| &repo.id == id)?;
                Some((repo.id.clone(), repo.path.clone()))
            })
        };

        (state.write_queues.clone(), reconcile)
    };

    let started = Instant::now();
    let (statuses, errors, stragglers) = collect(write_queues, repos, SWEEP_PATIENCE).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    // Only the slow ones. A sweep runs every 60 s and normally lands inside
    // §1's 300 ms budget, so logging each would bury the launch it is here to
    // explain; a sweep past this threshold is one that held the 8-process cap
    // (§7.3) long enough for clicking a repo to feel stuck.
    const SLOW_SWEEP_MS: u64 = 2_000;
    if elapsed_ms >= SLOW_SWEEP_MS || !stragglers.is_empty() {
        log::info!(
            "slow sweep: {} ok, {} failed in {} ms, {} still reading",
            statuses.len(),
            errors.len(),
            elapsed_ms,
            stragglers.len(),
        );
    }

    let state = app.state::<AppState>();
    // Not the whole cost while repos are still reading: `finish_stragglers`
    // puts the real figure in once the last of them is done.
    state.last_sweep_ms.store(elapsed_ms, Ordering::Relaxed);

    let (moved, outcome) = {
        let mut current = state.root.lock().expect("root mutex poisoned");
        // Asked before `decide` merges the answer away.
        let moved = current.as_ref().is_some_and(|root| root.differs_from(&statuses, &errors));
        (moved, decide(current.as_mut(), generation, &statuses, &errors, elapsed_ms))
    };

    match outcome {
        Outcome::Publish(event, last_fetch_at) => {
            // Saved after every sweep rather than on a separate debounce
            // timer: sweeps are already throttled to the configured interval
            // (§6), so this already satisfies "not on every status change"
            // (§9.5 rule 4) without a second timer to keep in sync with the
            // first. Errors are deliberately not cached — a repo that failed
            // this round keeps whatever the *previous* successful sweep or
            // cache load left behind, until it succeeds again.
            //
            // A poll that found nothing new does neither: the file and the
            // rows already say exactly this.
            if moved || publish == Publish::Always {
                persist_cache(&app, &event.root, event.statuses.clone(), last_fetch_at).await;

                if let Err(err) = app.emit(SWEEP_EVENT, event) {
                    log::warn!("could not publish sweep results ({err})");
                }
            }

            // Released only now: the guard has to cover the cache write and
            // event emit too, not just the git spawns in `collect`, or a
            // sweep triggered in that window races `cache::save` against
            // this one for the same root file (§6 — "a sweep never starts
            // while one is in flight").
            //
            // And not here at all when repos are still reading: publishing
            // early moved the *event*, not the end of the sweep. §6's "a sweep
            // never starts while one is in flight" is what keeps a straggler
            // from being overtaken by the next tick's read of the same repo
            // and publishing the older answer second, so `finish_stragglers`
            // owns the guard from here.
            if stragglers.is_empty() {
                release(&app);
            } else {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    finish_stragglers(app, generation, stragglers, publish, started).await;
                });
            }

            // A sweep publishes counts, and counts are all the *rows* need.
            // The middle pane's file list and the open diff are fed by
            // `status:repo` instead (§5.2, §5.4), so reconciling the rows
            // without reconciling the selected repo in full leaves those two
            // describing the working tree as it was when a watcher last
            // fired. The case that makes it visible is the one where the
            // sweep itself has nothing to show: editing a file that was
            // already modified moves no count, so the row is right, the list
            // is right, and the diff under them is stale.
            //
            // This is what covers the window with no watchers at all — §6
            // drops them on blur, so *every* change made in an editor while
            // Corgit is in the background arrives through the focus-gain
            // sweep and nothing else. It also covers repos that could never
            // be watched (a linked worktree, a network share), which have no
            // other path to a fresh diff than this one.
            //
            // One extra `git status` for one repo, on sweeps that covered it.
            if let Some((repo_id, path)) = reconcile {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    publish_repo(&app, &repo_id, &path, publish).await;
                });
            }
        }
        // A root nobody is looking at, so a straggler still reading one of its
        // repos has no one to publish to. Aborted rather than left to finish:
        // `kill_on_drop` (§7.3) turns that into killing the git process, which
        // is the whole point — the results are worthless and the semaphore
        // permits are not.
        //
        // No restart of its own. A replaced root asked for its sweep through
        // `open_root`, the gate queued that request when it turned it away,
        // and `release` runs it now against the root that is open.
        Outcome::Discard => {
            for task in stragglers {
                task.abort();
            }
            release(&app);
        }
    }
}

/// Whether a finished sweep's results still belong to the open root.
///
/// Named and pure for the same reason `RootState::merge_sweep_results` is —
/// and it is the half of the generation counter that has no other way of being
/// checked. `Discard` only ever happens when a root was swapped or closed
/// *while a sweep was in flight*, which is a race no test can arrange through
/// `sweep` itself, and getting it wrong is silent: results merged into the
/// wrong root paint one folder's rows with another's answers.
///
/// Takes the root rather than the `AppState` so the caller keeps the lock
/// exactly as long as it did before: decide under the lock, act after it.
fn decide(
    current: Option<&mut crate::RootState>,
    generation: u64,
    statuses: &HashMap<String, RepoStatus>,
    errors: &HashMap<String, String>,
    elapsed_ms: u64,
) -> Outcome {
    match current {
        Some(root) if root.generation == generation => {
            root.merge_sweep_results(statuses, errors);
            Outcome::Publish(
                SweepEvent {
                    root: root.path.clone(),
                    statuses: root.statuses.clone(),
                    errors: root.errors.clone(),
                    elapsed_ms,
                },
                root.last_fetch_at.clone(),
            )
        }
        // The root was replaced or closed while we were out, so these results
        // describe a folder nobody is looking at any more.
        _ => Outcome::Discard,
    }
}

/// What a finished sweep does next. Split out so the decision is made while
/// the root lock is held and acted on after it is released.
enum Outcome {
    Publish(SweepEvent, HashMap<String, i64>),
    Discard,
}

/// Every repo is dispatched at once; the semaphore in `git.rs` is what
/// actually holds concurrency to 8 (§7.3). One batched result rather than 77
/// events keeps the IPC cost off the sweep's measured time. A repo whose
/// write lock is currently held is skipped rather than queried — a
/// non-blocking `try_read`, not a wait, so one busy repo never holds up the
/// other 76 (§6, §7 rule 2) — and is simply absent from both maps; `sweep`
/// merges results in rather than replacing wholesale, so a skipped repo keeps
/// its last known status until the next tick.
pub(crate) async fn collect(
    write_queues: Arc<WriteQueues>,
    repos: Vec<Repo>,
    patience: Duration,
) -> (HashMap<String, RepoStatus>, HashMap<String, String>, Vec<StatusTask>) {
    let tasks: Vec<_> = repos
        .into_iter()
        .map(|repo| {
            let write_queues = write_queues.clone();
            tauri::async_runtime::spawn(async move {
                let result = match write_queues.try_read(&repo.id) {
                    Some(_read_guard) => Some(status::query(&repo.path).await),
                    None => None,
                };
                (repo.id, result)
            })
        })
        .collect();

    let mut statuses = HashMap::new();
    let mut errors = HashMap::new();
    let mut stragglers = Vec::new();

    // One deadline for the batch, not one per repo: what the user is waiting
    // for is the *list*, and the list arrives when the last repo in it does.
    let deadline = tokio::time::Instant::now() + patience;

    for mut task in tasks {
        // `&mut task`, so a repo that runs past the deadline keeps running and
        // keeps its read guard. Taking the handle by value would drop it, and
        // a dropped `JoinHandle` detaches the task — the read would still cost
        // its process and its semaphore permit, and then throw the answer
        // away. `timeout_at` polls the task before it looks at the clock, so a
        // task that finished while we waited on an earlier one is still
        // collected here rather than needlessly deferred.
        match tokio::time::timeout_at(deadline, &mut task).await {
            // A panicked task is a bug in the parser, not a reason to lose the
            // other 76 repos' results.
            Ok(Err(_)) => continue,
            Ok(Ok((id, result))) => match result {
                Some(Ok(status)) => {
                    statuses.insert(id, status);
                }
                Some(Err(err)) => {
                    errors.insert(id, err);
                }
                None => {}
            },
            Err(_) => stragglers.push(task),
        }
    }

    (statuses, errors, stragglers)
}

/// One repo's in-flight status read. `None` in the payload means the repo was
/// skipped because a write held it, which is not an outcome a straggler can
/// have — a skipped repo never reaches the deadline — but the type is the same
/// one `collect` dispatches, so both arms exist.
type StatusTask = tauri::async_runtime::JoinHandle<(String, Option<Result<RepoStatus, String>>)>;

/// How long the batch waits for its slowest repo before publishing without it
/// (§1, §6).
///
/// A full pass over 69 repos costs about 1.2 s at best, so this is not a
/// budget the healthy case is meant to feel — it is the point past which one
/// repo is no longer merely slow. The case it exists for is real and
/// repeatable: on a cold file cache a large repo can take the whole 30 s
/// `READ_TIMEOUT` and then be killed, and holding all 69 rows and the sweeping
/// indicator for that is what made a launch look like a hang. The stragglers
/// publish themselves as they land, through the same per-repo event a watcher
/// uses (§5.2), so nothing is lost — it arrives separately.
pub(crate) const SWEEP_PATIENCE: Duration = Duration::from_secs(3);

/// How many status ticks pass between full reconciliation sweeps (§6).
///
/// Every tick sweeps the repos nothing is watching, which is normally none of
/// them and therefore free; every fifth also sweeps the rest, to repair what a
/// watcher can miss — a dropped-event overflow, a change that landed while the
/// window was blurred. At the default 60 s interval that is a full pass every
/// five minutes.
///
/// The full pass is the expensive one — one process per repo, 1.2 s at best
/// for 69 of them — which is precisely why it is no longer what keeps the rows
/// current. Lowering this number gives back the cost the watchers removed.
pub(crate) const RECONCILE_EVERY: u32 = 5;

/// The shortest gap between two polls (§6), and the usual one.
///
/// The user-facing question is how long an edit made elsewhere goes unnoticed
/// while Corgit has focus, and on Linux the answer is cheap: a `git status`
/// there costs 2–7 ms all in, against the 60–340 ms that made this unthinkable
/// on Windows.
const POLL_FLOOR: Duration = Duration::from_secs(5);

/// How long to wait before the next poll, given what the last sweep cost.
///
/// Ten times that cost, so polling never holds the 8-process cap (§7.3) for
/// more than about a tenth of the time. On an ordinary root the floor wins and
/// this is 5 s; it is a root of huge repos, or a cold disk, that would otherwise
/// be swept back to back with every click queueing behind it. `ceiling` is the
/// `statusSweepSecs` setting — the interval the other platforms tick at.
pub(crate) fn poll_interval(last_sweep: Duration, ceiling: Duration) -> Duration {
    (last_sweep * 10).clamp(POLL_FLOOR, ceiling.max(POLL_FLOOR))
}

/// What the frontend was last told about the selected repo (§5.2, §5.4), so a
/// poll can tell whether there is anything new to say.
///
/// Counts and paths are not enough: editing a file that was already modified
/// moves neither, and the open diff is stale all the same. So each listed file
/// carries its modification time and size too — what git's own index compares
/// before it will read a file. Reading contents instead would be certain, and
/// would cost a read of every changed file every few seconds.
///
/// A failure is something the frontend was told too, so it is remembered the
/// same way. A repo git refuses to read — "dubious ownership" is the everyday
/// case on Linux — fails identically on every poll, and is news only once.
#[derive(PartialEq, Eq)]
pub(crate) struct Shown {
    repo_id: String,
    answer: Result<ShownFiles, String>,
}

#[derive(PartialEq, Eq)]
struct ShownFiles {
    status: RepoStatus,
    files: FileChanges,
    stamps: Vec<Option<(SystemTime, u64)>>,
}

impl Shown {
    /// `stat` on at most the listed files — the lists stop at 100 a side — so
    /// this is microseconds, next to the `git status` it follows.
    pub(crate) fn new(repo_id: &str, repo: &Path, status: &RepoStatus, files: &FileChanges) -> Self {
        let stamp = |path: &str| {
            // Not followed: git tracks the link, not what it points at.
            let meta = std::fs::symlink_metadata(repo.join(path)).ok()?;
            Some((meta.modified().ok()?, meta.len()))
        };
        let stamps = [&files.staged, &files.unstaged, &files.conflicted]
            .into_iter()
            .flatten()
            .map(|entry| stamp(&entry.path))
            .collect();
        let answer = Ok(ShownFiles { status: status.clone(), files: files.clone(), stamps });
        Self { repo_id: repo_id.to_string(), answer }
    }

    pub(crate) fn failed(repo_id: &str, err: &str) -> Self {
        Self { repo_id: repo_id.to_string(), answer: Err(err.to_string()) }
    }
}

/// Publishes the repos that outran [`SWEEP_PATIENCE`], one at a time as they
/// land, and only then lets the next sweep start.
///
/// Per-repo events rather than a second batch: this *is* the "one repo's
/// status arrived on its own" case, which `status:repo` already exists for and
/// which the frontend already merges without disturbing the other 68 rows
/// (§5.2). Carrying the status the read already produced rather than calling
/// `emit_repo_status` matters for the same reason `query_with_files` exists —
/// re-reading would spend another process to learn what is in hand.
async fn finish_stragglers<R: Runtime>(
    app: AppHandle<R>,
    generation: u64,
    stragglers: Vec<StatusTask>,
    publish: Publish,
    started: Instant,
) {
    let state = app.state::<AppState>();
    let mut published = 0usize;

    let mut remaining = stragglers.into_iter();
    while let Some(task) = remaining.next() {
        let Ok((repo_id, Some(status))) = task.await else { continue };

        let (root_path, moved) = {
            let mut current = state.root.lock().expect("root mutex poisoned");
            // Same guard as the batch: a result whose root was replaced while
            // it was reading must not be written over the new one.
            match current.as_mut() {
                Some(root) if root.generation == generation => {
                    let moved = match &status {
                        Ok(fresh) => root.statuses.get(&repo_id) != Some(fresh),
                        Err(err) => root.errors.get(&repo_id) != Some(err),
                    };
                    match &status {
                        Ok(fresh) => {
                            root.statuses.insert(repo_id.clone(), fresh.clone());
                            root.errors.remove(&repo_id);
                        }
                        Err(err) => {
                            root.errors.insert(repo_id.clone(), err.clone());
                            root.statuses.remove(&repo_id);
                        }
                    }
                    (root.path.clone(), moved)
                }
                // The root was replaced under us. Every straggler still out
                // describes it, so they go the same way the `Discard` arm
                // sends them rather than being awaited for nothing — and the
                // `release` below runs the new root's queued sweep.
                _ => {
                    remaining.by_ref().for_each(|task| task.abort());
                    break;
                }
            }
        };

        if !moved && publish == Publish::IfChanged {
            continue;
        }

        published += 1;
        let event = RepoStatusEvent {
            root: root_path,
            repo_id,
            status: status.as_ref().ok().cloned(),
            error: status.as_ref().err().cloned(),
            // Counts only, exactly as the batch would have carried. A straggler
            // that happens to be the selected repo gets its file list from the
            // reconciling read the sweep already scheduled (§5.2, §5.4).
            files: None,
        };
        if let Err(err) = app.emit(REPO_STATUS_EVENT, event) {
            log::warn!("could not publish a late repo status ({err})");
        }
    }

    // What the sweep cost in full, which is what paces the next poll (§6). The
    // batch's own figure stops at `SWEEP_PATIENCE`, and pacing by that would
    // poll hardest exactly the root that is slowest to answer.
    state.last_sweep_ms.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);

    // Once, not per repo: the file is rewritten wholesale (§9.5), and these
    // arrived seconds apart at most.
    if published > 0 {
        let snapshot = {
            let current = state.root.lock().expect("root mutex poisoned");
            current
                .as_ref()
                .filter(|root| root.generation == generation)
                .map(|root| (root.path.clone(), root.statuses.clone(), root.last_fetch_at.clone()))
        };
        if let Some((root_path, statuses, last_fetch_at)) = snapshot {
            persist_cache(&app, &root_path, statuses, last_fetch_at).await;
        }
    }

    release(&app);
}

/// Re-reads one repo's status outside any write lock, updates it in the open
/// root (if that root and repo are still current), saves the cache, and
/// notifies every window watching this root — the single-repo counterpart to
/// what a full sweep does for all of them. `pub(crate)` so `watch.rs`'s
/// debounced FS-watcher callbacks (§6) can call it directly, the same way
/// `write_and_refresh` does after every mutating command.
pub(crate) async fn emit_repo_status<R: Runtime>(app: &AppHandle<R>, repo_id: &str, path: &Path) {
    publish_repo(app, repo_id, path, Publish::Always).await;
}

/// `emit_repo_status`, except that a poll says nothing about a selected repo
/// that looks exactly as it did when the frontend last heard about it.
async fn publish_repo<R: Runtime>(app: &AppHandle<R>, repo_id: &str, path: &Path, publish: Publish) {
    let state = app.state::<AppState>();

    // Whether the middle pane is looking at this repo decides how much of the
    // read to keep: paths for the selected repo, counts for everyone else.
    // Asked *before* the git call rather than after, because the answer picks
    // the command — deciding afterwards would mean a second `git status` for
    // the paths, which is precisely the spawn this exists to remove.
    //
    // Racing the user's selection here is harmless in the direction that
    // matters: a selection that moves on mid-read publishes file lists the
    // frontend drops, whereas one that arrives late leaves the pane to
    // `repo_files`, which selection calls anyway.
    let selected = {
        let current = state.root.lock().expect("root mutex poisoned");
        current
            .as_ref()
            .is_some_and(|root| root.selected.as_deref() == Some(repo_id))
    };

    // §7 rule 2, and it matters far more now than when this was reached only
    // by the hot set: every repo is watched, and a commit writes `.git` a
    // dozen times, so an unguarded read here would parse repos mid-mutation
    // routinely rather than rarely. Blocking rather than `try_read` because
    // unlike the sweep this refresh has no next tick to fall back on — it is
    // the only thing that will publish this change.
    //
    // No deadlock with `write_and_refresh`: that releases its write guard
    // before calling here, precisely so this can be taken.
    let _read_guard = state.write_queues.read(repo_id).await;

    let (status, files) = if selected {
        match status::query_with_files(path).await {
            Ok((status, files)) => (Ok(status), Some(files)),
            Err(err) => (Err(err), None),
        }
    } else {
        (status::query(path).await, None)
    };

    if selected {
        let now = match (&status, &files) {
            (Ok(status), Some(files)) => Some(Shown::new(repo_id, path, status, files)),
            (Err(err), _) => Some(Shown::failed(repo_id, err)),
            // Not a state the read above produces for a selected repo, and
            // `None` is the safe answer to it: it matches no baseline.
            (Ok(_), None) => None,
        };
        let mut shown = state.shown.lock().expect("shown mutex poisoned");
        let same = now.is_some() && *shown == now;
        *shown = now;
        if same && publish == Publish::IfChanged {
            return;
        }
    }

    let published = {
        let mut current = state.root.lock().expect("root mutex poisoned");
        let Some(root) = current.as_mut() else { return };
        if !root.repos.iter().any(|repo| repo.id == repo_id) {
            return;
        }

        match &status {
            Ok(s) => {
                root.statuses.insert(repo_id.to_string(), s.clone());
                root.errors.remove(repo_id);
            }
            Err(err) => {
                root.errors.insert(repo_id.to_string(), err.clone());
                root.statuses.remove(repo_id);
            }
        }

        (root.path.clone(), root.statuses.clone(), root.last_fetch_at.clone())
    };

    let (root_path, statuses, last_fetch_at) = published;
    persist_cache(app, &root_path, statuses, last_fetch_at).await;

    let event = RepoStatusEvent {
        root: root_path,
        repo_id: repo_id.to_string(),
        status: status.as_ref().ok().cloned(),
        error: status.as_ref().err().cloned(),
        files,
    };
    if let Err(err) = app.emit(REPO_STATUS_EVENT, event) {
        log::warn!("could not publish repo status ({err})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both halves of what makes publishing early worth having. Raised to meet
    /// `READ_TIMEOUT` the mechanism is dead code — no read can outlive its own
    /// kill — and the 30 s wait it exists to remove comes straight back.
    /// Lowered under a healthy full pass (about 1.2 s over 69 repos, per
    /// `RECONCILE_EVERY`) it fires every time, and the batch the frontend
    /// applies wholesale is routinely split for no reason.
    #[test]
    fn sweep_patience_sits_between_a_healthy_pass_and_a_killed_read() {
        assert!(
            SWEEP_PATIENCE < crate::git::READ_TIMEOUT,
            "a read that cannot outlive the patience can never straggle",
        );
        assert!(
            SWEEP_PATIENCE >= Duration::from_secs(2),
            "a full pass over 69 repos costs ~1.2 s; splitting that one is noise, not news",
        );
    }

    /// The floor for an ordinary root, a share of the time for a slow one, and
    /// never longer than the setting — nor shorter than the floor because of it.
    #[test]
    fn a_poll_backs_off_from_a_slow_root() {
        let minute = Duration::from_secs(60);
        assert_eq!(poll_interval(Duration::from_millis(80), minute), POLL_FLOOR);
        assert_eq!(poll_interval(Duration::from_secs(2), minute), Duration::from_secs(20));
        assert_eq!(poll_interval(Duration::from_secs(30), minute), minute);
        assert_eq!(poll_interval(Duration::from_secs(30), Duration::from_secs(1)), POLL_FLOOR);
    }

    /// The batch gives up waiting at `SWEEP_PATIENCE`; the poll's pace must not.
    #[test]
    fn a_straggler_counts_towards_what_the_sweep_cost() {
        let h = crate::mockapp::Harness::new("straggler-cost");
        h.open(vec![repo("slow")]);
        assert!(h.state().sweep_gate.begin(false));
        h.state().last_sweep_ms.store(SWEEP_PATIENCE.as_millis() as u64, Ordering::Relaxed);

        let slow: StatusTask =
            tauri::async_runtime::spawn(async { ("slow".to_string(), Some(Ok(RepoStatus::default()))) });
        let started = Instant::now().checked_sub(Duration::from_secs(20)).unwrap();
        tauri::async_runtime::block_on(finish_stragglers(
            h.handle().clone(),
            1,
            vec![slow],
            Publish::IfChanged,
            started,
        ));

        assert!(h.state().last_sweep_ms.load(Ordering::Relaxed) >= 20_000);
        assert!(h.state().sweep_gate.begin(false), "the sweep did not let go");
    }

    use std::collections::HashSet;

    fn repo(id: &str) -> crate::Repo {
        crate::Repo { id: id.to_string(), name: id.to_string(), path: PathBuf::from(id) }
    }

    fn root_at(generation: u64, repos: &[&str]) -> crate::RootState {
        crate::RootState {
            generation,
            path: PathBuf::from("root"),
            repos: repos.iter().map(|id| repo(id)).collect(),
            statuses: HashMap::new(),
            errors: HashMap::new(),
            last_fetch_at: HashMap::new(),
            auth_needed: HashSet::new(),
            unwatched: HashSet::new(),
            pins: HashSet::new(),
            selected: None,
        }
    }

    fn status_on(branch: &str) -> RepoStatus {
        RepoStatus { branch: Some(branch.to_string()), ..Default::default() }
    }

    /// The ordinary case: the root the sweep was started for is still the one
    /// open, so its results are merged in and published.
    #[test]
    fn results_for_the_current_root_are_published() {
        let mut root = root_at(7, &["api"]);
        let statuses = HashMap::from([("api".to_string(), status_on("main"))]);

        let outcome = decide(Some(&mut root), 7, &statuses, &HashMap::new(), 42);

        match outcome {
            Outcome::Publish(event, _) => {
                assert_eq!(event.elapsed_ms, 42);
                assert_eq!(event.statuses["api"].branch.as_deref(), Some("main"));
            }
            _ => panic!("the open root's own results were not published"),
        }
        // Merged into the root as well as into the event — the next sweep
        // starts from this, and the cache is written from it.
        assert_eq!(root.statuses["api"].branch.as_deref(), Some("main"));
    }

    /// The race the generation counter exists for, and the dangerous one: the
    /// user opened another folder while this sweep was out. Publishing here
    /// would paint one folder's rows with another folder's answers — silently,
    /// because both are plausible repo states.
    #[test]
    fn results_for_a_replaced_root_are_never_merged_into_the_new_one() {
        let mut root = root_at(8, &["billing"]);
        let statuses = HashMap::from([("api".to_string(), status_on("main"))]);

        let outcome = decide(Some(&mut root), 7, &statuses, &HashMap::new(), 42);

        assert!(
            matches!(outcome, Outcome::Discard),
            "a stale sweep's results were applied to the root that replaced it",
        );
        assert!(root.statuses.is_empty(), "the new root took the old root's statuses");
    }

    /// The folder was closed while the sweep was out. Nothing to publish.
    #[test]
    fn results_for_a_closed_root_are_dropped() {
        let outcome = decide(None, 7, &HashMap::new(), &HashMap::new(), 0);
        assert!(matches!(outcome, Outcome::Discard));
    }

    #[test]
    fn an_idle_gate_lets_a_sweep_in_and_takes_it_back() {
        let gate = SweepGate::default();
        assert!(gate.begin(false));
        assert!(!gate.finish(), "nothing was queued, so there is nothing to rerun");
        assert!(gate.begin(false), "the guard was not released");
    }

    /// The case the gate exists for: a full sweep asked for mid-sweep — the
    /// root just opened, the window just focused — is run, not lost.
    #[test]
    fn a_full_sweep_turned_away_is_run_when_the_guard_is_released() {
        let gate = SweepGate::default();
        assert!(gate.begin(false));
        assert!(!gate.begin(true), "two sweeps ran at once");

        assert!(gate.finish(), "the queued sweep was dropped");
        assert!(!gate.begin(false), "the guard went idle while the queued sweep was meant to hold it");
        assert!(!gate.finish(), "the queued sweep was run twice");
    }

    /// §6's "skipped, not queued", which still holds for the partial tick: an
    /// unwatched-only sweep turned away must not buy a full pass afterwards.
    #[test]
    fn a_partial_tick_turned_away_is_skipped() {
        let gate = SweepGate::default();
        assert!(gate.begin(true));
        assert!(!gate.begin(false));
        assert!(!gate.finish(), "a skipped tick queued a rerun");
    }

    /// One rerun answers every request made before it, because it reads the
    /// root when it starts. More than one would ask git the same question again.
    #[test]
    fn many_requests_queue_one_rerun() {
        let gate = SweepGate::default();
        assert!(gate.begin(false));
        for _ in 0..5 {
            assert!(!gate.begin(true));
        }
        assert!(gate.finish());
        assert!(!gate.finish(), "five requests queued more than one rerun");
    }

    /// The poll's two promises for the selected repo, against real git and a
    /// real file. Silence when nothing moved is what keeps the graph where the
    /// user scrolled it; speaking up for an edit that moves no count is what
    /// keeps the open diff from going stale — and that second one is invisible
    /// to anything comparing statuses or file lists.
    #[test]
    fn a_poll_reports_an_edit_to_an_already_modified_file_and_nothing_else() {
        let h = crate::mockapp::Harness::new("poll-quiet");
        let git = crate::testrepo::TempRepo::new("poll-quiet");
        git.write("a.txt", "one\n");
        git.commit_all("initial");
        git.write("a.txt", "two\n");
        h.open(vec![crate::mockapp::repo("r", git.path())]);
        h.state().root.lock().unwrap().as_mut().unwrap().selected = Some("r".to_string());

        let published = h.record(REPO_STATUS_EVENT);
        let poll = || {
            tauri::async_runtime::block_on(publish_repo(h.handle(), "r", git.path(), Publish::IfChanged));
            published.lock().unwrap().len()
        };

        assert_eq!(poll(), 1, "a repo nobody has described yet is news");
        assert_eq!(poll(), 1, "an unchanged repo was republished");

        git.write("a.txt", "a longer second edit\n");
        assert_eq!(poll(), 2, "an edit that moved no count went unreported");
        assert_eq!(poll(), 2);
    }

    /// The same silence for a repo that keeps failing, and the way back out of
    /// it. A corrupt index because it is the case that hurts: `git status`
    /// fails while `git log` still works, so there is a graph on screen for a
    /// repeated event to throw back to its first page.
    #[test]
    fn a_poll_reports_a_failure_once_and_then_the_recovery() {
        let h = crate::mockapp::Harness::new("poll-failing");
        let git = crate::testrepo::TempRepo::new("poll-failing");
        git.write("a.txt", "one\n");
        git.commit_all("initial");
        h.open(vec![crate::mockapp::repo("r", git.path())]);
        h.state().root.lock().unwrap().as_mut().unwrap().selected = Some("r".to_string());

        let published = h.record(REPO_STATUS_EVENT);
        let poll = || {
            tauri::async_runtime::block_on(publish_repo(h.handle(), "r", git.path(), Publish::IfChanged));
            published.lock().unwrap().len()
        };
        assert_eq!(poll(), 1);

        let index = git.path().join(".git/index");
        let healthy = std::fs::read(&index).unwrap();
        std::fs::write(&index, b"garbage").unwrap();
        assert_eq!(poll(), 2, "a repo that started failing went unreported");
        assert_eq!(poll(), 2, "the same failure was reported again");

        std::fs::write(&index, healthy).unwrap();
        assert_eq!(poll(), 3, "a recovery went unreported");
        assert_eq!(poll(), 3);
    }

    /// The batch half of the same promise: the rows hear from a poll only when
    /// one of them changed, while a full sweep always answers whoever asked.
    #[test]
    fn a_poll_updates_the_rows_only_when_one_moved() {
        let h = crate::mockapp::Harness::new("poll-rows");
        let git = crate::testrepo::TempRepo::new("poll-rows");
        let repos = vec![crate::mockapp::repo("r", git.path())];
        h.open(repos.clone());

        let swept = h.record(SWEEP_EVENT);
        let run = |publish| {
            assert!(h.state().sweep_gate.begin(false), "the last sweep did not let go");
            tauri::async_runtime::block_on(sweep(h.handle().clone(), 1, repos.clone(), publish));
            swept.lock().unwrap().len()
        };

        assert_eq!(run(Publish::Always), 1);
        assert_eq!(run(Publish::IfChanged), 1, "an unchanged root was republished");
        git.write("new.txt", "x\n");
        assert_eq!(run(Publish::IfChanged), 2, "a new file went unreported");
        assert_eq!(run(Publish::Always), 3, "a full sweep must always answer");
    }

    /// The bug, end to end through the real `AppState`: a sweep is in flight
    /// for the old root, a new root is opened and its own sweep is turned away,
    /// and then the old sweep ends by `release`. The new root must still get
    /// its rows. Before the gate, `finish_stragglers` cleared a bare flag here
    /// and the new root stayed on the cache until the five-minute reconcile.
    #[test]
    fn a_root_opened_mid_sweep_is_swept_once_the_old_sweep_ends() {
        let h = crate::mockapp::Harness::new("sweep-queued");
        let git = crate::testrepo::TempRepo::new("sweep-queued");
        let repos = vec![crate::mockapp::repo("r", git.path())];
        h.open(repos.clone());

        // The old root's sweep, still out.
        assert!(h.state().sweep_gate.begin(false));
        // `open_root` asking for the new one.
        start_sweep(h.handle(), 1, repos);
        assert!(h.state().root.lock().unwrap().as_ref().unwrap().statuses.is_empty(), "two sweeps ran at once");

        release(h.handle());

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let swept = h.state().root.lock().unwrap().as_ref().unwrap().statuses.contains_key("r");
            if swept {
                break;
            }
            assert!(Instant::now() < deadline, "the root opened mid-sweep was never swept");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
