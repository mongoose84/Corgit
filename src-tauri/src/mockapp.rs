//! Tests that need a real `AppHandle` — the orchestration that has no value to
//! assert on, only something that must *happen*.
//!
//! Everything else in this crate is tested the way `merge_sweep_results`,
//! `bulk::tally` and `sweep::decide` were: pull the decision out as a pure
//! function and pin that. What is left here cannot be pulled out, because it
//! is not a decision. `write_and_refresh` publishing a status after a failed
//! write is nothing more than where a call sits relative to an `if`, and that a
//! prune is still *called* is only true of the caller. Each was untested for
//! as long as no test could build an app.
//!
//! The app is `tauri::test::mock_app` with the real `AppState` managed on it
//! via `AppState::new` — the constructor `setup` uses, so these run against the
//! state the app runs with. It needs `build.rs`'s manifest handling to start at
//! all on Windows; `a_mock_app_can_start` is the canary for that.
//!
//! The harness is `pub(crate)` so tests can live beside the code they cover —
//! `bulk.rs` uses it for the run's cap and Stop.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use tauri::test::{mock_app, MockRuntime};
use tauri::{App, AppHandle, Listener, Manager};

use crate::settings::Settings;
use crate::testrepo::TempRepo;
use crate::{AppState, Repo, RootState};

pub(crate) struct Harness {
    app: App<MockRuntime>,
    pub(crate) dir: PathBuf,
}

impl Harness {
    /// A mock app with a fresh `AppState` whose config and cache directories
    /// are this test's own, so `roots/` and `cache/` writes land somewhere
    /// disposable rather than in the developer's real profile.
    pub(crate) fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("corgit-test-mockapp-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("could not create the test directory");

        let app = mock_app();
        app.manage(AppState::new(
            dir.join("config"),
            dir.join("cache"),
            Settings::default(),
            Arc::new(tokio::sync::OnceCell::new()),
        ));
        Self { app, dir }
    }

    pub(crate) fn handle(&self) -> &AppHandle<MockRuntime> {
        self.app.handle()
    }

    pub(crate) fn state(&self) -> tauri::State<'_, AppState> {
        self.app.state::<AppState>()
    }

    /// Installs `repos` as the open root, the way `open_root` would minus the
    /// scan — the tests choose exactly which repos exist.
    pub(crate) fn open(&self, repos: Vec<Repo>) {
        let root = RootState {
            generation: 1,
            path: self.dir.join("root"),
            repos,
            statuses: HashMap::new(),
            errors: HashMap::new(),
            last_fetch_at: HashMap::new(),
            auth_needed: HashSet::new(),
            pins: HashSet::new(),
            unwatched: HashSet::new(),
            selected: None,
        };
        *self.state().root.lock().unwrap() = Some(root);
    }

    fn close(&self) {
        *self.state().root.lock().unwrap() = None;
    }

    /// Every payload emitted under `event` from now on, as raw JSON.
    pub(crate) fn record(&self, event: &str) -> Arc<Mutex<Vec<serde_json::Value>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        self.app.listen_any(event, move |event| {
            let payload = serde_json::from_str(event.payload()).expect("event payload is not JSON");
            sink.lock().unwrap().push(payload);
        });
        seen
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub(crate) fn repo(id: &str, path: &Path) -> Repo {
    Repo { id: id.to_string(), name: id.to_string(), path: path.to_path_buf() }
}

/// Not a test of Corgit — a test that tests *can* drive Corgit. For a long
/// time a test binary containing `mock_app` would not even start on Windows
/// (`STATUS_ENTRYPOINT_NOT_FOUND`); `build.rs` explains the cause. Should that
/// regress, this fails alone and by name, rather than as every test in this
/// file dying at once with a loader error that says nothing about why.
#[test]
fn a_mock_app_can_start() {
    let _app = mock_app();
}

