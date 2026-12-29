"""tools/retry_macos_jobs.py against a fake `gh`: only a release that waits for a Mac is re-run."""

import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
import retry_macos_jobs  # noqa: E402

REPO = "owner/repo"
# Recorded from Release run 52478449090, attempt 4 (v0.11.0, 29 December 2026).
DROPPED = {
    "id": 162398316462,
    "name": "custom-release-smoke / smoke (macos-15, aarch64-apple-darwin, false)",
    "status": "completed",
    "conclusion": "cancelled",
    "runner_id": 0,
    "labels": ["macos-15"],
    "steps": [],
}
NOTES = [
    {
        "annotation_level": "failure",
        "message": "The job was not acquired by Runner of type hosted even after multiple attempts",
    },
    {
        "annotation_level": "notice",
        "message": "Due to capacity constraints, jobs targeting macOS arm64 runners may experience longer queue times.",
    },
]
PASSED = {**DROPPED, "id": 1, "name": "plan", "conclusion": "success", "runner_id": 7, "labels": ["ubuntu-24.04"]}
SKIPPED = {**DROPPED, "id": 2, "name": "host", "conclusion": "skipped", "labels": []}
FAKE_GH = """#!/usr/bin/env python3
import json, os, sys
answers = json.load(open(os.environ["FAKE_GH_ANSWERS"]))
key = " ".join(sys.argv[2:])
with open(os.environ["FAKE_GH_LOG"], "a") as log:
    log.write(key + "\\n")
if key not in answers:
    sys.exit(f"HTTP 404: {key}")
print(json.dumps(answers[key]))
"""


def release(**changes: Any) -> dict[str, Any]:
    """A failed Release run on a tag, an hour old."""
    return {
        "id": 9,
        "event": "workflow_dispatch",
        "head_branch": "v0.11.0",
        "status": "completed",
        "conclusion": "failure",
        "run_attempt": 4,
        "created_at": (datetime.now(UTC) - timedelta(hours=1)).isoformat(),
        **changes,
    }


