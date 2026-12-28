//! What a worker does with an operation it takes over from one that died:
//! sends, fans, forks and delegating tasks, and a worker on another host.
//! Hermetic: the real server binary killed with SIGKILL, or its claim and
//! its turn's lease planted in the stores, with the fake ACP agent and a
//! shell stand-in for Claude Code. Unix only.
#![cfg(unix)]
#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
mod common;

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Child;
use std::time::Duration;

use branchyard::{Activity, BranchStatus, Envelope, TaskOptions, Yard};
use branchyard_client::api::{
    ForkRequest, Operation, OperationState, PolicySpec, SendRequest, TaskRequest,
};
use branchyard_client::{new_key, Client};
use branchyard_server::store::{OperationStore as _, SqliteStore, Worker};
use branchyard_testkit::wait;
use common::{fake_agent, git, run, spawn_with, task, Fixture, TOKEN};

/// The server binary, killed when the test ends, however it does.
struct Killed(Child);

impl Killed {
    /// Its death, as the kernel's out-of-memory killer brings it.
    fn kill(&mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

impl Drop for Killed {
    fn drop(&mut self) {
        branchyard_support::best_effort("kill the server", self.0.kill());
        branchyard_support::best_effort("reap the server", self.0.wait());
    }
}

fn serve(f: &Fixture, extra: &[&str]) -> (Killed, Client) {
    let (child, url) = spawn_with(f, "60", extra);
    (Killed(child), Client::new(&url, TOKEN).unwrap())
}

/// The prompts submitted on `branch`, as its harness got them.
fn prompts(client: &Client, branch: &str) -> Vec<String> {
    let log = client.repo("app").events(branch, 0);
    let events = log.map(|log| log.events).unwrap_or_default();
    events
        .into_iter()
        .filter_map(|event| match event.activity {
            Activity::Prompt(prompt) => Some(prompt),
            _ => None,
        })
        .collect()
}

/// Wait until `branch`'s turn has made `file`, and its session is recorded.
/// Cut off before that, the next turn is given every earlier prompt again,
/// and the fake agent runs what they say as well.
fn working(client: &Client, branch: &str, file: &Path) {
    wait::until(&format!("{branch} to work, its session recorded"), || {
        let log = client.repo("app").events(branch, 0);
        file.exists()
            && log.is_ok_and(|log| {
                log.events.iter().any(|event| {
                    matches!(
                        &event.activity,
                        Activity::Harness(branchyard::Event::SessionStarted { .. })
                    )
                })
            })
    });
}

/// A shell prompt that appends a line to `kept.txt`, then runs until the
/// file `mark` is there.
fn works_until(mark: &Path) -> String {
    format!(
        "SH echo here >> kept.txt; test -e '{}' || exec sleep 600",
        mark.display()
    )
}

fn send(prompt: &str) -> SendRequest {
    SendRequest {
        prompt: prompt.into(),
        policy: PolicySpec::allow_all(),
        auto_resume: 1,
        ..SendRequest::default()
    }
}

/// Options for a turn a test runs itself, on the fake agent.
fn here() -> TaskOptions {
    TaskOptions {
        harness: Some("gemini-cli".into()),
        command: Some(vec![fake_agent().display().to_string()]),
        policy: branchyard::Policy::allow_all(),
        ..TaskOptions::default()
    }
}

/// Admit what `submit` asks and have a worker claim it and die before it
/// does anything: both of a busy server's slots hold turns that never end
/// when it is killed, and the claim is planted as one that has run out.
/// `prepare` runs first, for what the operation needs.
fn claimed_and_lost(
    f: &Fixture,
    prepare: &TaskRequest,
    submit: impl Fn(&Client) -> Operation,
) -> Operation {
    let (mut server, client) = serve(f, &["--max-running", "1"]);
    let repo = client.repo("app");
    for request in [prepare, &task("WRITE o.txt=1", "other")] {
        let ran = run(&client, request);
        assert_eq!(ran.state, OperationState::Succeeded, "{ran:?}");
    }
    repo.submit_task(&task("HANG", "busy"), &new_key()).unwrap();
    repo.send("other", &send("HANG"), &new_key()).unwrap();
    wait::until("both slots to be taken", || {
        prompts(&client, "busy").len() == 1 && prompts(&client, "other").len() == 2
    });
    let admitted = submit(&client);
    server.kill();
    let store = SqliteStore::open(f.data.join("state.db"), None).unwrap();
    let dead = Worker {
        id: "dead".into(),
        host: "elsewhere".into(),
        ..Worker::current()
    };
    store.reset().unwrap();
    let minute = Duration::from_secs(60);
    let claim = std::iter::from_fn(|| store.claim(&dead, &["app".into()], &[], minute).unwrap())
        .find(|claim| claim.operation.operation.id == admitted.id)
        .unwrap();
    let mut running = claim.operation.clone();
    running.operation.state = OperationState::Running;
    let lapsed = Duration::from_millis(1);
    assert!(store.start(&dead, claim.fence, &running, lapsed).unwrap());
    admitted
}

fn succeeded(client: &Client, operation: &Operation) -> Operation {
    let ended = client.wait(&operation.id).unwrap();
    assert_eq!(ended.state, OperationState::Succeeded, "{ended:?}");
    assert_eq!(ended.resumes, 1, "{ended:?}");
    ended
}

/// A send whose worker is killed in the middle of its turn: the next one
/// submits its prompt again, on what the turn left.
#[test]
fn a_killed_servers_send_is_gone_on_with() {
    let f = Fixture::new();
    let mark = f.dir.join("mark");
    let (mut first, client) = serve(&f, &[]);
    run(&client, &task("WRITE a.txt=1", "b"));
    let sent = client
        .repo("app")
        .send("b", &send(&works_until(&mark)), &new_key())
        .unwrap();
    let kept = f.root.join(".branchyard/worktrees/b/kept.txt");
    working(&client, "b", &kept);
    first.kill();
    std::fs::write(&mark, "").unwrap();

    let (_second, client) = serve(&f, &[]);
    succeeded(&client, &sent);
    let asked = prompts(&client, "b");
    assert_eq!(asked.len(), 3, "{asked:?}");
    assert!(
        branchyard::asks(&asked[2], &works_until(&mark)),
        "{asked:?}"
    );
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "here\nhere\n");
}

/// A worker that died before the send reached the branch: it is sent once,
/// and its feedback, which was on the log already, is not recorded again.
#[test]
fn a_send_that_never_reached_its_branch_is_sent_once() {
    let f = Fixture::new();
    let feedback = branchyard::Feedback {
        source: branchyard::FeedbackSource::Review,
        reference: None,
        items: Vec::new(),
        prompt: None,
    };
    let sent = claimed_and_lost(&f, &task("WRITE a.txt=1", "b"), |client| {
        let request = SendRequest {
            feedback: Some(feedback.clone()),
            ..send("WRITE mine.txt=1")
        };
        client.repo("app").send("b", &request, &new_key()).unwrap()
    });
    let yard = Yard::open(&f.root).unwrap();
    let branch = yard.branch("b").unwrap();
    branch
        .record_feedback("WRITE mine.txt=1", feedback)
        .unwrap();

    let (_second, client) = serve(&f, &[]);
    succeeded(&client, &sent);
    assert_eq!(prompts(&client, "b"), ["WRITE a.txt=1", "WRITE mine.txt=1"]);
    let log = branch.events().unwrap();
    let noted = log
        .iter()
        .filter(|e| matches!(e.activity, Activity::Feedback(_)));
    assert_eq!(noted.count(), 1);
}

/// A worker that died after the send's turn ended, before it recorded the
/// operation: the turn is kept, not run again.
#[test]
fn a_send_whose_turn_had_ended_is_not_sent_again() {
    let f = Fixture::new();
    let sent = claimed_and_lost(&f, &task("WRITE a.txt=1", "b"), |client| {
        let request = send("SH echo once >> n.txt");
        client.repo("app").send("b", &request, &new_key()).unwrap()
    });
    let yard = Yard::open(&f.root).unwrap();
    let branch = yard.branch("b").unwrap();
    let ran = branch.send("SH echo once >> n.txt", here()).unwrap();

    let (_second, client) = serve(&f, &[]);
    let ended = succeeded(&client, &sent);
    assert_eq!(ended.result.unwrap().branches[0].turns, 2);
    assert_eq!(prompts(&client, "b").len(), 2);
    let n = ran.info().worktree.join("n.txt");
    assert_eq!(std::fs::read_to_string(n).unwrap(), "once\n");
}

/// A fan taken over: the member that had ended is kept, the one cut off
/// gets its prompt again, and the one never made is made, from the commit
/// and in the task of the others.
#[test]
fn a_fan_is_gone_on_with_member_by_member() {
    let f = Fixture::new();
    let mark = f.dir.join("mark");
    let more: Vec<String> = ["gemini-cli-acp", "goose-acp"]
        .iter()
        .flat_map(|id| {
            let agent = fake_agent();
            [
                "--harness-command".into(),
                format!("{id}={}", agent.display()),
            ]
        })
        .collect();
    let more: Vec<&str> = more.iter().map(String::as_str).collect();
    let (mut first, client) = serve(&f, &more);
    let prompt = format!(
        "SH echo here >> kept.txt; case $PWD in *-gemini-cli) ;; *) test -e '{}' || exec sleep \
         600;; esac",
        mark.display()
    );
    let request = TaskRequest {
        harness: None,
        harnesses: vec![
            "gemini-cli".into(),
            "gemini-cli-acp".into(),
            "goose-acp".into(),
        ],
        auto_resume: 1,
        ..task(&prompt, "fan")
    };
    let repo = client.repo("app");
    let fan = repo.submit_task(&request, &new_key()).unwrap();
    let names = ["fan-gemini-cli", "fan-gemini-cli-acp", "fan-goose-acp"];
    assert_eq!(fan.branches, names);
    let kept = |name: &str| {
        let path = f.root.join(".branchyard/worktrees").join(name);
        std::fs::read_to_string(path.join("kept.txt")).unwrap_or_default()
    };
    wait::until("one member to end and the others to work", || {
        repo.branch(names[0])
            .is_ok_and(|b| b.status == BranchStatus::Ready)
            && names.iter().all(|name| !kept(name).is_empty())
    });
    first.kill();
    std::fs::write(&mark, "").unwrap();
    // As if the worker had died before it made the last, and the base moved.
    let yard = Yard::open(&f.root).unwrap();
    yard.remove(names[2]).unwrap();
    git(&f.root, &["commit", "-q", "--allow-empty", "-m", "later"]);

    let (_second, client) = serve(&f, &more);
    let ended = succeeded(&client, &fan);
    let branches = ended.result.unwrap().branches;
    let made: Vec<&str> = branches.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(made, names);
    let harnesses: Vec<&str> = branches.iter().map(|b| b.harness.as_str()).collect();
    assert_eq!(harnesses, ["gemini-cli", "gemini-cli", "goose"]);
    assert!(branches.iter().all(|b| b.status == BranchStatus::Ready));
    assert_eq!(names.map(kept), ["here\n", "here\nhere\n", "here\n"]);
    assert_eq!(names.map(|name| prompts(&client, name).len()), [1, 2, 1]);
    assert_eq!(branches[2].base, branches[0].base);
    let of = |name| {
        branchyard::tasks::task_of(&f.root, name)
            .unwrap()
            .unwrap()
            .id
    };
    assert_eq!(of(names[2]), of(names[0]), "one task, as a fan is");
}

/// One member's planned name taken by someone else ends a fan taken over
/// before any of it is gone on with.
#[test]
fn a_fan_with_someone_elses_branch_in_it_is_left_alone() {
    let f = Fixture::new();
    let acp = format!("gemini-cli-acp={}", fake_agent().display());
    let more = ["--harness-command", acp.as_str()];
    let (mut first, client) = serve(&f, &more);
    let request = TaskRequest {
        harness: None,
        harnesses: vec!["gemini-cli".into(), "gemini-cli-acp".into()],
        auto_resume: 1,
        ..task("HANG", "fan")
    };
    let repo = client.repo("app");
    let fan = repo.submit_task(&request, &new_key()).unwrap();
    let names = ["fan-gemini-cli", "fan-gemini-cli-acp"];
    wait::until("both members to start", || {
        names.iter().all(|name| prompts(&client, name).len() == 1)
    });
    first.kill();
    let yard = Yard::open(&f.root).unwrap();
    yard.remove(names[1]).unwrap();
    let theirs = TaskOptions {
        name: Some(names[1].into()),
        ..here()
    };
    yard.task("WRITE theirs.txt=1")
        .options(theirs)
        .run()
        .unwrap();

    let (_second, client) = serve(&f, &more);
    let ended = client.wait(&fan.id).unwrap();
    assert_eq!(ended.state, OperationState::Interrupted, "{ended:?}");
    let why = ended.error.unwrap().message;
    assert!(
        why.contains("fan-gemini-cli-acp is not the branch"),
        "{why}"
    );
    assert_eq!(prompts(&client, names[0]).len(), 1, "not sent again");
    assert_eq!(prompts(&client, names[1]), ["WRITE theirs.txt=1"]);
}

fn fork(prompt: &str, name: &str, fresh_session: bool) -> ForkRequest {
    ForkRequest {
        prompt: prompt.into(),
        name: Some(name.into()),
        fresh_session,
        policy: PolicySpec::allow_all(),
        auto_resume: 1,
        ..ForkRequest::default()
    }
}

/// A fork cut off is continued, and one not made yet is made.
#[test]
fn a_fork_is_continued_or_made() {
    let f = Fixture::new();
    let mark = f.dir.join("mark");
    let made = claimed_and_lost(&f, &task("WRITE a.txt=1", "source"), |client| {
        let request = fork("WRITE b.txt=1", "made", true);
        let repo = client.repo("app");
        repo.fork("source", &request, &new_key()).unwrap()
    });
    let (mut second, client) = serve(&f, &[]);
    succeeded(&client, &made);
    assert_eq!(prompts(&client, "made"), ["WRITE b.txt=1"]);
    let branch = client.repo("app").branch("made").unwrap();
    assert_eq!(branch.parent.as_deref(), Some("source"));

    let request = fork(&works_until(&mark), "cut", true);
    let repo = client.repo("app");
    let cut = repo.fork("source", &request, &new_key()).unwrap();
    let kept = f.root.join(".branchyard/worktrees/cut/kept.txt");
    working(&client, "cut", &kept);
    second.kill();
    std::fs::write(&mark, "").unwrap();
    let (_third, client) = serve(&f, &[]);
    succeeded(&client, &cut);
    let asked = prompts(&client, "cut");
    assert_eq!(asked.len(), 2, "{asked:?}");
    let ran = std::fs::read_to_string(&kept).unwrap();
    assert_eq!(ran, "here\nhere\n", "{asked:?}");
}

/// A stand-in for Claude Code, which forks sessions: it logs its arguments,
/// and stops for good before it answers, before it names its session or in
/// its turn while the file `hang-open`, `hang-prompt` or `hang-turn` is
/// beside it.
const FORKING: &str = r#"#!/bin/sh
here=$(dirname "$0")
hang() { [ -e "$here/$1" ] && : > "$here/$1.reached" && exec sleep 600; }
reply() {
  id=$(printf '%s' "$1" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id"
}
session=; previous=; how=fresh
for a in "$@"; do
  [ "$previous" = --resume ] && session=$a && how=resume
  [ "$a" = --fork-session ] && how=fork
  previous=$a
done
echo "$how $session" >> "$here/launches"
[ "$how" = resume ] || session="session-$$"
[ "$how" = fresh ] && echo 1 > first.txt
hang hang-open
read -r line; reply "$line"
read -r prompt
hang hang-prompt
printf '{"type":"system","subtype":"init","session_id":"%s","permissionMode":"default"}\n' "$session"
hang hang-turn
printf '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.1}\n'
while read -r line; do
  case "$line" in
    *end_session*) reply "$line"; exit 0;;
    *control_request*) reply "$line";;
  esac
