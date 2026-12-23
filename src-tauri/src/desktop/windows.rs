//! The Windows half of `desktop` (SPEC.md §10).

use std::ffi::OsString;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::searchpath;

/// VS Code's Windows entry point is `code.cmd`, a shim, and Windows does not
/// walk PATHEXT for a bare child process the way a shell does — so the name
/// has to be resolved before spawning. This used to hand it to `cmd /C`
/// instead, which resolved it by putting a shell between Corgit and these
/// arguments; see `program_on_path` for why that was not survivable.
///
/// A missing VS Code is an error rather than a spawn that succeeds and does
/// nothing: `cmd` exists whether or not `code` does, so the old form reported
/// success and left the user looking at a window that never opened — precisely
/// what §13 forbids, and what `openInVSCode`'s own error handling in
/// `repos.svelte.ts` was already written to catch.
pub fn start_vscode(args: &[OsString]) -> Result<(), String> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let program = program_on_path("code").ok_or_else(|| {
        "could not find VS Code — install it, or re-run its installer with \
         \"Add to PATH\" ticked"
            .to_string()
    })?;
    Command::new(program)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("could not launch VS Code: {err}"))
}

/// Unlike every git spawn, this one is meant to leave a visible window behind,
/// so `CREATE_NO_WINDOW` is deliberately never set here.
pub fn open_terminal(dir: &Path) -> Result<(), String> {
    let mut command = match windows_terminal_on_path() {
        // `wt -d <path>` opens straight into the repo; no separate `cd`.
        Some(wt) => {
            let mut command = Command::new(wt);
            command.arg("-d").arg(dir);
            command
        }
        None => {
            let mut command = Command::new("cmd");
            command.arg("/K").current_dir(dir);
            command
        }
    };

    command.spawn().map(|_| ()).map_err(|err| format!("could not open a terminal: {err}"))
}

/// `git status` reports paths with forward slashes on every platform, so
/// joining one onto a Windows root leaves `C:\repo/src/file.rs`. Everything
/// that *opens* a path takes that as-is — `Path::exists` and VS Code
/// both do — but `explorer` does not open its argument, it parses it, and one
/// forward slash makes it give up and show the user's home folder instead.
/// That is the same silent wrong-window failure this pair already guards
/// against for missing files, arriving by another route, so the separators are
/// flipped here rather than at the join: explorer is the only thing that cares.
fn explorer_arg(path: &Path) -> String {
    path.display().to_string().replace('/', "\\")
}

/// `explorer /select,<file>` opens the containing folder with the file
/// highlighted. The argument is written raw because explorer parses its own
/// command line rather than reading argv: Rust's quoting would hand it
/// `"/select,C:\a b\f.txt"` as a single quoted token, which it takes for a
/// folder name and gives up on. Quoting the path alone is the form it does
/// understand.
pub fn reveal(target: &Path) -> Result<(), String> {
    // `explorer` exits non-zero even when it succeeds, so spawning is the only
    // thing worth checking, here and in `open_folder`.
    Command::new("explorer")
        .raw_arg(format!("/select,\"{}\"", explorer_arg(target)))
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("could not open File Explorer: {err}"))
}

pub fn open_folder(dir: &Path) -> Result<(), String> {
    // Same separator trap as `reveal`, and the fallback path is the
    // one most likely to carry a slash: it is an ancestor of a git-reported
    // path. Explorer takes a mixed-separator folder to mean Documents.
    Command::new("explorer")
        .arg(explorer_arg(dir))
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("could not open the folder: {err}"))
}

