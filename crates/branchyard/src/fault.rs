//! Faults at the store's commits, for `fault_sweep`: compiled into this
//! crate's unit tests only, so no shipped binary can be told to fail.
//!
//! `BY_FAULT=<mode>:<n>` in a child process's environment arms one fault at
//! its `n`th transaction, counting from 1:
//!
//! - `before`: the process dies before the commit, which is rolled back.
//! - `after`: it dies once the commit is durable.
//! - `fail`: that commit fails, as on a full disk, and later ones succeed.
//! - `fail-from`: that commit and every later one fail.
//! - `pause`: once the commit is durable, the process creates
//!   `<BY_FAULT_AT>.reached` and waits for `<BY_FAULT_AT>.go`, so another
//!   engine can run in between.
//! - `pause-read`: as `pause`, once the `n`th read of a record is back:
//!   what it read may be out of date when the engine goes on.
//! - `lost`: that commit is durable and the engine is told that it failed,
//!   as when a database server's answer is lost with the connection.
//! - `count`: nothing fails; [`synced`] says how many there were.
//!
//! With `BY_FAULT_AT` set, a fault that fires leaves `<BY_FAULT_AT>.fired`:
//! a sweep that never reached its point tested nothing, and must say so.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;

use crate::Error;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Before,
    After,
    Fail,
    FailFrom,
    Pause,
    PauseRead,
    Lost,
    Count,
}

struct Armed {
    mode: Mode,
    at: u64,
}

fn armed() -> Option<&'static Armed> {
    static ARMED: OnceLock<Option<Armed>> = OnceLock::new();
    ARMED
        .get_or_init(|| {
            let spec = std::env::var("BY_FAULT").ok()?;
            let (mode, at) = spec.split_once(':').expect("BY_FAULT is mode:n");
            let mode = match mode {
                "before" => Mode::Before,
                "after" => Mode::After,
                "fail" => Mode::Fail,
                "fail-from" => Mode::FailFrom,
                "pause" => Mode::Pause,
                "pause-read" => Mode::PauseRead,
                "lost" => Mode::Lost,
                "count" => Mode::Count,
                other => panic!("unknown BY_FAULT mode {other}"),
            };
            Some(Armed {
                mode,
                at: at.parse().expect("BY_FAULT's number"),
            })
        })
        .as_ref()
}

fn marker(suffix: &str) -> Option<PathBuf> {
    let mut path = std::env::var_os("BY_FAULT_AT")?;
    path.push(suffix);
    Some(path.into())
}

fn fired() {
    if let Some(path) = marker(".fired") {
        std::fs::write(path, "").expect("write the fired marker");
    }
}

static COMMITS: AtomicU64 = AtomicU64::new(0);

static SYNCED: AtomicU64 = AtomicU64::new(0);

/// The transactions this process waited to reach the disk, counted only
/// while a fault is armed. A lease's renewals are not among them, so the
/// count does not depend on how long a turn took.
pub(crate) fn synced() -> u64 {
    SYNCED.load(Ordering::SeqCst)
}

/// A commit [`synced`] counted was a lease's renewal.
pub(crate) fn renewed() {
    if armed().is_some() {
        SYNCED.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Called with a transaction's work done and not committed; its number.
/// `full` is whether the commit waits for the disk.
pub(crate) fn before_commit(full: bool) -> Result<u64, Error> {
    let Some(armed) = armed() else {
        return Ok(0);
    };
    SYNCED.fetch_add(u64::from(full), Ordering::SeqCst);
    let n = COMMITS.fetch_add(1, Ordering::SeqCst) + 1;
    if armed.mode == Mode::Before && n == armed.at {
        fired();
        std::process::abort();
    }
    if (armed.mode == Mode::Fail && n == armed.at)
        || (armed.mode == Mode::FailFrom && n >= armed.at)
    {
        fired();
        return Err(Error::State("commit: database or disk is full".into()));
    }
    Ok(n)
}

static STRUCK: AtomicBool = AtomicBool::new(false);

/// Called once transaction `n` is durable: the fault strikes the first from
/// its number on, since one that lost a conflict had a number and is tried
/// again under the next.
pub(crate) fn after_commit(n: u64) -> Result<(), Error> {
    let Some(armed) = armed().filter(|armed| {
        n >= armed.at
            && matches!(armed.mode, Mode::After | Mode::Pause | Mode::Lost)
            && !STRUCK.swap(true, Ordering::SeqCst)
    }) else {
        return Ok(());
    };
    match armed.mode {
        Mode::After => {
            fired();
            std::process::abort();
        }
        Mode::Pause => pause(),
        Mode::Lost => {
            fired();
            return Err(Error::State("commit: connection closed".into()));
        }
        _ => {}
    }
    Ok(())
}

static READS: AtomicU64 = AtomicU64::new(0);

/// Called with a record read from the store and not used yet.
pub(crate) fn after_read() {
    if let Some(armed) = armed().filter(|armed| armed.mode == Mode::PauseRead) {
        if READS.fetch_add(1, Ordering::SeqCst) + 1 == armed.at {
            pause();
        }
    }
}

fn pause() {
    fired();
    let (Some(reached), Some(go)) = (marker(".reached"), marker(".go")) else {
        panic!("a pause needs BY_FAULT_AT");
    };
    std::fs::write(reached, "").expect("write the reached marker");
    branchyard_testkit::wait::until("the paused engine is let go", || go.exists());
}