done
"#;

/// A native fork cut off keeps the source's conversation or is not gone on
/// with: made again when nothing had reached its harness, resumed in the
/// session it forked into, and left for a person when its harness had the
/// prompt and never said which session that was.
#[test]
fn a_native_fork_never_loses_its_sources_conversation() {
    let f = Fixture::new();
    let claude = f.dir.join("claude");
    std::fs::write(&claude, FORKING).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let command = format!("claude-code={}", claude.display());
    let more = ["--harness-command", command.as_str()];
    let launches = || std::fs::read_to_string(f.dir.join("launches")).unwrap();

    let (mut server, mut client) = serve(&f, &more);
    let source = TaskRequest {
        harness: Some("claude-code".into()),
        ..task("start", "source")
    };
    let ran = run(&client, &source);
    let session = ran.result.unwrap().branches[0].session.clone().unwrap();
    for at in ["hang-open", "hang-turn", "hang-prompt"] {
        std::fs::write(f.dir.join(at), "").unwrap();
        let before = launches();
        let request = fork("go on", at, false);
        let repo = client.repo("app");
        let forked = repo.fork("source", &request, &new_key()).unwrap();
        wait::until(&format!("{at}: the fork to hang"), || {
            let state = client.operation(&forked.id).unwrap();
            assert!(!state.state.is_terminal(), "{at}: {state:?}");
            let reached = f.dir.join(format!("{at}.reached")).exists();
            // The session its harness named is on the branch's log.
            let named = repo.events(at, 0).is_ok_and(|page| {
                page.events.iter().any(|e| {
                    matches!(
                        &e.activity,
                        Activity::Harness(branchyard::Event::SessionStarted { .. })
                    )
                })
            });
            reached && (named || at != "hang-turn")
        });
        server.kill();
        std::fs::remove_file(f.dir.join(at)).unwrap();
        (server, client) = serve(&f, &more);
        let ended = client.wait(&forked.id).unwrap();
        let log = launches();
        let log: Vec<&str> = log[before.len()..].lines().collect();
        let native = format!("fork {session}");
        assert_eq!(log[0], native);
        match at {
            "hang-open" => {
                assert_eq!(ended.state, OperationState::Succeeded, "{ended:?}");
                assert_eq!(log[1..], [native.as_str()], "forked again");
            }
            "hang-turn" => {
                assert_eq!(ended.state, OperationState::Succeeded, "{ended:?}");
                assert_eq!(log.len(), 2, "{log:?}");
                assert!(log[1].starts_with("resume session-"), "{log:?}");
                assert_ne!(log[1], format!("resume {session}"));
            }
            _ => {
                assert_eq!(ended.state, OperationState::Interrupted, "{ended:?}");
                let why = ended.error.unwrap().message;
                assert!(why.contains("conversation"), "{why}");
                assert_eq!(log.len(), 1, "{log:?}");
            }
        }
    }
}