/// Resolve a bare program name against `PATH` the way a shell would, trying
/// each `PATHEXT` extension in turn.
///
/// This exists so VS Code is spawned *directly* rather than through
/// `cmd /C code`, which is what *Open in VS Code* used to do. cmd re-parses the
/// command line it is handed, and Rust quotes an argument only when it
/// contains a space or a tab — so a repo folder or a file named `build&deploy`
/// reached cmd unquoted and the `&` in it started a second command. `&`, `|`,
/// `^`, `<` and `>` are all legal in Windows filenames, and the name can
/// arrive in a repo someone cloned, which made a right-click on a file row
/// enough to run it. Resolving the shim here takes the shell out of the path
/// entirely, which is the only fix that holds: no amount of quoting survives
/// a second parser with different rules.
///
/// Spawning the resolved `.cmd` is then safe on its own terms — CVE-2024-24576
/// is this same hazard from the other direction, and std has escaped a batch
/// file's arguments since Rust 1.77.2, well under the floor in Cargo.toml.
fn program_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let extensions = path_extensions(std::env::var("PATHEXT").ok().as_deref());

    for dir in searchpath::dirs(&path) {
        for extension in &extensions {
            let candidate = dir.join(format!("{name}{extension}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// The extensions Windows tries for a bare program name, in the order its
/// shell tries them. Read from `PATHEXT` rather than hard-coded so a machine
/// that has added one still resolves it, falling back to the documented
/// default that every Windows install has shipped since NT.
///
/// `.CMD` is the entry that matters and the reason this is not simply
/// `[".EXE"]`: VS Code's Windows entry point is `code.cmd`. A resolver that
/// missed it would leave *Open in VS Code* permanently unavailable, which is
/// the failure this whole change was made to stop having a silent version of.
///
/// Takes the value rather than reading the environment so the list is testable
/// without setting a process-wide variable.
fn path_extensions(pathext: Option<&str>) -> Vec<String> {
    const DEFAULT: &str = ".COM;.EXE;.BAT;.CMD";

    pathext
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT)
        .split(';')
        .map(str::trim)
        .filter(|extension| !extension.is_empty())
        .map(str::to_string)
        .collect()
}

fn windows_terminal_on_path() -> Option<PathBuf> {
    searchpath::dirs(&std::env::var_os("PATH")?)
        .map(|dir| dir.join("wt.exe"))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole point of `explorer_arg`: a repo-relative path off `git status`
    /// joined onto a Windows root is mixed-separator, and explorer answers that
    /// by opening the home folder rather than failing.
    #[test]
    fn explorer_arg_flips_git_slashes() {
        let target = PathBuf::from(r"C:\dev\corgit").join("src/lib/repos.svelte.ts");
        assert_eq!(explorer_arg(&target), r"C:\dev\corgit\src\lib\repos.svelte.ts");
    }

    /// The reason `program_on_path` reads `PATHEXT` at all. VS Code's entry
    /// point is `code.cmd`, so an extension list without `.CMD` resolves
    /// nothing and *Open in VS Code* is dead on every machine — a failure with
    /// no symptom other than the feature never working.
    #[test]
    fn the_extension_list_can_always_find_a_cmd_shim() {
        for pathext in [None, Some(""), Some("   "), Some(".COM;.EXE;.BAT;.CMD")] {
            let extensions = path_extensions(pathext);
            assert!(
                extensions.iter().any(|extension| extension.eq_ignore_ascii_case(".cmd")),
                "{pathext:?} resolved to {extensions:?}, which cannot find code.cmd"
            );
        }
    }

    /// Order is the machine's to decide, not ours: `PATHEXT` is what the shell
    /// would try first, and a resolver that reordered it could pick a
    /// different program than the one the user gets by typing the name.
    #[test]
    fn the_extension_list_keeps_the_order_pathext_gave() {
        assert_eq!(path_extensions(Some(".CMD;.EXE")), [".CMD", ".EXE"]);
        assert_eq!(path_extensions(Some(".EXE;.CMD")), [".EXE", ".CMD"]);
    }

    /// A real `PATHEXT` picks up debris — a trailing separator from an
    /// installer that appended carelessly, spaces from one that used a GUI.
    /// An empty entry would build the bare name `code`, which is the one
    /// candidate Windows will not execute.
    #[test]
    fn the_extension_list_drops_blank_entries_and_surrounding_space() {
        assert_eq!(path_extensions(Some(".EXE; .CMD ;;")), [".EXE", ".CMD"]);
    }
}
