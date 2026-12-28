//! The engine stopped before and after every call to a sandbox provider, and
//! told that the call failed: a turn in a container, through a stand-in for
//! the Docker command line (`tests/fixtures/native-docker`). It proves the
//! engine's side only, not what a real daemon does.
//!
//! On top of what any turn owes: no container is left, and none is still
//! listed as running.

use super::*;

const DOCKER_SHIM: &str = r#"#!/bin/sh
echo "$*" >> "$BY_DOCKER_LOG"
n=$(wc -l < "$BY_DOCKER_LOG")
if [ "${BY_DOCKER_FAULT#*:}" = "$((n))" ]; then
    : > "$BY_FAULT_AT.fired"
    case "$BY_DOCKER_FAULT" in
        before:*) kill -9 $PPID; exit 137 ;;
        after:*) "$BY_REAL_DOCKER" "$@"; kill -9 $PPID; exit 137 ;;
        fail:*) echo "error during connect: the daemon went away" >&2; exit 1 ;;
        lost:*) "$BY_REAL_DOCKER" "$@" > /dev/null
            echo "error during connect: unexpected EOF" >&2; exit 1 ;;
    esac
fi
exec "$BY_REAL_DOCKER" "$@"
"#;

pub(super) fn container() -> crate::Provider {
    crate::Provider::container(crate::ContainerOptions {
        image: format!("example.test/runtime@sha256:{}", "a".repeat(64)),
        ..Default::default()
    })
}

impl Trial {
    fn sandboxed() -> Trial {
        let trial = Trial::new();
        let docker = trial.path("docker");
        std::fs::create_dir(&docker).unwrap();
        std::fs::write(
            docker.join("host-agent"),
            trial.path("agent").to_str().unwrap(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/native-docker"),
            docker.join("docker"),
        )
        .unwrap();
        script(&trial.path("bin/docker"), DOCKER_SHIM);
        trial
    }

    fn act_in_container(&self, act: Act, fault: &str) -> ExitStatus {
        let said = std::fs::File::create(self.path("said")).unwrap();
        self.command(act, None)
            .env("BY_SWEEP_CONTAINER", "1")
            .env("BY_DOCKER_FAULT", fault)
            .env("BY_DOCKER_LOG", self.path("docker.log"))
            .env("BY_REAL_DOCKER", self.path("docker/docker"))
            .env("BRANCHYARD_REGISTRY", self.path("registry.db"))
            .stderr(said)
            .status()
            .unwrap()
    }

    fn judge_container(&self) -> Result<(), String> {
        let recovered = self.act_in_container(Act::Recover, "none");
        check(recovered.success(), || {
            "the repository does not open".into()
        })?;
        self.no_container("once recovered")?;
        let yard = self.yard()?;
        agrees(&yard)?;
        let before = match yard.branch(NAME) {
            Ok(branch) => Some(branch.info().status.clone()),
            Err(Error::UnknownBranch(_)) => None,
            Err(error) => return Err(format!("inspect: {error}")),
        };
        let on = match before {
            Some(BranchStatus::Ready) => None,
            Some(_) => Some(Act::Retry),
            None => Some(Act::Run),
        };
        if let Some(on) = on {
            check(self.act_in_container(on, "none").success(), || {
                let said = std::fs::read_to_string(self.path("said")).unwrap();
                format!("no way on from {before:?}: {said}")
            })?;
            self.no_container("after the next turn")?;
        }
        yard.merge(NAME, "main")
            .map_err(|error| format!("merge from {before:?}: {error}"))?;
        agrees(&yard)?;
        self.whole(Act::Run, &yard, before)
    }

    fn no_container(&self, when: &str) -> Result<(), String> {
        // Not there when no call reached the provider.
        let state = self.path("docker/docker.json");
        if state.exists() {
            let state = std::fs::read_to_string(state).map_err(|e| e.to_string())?;
            check(!state.contains("\"container\""), || {
                format!("a container is left {when}")
            })?;
        }
        let live = rusqlite::Connection::open(self.path("registry.db"))
            .and_then(|db| {
                db.query_row(
                    "SELECT count(*) FROM services WHERE kind = 'sandbox' AND state = 'live'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
            })
            .unwrap_or(0);
        check(live == 0, || {
            format!("{live} sandboxes are listed live {when}")
        })
    }
}

/// One call in six from `part`: all of them in one test outlast a slow
/// runner's limit for a test.
fn sweep_docker(mode: &str, part: usize) {
    sweep(&format!("Docker {mode}, part {part} of 6"), 2, |n| {
        let trial = Trial::sandboxed();
        let call = 6 * (n - 1) + part;
        let status = trial.act_in_container(Act::Run, &format!("{mode}:{call}"));
        if !trial.fired() && !status.success() {
            return (true, Err(format!("failed with no fault ({status})")));
        }
        let judged = trial
            .judge_container()
            .map_err(|why| format!("{why} (child: {status})"));
        (trial.fired(), judged)
    });
}

/// A test for each sixth of the calls.
macro_rules! every_provider_call {
    ($($name:ident: $mode:literal,)*) => {$(
        mod $name {
            use super::sweep_docker;

            #[test]
            fn first() {
                sweep_docker($mode, 1);
            }

            #[test]
            fn second() {
                sweep_docker($mode, 2);
            }

            #[test]
            fn third() {
                sweep_docker($mode, 3);
            }

            #[test]
            fn fourth() {
                sweep_docker($mode, 4);
            }

            #[test]
            fn fifth() {
                sweep_docker($mode, 5);
            }

            #[test]
            fn sixth() {
                sweep_docker($mode, 6);
            }
        }
    )*};
}

every_provider_call! {
    a_sandboxed_turn_survives_a_crash_before_every_provider_call: "before",
    a_sandboxed_turn_survives_a_crash_after_every_provider_call: "after",
    a_sandboxed_turn_survives_a_provider_call_that_fails: "fail",
    a_sandboxed_turn_survives_a_provider_call_whose_answer_is_lost: "lost",
}