class RetryMacosJobs(unittest.TestCase):
    def sweep(self, runs, jobs, notes=NOTES, total=None, refuse=False, args=()):
        """Run the tool; its exit status, its output and the runs it re-ran."""
        answers = {
            f"repos/{REPO}/actions/workflows/release.yml/runs?status=failure&per_page=50": {"workflow_runs": runs},
        }
        for run in runs:
            path = f"repos/{REPO}/actions/runs/{run['id']}"
            count = len(jobs) if total is None else total
            answers[f"{path}/jobs?filter=latest&per_page=100"] = {"total_count": count, "jobs": jobs}
            if not refuse:
                answers[f"-X POST {path}/rerun-failed-jobs"] = {}
        for job in jobs:
            answers[f"repos/{REPO}/check-runs/{job['id']}/annotations"] = notes
        with tempfile.TemporaryDirectory() as tmp:
            fake, log = Path(tmp, "gh"), Path(tmp, "log")
            fake.write_text(FAKE_GH)
            fake.chmod(0o755)
            Path(tmp, "answers").write_text(json.dumps(answers))
            done = subprocess.run(
                [sys.executable, str(ROOT / "tools/retry_macos_jobs.py"), "--repo", REPO, *args],
                capture_output=True,
                text=True,
                env={
                    **os.environ,
                    "PATH": f"{tmp}:{os.environ['PATH']}",
                    "FAKE_GH_ANSWERS": str(Path(tmp, "answers")),
                    "FAKE_GH_LOG": str(log),
                },
            )
            reruns = re.findall(r"^-X POST \S+/runs/(\d+)/rerun-failed-jobs$", log.read_text(), re.M)
        return done.returncode, done.stdout + done.stderr, reruns

    def test_a_release_that_only_waits_for_macs_is_re_run_once(self):
        intel = {**DROPPED, "id": 3, "name": "smoke (macos-15-intel)", "labels": ["macos-15-intel"]}
        status, output, reruns = self.sweep([release()], [PASSED, DROPPED, intel, SKIPPED])
        self.assertEqual((status, reruns), (0, ["9"]), output)
        self.assertIn("re-ran: v0.11.0 (run 9, attempt 4): no Mac was free", output)

    def test_any_other_cause_beside_a_dropped_mac_job_stops_the_retry(self):
        ran = [{"name": "Run tests", "conclusion": "failure"}]
        for change in [
            {"conclusion": "failure", "runner_id": 7, "steps": ran},
            {"conclusion": "timed_out", "runner_id": 7, "steps": ran},
            {"conclusion": "cancelled", "runner_id": 7, "steps": ran},
            {"conclusion": "failure"},
            {"labels": ["ubuntu-24.04"]},
        ]:
            with self.subTest(change=change):
                other = {**DROPPED, "id": 4, "name": "other", **change}
                status, output, reruns = self.sweep([release()], [DROPPED, other])
                self.assertEqual((status, reruns), (0, []), output)
                self.assertIn("left alone: v0.11.0", output)
                self.assertIn("other ended as", output)

    def test_a_cancelled_job_without_githubs_note_is_left_alone(self):
        for notes in [[], [{"message": "The run was canceled by @someone."}], NOTES[1:]]:
            with self.subTest(notes=notes):
                status, output, reruns = self.sweep([release()], [DROPPED], notes=notes)
                self.assertEqual((status, reruns), (0, []), output)
                self.assertIn("does not say that no runner took it", output)

    def test_attempts_are_capped(self):
        limit = retry_macos_jobs.MAX_ATTEMPTS
        self.assertEqual(self.sweep([release(run_attempt=limit - 1)], [DROPPED])[2], ["9"])
        status, output, reruns = self.sweep([release(run_attempt=limit)], [DROPPED])
        self.assertEqual((status, reruns), (0, []), output)
        self.assertIn(f"{limit} attempts, and the limit is {limit}", output)

    def test_only_a_recent_failed_run_on_a_version_tag_counts(self):
        old = (datetime.now(UTC) - retry_macos_jobs.MAX_AGE - timedelta(minutes=5)).isoformat()
        for change in [
            {"head_branch": "main"},
            {"head_branch": "vamsi-topic"},
            {"head_branch": None},
            {"event": "pull_request"},
            {"conclusion": "cancelled"},
            {"status": "queued", "conclusion": None},
            {"created_at": old},
        ]:
            with self.subTest(change=change):
                status, output, reruns = self.sweep([release(**change)], [DROPPED])
                self.assertEqual((status, reruns), (0, []), output)
                self.assertIn("no failed release", output)
        self.assertEqual(self.sweep([release(event="push", head_branch="v1.0.0-rc.1")], [DROPPED])[2], ["9"])

    def test_a_job_list_that_is_cut_short_is_not_trusted(self):
        status, output, reruns = self.sweep([release()], [DROPPED], total=101)
        self.assertEqual((status, reruns), (0, []), output)
        self.assertIn("only 1 could be read", output)

    def test_a_dry_run_changes_nothing(self):
        status, output, reruns = self.sweep([release()], [DROPPED], args=["--dry-run"])
        self.assertEqual((status, reruns), (0, []), output)
        self.assertIn("would re-run: v0.11.0", output)

    def test_a_refusal_from_github_fails_the_job_with_its_words(self):
        status, output, _ = self.sweep([release()], [DROPPED], refuse=True)
        self.assertEqual(status, 1)
        self.assertIn("HTTP 404", output)
        self.assertNotIn("Traceback", output)

    def test_the_workflow_runs_the_tool_from_main_with_the_least_it_needs(self):
        text = (ROOT / ".github/workflows/retry-macos.yml").read_text()
        self.assertIn("permissions: {}\n", text)
        self.assertIn(
            "    permissions:\n      contents: read\n      actions: write\n      checks: read\n    steps:\n", text
        )
        self.assertIn("    if: github.ref == 'refs/heads/main'\n", text)
        self.assertIn('python3 tools/retry_macos_jobs.py --repo "$GITHUB_REPOSITORY"', text)
        for use in re.findall(r"uses:\s*(\S+)", text):
            self.assertRegex(use, r"^[\w.-]+/[\w.-]+@[0-9a-f]{40}$")


if __name__ == "__main__":
    unittest.main()
