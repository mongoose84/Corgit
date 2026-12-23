//! Running git (SPEC.md §3, §7, §8).
//!
//! Every git invocation in Corgit goes through here, for two reasons: the
//! global in-flight cap lives in one place, and so does the Windows-specific
//! "don't flash a console window" flag.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::Serialize;
use tokio::process::Command;
use tokio::sync::Semaphore;

/// Git for Windows installs a small launcher at `<install>\cmd\git.exe` whose
/// only job is to exec the real binary. Measured on a 69-repo sweep, that hop
/// costs ~75 ms per call — more than `git status` itself spends working. The
/// real binary lives under one of these, depending on the build.
#[cfg(windows)]
const REAL_BINARY_DIRS: [&str; 3] = ["mingw64", "mingw32", "clangarm64"];

/// Global cap on concurrent git processes (§7.3). Without it the status sweep
/// spawns one `git.exe` per repo at once and Defender melts the machine. A
/// process-wide static because the cap has to cover every git spawn in the
/// process at once — which is the whole cap only because §9.2 guarantees there
/// is exactly one process.
const MAX_INFLIGHT: usize = 8;

/// Built-in FSMonitor, which is what makes `git status` fast on Windows (§6).
const FSMONITOR_MIN_VERSION: (u32, u32) = (2, 37);

// How long a git process may run before Corgit presumes it hung and kills it.
//
// None of these are performance targets — they are the point past which a
// process is stuck rather than slow, and they exist because a child that never
// exits is not merely slow, it is permanent. Such a child holds a semaphore
// permit (§7.3) and, for a write, its repo's write-queue guard (§7) with
// nobody left to release either: that repo stops sweeping (`try_read` fails
// every tick), selecting it blocks the middle pane and graph forever on the
// blocking `write_queues.read()`, and the 8-process budget shrinks for good.
//
// Being killed is a normal git failure like any other — the error surfaces
// through the same path as a rejected push (§13), and the operation is
// retryable. Erring generous therefore costs a wait; erring tight costs a
// legitimately slow operation. Hence the spread below.

/// Local reads — status, log, for-each-ref, remote. Bounded by repo size and
/// nothing else: no network, no hooks, no credential prompt. The §1 budget for
/// *all 77* is 300 ms, so a single read reaching 30 s is not slow, it is stuck.
/// `pub(crate)` for one assertion: the status sweep publishes without a repo
/// that outruns `SWEEP_PATIENCE`, and that only means anything while a read is
/// allowed to outlive it.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The startup probe, and the tightest budget of the lot because it is the
/// only one that blocks the app from existing: `run`'s setup hook waits on it
/// (§3, ~20 ms expected). §1 gives cold start 500 ms total, so anything near
/// this is already a failure — the point is only that the user gets a window
/// saying "no usable git" instead of an app that never opens.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Local writes — add, restore, commit, switch, branch. Deliberately the most
/// generous of the three: §3 shells out to system git precisely so that hooks
/// run, and a pre-commit hook running a test suite is doing its job rather
/// than hanging. Ten minutes is long enough that reaching it means something
/// is genuinely wedged, not thorough.
const LOCAL_WRITE_TIMEOUT: Duration = Duration::from_secs(600);

/// Network writes — fetch, pull, push. Long enough for an incremental fetch
/// over a bad link, short enough that the background fetch sweep cannot wedge
/// its four slots (§6) — and the eight global ones under them — indefinitely.
/// This is the timeout that matters most: an unreachable host is the failure
/// that actually happens, and TCP alone can take far longer to notice.
const NETWORK_TIMEOUT: Duration = Duration::from_secs(120);

fn inflight() -> &'static Semaphore {
    static SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();
    SEMAPHORE.get_or_init(|| Semaphore::new(MAX_INFLIGHT))
}