/// CLAUDE.md's "regardless of whether the operation succeeded", and the reason
/// it is a rule at all: a write that fails can still have changed the repo.
/// The op here does exactly that — stages a file, then reports failure — and
/// the row must show the staged file anyway, both in Rust's state and in the
/// event the frontend mirrors it from.
#[test]
fn a_failed_write_still_publishes_the_repo_status() {
    let h = Harness::new("publish-regardless");
    let git = TempRepo::new("publish-regardless");
    git.write("a.txt", "a\n");
    h.open(vec![repo("r", git.path())]);
    let published = h.record(crate::sweep::REPO_STATUS_EVENT);

    let result = tauri::async_runtime::block_on(crate::write_and_refresh(
        h.handle(),
        "r".to_string(),
        "Stage",
        |path| async move {
            let staged = Command::new("git").args(["add", "a.txt"]).current_dir(&path).status().unwrap();
            assert!(staged.success());
            Err("failed after the index had already changed".to_string())
        },
    ));

    assert!(result.is_err(), "the op's failure must reach the caller unchanged");

    {
        let state = h.state();
        let root = state.root.lock().unwrap();
        let status = root.as_ref().unwrap().statuses.get("r").expect("no status recorded after a failed write");
        assert_eq!(status.staged, 1, "the recorded status predates the failed write");
    }

    let published = published.lock().unwrap();
    assert_eq!(published.len(), 1, "expected exactly one status event, got {published:?}");
    assert_eq!(published[0]["repoId"], "r");
    assert_eq!(published[0]["status"]["staged"], 1);
}

/// §13's *Work in progress*: the row spins from `write:begin` to `write:end`,
/// so an end that is not sent is a row that spins forever. `WriteMarker` is a
/// `Drop` guard so that a failing op cannot skip it — this is that case.
#[test]
fn a_failed_write_still_ends_its_busy_marker() {
    let h = Harness::new("busy-marker");
    let git = TempRepo::new("busy-marker");
    h.open(vec![repo("r", git.path())]);
    let begun = h.record(crate::WRITE_BEGIN_EVENT);
    let ended = h.record(crate::WRITE_END_EVENT);

    let _ = tauri::async_runtime::block_on(crate::write_and_refresh(h.handle(), "r".to_string(), "Stage", |_| async {
        Err("refused".to_string())
    }));

    assert_eq!(begun.lock().unwrap().len(), 1);
    assert_eq!(ended.lock().unwrap().len(), 1, "a failed write left its row marked busy");
}

/// Runs Commit + Push in a repo whose push can only fail — there is no
/// `origin` — and returns what the frontend would be told.
fn failed_commit_and_push(h: &Harness, message: &str) -> crate::CommitPushError {
    tauri::async_runtime::block_on(async {
        // Commit + Push reads the branch from the known status, so there has to
        // be one. Any write publishes it.
        crate::write_and_refresh(h.handle(), "r".to_string(), "Stage", |_| async { Ok(()) }).await.unwrap();
        crate::commit_then_push(h.handle(), "r".to_string(), message.to_string()).await.unwrap_err()
    })
}

/// §13's *Retry* after a push that failed: the frontend only pushes again if it
/// is told that the commit is already there. Told otherwise it commits twice,
/// taking whatever has been staged since along with it.
#[test]
fn a_failed_push_reports_that_the_commit_landed() {
    let h = Harness::new("commit-push-landed");
    let git = TempRepo::new("commit-push-landed");
    git.write("a.txt", "one\n");
    git.commit_all("initial");
    git.write("a.txt", "two\n");
    git.git(&["add", "a.txt"]);
    h.open(vec![repo("r", git.path())]);

    let err = failed_commit_and_push(&h, "second");

    assert!(err.committed, "the commit landed but was reported as missing: {}", err.message);
    assert_eq!(git.git_stdout(&["log", "-1", "--format=%s"]), "second");
}

/// The other half: nothing was committed, so *Retry* has to run both steps.
#[test]
fn a_failed_commit_reports_that_nothing_landed() {
    let h = Harness::new("commit-push-refused");
    let git = TempRepo::new("commit-push-refused");
    git.write("a.txt", "one\n");
    git.commit_all("initial");
    h.open(vec![repo("r", git.path())]);

    let err = failed_commit_and_push(&h, "second");

    assert!(!err.committed, "a refused commit was reported as landed");
    assert_eq!(git.git_stdout(&["log", "-1", "--format=%s"]), "initial");
}