/// A server whose harnesses may delegate, through the `by` beside the test.
fn delegating(f: &Fixture) -> [String; 3] {
    let by = branchyard_testkit::built("branchyard-cli", "by", &std::env::current_exe().unwrap());
    let config = f.dir.join("config.json");
    let text = serde_json::json!({ "by_path": by });
    std::fs::write(&config, text.to_string()).unwrap();
    [
        "--allow-delegation".into(),
        "--config".into(),
        config.display().to_string(),
    ]
}

/// The MCP call by which a lead spawns `kid`, whose turn never ends.
fn spawn_kid(ran: &Path) -> String {
    let arguments = serde_json::json!({
        "prompt": format!("SH echo ran >> '{}'; exec sleep 600", ran.display()),
        "name": "kid",
        "harness": "gemini-cli",
    });
    format!("MCP spawn {arguments}")
}

/// A lead and its child cut off together: the lead's prompt is submitted
/// again and says how the child ended. The child is not run again by the
/// server: the lead decides.
#[test]
fn a_resumed_lead_is_told_of_its_child_which_is_not_run_again() {
    let f = Fixture::new();
    let more = delegating(&f);
    let more: Vec<&str> = more.iter().map(String::as_str).collect();
    let ran = f.dir.join("ran");
    let (mut first, client) = serve(&f, &more);
    let request = TaskRequest {
        delegation: Some(Envelope::depth(2)),
        auto_resume: 1,
        ..task(&format!("{}\nMCP wait kid", spawn_kid(&ran)), "lead")
    };
    let repo = client.repo("app");
    let lead = repo.submit_task(&request, &new_key()).unwrap();
    working(&client, "lead", &ran);
    assert_eq!(repo.branch("lead").unwrap().status, BranchStatus::Running);
    first.kill();

    let (_second, client) = serve(&f, &more);
    let ended = succeeded(&client, &lead);
    let result = ended.result.unwrap();
    let kids: Vec<_> = result.descendants.iter().map(|b| &b.name).collect();
    assert_eq!(kids, ["kid"], "none beside it");
    assert_eq!(result.descendants[0].status, BranchStatus::Interrupted);
    assert_eq!(std::fs::read_to_string(&ran).unwrap(), "ran\n");
    assert_eq!(prompts(&client, "kid").len(), 1);
    let asked = prompts(&client, "lead");
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(
        asked[1].contains("Your children now: kid (interrupted"),
        "{}",
        asked[1]
    );
}

