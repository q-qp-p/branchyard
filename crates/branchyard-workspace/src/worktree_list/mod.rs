//! What `git worktree list --porcelain -z` says, read from its bytes alone.
//!
//! Attributes end in NUL and are `name` or `name value`; an entry begins
//! with `worktree` and ends with an empty attribute. The text is bytes: a
//! path is whatever the file system holds, and one entry that is not UTF-8
//! (a worktree somebody else made) must not hide the others.
//!
//! This file has no dependency on the rest of the crate, because the fuzz
//! target `worktrees` (`fuzz/`) compiles it as it is.

use std::path::PathBuf;

#[cfg(any(test, fuzzing))]
pub(crate) mod properties;

/// One entry of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorktreeEntry {
    pub path: PathBuf,
    /// The full ref checked out; `None` when HEAD is detached, and when the
    /// ref's name is not UTF-8, which no name Branchyard uses is.
    pub branch: Option<String>,
    pub bare: bool,
    pub prunable: bool,
}

/// The entries of `out`, or what is wrong with it.
pub(crate) fn parse(out: &[u8]) -> Result<Vec<WorktreeEntry>, String> {
    let mut entries = Vec::new();
    let mut current: Option<WorktreeEntry> = None;
    for field in out.split(|b| *b == 0) {
        if field.is_empty() {
            entries.extend(current.take());
            continue;
        }
        let (key, value) = match field.iter().position(|b| *b == b' ') {
            Some(at) => (&field[..at], &field[at + 1..]),
            None => (field, &field[field.len()..]),
        };
        if key == b"worktree" {
            entries.extend(current.take());
            if value.is_empty() {
                return Err("a worktree without a path".into());
            }
            current = Some(WorktreeEntry {
                path: path(value)?,
                branch: None,
                bare: false,
                prunable: false,
            });
            continue;
        }
        let Some(entry) = current.as_mut() else {
            return Err(format!(
                "worktree field before path: {}",
                field.escape_ascii()
            ));
        };
        match key {
            b"branch" => entry.branch = String::from_utf8(value.to_vec()).ok(),
            b"bare" => entry.bare = true,
            b"prunable" => entry.prunable = true,
            _ => {}
        }
    }
    entries.extend(current);
    Ok(entries)
}

#[cfg(unix)]
fn path(bytes: &[u8]) -> Result<PathBuf, String> {
    use std::os::unix::ffi::OsStrExt as _;
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

#[cfg(not(unix))]
fn path(bytes: &[u8]) -> Result<PathBuf, String> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(PathBuf::from(text)),
        Err(e) => Err(format!("a path: {e}")),
    }
}
