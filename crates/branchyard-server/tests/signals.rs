//! The `branchyard-server` binary stopped by SIGTERM (what `docker stop`
//! sends) and SIGINT: each starts the same graceful shutdown, and the
//! process exits within its grace period even with a running operation and
//! a connection that never finishes its request; and what it logs about
//! its token, closed connections and a shutdown. Unix only; requires
//! `kill`.
#![cfg(unix)]
#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use branchyard_client::api::OperationState;
use branchyard_client::{new_key, Client};
use branchyard_testkit::wait;
use common::{fake_agent, started, task, Fixture, TOKEN};

/// The server binary on an ephemeral port, serving the fixture's
/// repository with the fake agent, and its URL.
fn spawn(f: &Fixture, grace: &str) -> (Child, String) {
    spawn_with(f, grace, &[])
}

/// [`spawn`] with more arguments.
fn spawn_with(f: &Fixture, grace: &str, extra: &[&str]) -> (Child, String) {
    let token = f.dir.join("token");
    std::fs::write(&token, format!("{TOKEN}\n")).unwrap();
    let mut child =
        branchyard_testkit::hermetic(&mut Command::new(env!("CARGO_BIN_EXE_branchyard-server")))
            .args([
                "--listen",
                "127.0.0.1:0",
                "--quiet",
                "--shutdown-grace",
                grace,
            ])
            .args(extra)
            .arg("--repo")
            .arg(format!("app={}", f.root.display()))
            .arg("--data-dir")
            .arg(&f.data)
            .arg("--token-file")
            .arg(&token)
            .arg("--harness-command")
            .arg(format!("gemini-cli={}", fake_agent().display()))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let url = line
        .trim()
        .strip_prefix("listening on ")
        .unwrap_or_else(|| panic!("server did not start: {line:?}"))
        .to_owned();
    (child, url)
}