/// A lead whose turn had ended to wait for its child: the next worker wakes
/// it, told that the child was cut off, and the operation ends with it.
#[test]
fn a_lead_waiting_for_a_child_that_was_lost_is_woken() {
    let f = Fixture::new();
    let more = delegating(&f);
    let more: Vec<&str> = more.iter().map(String::as_str).collect();
    let ran = f.dir.join("ran");
    let (mut first, client) = serve(&f, &more);
    let request = TaskRequest {
        delegation: Some(Envelope::depth(2)),
        auto_resume: 1,
        ..task(&spawn_kid(&ran), "lead")
    };
    let repo = client.repo("app");
    let lead = repo.submit_task(&request, &new_key()).unwrap();
    wait::until("the lead to wait for its working child", || {
        ran.exists()
            && repo
                .branch("lead")
                .is_ok_and(|b| b.status == BranchStatus::WaitingOnChildren)
    });
    first.kill();

    let (_second, client) = serve(&f, &more);
    let ended = succeeded(&client, &lead);
    let result = ended.result.unwrap();
    assert_eq!(result.branches[0].status, BranchStatus::NoChanges);
    assert_eq!(result.descendants[0].status, BranchStatus::Interrupted);
    assert_eq!(std::fs::read_to_string(&ran).unwrap(), "ran\n");
    let asked = prompts(&client, "lead");
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked[1].contains("<branchyard-wake>"), "{}", asked[1]);
    assert!(asked[1].contains("- kid: interrupted"), "{}", asked[1]);
}

