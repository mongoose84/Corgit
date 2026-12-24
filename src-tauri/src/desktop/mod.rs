//! Handing a folder or a file to the rest of the desktop (SPEC.md §10): *Open
//! in Terminal*, *Reveal in File Manager*, *Open in VS Code* and *Open Log
//! Folder*.
//!
//! One module per platform, each with the same four functions, so a command in
//! `lib.rs` never asks which platform it is on and a platform missing one of
//! them does not compile. What is the same everywhere is here.
//!
//! Two rules hold on both sides. Finding no program is an error the user sees,
//! never a click that does nothing (§13). And no shell, ever: a path can arrive
//! in a repo someone cloned, and a shell would parse it — see
//! `program_on_path` in `windows.rs` for the version of this that did.

use std::ffi::OsString;
use std::path::Path;

#[cfg(not(windows))]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(not(windows))]
use linux as platform;
#[cfg(windows)]
use windows as platform;

pub use platform::{open_folder, open_terminal, reveal};

/// Opens the repo, and one of its files as well when there is one (§5.4).
pub fn open_vscode(repo: &Path, file: Option<&Path>, line: Option<u32>) -> Result<(), String> {
    platform::start_vscode(&vscode_args(repo, file, line))
}

/// The folder always goes first so VS Code opens it as the workspace, because a
/// lone file argument gives a window with no repo around it — no source
/// control, no search, which is the context that made opening VS Code worth
/// offering. `-g <file>:<line>` lands on the first change rather than at the
/// top of the file.
///
/// Built as `OsString`s: off Windows a file name need not be UTF-8.
fn vscode_args(repo: &Path, file: Option<&Path>, line: Option<u32>) -> Vec<OsString> {
    let mut args = vec![repo.as_os_str().to_owned()];
    if let Some(file) = file {
        let mut target = file.as_os_str().to_owned();
        if let Some(line) = line {
            target.push(format!(":{line}"));
        }
        args.extend(["-g".into(), target]);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vscode_gets_the_repo_first_and_the_file_as_one_argument() {
        let (repo, file) = (Path::new("/code/my repo"), Path::new("/code/my repo/a b.rs"));

        assert_eq!(vscode_args(repo, None, None), ["/code/my repo"]);
        assert_eq!(vscode_args(repo, Some(file), None), ["/code/my repo", "-g", "/code/my repo/a b.rs"]);
        assert_eq!(vscode_args(repo, Some(file), Some(7)), ["/code/my repo", "-g", "/code/my repo/a b.rs:7"]);
    }
}
