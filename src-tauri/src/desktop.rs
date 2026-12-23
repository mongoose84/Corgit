//! Handing a folder or a file to the rest of a Linux desktop (SPEC.md §10):
//! *Open in Terminal*, *Reveal in File Manager*, *Open in VS Code* and *Open
//! Log Folder*.
//!
//! Windows has one answer to each of these and it lives beside the command that
//! asks (`lib.rs`). Linux has a different answer per desktop, so what is here is
//! mostly *which* program — and the rule that finding none is an error the user
//! sees, never a click that does nothing (§13).
//!
//! No shell anywhere, for the reason `program_on_path` in `lib.rs` gives: a
//! path can arrive in a repo someone cloned, and a shell would parse it.

use std::ffi::{OsStr, OsString};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// How a terminal is told where to start.
enum Dir {
    /// `--flag=<dir>`, one argument.
    Joined(&'static str),
    /// `--flag <dir>`, after these.
    After(&'static [&'static str]),
    /// `--flag <url>`, for one that reads the folder as a URL even when it is
    /// given a path. Ptyxis does: `C# projects` loses everything from the `#`,
    /// names no folder, and opens the user's home instead — reporting success.
    AfterAsUrl(&'static [&'static str]),
    /// It has no flag, or none worth trusting, and starts where it is spawned.
    Inherited,
}

/// Terminals worth looking for, in order.
///
/// `xdg-terminal-exec` first because it is not a terminal but the user's own
/// choice of one. `x-terminal-emulator` is Debian's older form of the same idea.
/// After those there is no choice to read, so it is the ones desktops ship,
/// then the ones people install.
///
/// The flags matter even though every process is also *spawned* in the folder:
/// GNOME's and KDE's terminals hand the request to an instance that is already
/// running, and that one's working directory is not ours.
const TERMINALS: [(&str, Dir); 16] = [
    ("xdg-terminal-exec", Dir::Inherited),
    ("x-terminal-emulator", Dir::Inherited),
    ("ptyxis", Dir::AfterAsUrl(&["--new-window", "-d"])),
    ("kgx", Dir::Joined("--working-directory=")),
    ("gnome-terminal", Dir::Joined("--working-directory=")),
    ("konsole", Dir::After(&["--workdir"])),
    ("xfce4-terminal", Dir::Joined("--working-directory=")),
    ("mate-terminal", Dir::Joined("--working-directory=")),
    ("tilix", Dir::Joined("--working-directory=")),
    ("ghostty", Dir::Joined("--working-directory=")),
    ("kitty", Dir::After(&["--directory"])),
    ("alacritty", Dir::After(&["--working-directory"])),
    ("wezterm", Dir::After(&["start", "--cwd"])),
    ("foot", Dir::Joined("--working-directory=")),
    ("urxvt", Dir::Inherited),
    ("xterm", Dir::Inherited),
];

/// VS Code's names on PATH: the packaged one, then the one Flatpak exports, then
/// the community build, which takes the same command line.
const EDITORS: [&str; 3] = ["code", "com.visualstudio.code", "codium"];

/// The first of `TERMINALS` that `find` can resolve, with its arguments. Takes
/// the lookup so the choice is testable on a machine with none of them.
fn terminal_for(dir: &Path, find: impl Fn(&str) -> Option<PathBuf>) -> Option<(PathBuf, Vec<OsString>)> {
    TERMINALS.iter().find_map(|(name, how)| {
        let program = find(name)?;
        let args = match how {
            Dir::Joined(flag) => {
                // Built as an `OsString`: a folder name need not be UTF-8 here.
                let mut arg = OsString::from(flag);
                arg.push(dir);
                vec![arg]
            }
            Dir::After(before) => {
                before.iter().map(OsString::from).chain([dir.as_os_str().to_owned()]).collect()
            }
            Dir::AfterAsUrl(before) => {
                let url = tauri::Url::from_file_path(dir).ok()?;
                before.iter().map(OsString::from).chain([url.as_str().into()]).collect()
            }
            Dir::Inherited => Vec::new(),
        };
        Some((program, args))
    })
}

pub fn open_terminal(dir: &Path) -> Result<(), String> {
    let (program, args) = terminal_for(dir, on_path).ok_or(
        "could not find a terminal — install one, or xdg-terminal-exec to choose which one opens",
    )?;
    launch(Command::new(program).args(args).current_dir(dir)).map_err(|err| format!("could not open a terminal: {err}"))
}

pub fn vscode() -> Result<PathBuf, String> {
    EDITORS.iter().find_map(|name| on_path(name)).ok_or_else(|| {
        "could not find VS Code — install it, and check that its `code` command is on PATH".to_string()
    })
}