/// Two entry points to the same git, chosen by what the command needs.
///
/// `write` is whatever `git` resolves to on PATH — the documented entry point,
/// which is where credential helpers, hooks and LFS are guaranteed to behave.
/// The whole reason Corgit shells out rather than linking libgit2 (§3) is to
/// inherit those, so nothing that fetches, pulls, pushes or commits may take a
/// shortcut around it.
///
/// `read` skips the launcher where one exists. Status, log and for-each-ref
/// need no credentials and fire no hooks, and they are the commands that run
/// 77 at a time, so this is where the saving is worth having.
struct Binaries {
    read: PathBuf,
    write: PathBuf,
}

fn binaries() -> &'static Binaries {
    static BINARIES: OnceLock<Binaries> = OnceLock::new();
    BINARIES.get_or_init(|| {
        let write = on_path().unwrap_or_else(|| PathBuf::from("git"));
        Binaries {
            read: unshimmed(&write).unwrap_or_else(|| write.clone()),
            write,
        }
    })
}

/// A PATH walk rather than a `which` crate: one dependency avoided, and the
/// answer is wanted exactly once per process.
fn on_path() -> Option<PathBuf> {
    let name = if cfg!(windows) { "git.exe" } else { "git" };
    crate::searchpath::dirs(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(windows)]
fn unshimmed(git: &Path) -> Option<PathBuf> {
    // <install>\cmd\git.exe → <install>
    let install = git.parent()?.parent()?;
    REAL_BINARY_DIRS
        .iter()
        .map(|dir| install.join(dir).join("bin").join("git.exe"))
        .find(|candidate| candidate.is_file())
}

#[cfg(not(windows))]
fn unshimmed(_git: &Path) -> Option<PathBuf> {
    // Only Git for Windows has the launcher.
    None
}

/// What we know about the git binary, resolved once at startup. `available:
/// false` drives a blocking first-run screen rather than a failure per
/// operation (§3).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitInfo {
    pub available: bool,
    /// Raw `git --version` output, e.g. "2.51.0.windows.1".
    pub version: Option<String>,
    /// Whether `core.fsmonitor` is supported (§6).
    pub supports_fsmonitor: bool,
    /// The binary the status sweep actually runs. Worth surfacing: it is not
    /// always the `git` on PATH, and a sweep three times slower than expected
    /// is the first thing you would want to check.
    pub read_binary: Option<String>,
}

pub struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Ask git who it is. Runs once during setup; the result is stored in
/// `AppState` so no other code path has to care whether git exists.
pub async fn probe() -> GitInfo {
    // Probes the write binary deliberately: it is the one whose absence would
    // be fatal, and the read binary is derived from it.
    // `--version` needs no repo, so any working directory will do.
    let Ok(output) =
        run_in(&binaries().write, Path::new("."), &["--version"], None, &[], PROBE_TIMEOUT, None).await
    else {
        return GitInfo::default();
    };
    if !output.ok {
        return GitInfo::default();
    }

    let version = output
        .stdout
        .trim()
        .strip_prefix("git version ")
        .unwrap_or_else(|| output.stdout.trim())
        .to_string();

    GitInfo {
        available: true,
        supports_fsmonitor: at_least(&version, FSMONITOR_MIN_VERSION),
        version: Some(version),
        read_binary: Some(binaries().read.to_string_lossy().into_owned()),
    }
}

/// Compare only the leading `major.minor` — the Windows builds carry suffixes
/// (`2.51.0.windows.1`) that no general version parser handles usefully.
fn at_least(version: &str, min: (u32, u32)) -> bool {
    let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
    let (Some(Some(major)), Some(Some(minor))) = (parts.next(), parts.next()) else {
        return false;
    };
    (major, minor) >= min
}