/// §13's ⚿ badge: a manual fetch is the only thing that clears it, and the
/// frontend redraws it from `fetch:sweep` alone. Clearing the flag in Rust
/// without saying so left the badge up until the next background sweep had
/// something to fetch.
#[test]
fn a_manual_fetch_tells_the_frontend_the_auth_badge_is_gone() {
    let h = Harness::new("fetch-auth-badge");
    let origin = TempRepo::new("fetch-auth-badge-origin");
    origin.write("a.txt", "one\n");
    origin.commit_all("initial");
    let git = TempRepo::new("fetch-auth-badge");
    git.git(&["remote", "add", "origin", &origin.remote_url()]);
    h.open(vec![repo("r", git.path()), repo("other", &h.dir.join("other"))]);
    {
        let state = h.state();
        let mut current = state.root.lock().unwrap();
        let root = current.as_mut().unwrap();
        root.auth_needed.insert("r".to_string());
        root.auth_needed.insert("other".to_string());
    }
    let published = h.record(crate::fetchsweep::FETCH_SWEEP_EVENT);

    tauri::async_runtime::block_on(crate::fetch_repo("r".to_string(), h.handle().clone())).unwrap();

    let published = published.lock().unwrap();
    assert_eq!(published.len(), 1, "expected exactly one fetch event, got {published:?}");
    // The other repo's badge stays: nobody fetched it.
    assert_eq!(published[0]["authNeeded"], serde_json::json!(["other"]));
    assert!(published[0]["lastFetchAt"]["r"].is_i64(), "the fetch time was not published");
}

/// Pins have no copy but `roots/<hash>.json` (§9.5 rule 5), and every change
/// writes the whole file from a thread of its own. Saved out of order, an older
/// snapshot lands last and a pin the user can see is missing at next launch.
///
/// Pins and selection together because that is the ordinary case: pin a repo,
/// then click another. Many rounds because the wrong order is a matter of luck
/// — without the ordering, six runs out of six failed before round 25.
#[test]
fn overlapping_pin_and_selection_changes_leave_the_newest_on_disk() {
    let h = Harness::new("pin-order");
    let ids: Vec<String> = (0..6).map(|n| format!("repo-{n}")).collect();
    h.open(ids.iter().map(|id| repo(id, &h.dir.join(id))).collect());

    for round in 0..40 {
        let start = std::sync::Barrier::new(ids.len() * 2);
        std::thread::scope(|scope| {
            for id in &ids {
                let (start, app) = (&start, h.handle());
                scope.spawn(move || {
                    start.wait();
                    crate::toggle_pin(id.clone(), app.clone()).unwrap();
                });
                scope.spawn(move || {
                    start.wait();
                    crate::set_selected_repo(Some(id.clone()), app.clone()).unwrap();
                });
            }
        });

        let state = h.state();
        let current = state.root.lock().unwrap();
        let root = current.as_ref().unwrap();
        let saved = crate::roots::load(&state.config_dir, &root.path);
        assert_eq!(saved.pins, root.pins, "round {round}: the pins on disk are not the pins on screen");
        assert_eq!(saved.last_selected, root.selected, "round {round}: an older selection was saved last");
    }
}