/// Send `signal` and time the exit; kills the server after `limit`.
fn stop(child: &mut Child, signal: &str, limit: Duration) -> (Option<i32>, Duration, String) {
    let sent = Instant::now();
    let status = Command::new("kill")
        .args([&format!("-{signal}"), &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let exited = wait::try_until_for(limit, || child.try_wait().unwrap());
    let elapsed = sent.elapsed();
    match exited {
        Ok(status) => {
            // Empty when the log went to a file instead.
            let mut stderr = String::new();
            if let Some(mut piped) = child.stderr.take() {
                std::io::Read::read_to_string(&mut piped, &mut stderr).unwrap();
            }
            (status.code(), elapsed, stderr)
        }
        Err(_) => {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("still running {limit:?} after SIG{signal}");
        }
    }
}

/// What `branchyard-server` (and `by serve`) logs when started as
/// docs/server.md starts it, with no token: where the token it made is, in
/// one sentence; nothing above debug when a client closes the event stream
/// it was reading (every `by --remote run` does once its work is done: on
/// 27 October 2026 each left `WARN best-effort step failed: serve a
/// connection: connection closed before message completed`); and, at a
/// shutdown, what runs and gets the grace period, what stays queued, and
/// what became of them, where it said only `shutting down; running
/// operations may finish`.
#[test]
fn the_log_says_where_the_token_is_and_what_a_shutdown_did() {
    let f = Fixture::new();
    let log_path = f.dir.join("server.log");
    let mut child =
        branchyard_testkit::hermetic(&mut Command::new(env!("CARGO_BIN_EXE_branchyard-server")))
            .env("BRANCHYARD_LOG", "info,branchyard_server::serve=debug")
            .args([
                "--listen",
                "127.0.0.1:0",
                "--shutdown-grace",
                "4",
                "--max-running",
                "1",
                "--no-inventory",
            ])
            .arg("--repo")
            .arg(format!("app={}", f.root.display()))
            .arg("--data-dir")
            .arg(&f.data)
            .arg("--harness-command")
            .arg(format!("gemini-cli={}", fake_agent().display()))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let url = line
        .trim()
        .strip_prefix("listening on ")
        .unwrap_or_else(|| panic!("server did not start: {line:?}"))
        .to_owned();
    let log = || std::fs::read_to_string(&log_path).unwrap();
    let token_file = f.data.join("token");
    let token = std::fs::read_to_string(&token_file).unwrap();
    assert!(
        log().contains(&format!(
            "created a token in {}; clients pass --token-file with it",
            token_file.display()
        )),
        "{}",
        log()
    );
    let client = Client::new(&url, token.trim()).unwrap();

    // A client reads the event stream, then goes away.
    let mut stream = TcpStream::connect(url.strip_prefix("http://").unwrap()).unwrap();
    write!(
        stream,
        "GET /v1/repos/app/events/stream HTTP/1.1\r\nHost: x\r\n\
         Authorization: Bearer {}\r\n\r\n",
        token.trim()
    )
    .unwrap();
    let mut status = String::new();
    BufReader::new(stream.try_clone().unwrap())
        .read_line(&mut status)
        .unwrap();
    assert!(status.contains(" 200 "), "the stream: {status:?}");
    drop(stream);

    // One operation runs (and never ends by itself); with --max-running 1
    // the next waits in the queue. The first one's events go to the
    // closed stream.
    let repo = client.repo("app");
    repo.submit_task(&task("HANG", "held"), &new_key()).unwrap();
    wait::until("the turn to start", || started(&client, "app", "held"));
    let queued = repo
        .submit_task(&task("WRITE w.txt=1", "waits"), &new_key())
        .unwrap();
    wait::until("the server to see the stream's client gone", || {
        log().contains("a client closed its connection")
    });

    let (code, _, _) = stop(&mut child, "TERM", Duration::from_secs(30));
    assert_eq!(code, Some(0), "{}", log());
    let log = log();
    assert!(!log.contains("wrote a secret file"), "{log}");
    assert!(!log.contains("serve a connection"), "{log}");
    assert!(
        log.contains(
            "shutting down: 1 running operation may finish within 4s (signal again to stop \
             waiting); 1 queued stay queued for the next start"
        ),
        "{log}"
    );
    assert!(
        log.contains(
            "stopped: 0 finished within the grace period; 1 stopped cleanly for the shutdown; 1 \
             left in the queue for the next start, or another server on the database"
        ),
        "{log}"
    );
    // The queued one runs after the next start.
    let (mut again, url) = spawn(&f, "0");
    let restarted = Client::new(&url, TOKEN).unwrap();
    let ran = restarted.wait(&queued.id).unwrap();
    assert_eq!(ran.state, OperationState::Succeeded, "{ran:?}");
    let (code, _, _) = stop(&mut again, "INT", Duration::from_secs(20));
    assert_eq!(code, Some(0));
}

#[test]
fn sigterm_and_sigint_stop_an_idle_server_at_once() {
    for signal in ["TERM", "INT"] {
        let f = Fixture::new();
        let (mut child, url) = spawn(&f, "60");
        // An open event stream ends with the shutdown too.
        let mut stream = TcpStream::connect(url.strip_prefix("http://").unwrap()).unwrap();
        write!(
            stream,
            "GET /v1/repos/app/events/stream HTTP/1.1\r\nHost: x\r\n\
             Authorization: Bearer {TOKEN}\r\n\r\n"
        )
        .unwrap();
        // The stream is established once the server has answered with its
        // headers; the signal goes after that, not after a guess.
        let mut headers = BufReader::new(stream.try_clone().unwrap());
        stream
            .set_read_timeout(Some(wait::scaled(Duration::from_secs(30))))
            .unwrap();
        let mut status = String::new();
        headers.read_line(&mut status).unwrap();
        assert!(status.contains(" 200 "), "the stream: {status:?}");
        loop {
            let mut line = String::new();
            headers.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
        }
        let (code, elapsed, stderr) = stop(&mut child, signal, Duration::from_secs(20));
        assert_eq!(code, Some(0), "SIG{signal}: {stderr}");
        // Contract: an idle server does not wait out its grace period (60 s
        // here). The bound is a sixth of it: room for the spawn of `kill` and
        // a coverage-instrumented shutdown on a loaded runner, and still far
        // under the 60 s a server that waited would take.
        assert!(
            elapsed < wait::scaled(Duration::from_secs(10)),
            "SIG{signal} took {elapsed:?}"
        );
    }
}

/// `--shutdown-grace 6` with a turn that never ends and a client that sent
/// half a request: the process is gone within the grace period (plus the
/// time to record the operation), not the grace period plus the ten
/// seconds connections used to get first. The turn is stopped cleanly in
/// the grace period's last 2 seconds: its operation succeeds and its branch
/// is `interrupted`, cancelled by the server's shutdown, with a known
/// outcome rather than lost with the process.
#[test]
fn sigterm_stops_the_server_within_its_grace_period() {
    let f = Fixture::new();
    let (mut child, url) = spawn(&f, "6");
    let client = Client::new(&url, TOKEN).unwrap();
    let op = client
        .repo("app")
        .submit_task(&task("HANG", "held"), &new_key())
        .unwrap();
    wait::until("the turn to start", || started(&client, "app", "held"));
    let addr = url.strip_prefix("http://").unwrap();
    let mut slow = TcpStream::connect(addr).unwrap();
    slow.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n")
        .unwrap();
    // Connections are accepted in the order they arrive: a request that
    // gets its answer on a later connection means the slow one was
    // accepted before it and is being read.
    let mut probe = TcpStream::connect(addr).unwrap();
    probe
        .set_read_timeout(Some(wait::scaled(Duration::from_secs(30))))
        .unwrap();
    probe
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    std::io::Read::read_to_string(&mut probe, &mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer:?}");
    let (code, elapsed, stderr) = stop(&mut child, "TERM", Duration::from_secs(30));
    assert_eq!(code, Some(0), "{stderr}");
    // Contract: a running operation gets the grace period less the time
    // kept for stopping it (6 s less 2 s) to finish on its own. The clock
    // is the server's, so this bound is not scaled.
    assert!(
        elapsed >= Duration::from_millis(3900),
        "running operations get the grace period: {elapsed:?}"
    );
    // Contract: the process is gone within the grace period plus the time
    // to record the operation, not the grace period plus the ten seconds
    // connections used to get first. The bound is the grace period plus a
    // margin of 5 s (half of that regression's ten) for the spawn of `kill`
    // and a slow, instrumented shutdown.
    assert!(
        elapsed < wait::scaled(Duration::from_secs(11)),
        "SIGTERM took {elapsed:?}; the grace period is 6s"
    );
    drop(slow);
    // The next start finds the operation finished, its turn stopped for
    // the shutdown: the branch is interrupted with a known outcome, and
    // nothing was left for recovery to call lost.
    let (mut again, url) = spawn(&f, "0");
    let client = Client::new(&url, TOKEN).unwrap();
    let state = client.operation(&op.id).unwrap().state;
    assert_eq!(state, OperationState::Succeeded, "{stderr}");
    let held = client.repo("app").branch("held").unwrap();
    assert_eq!(
        held.status,
        branchyard::BranchStatus::Interrupted,
        "{held:?}"
    );
    let log = client.repo("app").events("held", 0).unwrap().events;
    assert!(
        log.iter().any(|e| matches!(&e.activity,
            branchyard::Activity::Warning(w) if w == "cancelled by the server's shutdown")),
        "{log:?}"
    );
    assert!(
        !log.iter()
            .any(|e| matches!(e.activity, branchyard::Activity::Recovered { .. })),
        "{log:?}"
    );
    let (code, _, _) = stop(&mut again, "INT", Duration::from_secs(20));
    assert_eq!(code, Some(0));
}

/// A server killed in the middle of a turn: with `auto_resume` the next one
/// goes on with the task, in the same operation, on what the turn left.
/// Killed again, with none left, the operation is `interrupted` as any other.
#[test]
fn a_killed_servers_task_is_gone_on_with_as_often_as_it_asked() {
    let f = Fixture::new();
    let mark = f.dir.join("mark");
    let submit = |client: &Client, name: &str, prompt: &str| {
        let request = branchyard_client::api::TaskRequest {
            auto_resume: 1,
            ..task(prompt, name)
        };
        let repo = client.repo("app");
        repo.submit_task(&request, &new_key()).unwrap()
    };
    let prompts = |client: &Client, name: &str| {
        let log = client.repo("app").events(name, 0);
        let log = log.map(|log| log.events).unwrap_or_default();
        log.iter()
            .filter(|e| matches!(e.activity, branchyard::Activity::Prompt(_)))
            .count()
    };

    let (mut first, url) = spawn(&f, "60");
    let client = Client::new(&url, TOKEN).unwrap();
    let hangs = submit(&client, "hangs", "HANG");
    // Hangs until `mark` says it may finish.
    let ends = submit(
        &client,
        "ends",
        &format!(
            "SH echo here >> kept.txt; test -e '{}' || exec sleep 600",
            mark.display()
        ),
    );
    let kept = f.root.join(".branchyard/worktrees/ends/kept.txt");
    wait::until("both turns to start", || {
        prompts(&client, "hangs") == 1 && kept.exists()
    });
    first.kill().unwrap();
    first.wait().unwrap();
    std::fs::write(&mark, "").unwrap();

    let (mut second, url) = spawn(&f, "60");
    let client = Client::new(&url, TOKEN).unwrap();
    let ended = client.wait(&ends.id).unwrap();
    assert_eq!(ended.state, OperationState::Succeeded, "{ended:?}");
    assert_eq!(ended.resumes, 1);
    let branch = client.repo("app").branch("ends").unwrap();
    assert_eq!(branch.status, branchyard::BranchStatus::Ready, "{branch:?}");
    assert_eq!(prompts(&client, "ends"), 2);
    let kept = std::fs::read_to_string(branch.worktree.join("kept.txt")).unwrap();
    assert_eq!(kept, "here\nhere\n", "the first turn's work is still there");
    wait::until("the other to be gone on with", || {
        prompts(&client, "hangs") == 2
    });
    second.kill().unwrap();
    second.wait().unwrap();

    let (mut third, url) = spawn(&f, "60");
    let client = Client::new(&url, TOKEN).unwrap();
    let ended = client.wait(&hangs.id).unwrap();
    assert_eq!(ended.state, OperationState::Interrupted, "{ended:?}");
    let why = ended.error.unwrap().message;
    assert!(why.contains("its auto_resume of 1 is used up"), "{why}");
    assert_eq!(prompts(&client, "hangs"), 2, "not submitted a third time");
    let (code, _, _) = stop(&mut third, "INT", Duration::from_secs(20));
    assert_eq!(code, Some(0));
}

/// The name a task was planned to have is not reserved. When someone else's
/// branch has it by the time a worker takes the task over, the task's prompt
/// is not sent there.
#[test]
fn a_task_taken_over_never_goes_on_with_someone_elses_branch() {
    use branchyard::Activity;
    use branchyard_server::store::{OperationStore as _, SqliteStore, Worker};
    let f = Fixture::new();
    // One slot, so that the second task is admitted and not started.
    let (mut first, url) = spawn_with(&f, "60", &["--max-running", "1"]);
    let client = Client::new(&url, TOKEN).unwrap();
    let repo = client.repo("app");
    repo.submit_task(&task("HANG", "busy"), &new_key()).unwrap();
    wait::until("the turn to start", || started(&client, "app", "busy"));
    let request = branchyard_client::api::TaskRequest {
        auto_resume: 1,
        ..task("WRITE mine.txt=1", "taken")
    };
    let planned = repo.submit_task(&request, &new_key()).unwrap();
    first.kill().unwrap();
    first.wait().unwrap();

    // The worker that claimed it died before it made anything...
    let store = SqliteStore::open(f.data.join("state.db"), None).unwrap();
    let dead = Worker {
        id: "dead".into(),
        host: "elsewhere".into(),
        ..Worker::current()
    };
    store.reset().unwrap();
    let lease = Duration::from_millis(1);
    let claim = std::iter::from_fn(|| store.claim(&dead, &["app".into()], &[], lease).unwrap())
        .find(|claim| claim.operation.operation.id == planned.id)
        .unwrap();
    let mut running = claim.operation.clone();
    running.operation.state = OperationState::Running;
    assert!(store.start(&dead, claim.fence, &running, lease).unwrap());
    drop(store);
    // ...and a person made a branch of that name meanwhile.
    let yard = branchyard::Yard::open(&f.root).unwrap();
    yard.task("WRITE theirs.txt=1")
        .harness("gemini-cli")
        .command([fake_agent().display().to_string()])
        .policy(branchyard::Policy::allow_all())
        .name("taken")
        .run()
        .unwrap();

    let (mut second, url) = spawn(&f, "60");
    let client = Client::new(&url, TOKEN).unwrap();
    let ended = client.wait(&planned.id).unwrap();
    assert_eq!(ended.state, OperationState::Interrupted, "{ended:?}");
    let why = ended.error.unwrap().message;
    assert!(
        why.contains("taken is not the branch it was planned to make"),
        "{why}"
    );
    let log = yard.branch("taken").unwrap().events().unwrap();
    let asked = log
        .iter()
        .filter(|e| matches!(e.activity, Activity::Prompt(_)));
    assert_eq!(asked.count(), 1, "only its own prompt");
    let (code, _, _) = stop(&mut second, "INT", Duration::from_secs(20));
    assert_eq!(code, Some(0));
}