/// [`works_until`], with the pid of what it leaves running in `pid`: a
/// command that outlives the harness, which the kernel ends with its worker
/// on Linux.
fn running_until(mark: &Path, pid: &Path) -> String {
    let until = works_until(mark);
    let rest = until.strip_prefix("SH ").unwrap();
    format!("SH echo $$ > '{}'; {rest}", pid.display())
}

/// Start `far`, with `auto_resume` 1, kill its server in the middle of the
/// turn, and make everything that server held read as held on another host,
/// until `lease` from now. Returns the operation, the pid of a command of
/// the turn, still running, and when the lease lapses.
fn killed_on_another_host(f: &Fixture, prompt: &str, lease: Duration) -> (Operation, u32, u64) {
    let (mut first, client) = serve(f, &[]);
    let request = TaskRequest {
        auto_resume: 1,
        ..task(prompt, "far")
    };
    let far = client
        .repo("app")
        .submit_task(&request, &new_key())
        .unwrap();
    let kept = f.root.join(".branchyard/worktrees/far/kept.txt");
    working(&client, "far", &kept);
    first.kill();
    let pid = std::fs::read_to_string(f.dir.join("pid")).unwrap();

    let lapses = branchyard_support::time::now_ms() + u64::try_from(lease.as_millis()).unwrap();
    let expires = i64::try_from(lapses).unwrap();
    let state = rusqlite::Connection::open(f.root.join(".branchyard/state.db")).unwrap();
    for sql in [
        "UPDATE processes SET host = 'elsewhere'",
        "UPDATE steps SET intent = json_set(intent, '$.host', 'elsewhere') \
         WHERE json_extract(intent, '$.host') IS NOT NULL",
    ] {
        assert!(state.execute(sql, []).unwrap() > 0, "{sql}");
    }
    let leased = "UPDATE leases SET host = 'elsewhere', expires_ms = ?1 WHERE owner IS NOT NULL";
    assert_eq!(state.execute(leased, [expires]).unwrap(), 1);
    let queue = rusqlite::Connection::open(f.data.join("state.db")).unwrap();
    let claimed = "UPDATE operation_queue SET host = 'elsewhere', lease_until = ?1";
    assert_eq!(queue.execute(claimed, [expires]).unwrap(), 1);
    (far, pid.trim().parse().unwrap(), lapses)
}