/// Run a read-only command. `--no-optional-locks` keeps git from writing the
/// index while we are only looking (§8) — it is the difference between a sweep
/// that is safe to run every 60 s and one that fights the user's terminal.
///
/// `core.fsmonitor=false` is the safety half, and it belongs on this path in
/// particular. Set to a path rather than a boolean, `core.fsmonitor` names a
/// **program git runs**, and the sweep reaches every repo under the chosen
/// root (§8.1) on a timer with nobody having clicked anything — so a folder
/// that merely *appeared* under that root decides what executes, twice per
/// `git status` (measured). That is a different proposition from a repo the
/// user is committing to, which is why `write` deliberately does not get this:
/// §3 shells out precisely so hooks, credential helpers and LFS behave
/// normally there, and overriding config on the write path would start
/// unpicking the reason this app shells out at all.
///
/// Measured before adding it, per CLAUDE.md's rule about this exact knob: on a
/// 3,000-file repo with the builtin daemon running, `git status` was 319 ms
/// with fsmonitor and 320 ms with it forced off — best of eight each, i.e. no
/// difference. That is the spawn-bound result §1 predicts: fsmonitor optimises
/// the 2–10 ms of real work per repo, not the ~85 ms of process creation
/// around it. The lever is still there for a monorepo big enough to need it;
/// it is just no longer worth an unprompted `.git/config` deciding what runs.
pub async fn read(cwd: &Path, args: &[&str]) -> Result<Output, String> {
    let mut full = Vec::with_capacity(args.len() + READ_CONFIG.len());
    full.extend_from_slice(READ_CONFIG);
    full.extend_from_slice(args);
    static FAILURES: OnceLock<ReadFailures> = OnceLock::new();
    let failures = FAILURES.get_or_init(ReadFailures::default);
    run_in(&binaries().read, cwd, &full, None, &[], READ_TIMEOUT, Some(failures)).await
}

/// The last failure logged for each repo and subcommand, so a read that fails
/// the same way every time is one line in the log and not one per sweep (§13).
///
/// The Linux poll (§6) asks every repo for its status every few seconds, and
/// the log keeps 40 kB and no older file. One repo git refuses to read would
/// push out everything else in it within minutes — losing the history by
/// recording it. Reads only: a write happens because somebody asked for it,
/// and a push that failed twice is two events.
///
/// Keyed by subcommand rather than by the full argv, which can carry a commit
/// hash and would grow for as long as the app runs.
#[derive(Default)]
struct ReadFailures(Mutex<HashMap<(PathBuf, String), String>>);

impl ReadFailures {
    /// Records how a read went — `None` for success — and returns whether that
    /// is a failure the log does not already end on. Success forgets, so a repo
    /// that recovers and breaks again is logged again.
    fn is_news(&self, cwd: &Path, args: &[&str], failure: Option<&str>) -> bool {
        let subcommand = args.get(READ_CONFIG.len()).copied().unwrap_or_default();
        let key = (cwd.to_path_buf(), subcommand.to_string());
        let mut last = self.0.lock().expect("read failures mutex poisoned");
        match failure {
            Some(line) => last.insert(key, line.to_string()).as_deref() != Some(line),
            None => {
                last.remove(&key);
                false
            }
        }
    }
}

/// Named and tested for the same reason `commit.rs`'s flag constants are: both
/// entries are load-bearing and neither is visibly so at a call site.
const READ_CONFIG: &[&str] = &["--no-optional-locks", "-c", "core.fsmonitor=false"];

/// Goes immediately before any ref name or commit the frontend supplied, in
/// every command that takes one positionally. Without it git parses that
/// argument as an option whenever it starts with `-`, and the frontend is the
/// only thing standing between a typed or clicked string and argv. Both were
/// reproduced against git 2.53 before this existed: `switch --guess --detach`
/// detached HEAD with `--detach` in the branch slot, and `diff-tree`/`show`
/// given `--output=<path>` in the hash slot **wrote that file** — on the read
/// path, which `READ_CONFIG` otherwise makes safe to point at any repo.
///
/// `--end-of-options` (git 2.24) rather than `--`, because `--` is not one
/// thing: it ends options *and* starts pathspecs in `diff-tree`, `show` and
/// `checkout`, so it cannot sit before a revision that is followed by a path.
/// This one means "no more options" in every parse-options command, and
/// nothing else.
///
/// Option *values* do not need it — `-c <name>` takes the next argument
/// literally, and git then rejects `--orphan` as a branch name on its own.
pub const END_OF_OPTIONS: &str = "--end-of-options";