/// Root-swap wiring: `WriteQueues::retain_known` and `RepoWatchers::retain_reads`
/// are tested in their own files, and this checks `sync_watchers` still calls
/// both. A root swap that drops a repo must drop its queue and its throttle
/// entry; a repo that stays keeps both.
///
/// The repo paths have no `.git`, so nothing is actually watched — `start`
/// turns them down as unwatchable, which is all `sync` needs to run its prune.
#[test]
fn a_root_swap_prunes_the_queues_and_throttles_of_dropped_repos() {
    let h = Harness::new("sync-prune");
    let (kept, dropped) = (h.dir.join("kept"), h.dir.join("dropped"));
    h.open(vec![repo("kept", &kept), repo("dropped", &dropped)]);

    let state = h.state();
    drop(state.write_queues.try_read("kept"));
    drop(state.write_queues.try_read("dropped"));
    state.watchers.note_read("kept");
    state.watchers.note_read("dropped");
    assert_eq!(state.write_queues.len(), 2);

    h.open(vec![repo("kept", &kept)]);
    crate::sync_watchers(h.handle());

    assert_eq!(state.write_queues.len(), 1, "a dropped repo kept its write queue");
    assert!(!state.watchers.throttles("dropped"), "a dropped repo kept its throttle entry");
    assert!(state.watchers.throttles("kept"), "a repo still in the root lost its throttle entry");
}

/// The other branch of `sync_watchers`: the root closed outright. Everything
/// goes, because nothing is left that could need it.
#[test]
fn closing_the_root_prunes_every_queue_and_throttle() {
    let h = Harness::new("sync-close");
    let path = h.dir.join("repo");
    h.open(vec![repo("r", &path)]);

    let state = h.state();
    drop(state.write_queues.try_read("r"));
    state.watchers.note_read("r");

    h.close();
    crate::sync_watchers(h.handle());

    assert_eq!(state.write_queues.len(), 0, "a closed root's write queue survived");
    assert!(!state.watchers.throttles("r"), "a closed root's throttle entry survived");
}

/// A rescan of a slow drive must not hold the root while it waits: every row,
/// every git operation and the window's own focus handling need that lock. The
/// scan here stands in for the slow one and looks at the lock from inside it.
#[test]
fn a_rescan_leaves_the_root_unlocked_while_it_reads_the_disk() {
    let h = Harness::new("rescan-unlocked");
    h.open(vec![repo("old", &h.dir.join("old"))]);

    let (_, view) = crate::rescan(h.handle(), |_| {
        assert!(h.state().root.try_lock().is_ok(), "the root was locked during the scan");
        vec![repo("new", &h.dir.join("new"))]
    })
    .unwrap();

    assert_eq!(view.repos.iter().map(|repo| repo.id.as_str()).collect::<Vec<_>>(), ["new"]);
}

/// What unlocking it costs: another folder can be opened during the scan, and
/// its repo list must not be replaced by the old folder's.
#[test]
fn a_rescan_overtaken_by_another_root_is_dropped() {
    let h = Harness::new("rescan-overtaken");
    h.open(vec![repo("old", &h.dir.join("old"))]);

    let (generation, view) = crate::rescan(h.handle(), |_| {
        h.open(vec![repo("other", &h.dir.join("other"))]);
        h.state().root.lock().unwrap().as_mut().unwrap().generation = 2;
        vec![repo("old", &h.dir.join("old"))]
    })
    .unwrap();

    assert_eq!(generation, 2);
    assert_eq!(view.repos[0].id, "other", "a scan of the previous folder replaced the open one");
}

/// The same rule at startup, where a remembered folder on a disconnected drive
/// is a wait for a timeout.
#[test]
fn looking_for_the_last_root_leaves_the_settings_unlocked() {
    let h = Harness::new("initial-unlocked");
    let (gone, there) = (h.dir.join("gone"), h.dir.join("there"));
    h.state().settings.lock().unwrap().recent_roots = vec![gone, there.clone()];

    let found = crate::first_available_root(h.handle(), |root| {
        assert!(h.state().settings.try_lock().is_ok(), "the settings were locked during the look");
        root == there
    });

    assert_eq!(found, Some(there));
}

