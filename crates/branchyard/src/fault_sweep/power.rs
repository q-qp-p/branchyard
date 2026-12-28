//! The power goes, below the file system: after the `n`th durable commit
//! every process stops, and each file is back to what its last `fsync` left,
//! empty if there was none. A preloaded shim (`synced.c`) keeps those copies.
//!
//! The model is the worst that a journaling file system may do to data that
//! was not synced. Names are kept: a created, renamed or removed directory
//! entry survives, so an unsynced directory is not tried here.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt as _;

use super::*;

/// The shim, built once per test process.
fn shim() -> &'static Path {
    static SHIM: std::sync::OnceLock<Scratch> = std::sync::OnceLock::new();
    static LIB: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    LIB.get_or_init(|| {
        let dir = SHIM.get_or_init(|| Scratch::new("synced"));
        std::fs::write(dir.join("synced.c"), include_str!("synced.c")).unwrap();
        let built = Command::new("cc")
            .args([
                "-shared",
                "-fPIC",
                "-O1",
                "-o",
                "synced.so",
                "synced.c",
                "-ldl",
            ])
            .current_dir(dir.path())
            .status()
            .expect("the power sweep builds its shim with cc");
        assert!(built.success(), "cc synced.c: {built}");
        dir.join("synced.so")
    })
}

fn files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            files(&entry.path(), found);
        } else if kind.is_file() {
            found.push(entry.path());
        }
    }
}

impl Trial {
    fn synced(&self) -> PathBuf {
        self.path("synced")
    }

    fn files(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        files(&self.root(), &mut found);
        found
    }

    /// Everything there is now has long been on the disk.
    fn settled(&self) {
        std::fs::create_dir(self.synced()).unwrap();
        for file in self.files() {
            let ino = std::fs::metadata(&file).unwrap().ino();
            std::fs::copy(&file, self.synced().join(ino.to_string())).unwrap();
        }
    }

    /// Stop what the engine started and outlived it.
    fn stop_all(&self) {
        let here = self.root().canonicalize().unwrap();
        wait::until("everything the engine started is gone", || {
            let mut left = false;
            for entry in std::fs::read_dir("/proc").unwrap().flatten() {
                let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
                    continue;
                };
                let cwd = std::fs::read_link(entry.path().join("cwd"));
                if cwd.is_ok_and(|cwd| cwd.starts_with(&here)) {
                    left = true;
                    let _gone = Command::new("kill").args(["-9", &pid.to_string()]).output();
                }
            }
            !left
        });
    }

    /// What a machine that lost its power finds at its next boot.
    fn cut_power(&self) {
        self.stop_all();
        let mut done = HashSet::new();
        for file in self.files() {
            if file.to_string_lossy().ends_with("-shm") {
                std::fs::remove_file(&file).unwrap();
                continue;
            }
            let meta = std::fs::metadata(&file).unwrap();
            if !done.insert(meta.ino()) {
                continue;
            }
            // Never synced: nothing of it was kept.
            let synced = self.synced().join(meta.ino().to_string());
            let kept = match synced.exists() {
                true => std::fs::read(synced).unwrap(),
                false => Vec::new(),
            };
            if std::fs::read(&file).unwrap() == kept {
                continue;
            }
            let (mode, modified) = (meta.permissions(), meta.modified().unwrap());
            script_mode(&file, 0o600);
            let written = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
            written.set_len(0).unwrap();
            std::io::Write::write_all(&mut &written, &kept).unwrap();
            // The file system's journal has the time of the last write.
            written.set_modified(modified).unwrap();
            std::fs::set_permissions(&file, mode).unwrap();
        }
        // Git wrote its indexes before the machine started.
        for index in self.files() {
            if index.ends_with("index") {
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&index)
                    .unwrap();
                let old = Duration::from_secs(3650 * 86400);
                let written = file.metadata().unwrap().modified().unwrap();
                file.set_modified(written - old).unwrap();
            }
        }
        // The engine's lease runs out while the machine starts.
        let state = self.root().join(".branchyard/state.db");
        if std::fs::metadata(&state).is_ok_and(|m| m.len() > 0) {
            rusqlite::Connection::open(&state)
                .and_then(|db| {
                    db.execute(
                        "UPDATE leases SET expires_ms = 1, \
                         host = substr(host, 1, instr(host, '/')) || 'before' \
                         WHERE owner IS NOT NULL",
                        [],
                    )
                })
                .unwrap();
        }
    }
}

fn script_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn sweep_power(act: Act, least: usize) {
    sweep(&format!("power lost in {act:?}"), least, |n| {
        let trial = Trial::ready_for(act, None);
        trial.settled();
        let status = trial
            .command(act, Some(Fault::Commit("after", n)))
            .env("LD_PRELOAD", shim())
            .env("BY_SYNCED", trial.synced())
            .status()
            .unwrap();
        if !trial.fired() {
            return (
                !status.success(),
                check(status.success(), || format!("no fault: {status}")),
            );
        }
        trial.cut_power();
        let judged = trial
            .judged(act)
            .and_then(|()| trial.sound())
            .map_err(|why| format!("{why} (child: {status})"));
        (true, judged)
    });
}

impl Trial {
    /// Git finds every object it names, and no file was taken for empty.
    fn sound(&self) -> Result<(), String> {
        let fsck = branchyard_support::child::git_command()
            .args(["fsck", "--connectivity-only", "--no-dangling"])
            .current_dir(self.root())
            .output()
            .map_err(|e| format!("git fsck: {e}"))?;
        check(fsck.status.success(), || {
            format!("git fsck: {}", String::from_utf8_lossy(&fsck.stderr))
        })?;
        for blob in self.git(&["ls-tree", "-r", "--long", "main"]).lines() {
            check(blob.split_whitespace().nth(3) != Some("0"), || {
                format!("main has an emptied file: {blob}")
            })?;
        }
        Ok(())
    }
}

#[test]
fn a_turn_survives_a_power_cut_after_every_commit() {
    sweep_power(Act::Run, 25);
}

#[test]
fn a_second_turn_survives_a_power_cut_after_every_commit() {
    sweep_power(Act::Send, 15);
}

#[test]
fn a_merge_survives_a_power_cut_after_every_commit() {
    sweep_power(Act::Merge, 4);
}