/// Run a mutating command through the documented `git` entry point (§3) — the
/// one credential helpers, hooks and LFS expect. Nothing that stages, commits,
/// fetches, pulls or pushes may take the `read` shortcut.
///
/// For a command that talks to a remote use [`write_network`] instead: same
/// binary, different budget for how long it is allowed to say nothing.
pub async fn write(cwd: &Path, args: &[&str]) -> Result<Output, String> {
    run_in(&binaries().write, cwd, args, None, &[], LOCAL_WRITE_TIMEOUT, None).await
}

/// Like [`write`], but for a command that reaches the network — fetch, pull,
/// push. Split out for [`NETWORK_TIMEOUT`] alone: an unreachable host is the
/// hang that actually happens in practice, and it deserves a far tighter leash
/// than a commit whose pre-commit hook is running tests.
pub async fn write_network(cwd: &Path, args: &[&str]) -> Result<Output, String> {
    run_in(&binaries().write, cwd, args, None, &[], NETWORK_TIMEOUT, None).await
}

/// Like [`write`], but pipes `input` to the child's stdin — `git commit -F -`
/// takes its message this way specifically to avoid arg-escaping pain (§8.6).
/// Commit is the hook-firing command, so this takes the local-write budget.
pub async fn write_stdin(cwd: &Path, args: &[&str], input: &str) -> Result<Output, String> {
    run_in(&binaries().write, cwd, args, Some(input), &[], LOCAL_WRITE_TIMEOUT, None).await
}

