//! A fault at every step of a branch's life, one at a time.
//!
//! A child process runs the real engine, with the fake agent, on a real
//! repository: a turn, or a merge. One fault is armed in it, at its `n`th
//! store commit (`crate::fault`) or its `n`th `git` call (a stand-in `git`
//! first on its `PATH`), and `n` runs over every one there is. After each,
//! this process opens the repository as the next `by` command would, and the
//! same oracle judges what it finds, whatever the fault was:
//!
//! - recovery settles the branch, submits nothing, and has nothing left to
//!   do when it runs again;
//! - the record agrees with its log (rule P1 of `docs/durability-contract.md`);
//! - the way on that the branch itself offers works: it is absent and its
//!   name is free, or it has the work, or `--retry` runs its prompt;
//! - merging it leaves the target with exactly the tree a run without a
//!   fault leaves, integrated once, in a repository `git fsck` accepts.
//!
//! The same points are where a second engine is let in: with the first held
//! at each one, the other recovers, cancels, merges or removes, and the end
//! must still be one that some order of the two explains.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use branchyard_support::LockExt as _;
use branchyard_testkit::{wait, Scratch};

use crate::{BranchStatus, Error, Policy, TaskOptions, Yard};

const NAME: &str = "swept";

/// Trials at once in one test: each is mostly waiting on processes.
const WORKERS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    /// The branch's first turn.
    Run,
    /// Its second.
    Send,
    /// Its merge after one turn.
    Merge,
    /// What a second engine does to it ([`sweep_pairs`]).
    Cancel,
    Remove,
}

impl Act {
    fn name(self) -> &'static str {
        match self {
            Act::Run => "run",
            Act::Send => "send",
            Act::Merge => "merge",
            Act::Cancel => "cancel",
            Act::Remove => "remove",
        }
    }

    /// The prompt of the turn the branch must have run in the end.
    fn prompt(self) -> &'static str {
        match self {
            Act::Run | Act::Merge | Act::Cancel | Act::Remove => "WRITE made.txt=one",
            Act::Send => "WRITE second.txt=two",
        }
    }

    /// The file that turn makes, and the tree every trial must end with.
    fn makes(self) -> (&'static str, &'static str) {
        match self {
            Act::Run | Act::Merge | Act::Cancel | Act::Remove => ("made.txt", "kept.txt made.txt"),
            Act::Send => ("second.txt", "kept.txt made.txt second.txt"),
        }
    }
}

/// One armed fault.
#[derive(Clone, Copy, Debug)]
enum Fault {
    Commit(&'static str, usize),
    Git(&'static str, usize),
}

struct Trial {
    scratch: Scratch,
}

/// The stand-in `git`: counts the engine's calls and acts at the `n`th.
/// `torn` is a machine that stopped while a worktree was being checked out:
/// registered, locked as git locks one it is still making, and with only
/// part of its files.
const GIT_SHIM: &str = r#"#!/bin/sh
echo "$*" >> "$BY_GIT_LOG"
n=$(wc -l < "$BY_GIT_LOG")
if [ "${BY_GIT_FAULT#*:}" = "$((n))" ]; then
    : > "$BY_FAULT_AT.fired"
    case "$BY_GIT_FAULT" in
        before:*) kill -9 $PPID; exit 137 ;;
        after:*) "$BY_REAL_GIT" "$@"; kill -9 $PPID; exit 137 ;;
        fail:*) echo "fatal: unable to write new index file" >&2; exit 128 ;;
        pause:*)
            : > "$BY_FAULT_AT.reached"
            while [ ! -e "$BY_FAULT_AT.go" ]; do sleep 0.02; done ;;
    esac