/// A worker on another host is taken over once its claim and its turn's
/// lease have lapsed, not before, and nothing is killed here by what was
/// recorded there: that pid is some other process on this host, which what
/// is left of the turn stands for.
#[test]
fn a_worker_on_another_host_is_taken_over_once_its_leases_lapse() {
    let f = Fixture::new();
    let mark = f.dir.join("mark");
    let prompt = running_until(&mark, &f.dir.join("pid"));
    let (far, running, lapses) = killed_on_another_host(&f, &prompt, Duration::from_secs(2));
    std::fs::write(&mark, "").unwrap();

    let (_second, client) = serve(&f, &[]);
    succeeded(&client, &far);
    let now = branchyard_support::time::now_ms();
    assert!(now >= lapses, "taken over {} ms early", lapses - now);
    assert_eq!(prompts(&client, "far").len(), 2);
    let log = client.repo("app").events("far", 0).unwrap().events;
    let recovered: Vec<_> = log
        .iter()
        .filter_map(|e| match &e.activity {
            Activity::Recovered { reason, killed } => Some((reason, killed)),
            _ => None,
        })
        .collect();
    assert_eq!(recovered.len(), 1, "{recovered:?}");
    assert!(recovered[0].0.contains("lease expired"), "{recovered:?}");
    assert!(recovered[0].1.is_empty(), "{recovered:?}");
    assert!(wait::alive(running), "a pid of another host was killed");
    branchyard_support::kill_process(running);
}

/// The next worker needs the branch's worktree at the same path, on storage
/// both hosts reach. Without it the operation fails and says so, and nothing
/// is submitted anywhere else.
#[test]
fn a_takeover_without_the_worktree_submits_nothing() {
    let f = Fixture::new();
    let prompt = running_until(&f.dir.join("mark"), &f.dir.join("pid"));
    let (far, running, _) = killed_on_another_host(&f, &prompt, Duration::from_millis(1));
    branchyard_support::kill_process(running);
    let worktree = f.root.join(".branchyard/worktrees/far");
    std::fs::rename(&worktree, f.dir.join("only-there")).unwrap();

    let (_second, client) = serve(&f, &[]);
    let ended = client.wait(&far.id).unwrap();
    assert_eq!(ended.state, OperationState::Failed, "{ended:?}");
    let why = ended.error.unwrap().message;
    assert!(why.contains("is missing"), "{why}");
    assert_eq!(prompts(&client, "far").len(), 1);
}