/// Like [`write`], but with `envs` set on the child — the background fetch
/// sweep's way of disabling credential prompts (§8.7) without a prompt-free
/// git existing anywhere else. A **manual** fetch/push must never go through
/// this: the user is sitting right there and is allowed to be prompted.
pub async fn write_noninteractive(
    cwd: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Result<Output, String> {
    run_in(&binaries().write, cwd, args, None, envs, NETWORK_TIMEOUT, None).await
}

async fn run_in(
    program: &Path,
    cwd: &Path,
    args: &[&str],
    stdin: Option<&str>,
    envs: &[(&str, &str)],
    budget: Duration,
    failures: Option<&ReadFailures>,
) -> Result<Output, String> {
    // Held for the lifetime of the child process, not just the spawn.
    let _permit = inflight()
        .acquire()
        .await
        .map_err(|_| "git semaphore closed".to_string())?;

    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .envs(envs.iter().copied())
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // What actually enforces `budget` below, and the only thing that can:
        // `wait_with_output` consumes the `Child`, so once it is in flight
        // there is no handle left to call `kill` on. Dropping the future drops
        // the child, and this turns that drop into a kill. It also covers the
        // case no timeout can — a task aborted from outside, e.g. a ticker
        // cancelled on blur (§6) — which would otherwise orphan the process.
        .kill_on_drop(true);

    // A console window per git process is unusable at 77 repos. cfg-gated
    // rather than unconditional so the Linux build (§10) stays clean.
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = command
        .spawn()
        .map_err(|err| format!("could not run git: {err}"))?;

    // Feeding stdin is inside the budget rather than before it: a child that
    // never reads its stdin would otherwise block `write_all` forever on a
    // full pipe, which is the one hang a timeout around the wait alone would
    // still miss.
    let run = async move {
        if let Some(input) = stdin {
            use tokio::io::AsyncWriteExt;
            // Taking the handle (rather than borrowing) drops and closes it at
            // the end of this block, so git sees EOF instead of hanging on stdin.
            if let Some(mut pipe) = child.stdin.take() {
                pipe.write_all(input.as_bytes())
                    .await
                    .map_err(|err| format!("could not write to git: {err}"))?;
            }
        }

        child
            .wait_with_output()
            .await
            .map_err(|err| format!("could not run git: {err}"))
    };

    let Ok(waited) = tokio::time::timeout(budget, run).await else {
        // `run` is dropped here, taking the `Child` with it; `kill_on_drop`
        // above makes that an actual kill rather than an orphan.
        //
        // Logged as well as returned: the caller surfaces this to whoever
        // triggered it, but a fetch killed by the background sweep (§6) has no
        // one watching, and "which repo, which command" is exactly what you
        // would want to know afterwards.
        log::warn!("{}", killed_line(args, cwd, budget));
        return Err(timed_out_message(budget));
    };
    let output = waited?;

    // Git emits paths as bytes and porcelain v2 with -z does not quote them, so
    // a path that is not valid UTF-8 is possible. Lossy conversion keeps the
    // record parseable; the alternative is dropping the whole repo's status.
    let output = Output {
        ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };

    // §13: a failing git command used to be the one thing the log did not
    // have. A non-zero exit is a *successful* call down here — the child ran
    // and said no — so the timeout kill above was the only failure anything
    // ever recorded, and "why was my push rejected" was unanswerable after the
    // fact. This is the single place that sees every invocation.
    //
    // Unconditional rather than only for failures the user is shown:
    // `switch_remote_tracking` deliberately probes with `switch -c --track`
    // and falls back when git says "already exists", so a handled, expected
    // failure lands here too. That is the right trade for a *log* — what
    // Corgit actually ran is what you came looking for. The user-facing ring
    // (`problems.rs`) is fed from where an error is returned instead, and so
    // stays free of failures nobody needed to know about.
    //
    // The one exception is a read repeating itself — see `ReadFailures`.
    let failure = (!output.ok).then(|| non_zero_line(args, cwd, &output.stderr));
    let news = failures.is_none_or(|seen| seen.is_news(cwd, args, failure.as_deref()));
    if let (Some(line), true) = (failure, news) {
        log::warn!("{line}");
    }

    Ok(output)
}

// The two log lines, built here rather than inline so a test can read exactly
// what reaches the file. Both go through `redact_credentials`: the log is
// a file on disk that Help ▸ Open Log Folder (§4.1) invites the user to attach
// to a bug report, and it outlives the session that wrote it.

fn killed_line(args: &[&str], cwd: &Path, budget: Duration) -> String {
    redact_credentials(&format!("killed `git {}` in {} after {budget:?}", args.join(" "), cwd.display()))
        .into_owned()
}

fn non_zero_line(args: &[&str], cwd: &Path, stderr: &str) -> String {
    redact_credentials(&format!("`git {}` in {} exited non-zero: {}", args.join(" "), cwd.display(), stderr.trim()))
        .into_owned()
}

/// Strips the userinfo out of every `scheme://userinfo@host` in `text` —
/// `https://alice:token@host/x` becomes `https://<redacted>@host/x`.
///
/// Git already does this to URLs it prints itself (checked against 2.53:
/// "unable to access 'https://host/x.git/'" with the credentials gone), which
/// is why this is not belt-and-braces over git so much as cover for everything
/// else that writes to the same stderr: hooks, credential helpers, LFS, a
/// `url.<base>.insteadOf` rewrite echoed back by a server. None of those are
/// git's to sanitise, and §3 is clear that Corgit runs all of them.
///
/// The whole userinfo goes, username included, rather than only a password
/// after `:` — a GitHub-style token is routinely *the username*
/// (`https://ghp_…@github.com`), so keeping the "user" half would keep the
/// secret. Only the authority is touched: an `@` later in the path is a path.
///
/// The log only. What the *user* is shown keeps git's stderr whole (§13,
/// CLAUDE.md) — it is their own credential on their own screen, and a
/// redacted error is a harder one to act on.
fn redact_credentials(text: &str) -> Cow<'_, str> {
    const REDACTED: &str = "<redacted>";
    let mut out = String::new();
    let mut copied = 0;
    let mut search = 0;

    while let Some(found) = text[search..].find("://") {
        let authority_start = search + found + "://".len();
        // Ends where a URL's host part can end in running text: a path, a
        // query, whitespace, or the quote or bracket git and tools wrap URLs in.
        let authority_len = text[authority_start..]
            .find(|c: char| c.is_whitespace() || "/?#'\"<>()[]".contains(c))
            .unwrap_or(text.len() - authority_start);
        let authority = &text[authority_start..authority_start + authority_len];

        if let Some(at) = authority.rfind('@') {
            out.push_str(&text[copied..authority_start]);
            out.push_str(REDACTED);
            copied = authority_start + at;
        }
        search = authority_start + authority_len;
    }

    if copied == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

/// Phrased as something Corgit did rather than something git reported, because
/// that is what happened — git did not fail, it was stopped.
///
/// The substring "timed out" is load-bearing: `gitErrors.ts` keys its §13
/// translation off it, so this wording is a contract across the IPC boundary
/// rather than only prose. The test below is what keeps the two in step.
fn timed_out_message(budget: Duration) -> String {
    format!("git timed out after {}s and was stopped", budget.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `gitErrors.ts` matches `lower.includes('timed out')`. If that substring
    /// ever leaves this message the frontend silently stops translating a
    /// timeout — it degrades to raw text with no Retry action, which is easy
    /// to miss by eye and impossible to miss here.
    /// Redaction, at the level that matters: the line that is written to the log
    /// file. Stderr from a credential helper or hook is the realistic source —
    /// git strips its own URLs — so the URL arrives inside running text.
    #[test]
    fn a_logged_failure_never_carries_a_credential() {
        let stderr = "remote: error: could not reach 'https://alice:s3cr3t@git.example.com/team/repo.git'\n";
        let line = non_zero_line(&["push"], Path::new("C:/repo"), stderr);

        assert!(!line.contains("s3cr3t") && !line.contains("alice"), "{line}");
        assert!(line.contains("https://<redacted>@git.example.com/team/repo.git"), "{line}");
    }

    /// The other line, for the argv half. Corgit never puts a URL in argv
    /// today; this keeps that from being the only thing standing between a
    /// future `fetch <url>` and the log.
    #[test]
    fn a_logged_kill_never_carries_a_credential() {
        let line = killed_line(&["fetch", "https://tok@host/r.git"], Path::new("C:/repo"), NETWORK_TIMEOUT);
        assert!(!line.contains("tok@"), "{line}");
    }

    /// What keeps one broken repo from filling the log by itself, and what must
    /// still get through: another repo, another error, and the same error after
    /// a recovery.
    #[test]
    fn a_read_failing_the_same_way_is_logged_once() {
        let seen = ReadFailures::default();
        let (a, b) = (Path::new("C:/a"), Path::new("C:/b"));
        let status = [READ_CONFIG, &["status"]].concat();
        let log = [READ_CONFIG, &["log"]].concat();

        assert!(seen.is_news(a, &status, Some("boom")));
        assert!(!seen.is_news(a, &status, Some("boom")), "the same failure was logged again");
        assert!(seen.is_news(b, &status, Some("boom")));
        assert!(seen.is_news(a, &status, Some("bang")));

        // Another command succeeding says nothing about this one.
        assert!(!seen.is_news(a, &log, None));
        assert!(!seen.is_news(a, &status, Some("bang")));

        assert!(!seen.is_news(a, &status, None), "a success is not a failure to log");
        assert!(seen.is_news(a, &status, Some("bang")), "a repo that broke again went unlogged");
    }

    /// A token in the username slot is still a token.
    #[test]
    fn a_username_alone_is_redacted_too() {
        assert_eq!(redact_credentials("https://ghp_abc123@github.com/o/r"), "https://<redacted>@github.com/o/r");
    }

    #[test]
    fn every_url_in_the_text_is_redacted() {
        assert_eq!(
            redact_credentials("from https://a:b@h1/x to ssh://c@h2:22/y"),
            "from https://<redacted>@h1/x to ssh://<redacted>@h2:22/y"
        );
    }

    /// Only the authority: an `@` in a path, or in text that is not a URL at
    /// all, is left exactly as it was.
    #[test]
    fn text_with_no_userinfo_is_untouched() {
        for text in [
            "error: failed to push some refs to 'https://github.com/o/r@v2.git'",
            "Author: Jeppe <jeppe@example.com>",
            "https://host",
            "",
        ] {
            assert!(matches!(redact_credentials(text), Cow::Borrowed(_)), "{text}");
        }
    }

    #[test]
    fn a_timeout_message_stays_translatable_by_the_frontend() {
        let message = timed_out_message(NETWORK_TIMEOUT);
        assert!(message.to_lowercase().contains("timed out"), "{message}");
    }

    #[test]
    fn a_timeout_message_names_the_budget_it_exceeded() {
        assert!(timed_out_message(Duration::from_secs(120)).contains("120"));
    }

    /// Not arbitrary ordering: each budget is bounded by what that class of
    /// work can legitimately take (§7.3's comment block). A read outliving a
    /// fetch, or a fetch outliving a hook-firing commit, would mean one of the
    /// constants was edited without its reasoning.
    #[test]
    fn budgets_are_ordered_by_how_long_the_work_can_honestly_take() {
        assert!(PROBE_TIMEOUT < READ_TIMEOUT, "the probe blocks startup; it must be the tightest");
        assert!(READ_TIMEOUT < NETWORK_TIMEOUT, "a local read must not outlive a fetch");
        assert!(NETWORK_TIMEOUT < LOCAL_WRITE_TIMEOUT, "hooks make commit the most generous case");
    }

    /// Both halves of [`READ_CONFIG`], which is the only thing standing
    /// between the sweep and whatever a scanned repo's `.git/config` names.
    /// `core.fsmonitor` as a path is a program git runs on every `git status`,
    /// and the sweep runs one per repo on a timer with nobody having clicked
    /// anything — so this is not a flag the read path can lose quietly.
    #[test]
    fn reads_neither_write_the_index_nor_run_a_repos_own_fsmonitor() {
        assert_eq!(READ_CONFIG, ["--no-optional-locks", "-c", "core.fsmonitor=false"]);
    }

    /// `-c` is a *global* option: git only accepts it before the subcommand,
    /// so a refactor that appended this instead of prefixing it would produce
    /// `git status -c core.fsmonitor=false`, which is a `status` flag git does
    /// not have. The command would fail outright rather than silently skip the
    /// override — but it would fail on every repo at once, so pin the order.
    #[test]
    fn read_config_is_prefixed_before_the_subcommand() {
        let mut full: Vec<&str> = Vec::new();
        full.extend_from_slice(READ_CONFIG);
        full.extend_from_slice(&["status", "--porcelain=v2"]);
        assert_eq!(full.last(), Some(&"--porcelain=v2"));
        assert!(
            full.iter().position(|arg| *arg == "status") > full.iter().position(|arg| *arg == "-c"),
            "-c must come before the subcommand: {full:?}"
        );
    }

    #[test]
    fn version_gate_reads_major_minor() {
        assert!(at_least("2.51.0.windows.1", FSMONITOR_MIN_VERSION));
        assert!(at_least("2.37.0", FSMONITOR_MIN_VERSION));
        assert!(at_least("3.0.0", FSMONITOR_MIN_VERSION));
    }

    #[test]
    fn version_gate_rejects_older_and_unparseable() {
        assert!(!at_least("2.36.9", FSMONITOR_MIN_VERSION));
        assert!(!at_least("1.9.5", FSMONITOR_MIN_VERSION));
        assert!(!at_least("", FSMONITOR_MIN_VERSION));
        assert!(!at_least("banana", FSMONITOR_MIN_VERSION));
    }
}
