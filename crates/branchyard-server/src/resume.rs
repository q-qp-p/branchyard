//! Going on with an operation whose worker died: what the next worker does
//! with each branch the dead one was running, by what it left there. Only an
//! operation that asked for it (`auto_resume`) gets here, and only once a
//! worker holds the queue's claim on it. See `docs/server.md#automatic-resume`.
//!
//! Every decision is made before anything is started, and nothing is sent
//! to a branch that is not the operation's own, nor over a turn that is not.

use branchyard::{Activity, Branch, BranchInfo, BranchStatus, CutOff, TaskOptions, Yard};
use branchyard_client::api::{ErrorBody, ForkRequest, Operation, SendRequest, TaskRequest};

use crate::api::RepoState;
use crate::error::{self, ApiError};

/// The most `auto_resume` a request may ask for: a turn that takes its
/// worker down with it each time stops costing money.
const MAX_AUTO_RESUME: u32 = 10;

/// How long a dead worker's turn may keep its lease: the engine's lease
/// time, and as much again for a slow store.
const LEASE_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// How often a wait for that lease looks again.
const LEASE_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// Refuse a request's `auto_resume` over the limit.
pub(crate) fn bounded(auto_resume: u32) -> Result<(), ApiError> {
    match auto_resume > MAX_AUTO_RESUME {
        true => Err(ApiError::bad_request(format!(
            "auto_resume is at most {MAX_AUTO_RESUME}, not {auto_resume}"
        ))),
        false => Ok(()),
    }
}

/// Refuse `auto_resume` where nothing would act on it, rather than take a
/// promise the server does not keep.
pub(crate) fn unsupported(auto_resume: u32, what: &str) -> Result<(), ApiError> {
    match auto_resume {
        0 => Ok(()),
        _ => Err(ApiError::bad_request(format!(
            "{what}; leave auto_resume out"
        ))),
    }
}

/// What to do about one branch of an operation taken over.
#[derive(Debug, PartialEq)]
pub(crate) enum Go {
    /// Its turn never started: do what the request asks, as at first.
    FromStart,
    /// Its turn was cut off: submit this prompt, its own, again.
    Again(String),
    /// Its turn ended, or someone stopped it: keep what is there.
    Done,
}

/// The operation cannot be gone on with: it ends `interrupted`.
fn interrupted(why: &str) -> ErrorBody {
    ErrorBody {
        code: "interrupted".into(),
        message: format!("the worker running this operation stopped, and {why}"),
        detail: None,
    }
}

fn sdk(error: branchyard::Error) -> ErrorBody {
    *error::sdk(&error).body
}

/// What the dead worker left on `name`, once its lease has lapsed; `None`
/// when there is no such branch.
fn left(yard: &Yard, name: &str) -> Result<Option<CutOff>, ErrorBody> {
    // Frees the name too, when that worker had only reserved it. Another
    // branch that cannot be recovered does not concern this one.
    branchyard_support::best_effort("recover after a lost worker", yard.recover());
    let started = std::time::Instant::now();
    loop {
        match yard.cut_off(name) {
            Err(branchyard::Error::UnknownBranch(_)) => return Ok(None),
            Ok(CutOff::Running) if started.elapsed() < LEASE_WAIT => std::thread::sleep(LEASE_POLL),
            left => return left.map(Some).map_err(sdk),
        }
    }
}

fn still_running(name: &str) -> ErrorBody {
    interrupted(&format!(
        "its turn on {name} is still running; it was not started again"
    ))
}

/// What to do about `name`, a branch the operation was planned to make.
/// Planned names are not reserved: another caller may have made a branch of
/// this one before the operation started, which `ours` tells apart.
fn made(yard: &Yard, name: &str, ours: impl Fn(&BranchInfo) -> bool) -> Result<Go, ErrorBody> {
    let Some(left) = left(yard, name)? else {
        return Ok(Go::FromStart);
    };
    if !ours(yard.branch(name).map_err(sdk)?.info()) {
        return Err(interrupted(&format!(
            "{name} is not the branch it was planned to make; nothing was sent to it"
        )));
    }
    match left {
        CutOff::Prompt(prompt) => Ok(Go::Again(prompt)),
        CutOff::Ended | CutOff::Stopped => Ok(Go::Done),
        CutOff::Running => Err(still_running(name)),
    }
}

/// Submit `prompt` again on `name`, which keeps the harness, base and name
/// it has.
fn again(
    yard: &Yard,
    name: &str,
    prompt: &str,
    options: &TaskOptions,
) -> Result<Branch, branchyard::Error> {
    let options = TaskOptions {
        name: None,
        base: None,
        ..options.clone()
    };
    yard.branch(name)?.send(prompt, options)
}

/// `name` as it was left. One whose turn had ended to wait for children the
/// dead worker took with it is woken, told how each ended: its harness
/// decides about them, as it would have.
pub(crate) fn kept(
    yard: &Yard,
    name: &str,
    options: &TaskOptions,
) -> Result<Branch, branchyard::Error> {
    let branch = yard.branch(name)?;
    if branch.info().status == BranchStatus::WaitingOnChildren {
        yard.wake(name, options)?;
    }
    Ok(branch)
}