/// Select a file in the file manager, or failing that open its folder.
///
/// `org.freedesktop.FileManager1` is the one interface Files, Dolphin, Nemo and
/// Thunar share for "show me this file"; `xdg-open` can only open things. It is
/// a D-Bus call rather than a spawn, so unlike everything else here it reports
/// back, and a desktop without it falls through to the folder.
///
/// Blocks for as long as the file manager takes to start, so not for an async
/// worker thread.
pub fn reveal(target: &Path) -> Result<(), String> {
    let Err(err) = show_item(target) else { return Ok(()) };
    log::info!("no file manager would select a file, opening its folder ({err})");
    open_folder(target.parent().unwrap_or(target))
}

fn show_item(target: &Path) -> Result<(), String> {
    /// A cold file manager takes a second or two. The limit is for one that
    /// never answers, which would otherwise mean no window and no fallback.
    const PATIENCE: Duration = Duration::from_secs(10);

    let uri = tauri::Url::from_file_path(target).map_err(|()| "not an absolute path".to_string())?;
    let show = || -> zbus::Result<()> {
        let bus = zbus::blocking::connection::Builder::session()?.method_timeout(PATIENCE).build()?;
        // The empty string is the startup id, which we have none of.
        bus.call_method(
            Some("org.freedesktop.FileManager1"),
            "/org/freedesktop/FileManager1",
            Some("org.freedesktop.FileManager1"),
            "ShowItems",
            &(vec![uri.as_str()], ""),
        )?;
        Ok(())
    };
    show().map_err(|err| err.to_string())
}

pub fn open_folder(dir: &Path) -> Result<(), String> {
    launch(Command::new("xdg-open").arg(dir)).map_err(|err| format!("could not open the folder: {err}"))
}

/// Start a program that outlives this call, and possibly Corgit.
///
/// Its own process group, so Ctrl+C in the terminal Corgit was started from
/// does not take the user's new terminal down too. And waited for, on a thread
/// that does nothing else: an exited child nobody waits for stays in the
/// process table for as long as Corgit runs. That wait is also the only way to
/// hear that `xdg-open` found nothing to open a folder with.
fn launch(command: &mut Command) -> std::io::Result<()> {
    let program = command.get_program().to_owned();
    let mut child =
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0).spawn()?;

    std::thread::spawn(move || match child.wait() {
        Ok(status) if !status.success() => log::warn!("{} ended with {status}", program.to_string_lossy()),
        _ => {}
    });
    Ok(())
}

fn on_path(name: &str) -> Option<PathBuf> {
    find_in(&std::env::var_os("PATH")?, name)
}

/// The execute bit is checked because PATH lookup checks it: a plain file of
/// the right name would be chosen here and then fail to spawn, hiding a working
/// one further along.
fn find_in(path: &OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path).map(|dir| dir.join(name)).find(|candidate| {
        candidate.metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chosen(installed: &[&str]) -> Option<(String, Vec<String>)> {
        let find = |name: &str| installed.contains(&name).then(|| PathBuf::from(name));
        let (program, args) = terminal_for(Path::new("/code/my C# repo"), find)?;
        let args = args.into_iter().map(|arg| arg.into_string().unwrap()).collect();
        Some((program.to_string_lossy().into_owned(), args))
    }

    /// The user's own choice beats every guess about what they might like.
    #[test]
    fn the_configured_terminal_wins() {
        assert_eq!(chosen(&["ptyxis", "xterm", "xdg-terminal-exec"]).unwrap().0, "xdg-terminal-exec");
        assert_eq!(chosen(&["xterm", "ptyxis"]).unwrap().0, "ptyxis");
        assert_eq!(chosen(&[]), None);
    }

    /// One of each spelling, and the space in the folder is the point: it has
    /// to arrive as part of one argument. The `#` is Ptyxis's.
    #[test]
    fn a_terminal_is_told_the_folder_the_way_it_understands() {
        assert_eq!(chosen(&["ptyxis"]).unwrap().1, ["--new-window", "-d", "file:///code/my%20C%23%20repo"]);
        assert_eq!(chosen(&["gnome-terminal"]).unwrap().1, ["--working-directory=/code/my C# repo"]);
        assert_eq!(chosen(&["konsole"]).unwrap().1, ["--workdir", "/code/my C# repo"]);
        assert!(chosen(&["xterm"]).unwrap().1.is_empty());
    }

    #[test]
    fn a_file_that_cannot_run_is_not_a_program() {
        let dir = std::env::temp_dir().join(format!("corgit-test-on-path-{}", std::process::id()));
        let (first, second) = (dir.join("first"), dir.join("second"));
        for (dir, mode) in [(&first, 0o644), (&second, 0o755)] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("code"), "").unwrap();
            std::fs::set_permissions(dir.join("code"), std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let path = std::env::join_paths([&first, &second]).unwrap();

        let found = find_in(&path, "code");
        let missing = find_in(&path, "codium");
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(found, Some(second.join("code")));
        assert_eq!(missing, None);
    }
}
