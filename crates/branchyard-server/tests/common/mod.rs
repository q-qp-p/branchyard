//! In-process servers over real HTTP on 127.0.0.1, temporary repositories,
//! the fake ACP agent, and a shell stand-in for Claude Code that reports a
//! cost. Hermetic: no real harness and no network beyond
//! loopback. Requires `git` and `sh`.

#![allow(dead_code)]
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::unwrap_used
)] // tests: a panic is the failure report
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Once;
use std::time::Duration;

use branchyard_client::api::{Operation, PolicySpec, TaskRequest};
use branchyard_client::{new_key, Client};
use branchyard_server::config::{Principal, TenantPolicy, Token};
use branchyard_server::store::{Lane, OperationStore, SqliteStore};
use branchyard_server::{Config, Running, Stopped};
use branchyard_testkit::wait;

pub use branchyard_testkit::fake_agent_here as fake_agent;

pub const TOKEN: &str = "test-token-0123456789";

static HERMETIC: Once = Once::new();

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// A temporary directory with a repository at `repo/` (one commit on
/// `main`) and a server data directory at `data/`. Removed on drop.
pub struct Fixture {
    pub dir: PathBuf,
    pub root: PathBuf,
    pub data: PathBuf,

    _scratch: branchyard_testkit::Scratch,
}

