#!/usr/bin/env python3
"""Re-run the macOS jobs of a release that GitHub dropped because no Mac was free.

    python3 tools/retry_macos_jobs.py --repo OWNER/NAME             re-run what qualifies
    python3 tools/retry_macos_jobs.py --repo OWNER/NAME --dry-run   say what it would re-run

GitHub cancels a job that waits too long for a macOS runner, and the whole
Release run then fails with nothing wrong in it. `.github/workflows/retry-macos.yml`
runs this every 15 minutes. It re-runs a Release run only when all of this holds:

- the run is on a version tag, started in the last three days, and failed;
- every job that did not pass is a macOS job that never started and carries
  GitHub's own note that no runner took it;
- the run has had fewer than 20 attempts, counting the ones a person started.

One job that failed for any other reason stops the retry, so a real failure
stays red until someone looks at it. A run that a person cancelled is left alone.

Needs `gh` with permission to write Actions. Standard library only. See
docs/distribution.md, "When no Mac is free".
"""

import argparse
import json
import subprocess
import sys
from datetime import UTC, datetime, timedelta
from typing import Any

from release_version import VERSION

NOT_ACQUIRED = "The job was not acquired by Runner"
MAX_ATTEMPTS = 20
MAX_AGE = timedelta(days=3)
PASSED = {"success", "skipped", "neutral"}


def gh(*args: str) -> Any:
    """What `gh api ARGS` answers, parsed; a refusal raises with GitHub's words."""
    done = subprocess.run(["gh", "api", *args], capture_output=True, text=True)
    if done.returncode != 0:
        raise RuntimeError(f"gh api {' '.join(args)} failed: {done.stderr.strip() or done.stdout.strip()}")
    return json.loads(done.stdout) if done.stdout.strip() else None


def is_recent_release(run: dict[str, Any], now: datetime) -> bool:
    """A failed Release run on a version tag, young enough to still matter."""
    tag = run["head_branch"] or ""
    return (
        run["event"] in {"push", "workflow_dispatch"}
        and tag.startswith("v")
        and VERSION.fullmatch(tag[1:]) is not None
        and run["status"] == "completed"
        and run["conclusion"] == "failure"
        and now - datetime.fromisoformat(run["created_at"]) <= MAX_AGE
    )


def never_started_on_a_mac(job: dict[str, Any]) -> bool:
    """A macOS job that GitHub cancelled before any runner took it."""
    return (
        job["conclusion"] == "cancelled"
        and not job["runner_id"]
        and not job["steps"]
        and any(label.startswith("macos-") for label in job["labels"])
    )


def blocker(repo: str, run: dict[str, Any]) -> str | None:
    """Why this run must not be re-run, or None when only missing Macs stopped it."""
    listing = gh(f"repos/{repo}/actions/runs/{run['id']}/jobs?filter=latest&per_page=100")
    jobs = listing["jobs"]
    if len(jobs) != listing["total_count"]:
        return f"it has {listing['total_count']} jobs and only {len(jobs)} could be read"
    missing = [job for job in jobs if job["conclusion"] not in PASSED]
    if not missing:
        return "no job failed"
    for job in missing:
        if not never_started_on_a_mac(job):
            return f"{job['name']} ended as {job['conclusion']}, which a free Mac would not fix"
        notes = gh(f"repos/{repo}/check-runs/{job['id']}/annotations")
        if not any(note["message"].startswith(NOT_ACQUIRED) for note in notes):
            return f"{job['name']} was cancelled, and GitHub does not say that no runner took it"
    if run["run_attempt"] >= MAX_ATTEMPTS:
        return f"it has had {run['run_attempt']} attempts, and the limit is {MAX_ATTEMPTS}"
    return None


def retry(repo: str, now: datetime, dry_run: bool) -> list[str]:
    """Re-run every release that only waits for a Mac; one line for each release looked at."""
    lines = []
    runs = gh(f"repos/{repo}/actions/workflows/release.yml/runs?status=failure&per_page=50")["workflow_runs"]
    for run in runs:
        if not is_recent_release(run, now):
            continue
        name = f"{run['head_branch']} (run {run['id']}, attempt {run['run_attempt']})"
        reason = blocker(repo, run)
        if reason:
            lines.append(f"left alone: {name}: {reason}")
        elif dry_run:
            lines.append(f"would re-run: {name}")
        else:
            gh("-X", "POST", f"repos/{repo}/actions/runs/{run['id']}/rerun-failed-jobs")
            lines.append(f"re-ran: {name}: no Mac was free")
    return lines or ["no failed release from the last three days"]


def main() -> int:
    """Print one line for each release; 1 when GitHub refused a request."""
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--repo", required=True, metavar="OWNER/NAME")
    parser.add_argument("--dry-run", action="store_true", help="say what it would re-run, and re-run nothing")
    args = parser.parse_args()
    try:
        print("\n".join(retry(args.repo, datetime.now(UTC), args.dry_run)))
    except RuntimeError as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
