//! Which directories of `PATH` Corgit will take a program from.
//!
//! Absolute ones only. A relative entry — `.`, `./bin`, or the empty string a
//! stray separator leaves behind — means "wherever the process happens to be",
//! and what Corgit starts is mostly started *in* a repo. An entry like that
//! would let a folder someone unpacked supply its own `git` or `code` (§8.1:
//! not every repo under the root was put there deliberately).

use std::ffi::OsStr;
use std::path::PathBuf;

pub fn dirs(path: &OsStr) -> impl Iterator<Item = PathBuf> + '_ {
    std::env::split_paths(path).filter(|dir| dir.is_absolute())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_entry_is_never_searched() {
        let absolute = std::env::temp_dir();
        let entries = [PathBuf::from("."), PathBuf::from(""), PathBuf::from("bin"), absolute.clone()];
        let path = std::env::join_paths(entries).unwrap();

        assert_eq!(dirs(&path).collect::<Vec<_>>(), [absolute]);
    }
}