fi
case "$BY_GIT_FAULT $*" in
    "torn worktree add "*|"torn "*" worktree add "*)
        : > "$BY_FAULT_AT.fired"
        "$BY_REAL_GIT" "$@"
        rm -f .branchyard/worktrees/*/kept.txt
        "$BY_REAL_GIT" worktree lock --reason initializing .branchyard/worktrees/*
        kill -9 $PPID
        exit 137 ;;
esac
exec "$BY_REAL_GIT" "$@"
"#;

fn on_path(program: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
        .unwrap()
}

fn script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

impl Trial {
    fn new() -> Trial {
        let scratch = Scratch::new("sweep");
        let trial = Trial { scratch };
        std::fs::create_dir_all(trial.root()).unwrap();
        std::fs::create_dir_all(trial.path("bin")).unwrap();
        trial.git(&["init", "-q", "-b", "main"]);
        for (key, value) in [
            ("user.name", "Test"),
            ("user.email", "test@localhost"),
            ("commit.gpgsign", "false"),
        ] {
            trial.git(&["config", key, value]);
        }
        std::fs::write(trial.root().join("kept.txt"), "kept\n").unwrap();
        trial.git(&["add", "."]);
        trial.git(&["commit", "-q", "-m", "initial"]);
        script(&trial.path("bin/git"), GIT_SHIM);
        // Who starts a harness, so one that recovery started is seen.
        std::fs::write(trial.path("spawned"), "").unwrap();
        script(
            &trial.path("agent"),
            &format!(
                "#!/bin/sh\necho $PPID >> '{}'\nexec '{}' \"$@\"\n",
                trial.path("spawned").display(),
                branchyard_testkit::fake_agent_here().display()
            ),
        );
        trial
    }

    fn path(&self, name: &str) -> PathBuf {
        self.scratch.join(name)
    }

    fn root(&self) -> PathBuf {
        self.path("repo")
    }

    fn git(&self, args: &[&str]) -> String {
        let out = branchyard_support::child::git_command()
            .args(args)
            .current_dir(self.root())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn command(&self, act: Act, fault: Option<Fault>) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        let mut path = vec![self.path("bin")];
        path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        command
            .args([
                "fault_sweep::engine_child",
                "--exact",
                "--ignored",
                "--test-threads=1",
            ])
            .env("BY_SWEEP_ROOT", self.root())
            .env("BY_SWEEP_ACT", act.name())
            .env("BY_SWEEP_AGENT", self.path("agent"))
            .env("BY_REAL_GIT", on_path("git"))
            .env("BY_GIT_LOG", self.path("git.log"))
            .env("BY_FAULT_AT", self.path("fault"))
            .env("PATH", std::env::join_paths(path).unwrap())
            .env_remove("BY_FAULT")
            .env("BY_GIT_FAULT", "none")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match fault {
            Some(Fault::Commit(mode, at)) => command.env("BY_FAULT", format!("{mode}:{at}")),
            Some(Fault::Git("torn", _)) => command.env("BY_GIT_FAULT", "torn"),
            Some(Fault::Git(mode, at)) => command.env("BY_GIT_FAULT", format!("{mode}:{at}")),
            // Past every commit: it counts and never fires.
            None => &mut command,
        };
        command
    }

    fn act(&self, act: Act, fault: Option<Fault>) -> ExitStatus {
        self.command(act, fault).status().unwrap()
    }

    fn fired(&self) -> bool {
        self.path("fault.fired").exists()
    }

    /// Harnesses this process started, rather than the engine under test.
    fn started_here(&self) -> usize {
        let here = std::process::id().to_string();
        std::fs::read_to_string(self.path("spawned"))
            .unwrap()
            .lines()
            .filter(|pid| *pid == here)
            .count()
    }

    fn yard(&self) -> Result<Yard, String> {
        Yard::open(self.root()).map_err(|e| format!("the repository does not open: {e}"))
    }

    fn options(&self) -> TaskOptions {
        options(&self.path("agent"))
    }

    /// What the module's documentation says, or what is wrong.
    fn judge(&self, act: Act) -> Result<(), String> {
        let yard = self.yard()?;
        let again = yard.recover().map_err(|e| format!("recover: {e}"))?;
        check(again.is_empty(), || format!("recovered twice: {again:?}"))?;
        check(self.started_here() == 0, || "recovery ran a turn".into())?;
        agrees(&yard)?;
        let info = match yard.branch(NAME) {
            Ok(branch) => Some(branch.info().clone()),
            Err(Error::UnknownBranch(_)) => None,
            Err(error) => return Err(format!("inspect: {error}")),
        };
        let before = info.as_ref().map(|i| i.status.clone());
        // `failed` says that nothing ran. Once the prompt reached the harness
        // the turn is lost or it ended, and is never called failed.
        if let Some(status @ BranchStatus::Failed { .. }) = before.as_ref().filter(|s| !unsaved(s))
        {
            let events = yard.branch(NAME).and_then(|branch| branch.events());
            let asked =
                |e: &&crate::RecordedEvent| matches!(e.activity, crate::Activity::Prompt(_));
            let prompts = events.map_err(|e| format!("events: {e}"))?;
            let prompts = prompts.iter().filter(asked).count();
            let earlier = usize::from(act != Act::Run);
            check(prompts <= earlier, || {
                format!("{status:?}, though its prompt was submitted")
            })?;
        }
        let (made, _) = act.makes();
        let has = |commit: &str| {
            let tree = self.git(&["ls-tree", "-r", "--name-only", commit]);
            tree.lines().any(|path| path == made)
        };
        let way_on = match &info {
            None => run(&yard, &self.path("agent")).map(|_| ()),
            Some(info) if matches!(info.status, BranchStatus::Merged { .. }) => Ok(()),
            // A turn cut off may have been killed halfway through a write, so
            // only a turn that ended is taken at its candidate's word.
            Some(info)
                if info.status == BranchStatus::Ready
                    && info.candidate.as_ref().is_some_and(|c| has(&c.commit)) =>
            {
                Ok(())
            }
            Some(info) if info.status == BranchStatus::Running => {
                return Err("still running once recovered".into())
            }
            Some(_) => yard.branch(NAME).and_then(|branch| {
                let prompt = match branch.retry_prompt() {
                    Ok(prompt) if prompt == act.prompt() => prompt,
                    Ok(other) => {
                        return Err(Error::State(format!("--retry would run {other:?}")));
                    }
                    // Stopped before anything recorded that it was asked for:
                    // the branch is as its first turn left it.
                    Err(_) if act == Act::Send && before == Some(BranchStatus::Ready) => {
                        act.prompt().to_owned()
                    }
                    // The turn ran and its work could not be committed: it is
                    // in the worktree, for the next turn's snapshot.
                    Err(_) if before.as_ref().is_some_and(unsaved) => act.prompt().to_owned(),
                    Err(error) => return Err(error),
                };
                branch.send(&prompt, self.options()).map(|_| ())
            }),
        };
        way_on.map_err(|e| format!("no way on from {before:?}: {e}"))?;
        if matches!(before, None | Some(BranchStatus::Interrupted)) {
            check(self.started_here() == 1, || {
                "the turn did not run here".into()
            })?;
        }
        if !matches!(before, Some(BranchStatus::Merged { .. })) {
            match yard.merge(NAME, "main") {
                Ok(_) | Err(Error::AlreadyMerged { .. }) => {}
                Err(error) => return Err(format!("merge from {before:?}: {error}")),
            }
        }
        agrees(&yard)?;
        self.whole(act, &yard, before)
    }

    /// What two engines left is a state some order of the two explains.
    fn explained(&self, first: Act, one: bool, second: Act, two: bool) -> Result<(), String> {
        let yard = self.yard()?;
        let left = yard.recover().map_err(|e| format!("recover: {e}"))?;
        check(left.is_empty(), || format!("recovered twice: {left:?}"))?;
        agrees(&yard)?;
        self.git(&["fsck", "--no-dangling"]);
        let on_main = self.git(&["ls-tree", "-r", "--name-only", "main"]);
        let merged = on_main.lines().any(|path| path == "made.txt");
        let integrated = self.git(&["log", "--format=%H", "--first-parent", "main"]);
        let integrated = integrated.lines().count() - 1;
        check(integrated == usize::from(merged), || {
            format!("integrated {integrated} times")
        })?;
        let did = |act: Act| (first == act && one) || (second == act && two);
        check(!did(Act::Merge) || merged, || {
            "a merge that succeeded is not on main".into()
        })?;
        let refs = self.git(&["branch", "--list", "by/swept"]);
        let worktree = self.root().join(".branchyard/worktrees").join(NAME);
        match yard.branch(NAME) {
            Err(Error::UnknownBranch(_)) => {
                check(did(Act::Remove), || "the branch vanished".into())?;
                // Removing a merged branch keeps its git branch.
                check(refs.is_empty() || merged, || {
                    format!("removed, but git has {refs}")
                })?;
                check(!worktree.exists(), || {
                    "removed, but its worktree is there".into()
                })
            }
            Err(error) => Err(format!("inspect: {error}")),
            Ok(branch) => {
                let status = branch.info().status.clone();
                check(!did(Act::Remove), || {
                    format!("removed, but still {status:?}")
                })?;
                check(status != BranchStatus::Running, || "left running".into())?;
                check(!refs.is_empty() || !worktree.exists(), || {
                    format!("{status:?} with a worktree and no branch")
                })?;
                match status {
                    BranchStatus::Merged { .. } => {
                        check(merged, || "says merged; main lacks its work".into())
                    }
                    _ => Ok(()),
                }
            }
        }
    }

    /// The target holds the work, once, and the repository is sound.
    fn whole(&self, act: Act, yard: &Yard, before: Option<BranchStatus>) -> Result<(), String> {
        let tree = self.git(&["ls-tree", "-r", "--name-only", "main"]);
        let tree = tree.split_whitespace().collect::<Vec<_>>().join(" ");
        check(tree == act.makes().1, || {
            format!("main holds {tree:?} after {before:?}")
        })?;
        let made = self.git(&["show", "main:made.txt"]);
        check(made == "one", || format!("made.txt is {made:?}"))?;
        let integrated = self.git(&["log", "--format=%H", "--first-parent", "main"]);
        let integrated = integrated.lines().count() - 1;
        check(integrated == 1, || format!("integrated {integrated} times"))?;
        self.git(&["fsck", "--no-dangling"]);
        let status = yard
            .branch(NAME)
            .map_err(|e| format!("inspect: {e}"))?
            .info()
            .status
            .clone();
        check(matches!(status, BranchStatus::Merged { .. }), || {
            format!("merged, but its record says {status:?}")
        })
    }
}

fn unsaved(status: &BranchStatus) -> bool {
    matches!(status, BranchStatus::Failed { reason } if reason.contains("snapshot failed"))
}

fn check(holds: bool, why: impl FnOnce() -> String) -> Result<(), String> {
    match holds {
        true => Ok(()),
        false => Err(why()),
    }
}

fn agrees(yard: &Yard) -> Result<(), String> {
    let drift = yard.drift(None).map_err(|e| format!("drift: {e}"))?;
    check(drift.is_empty(), || {
        format!("record and log disagree: {drift:?}")
    })
}

fn options(agent: &Path) -> TaskOptions {
    TaskOptions {
        harness: Some("gemini-cli".into()),
        command: Some(vec![agent.display().to_string()]),
        policy: Policy::allow_all(),
        unapproved_tools: true,
        ..TaskOptions::default()
    }
}

fn run(yard: &Yard, agent: &Path) -> Result<crate::Branch, Error> {
    yard.task(Act::Run.prompt())
        .options(options(agent))
        .name(NAME)
        .run()
}

/// The engine a sweep breaks. Run only as its child.
#[test]
#[ignore = "the child process of the fault sweeps"]
fn engine_child() {
    let (Some(root), Ok(act), Some(agent)) = (
        std::env::var_os("BY_SWEEP_ROOT"),
        std::env::var("BY_SWEEP_ACT"),
        std::env::var_os("BY_SWEEP_AGENT"),
    ) else {
        return;
    };
    let yard = Yard::open(root).unwrap();
    match act.as_str() {
        "run" => drop(run(&yard, Path::new(&agent)).unwrap()),
        "send" => {
            let branch = yard.branch(NAME).unwrap();
            drop(
                branch
                    .send(Act::Send.prompt(), options(Path::new(&agent)))
                    .unwrap(),
            );
        }
        "merge" => drop(yard.merge(NAME, "main").unwrap()),
        "cancel" => drop(yard.cancel(NAME).unwrap()),
        "remove" => yard.remove(NAME).unwrap(),
        other => panic!("unknown act {other}"),
    }
    if let Some(path) = std::env::var_os("BY_SWEEP_COMMITS") {
        std::fs::write(path, crate::fault::synced().to_string()).unwrap();
    }
}

/// What a turn and a merge cost in commits that wait for the disk: counted,
/// not timed, so the same on every machine. Raising one is a decision: the
/// change that needs it says why.
#[test]
fn a_turn_and_a_merge_commit_no_more_often_than_they_did() {
    branchyard_testkit::fake_agent_here();
    let trial = Trial::new();
    for (act, most) in [(Act::Run, 22), (Act::Send, 16), (Act::Merge, 6)] {
        let counted = trial.path("commits");
        let status = trial
            .command(act, Some(Fault::Commit("count", 0)))
            .env("BY_SWEEP_COMMITS", &counted)
            .status()
            .unwrap();
        assert!(status.success());
        let commits: usize = std::fs::read_to_string(&counted).unwrap().parse().unwrap();
        assert!(
            commits <= most,
            "{act:?} makes {commits} commits; at most {most}"
        );
    }
}

/// Run `trial` for 1, 2, 3, … until the fault no longer fires, and fail
/// with every point that broke. At least `least` must have fired.
fn sweep(what: &str, least: usize, trial: impl Fn(usize) -> (bool, Result<(), String>) + Sync) {
    // Built once, before any trial's clock runs.
    branchyard_testkit::fake_agent_here();
    let next = AtomicUsize::new(1);
    let end = AtomicUsize::new(usize::MAX);
    let broken = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| loop {
                let n = next.fetch_add(1, Ordering::SeqCst);
                if n >= end.load(Ordering::SeqCst) {
                    return;
                }
                let (fired, judged) = trial(n);
                if !fired {
                    end.fetch_min(n, Ordering::SeqCst);
                }
                if let Err(why) = judged {
                    broken.lock_recovering("broken").push((n, why));
                }
            });
        }
    });
    let points = end.load(Ordering::SeqCst) - 1;
    let mut broken = broken.into_inner().unwrap();
    broken.sort();
    let list: Vec<String> = broken
        .iter()
        .map(|(n, why)| format!("  {n}: {why}"))
        .collect();
    assert!(
        broken.is_empty(),
        "{what}: {} of {points} points broke:\n{}",
        broken.len(),
        list.join("\n")
    );
    assert!(
        points >= least,
        "{what}: only {points} points fired; the sweep no longer reaches the engine"
    );
}

/// [`sweep`] of one fault over one act, the trial ending in the oracle.
fn sweep_faults(act: Act, least: usize, fault: impl Fn(usize) -> Fault + Sync) {
    sweep(&format!("{act:?} {:?}", fault(0)), least, |n| {
        let trial = Trial::new();
        if act != Act::Run {
            assert!(trial.act(Act::Run, None).success(), "the turn before");
            std::fs::remove_file(trial.path("git.log")).unwrap();
        }
        let status = trial.act(act, Some(fault(n)));
        let judged = trial
            .judge(act)
            .map_err(|why| format!("{why} (child: {status})"));
        (trial.fired(), judged)
    });
}

#[test]
fn a_turn_survives_a_crash_before_every_commit() {
    sweep_faults(Act::Run, 25, |n| Fault::Commit("before", n));
}

#[test]
fn a_turn_survives_a_crash_after_every_commit() {
    sweep_faults(Act::Run, 25, |n| Fault::Commit("after", n));
}

#[test]
fn a_turn_survives_one_failed_commit_wherever_it_is() {
    sweep_faults(Act::Run, 25, |n| Fault::Commit("fail", n));
}

#[test]
fn a_turn_survives_a_store_that_stops_taking_writes_wherever_it_is() {
    sweep_faults(Act::Run, 25, |n| Fault::Commit("fail-from", n));
}

#[test]
fn a_turn_survives_a_crash_before_every_git_call() {
    sweep_faults(Act::Run, 15, |n| Fault::Git("before", n));
}

#[test]
fn a_turn_survives_a_crash_after_every_git_call() {
    sweep_faults(Act::Run, 15, |n| Fault::Git("after", n));
}

#[test]
fn a_turn_survives_one_failed_git_call_wherever_it_is() {
    sweep_faults(Act::Run, 15, |n| Fault::Git("fail", n));
}

#[test]
fn a_second_turn_survives_a_crash_before_every_commit() {
    sweep_faults(Act::Send, 20, |n| Fault::Commit("before", n));
}

#[test]
fn a_second_turn_survives_one_failed_commit_wherever_it_is() {
    sweep_faults(Act::Send, 20, |n| Fault::Commit("fail", n));
}

#[test]
fn a_second_turn_survives_a_crash_after_every_git_call() {
    sweep_faults(Act::Send, 5, |n| Fault::Git("after", n));
}

#[test]
fn a_merge_survives_a_crash_or_a_failure_at_every_commit() {
    for mode in ["before", "after", "fail", "fail-from"] {
        sweep_faults(Act::Merge, 4, |n| Fault::Commit(mode, n));
    }
}

#[test]
fn a_merge_survives_a_crash_before_every_git_call() {
    sweep_faults(Act::Merge, 10, |n| Fault::Git("before", n));
}

#[test]
fn a_merge_survives_a_crash_after_every_git_call() {
    sweep_faults(Act::Merge, 10, |n| Fault::Git("after", n));
}

/// A machine that stopped during the first checkout leaves a worktree with
/// part of its files. That is not the harness's work: committing it would
/// make a candidate that deletes the rest.
#[test]
fn a_checkout_cut_short_is_made_again_not_taken_for_work() {
    let trial = Trial::new();
    trial.act(Act::Run, Some(Fault::Git("torn", 0)));
    assert!(trial.fired());
    trial.judge(Act::Run).unwrap();
    assert_eq!(trial.git(&["show", "main:kept.txt"]), "kept");
}

/// Hold `first` at each of its commits and `git` calls in turn while a
/// second engine does `second` to the same branch, and check what the two
/// leave. Every schedule of the two with one switch, at those points, runs.
///
/// Either may refuse (its exit status says so); what is not allowed is a
/// state neither explains.
fn sweep_pairs(first: Act, second: Act, least: usize, fault: impl Fn(usize) -> Fault + Sync) {
    let what = format!("{first:?} held at {:?} for {second:?}", fault(0));
    sweep(&what, least, |n| {
        let trial = Trial::new();
        if first != Act::Run {
            assert!(trial.act(Act::Run, None).success(), "the turn before");
            std::fs::remove_file(trial.path("git.log")).unwrap();
        }
        let mut one = trial.command(first, Some(fault(n))).spawn().unwrap();
        let reached = trial.path("fault.reached");
        wait::until("the first engine is held or done", || {
            reached.exists() || one.try_wait().unwrap().is_some()
        });
        if !reached.exists() {
            return (false, Ok(()));
        }
        let mut two = trial
            .command(second, None)
            .env("BY_GIT_LOG", trial.path("git-two.log"))
            .spawn()
            .unwrap();
        // The second may wait for what the first holds; then it goes on once
        // the first does.
        let done =
            wait::try_until_for(Duration::from_secs(2), || two.try_wait().unwrap().is_some())
                .is_ok();
        std::fs::write(trial.path("fault.go"), "").unwrap();
        let one = one.wait().unwrap();
        let two = two.wait().unwrap();
        let judged = trial
            .explained(first, one.success(), second, two.success())
            .map_err(|why| format!("{why} (first: {one}, second: {two}, held out: {done})"));
        (true, judged)
    });
}

/// A person commits to the target while a merge into it is held at each of
/// its `git` calls: between any read of the target and git's own compare as
/// it moves the ref. The commit is never lost, and the merge is refused or
/// is made from it.
#[test]
fn a_commit_to_the_target_during_a_merge_is_never_lost() {
    sweep("Merge held for a commit", 10, |n| {
        let trial = Trial::new();
        assert!(trial.act(Act::Run, None).success(), "the turn before");
        std::fs::remove_file(trial.path("git.log")).unwrap();
        let mut merge = trial
            .command(Act::Merge, Some(Fault::Git("pause", n)))
            .spawn()
            .unwrap();
        let reached = trial.path("fault.reached");
        wait::until("the merge is held or done", || {
            reached.exists() || merge.try_wait().unwrap().is_some()
        });
        if !reached.exists() {
            return (false, Ok(()));
        }
        // By ref, so that a lock the merge holds on the checkout's index
        // does not decide it.
        let commit = |parent: &str| {
            trial.git(&[
                "commit-tree",
                "-p",
                parent,
                "-m",
                "by hand",
                &format!("{parent}^{{tree}}"),
            ])
        };
        let before = trial.git(&["rev-parse", "main"]);
        let mine = commit(&before);
        trial.git(&["update-ref", "refs/heads/main", &mine, &before]);
        std::fs::write(trial.path("fault.go"), "").unwrap();
        let ended = merge.wait().unwrap();
        let main = trial.git(&["rev-list", "main"]);
        let judged = check(main.lines().any(|commit| commit == mine), || {
            format!("the commit made during the merge is gone (merge: {ended})")
        })
        .and_then(|()| trial.yard().and_then(|yard| agrees(&yard)));
        (true, judged)
    });
}

#[test]
fn a_merge_and_a_removal_leave_one_story() {
    sweep_pairs(Act::Merge, Act::Remove, 4, |n| Fault::Commit("pause", n));
    sweep_pairs(Act::Merge, Act::Remove, 10, |n| Fault::Git("pause", n));
}

#[test]
fn two_merges_of_one_branch_integrate_it_once() {
    sweep_pairs(Act::Merge, Act::Merge, 4, |n| Fault::Commit("pause", n));
    sweep_pairs(Act::Merge, Act::Merge, 10, |n| Fault::Git("pause", n));
}

#[test]
fn a_merge_and_a_new_turn_leave_one_story() {
    sweep_pairs(Act::Merge, Act::Send, 4, |n| Fault::Commit("pause", n));
    sweep_pairs(Act::Merge, Act::Send, 10, |n| Fault::Git("pause", n));
}

#[test]
fn a_turn_cancelled_at_any_commit_settles() {
    sweep_pairs(Act::Run, Act::Cancel, 25, |n| Fault::Commit("pause", n));
}

#[test]
fn a_turn_removed_at_any_commit_leaves_nothing_or_all_of_it() {
    sweep_pairs(Act::Run, Act::Remove, 25, |n| Fault::Commit("pause", n));
}