/// `set_focused` is called on the thread that paints, so it may wait for
/// nothing. The root is held here the way a busy app would hold it, and on this
/// same thread — a version that waited would hang rather than fail.
///
/// The blur is the other half: it comes while the focus is still waiting, and
/// must win, or an unfocused window keeps its tickers (§6).
#[test]
fn a_focus_change_never_waits_and_the_latest_one_wins() {
    let h = Harness::new("focus-order");
    h.open(vec![]);

    let state = h.state();
    let busy = state.root.lock().unwrap();
    let focus = crate::set_focused(h.handle(), true);
    let blur = crate::set_focused(h.handle(), false);
    drop(busy);
    tauri::async_runtime::block_on(async {
        focus.await.unwrap();
        blur.await.unwrap();
    });
    assert!(state.ticker.lock().unwrap().is_none(), "the sweep ticker outlived the blur");
    assert!(state.fetch_ticker.lock().unwrap().is_none(), "the fetch ticker outlived the blur");

    // And a focus on its own does start them, or the above proves nothing.
    tauri::async_runtime::block_on(crate::set_focused(h.handle(), true)).unwrap();
    assert!(state.ticker.lock().unwrap().is_some());
    assert!(state.fetch_ticker.lock().unwrap().is_some());
    tauri::async_runtime::block_on(crate::set_focused(h.handle(), false)).unwrap();
}

/// Cache-prune wiring: `cache::prune` is tested in `cache.rs`, and this checks
/// `remember_root` still calls it. Opening enough new roots pushes the first
/// off the recent list, and its cache file must go with it — while the
/// newest root, still on the list, keeps its own.
#[test]
fn a_root_pushed_off_the_recent_list_loses_its_cache_file() {
    let h = Harness::new("remember-prune");
    let cache_dir = h.state().cache_dir.clone();
    let empty = crate::cache::RootCache { version: crate::cache::CACHE_VERSION, ..Default::default() };

    let oldest = h.dir.join("oldest");
    crate::cache::save(&cache_dir, &oldest, &empty).unwrap();
    crate::remember_root(h.handle(), &oldest);

    // The newest root's file is written just before its own `remember_root`,
    // the order `open_root` has: the cache is read, then the root is
    // remembered. Written any earlier it is rightly pruned by an earlier call,
    // since the root is not on the list yet — which is what the first draft of
    // this test did.
    let newest = h.dir.join(format!("root-{}", crate::MAX_RECENT_ROOTS));
    for n in 1..=crate::MAX_RECENT_ROOTS {
        let root = h.dir.join(format!("root-{n}"));
        if root == newest {
            crate::cache::save(&cache_dir, &newest, &empty).unwrap();
        }
        crate::remember_root(h.handle(), &root);
    }

    let file = |root: &Path| cache_dir.join(format!("{}.json", crate::cache::hash_root(root)));
    assert!(!file(&oldest).exists(), "a root off the recent list kept its cache file");
    assert!(file(&newest).exists(), "a recent root lost its cache file");
}

/// The shared `.git` watcher end to end (§6): real inotify, real git. Two repos
/// because attribution is the part a single one cannot test — one watcher
/// serves both, and only the repo that was touched may be read.
///
/// Not on Windows, where `sync` sets up a watcher per repo instead.
#[cfg(not(windows))]
#[test]
fn a_commit_is_noticed_in_the_repo_it_landed_in() {
    let h = Harness::new("shared-watch");
    let (touched, idle) = (TempRepo::new("shared-watch-a"), TempRepo::new("shared-watch-b"));
    h.open(vec![repo("touched", touched.path()), repo("idle", idle.path())]);
    crate::sync_watchers(h.handle());
    assert!(h.state().root.lock().unwrap().as_ref().unwrap().unwatched.is_empty());

    let published = h.record(crate::sweep::REPO_STATUS_EVENT);
    touched.git(&["commit", "--quiet", "--allow-empty", "--message", "from a terminal"]);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while published.lock().unwrap().is_empty() {
        assert!(std::time::Instant::now() < deadline, "a commit made outside Corgit was never noticed");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(published.lock().unwrap().iter().all(|event| event["repoId"] == "touched"));

    // A repo dropped from the root is no longer listened to.
    h.open(vec![repo("idle", idle.path())]);
    crate::sync_watchers(h.handle());
    published.lock().unwrap().clear();
    touched.git(&["commit", "--quiet", "--allow-empty", "--message", "nobody is watching"]);
    std::thread::sleep(std::time::Duration::from_millis(600));
    assert!(published.lock().unwrap().is_empty(), "a repo no longer in the root was still read");
}