/// Go on with a task, or a fan, each branch by its own state. `None` when
/// none was made: the request runs from the start.
pub(crate) fn task(
    yard: &Yard,
    operation: &Operation,
    request: &TaskRequest,
    options: &TaskOptions,
) -> Result<Option<Vec<Branch>>, ErrorBody> {
    let harnesses: Vec<Option<&String>> = match request.harnesses.is_empty() {
        true => vec![request.harness.as_ref()],
        false => request.harnesses.iter().map(Some).collect(),
    };
    let ours = |info: &BranchInfo| info.prompt == request.prompt;
    let mut members = Vec::new();
    for (name, harness) in operation.branches.iter().zip(harnesses) {
        members.push((name, harness, made(yard, name, ours)?));
    }
    let Some((first, ..)) = members.iter().find(|(.., go)| *go != Go::FromStart) else {
        return Ok(None);
    };
    // A member the dead worker had not made joins the others: the same
    // task, from the same commit, whatever the base has moved to since.
    let base = yard.branch(first).map_err(sdk)?.info().base.clone();
    let task = branchyard::tasks::task_of(yard.root(), first).map_err(sdk)?;
    let join_task = task.map(|task| task.id).or(options.join_task.clone());
    let run = |name: &str, harness: Option<&String>, go: &Go| match go {
        Go::Again(prompt) => again(yard, name, prompt, options),
        Go::Done => kept(yard, name, options),
        Go::FromStart => yard
            .task(request.prompt.clone())
            .options(TaskOptions {
                name: Some(name.to_owned()),
                harness: harness.cloned(),
                base: Some(base.clone()),
                join_task: join_task.clone(),
                ..options.clone()
            })
            .run(),
    };
    let run = &run;
    let ran: Vec<Result<Branch, branchyard::Error>> = std::thread::scope(|scope| {
        let threads: Vec<_> = members
            .iter()
            .map(|(name, harness, go)| scope.spawn(move || run(name, *harness, go)))
            .collect();
        threads
            .into_iter()
            .map(|thread| match thread.join() {
                Ok(ran) => ran,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    });
    let ran: Result<Vec<Branch>, _> = ran.into_iter().collect();
    ran.map(Some).map_err(sdk)
}

/// Go on with a fork of `source`; `None` when it is to be made.
pub(crate) fn fork(
    yard: &Yard,
    operation: &Operation,
    source: &str,
    request: &ForkRequest,
    options: &TaskOptions,
) -> Result<Option<Branch>, ErrorBody> {
    let Some(name) = operation.branches.first() else {
        return Ok(None);
    };
    let ours =
        |info: &BranchInfo| info.prompt == request.prompt && info.parent.as_deref() == Some(source);
    match made(yard, name, ours)? {
        Go::FromStart => Ok(None),
        Go::Done => kept(yard, name, options).map(Some).map_err(sdk),
        Go::Again(prompt) => {
            let branch = yard.branch(name).map_err(sdk)?;
            // Only the fork itself starts from the source's conversation: a
            // send to a branch with no session of its own starts without it.
            match (&branch.info().session, branch.info().turns) {
                // Nothing reached its harness, so there is nothing to lose.
                (None, 0) => {
                    yard.remove(name).map_err(sdk)?;
                    return Ok(None);
                }
                (None, _) if !request.fresh_session => {
                    return Err(interrupted(&format!(
                        "{name}'s harness had not said which session it forked {source}'s \
                         conversation into; its prompt was not submitted again without it"
                    )))
                }
                _ => {}
            }
            again(yard, name, &prompt, options).map(Some).map_err(sdk)
        }
    }
}

/// What the branch of a send recorded since the send was admitted. The
/// operation has held the branch since, so another operation's turn is not
/// among it; a person working in the repository itself may have run one.
#[derive(Debug, Default)]
pub(crate) struct Since {
    prompts: Vec<String>,
    recovered: bool,
    /// The send's feedback is on the log already.
    pub(crate) feedback: bool,
}

impl Since {
    /// Read `branch`'s events after `operation`'s cursor, for a send of
    /// `prompt`.
    fn read(
        repo: &RepoState,
        operation: &Operation,
        branch: &str,
        prompt: &str,
    ) -> Result<Since, branchyard::Error> {
        let digest = branchyard::prompt_digest(prompt);
        let mut since = Since::default();
        let mut cursor = operation.cursor;
        loop {
            let entries = repo.feed.read_after(cursor, 1000)?;
            let Some(last) = entries.last() else {
                return Ok(since);
            };
            cursor = last.seq;
            for entry in entries.into_iter().filter(|entry| entry.branch == branch) {
                match entry.activity {
                    Activity::Prompt(prompt) => since.prompts.push(prompt),
                    Activity::Recovered { .. } => since.recovered = true,
                    Activity::Feedback(feedback) if feedback.prompt.as_ref() == Some(&digest) => {
                        since.feedback = true;
                    }
                    _ => {}
                }
            }
        }
    }
}

/// What to do about a send to `target`: its own turn is the only one it
/// submits again.
pub(crate) fn send(
    target: &Branch,
    operation: &Operation,
    repo: &RepoState,
    request: &SendRequest,
) -> Result<(Go, Since), ErrorBody> {
    let name = &target.info().name;
    let left = left(target.yard(), name)?
        .ok_or_else(|| interrupted(&format!("{name} was removed; nothing was sent")))?;
    let since = Since::read(repo, operation, name, &request.prompt).map_err(sdk)?;
    // The prompt kept from the branch's last cut-off or stopped turn.
    let kept = target.retry_prompt().ok();
    sent(name, &left, &since, kept.as_deref(), request).map(|go| (go, since))
}

/// [`send`]'s decision.
fn sent(
    name: &str,
    left: &CutOff,
    since: &Since,
    kept: Option<&str>,
    request: &SendRequest,
) -> Result<Go, ErrorBody> {
    // A retry's prompt is that of the turn cut off before it.
    let own = |prompt: &str| request.retry || branchyard::asks(prompt, &request.prompt);
    let reached = since.prompts.iter().any(|prompt| own(prompt));
    match left {
        CutOff::Running => Err(still_running(name)),
        CutOff::Prompt(prompt) if own(prompt) => Ok(Go::Again(prompt.clone())),
        CutOff::Prompt(_) if reached => Err(interrupted(&format!(
            "the turn cut off on {name} is not this send's, which had reached it; nothing was \
             sent again"
        ))),
        CutOff::Ended if reached => Ok(Go::Done),
        CutOff::Stopped if reached || (since.recovered && kept.is_some_and(own)) => Ok(Go::Done),
        // What is there is from before it, as when it was admitted.
        CutOff::Prompt(_) | CutOff::Ended | CutOff::Stopped => Ok(Go::FromStart),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn since(prompts: &[&str], recovered: bool) -> Since {
        Since {
            prompts: prompts.iter().map(|p| (*p).to_owned()).collect(),
            recovered,
            feedback: false,
        }
    }

    /// The table of `docs/server.md#automatic-resume` for a send.
    #[test]
    fn a_send_goes_on_only_with_its_own_turn() {
        let request = SendRequest {
            prompt: "mine".into(),
            ..SendRequest::default()
        };
        let decide = |left: CutOff, since: Since, kept: Option<&str>| {
            sent("b", &left, &since, kept, &request).map_err(|e| e.message)
        };
        let cut = |prompt: &str| CutOff::Prompt(prompt.into());
        let none = || since(&[], false);

        // Its own turn, submitted or not.
        assert_eq!(
            decide(cut("mine"), since(&["mine"], true), Some("mine")),
            Ok(Go::Again("mine".into()))
        );
        assert_eq!(
            decide(cut("mine"), since(&[], true), Some("mine")),
            Ok(Go::Again("mine".into()))
        );
        assert_eq!(
            decide(CutOff::Ended, since(&["mine"], false), None),
            Ok(Go::Done)
        );
        assert_eq!(
            decide(CutOff::Stopped, since(&["mine"], true), Some("mine")),
            Ok(Go::Done)
        );
        // Stopped before its prompt was submitted.
        assert_eq!(
            decide(CutOff::Stopped, since(&[], true), Some("mine")),
            Ok(Go::Done)
        );
        // It never reached the branch: what is there was there before.
        assert_eq!(decide(CutOff::Ended, none(), None), Ok(Go::FromStart));
        assert_eq!(
            decide(cut("earlier"), none(), Some("earlier")),
            Ok(Go::FromStart)
        );
        assert_eq!(
            decide(CutOff::Stopped, none(), Some("mine")),
            Ok(Go::FromStart)
        );
        assert_eq!(
            decide(CutOff::Ended, since(&["someone's"], false), None),
            Ok(Go::FromStart)
        );
        // Its turn ended, and someone else's after it was cut off.
        let why = decide(cut("later"), since(&["mine", "later"], true), Some("later")).unwrap_err();
        assert!(why.contains("is not this send's"), "{why}");
        let why = decide(CutOff::Running, none(), None).unwrap_err();
        assert!(why.contains("still running"), "{why}");
    }

    /// A retry names no prompt: it is the one cut off when it was admitted.
    #[test]
    fn a_retry_goes_on_with_the_prompt_it_was_to_submit() {
        let request = SendRequest {
            retry: true,
            ..SendRequest::default()
        };
        let decide = |left: CutOff, since: Since| {
            sent("b", &left, &since, Some("it"), &request).map_err(|e| e.message)
        };
        let cut = || CutOff::Prompt("it".into());
        assert_eq!(decide(cut(), since(&[], false)), Ok(Go::Again("it".into())));
        assert_eq!(
            decide(cut(), since(&["it"], true)),
            Ok(Go::Again("it".into()))
        );
        assert_eq!(decide(CutOff::Ended, since(&["it"], false)), Ok(Go::Done));
        assert_eq!(decide(CutOff::Stopped, since(&["it"], true)), Ok(Go::Done));
    }
}