impl Fixture {
    pub fn new() -> Fixture {
        HERMETIC.call_once(|| {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        });
        // Build the agent before any test body starts timing.
        fake_agent();
        let scratch = branchyard_testkit::Scratch::new("server");
        let dir = scratch.path().to_path_buf();
        fs::create_dir_all(dir.join("repo")).unwrap();
        let root = dir.join("repo");
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["config", "user.email", "test@localhost"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        fs::write(root.join("a.txt"), "one\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "initial"]);
        Fixture {
            data: dir.join("data"),
            dir,
            root,
            _scratch: scratch,
        }
    }

    /// A second repository under this fixture's directory, with one commit
    /// on `main`, for tests of more than one served repository (such as
    /// per-tenant repository ownership). Not served unless added to a
    /// `Config`'s `repos`.
    pub fn extra_repo(&self, name: &str) -> PathBuf {
        let root = self.dir.join(name);
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["config", "user.email", "test@localhost"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        fs::write(root.join("a.txt"), "one\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "initial"]);
        root
    }

    /// A configuration serving the repository as `app` on an ephemeral
    /// loopback port, with the fake agent as `gemini-cli`.
    pub fn config(&self) -> Config {
        let mut config = Config::new(self.data.clone());
        config.listen = "127.0.0.1:0".parse().unwrap();
        config.repos = vec![("app".into(), self.root.clone())];
        config.tokens = vec![Token {
            name: "tester".into(),
            secret: TOKEN.into(),
        }];
        config.harness_commands.insert(
            "gemini-cli".into(),
            vec![fake_agent().display().to_string()],
        );
        config.shutdown_grace = Duration::from_secs(10);
        config.poll_interval = Duration::from_millis(100);
        config.log_requests = false;
        // Never this machine's real harnesses: a worker advertises none
        // unless a test gives it an inventory (tests/inventory.rs).
        config.inventory_source = Some(branchyard_server::ops::InventorySource(
            std::sync::Arc::new(|| None),
        ));
        config
    }
}

/// The `branchyard-server` binary, as a process of its own that a test can
/// kill, on an ephemeral port, serving the fixture's repository with the
/// fake agent, with `extra` arguments; and its URL.
pub fn spawn_with(f: &Fixture, grace: &str, extra: &[&str]) -> (Child, String) {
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

/// A server on its own runtime. Shut down on drop.
pub struct Server {
    pub runtime: tokio::runtime::Runtime,
    pub running: Option<Running>,
    pub addr: SocketAddr,
}

impl Server {
    pub fn start(config: Config) -> Server {
        Server::try_start(config).unwrap()
    }

    pub fn try_start(config: Config) -> Result<Server, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let running = runtime.block_on(branchyard_server::start(config))?;
        let addr = running.local_addr();
        Ok(Server {
            runtime,
            running: Some(running),
            addr,
        })
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn client(&self) -> Client {
        Client::new(&self.url(), TOKEN).unwrap()
    }

    /// Shut down and wait, as a signal would.
    pub fn stop(mut self) -> Stopped {
        self.stop_inner()
    }

    fn stop_inner(&mut self) -> Stopped {
        let running = self.running.take().expect("running");
        running.shutdown();
        self.runtime.block_on(running.wait())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.running.is_some() {
            self.stop_inner();
        }
    }
}

pub const ACME_TOKEN: &str = "acme-token-0123456789ab";
pub const GLOBEX_TOKEN: &str = "globex-token-0123456789";

/// Two tenants on `config`: `acme` owning `app` and `globex` owning the
/// repository at `appb` (served as `appb`), each with one principal of its
/// own name holding every scope ([`ACME_TOKEN`], [`GLOBEX_TOKEN`]), and
/// `tenant_max_running` as both tenants' `max_running`.
pub fn two_tenants(config: &mut Config, appb: PathBuf, tenant_max_running: Option<usize>) {
    config.repos.push(("appb".into(), appb));
    config.tokens = Vec::new();
    for (tenant, secret, repo) in [
        ("acme", ACME_TOKEN, "app"),
        ("globex", GLOBEX_TOKEN, "appb"),
    ] {
        config.tokens.push(Token {
            name: tenant.into(),
            secret: secret.into(),
        });
        let mut principal = Principal::default_for(tenant);
        principal.tenant = tenant.into();
        config.principals.insert(tenant.into(), principal);
        config.tenants.insert(
            tenant.into(),
            TenantPolicy {
                repos: Some([repo.to_owned()].into_iter().collect()),
                max_running: tenant_max_running,
                ..TenantPolicy::default()
            },
        );
    }
}

pub const GLOBEX_ADMIN_TOKEN: &str = "globex-admin-token-0123456789";

/// After [`two_tenants`]: acme's and globex's principals lose `admin`, and
/// globex gains a principal holding every scope, `globex-admin`
/// ([`GLOBEX_ADMIN_TOKEN`]). It differs from globex's other principal only
/// by `admin`.
pub fn one_admin(config: &mut Config) {
    for name in ["acme", "globex"] {
        let principal = config.principals.get_mut(name).expect("two_tenants first");
        principal.scopes.remove("admin");
    }
    config.tokens.push(Token {
        name: "globex-admin".into(),
        secret: GLOBEX_ADMIN_TOKEN.into(),
    });
    let mut admin = Principal::default_for("globex-admin");
    admin.tenant = "globex".into();
    config.principals.insert("globex-admin".into(), admin);
}

/// Whether `branch` of `repo` exists and its harness has been sent a
/// prompt: its turn has started.
pub fn started(client: &Client, repo: &str, branch: &str) -> bool {
    client.repo(repo).events(branch, 0).is_ok_and(|page| {
        page.events
            .iter()
            .any(|e| matches!(e.activity, branchyard::Activity::Prompt(_)))
    })
}

/// The lane operation `id` was admitted on, read from the operation store
/// of the server whose data directory is `data`: the wire leaves it out.
pub fn lane(data: &Path, id: &str) -> Lane {
    SqliteStore::open(data.join("state.db"), None)
        .unwrap()
        .get(id)
        .unwrap()
        .expect("the operation is stored")
        .lane
}

/// A task for the fake agent, allowed every permission.
pub fn task(prompt: &str, name: &str) -> TaskRequest {
    TaskRequest {
        prompt: prompt.into(),
        harness: Some("gemini-cli".into()),
        name: Some(name.into()),
        policy: PolicySpec::allow_all(),
        ..TaskRequest::default()
    }
}

/// A stand-in for Claude Code's stream-json protocol that spends what its
/// prompt names (`SPEND=0.25`) and reports, as Claude Code does, its
/// session's running total in `total_cost_usd`, kept in the branch's
/// private temporary directory. It answers every control request and
/// exits when asked to end its session or when its input closes.
const COSTLY: &str = r#"
reply() {
  id=$(printf '%s' "$1" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id"
}
session=costly-session; previous=
for a in "$@"; do [ "$previous" = --resume ] && session=$a; previous=$a; done
read -r line; reply "$line"
read -r prompt
printf '{"type":"system","subtype":"init","session_id":"%s","permissionMode":"default"}\n' "$session"
spend=$(printf '%s' "$prompt" | sed -n 's/.*SPEND=\([0-9.]*\).*/\1/p')
before=$(cat "$TMPDIR/spent" 2>/dev/null || echo 0)
total=$(awk -v spend="${spend:-0}" -v before="$before" 'BEGIN { print before + spend }')
printf '%s' "$total" > "$TMPDIR/spent"
printf '{"type":"result","subtype":"success","is_error":false,"result":"spent","total_cost_usd":%s}\n' "$total"
while read -r line; do
  case "$line" in
    *end_session*) reply "$line"; exit 0;;
    *control_request*) reply "$line";;
  esac
done
"#;

/// Serve [`COSTLY`] as the `claude-code` harness, a harness that reports
/// what it spends (the fake ACP agent reports nothing).
pub fn costly_harness(config: &mut Config) {
    config.harness_commands.insert(
        "claude-code".into(),
        vec!["sh".into(), "-c".into(), COSTLY.into(), "claude".into()],
    );
}

/// A task for [`costly_harness`], allowed every permission.
pub fn costly_task(prompt: &str, name: &str) -> TaskRequest {
    TaskRequest {
        harness: Some("claude-code".into()),
        ..task(prompt, name)
    }
}

/// Submit and wait for the result.
pub fn run(client: &Client, request: &TaskRequest) -> Operation {
    let op = client.repo("app").submit_task(request, &new_key()).unwrap();
    await_operation(client, &op.id)
}

/// A raw HTTP/1.1 exchange: status and body.
pub fn raw(addr: SocketAddr, request: &str) -> (u16, String, String) {
    raw_bytes(addr, request.as_bytes())
}

pub fn raw_bytes(addr: SocketAddr, request: &[u8]) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    // The server may answer and close before reading everything.
    branchyard_support::best_effort("send a raw request", stream.write_all(request));
    let mut response = Vec::new();
    branchyard_support::best_effort("read a raw response", stream.read_to_end(&mut response));
    let text = String::from_utf8_lossy(&response).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, head.to_owned(), body.to_owned())
}

/// A JSON `POST` as raw bytes, with optional extra header lines.
pub fn post(path: &str, token: Option<&str>, extra: &str, body: &str) -> String {
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{auth}{extra}\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

pub fn get(path: &str, token: Option<&str>) -> String {
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{auth}\r\n")
}

/// Wait for operation `id` to reach a terminal state; returns it.
pub fn await_operation(client: &Client, id: &str) -> Operation {
    wait::until(&format!("operation {id} to finish"), || {
        let op = client.operation(id).unwrap();
        if op.state.is_terminal() {
            Ok(op)
        } else {
            Err(format!("{:?}", op.state))
        }
    })
}
