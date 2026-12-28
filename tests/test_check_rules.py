#!/usr/bin/env python3
"""tools/check_rules.py over a small fixture repository and a fake `cargo` on PATH: which rules
are stale, what each outcome is called and exits with, that a filter which matches nothing is
never a catch, that the checkout is only read, and that the copy goes away however the run
ends. Then the real tools/rules.toml: it loads, and names enough rules to be worth running."""

import contextlib
import io
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))
import check_rules

ROOT = Path(__file__).resolve().parents[1]

SOURCE = """pub fn merge(check: bool) -> bool {
    if !check {
        return false;
    }
    true
}
"""

# What the fake cargo does with a source file is written in the rule's `replace`.
FAKE_CARGO = f"""#!{sys.executable}
import json, os, pathlib, re, signal, sys
args = sys.argv[1:]
record = pathlib.Path(os.environ["FAKE_CARGO_DIR"])
with (record / "calls").open("a") as calls:
    calls.write(json.dumps({{"args": args, "cwd": os.getcwd(), "target": os.environ["CARGO_TARGET_DIR"]}}) + "\\n")
wanted = re.findall(r"test\\(=([^)]*)\\)", args[args.index("-E") + 1])
source = pathlib.Path("crates/a/src/lib.rs").read_text()
tests = json.loads((record / "tests").read_text())
if args[:2] == ["nextest", "list"]:
    cases = {{}}
    for name, state in tests.items():
        status = {{"status": "matches"}}
        if name not in wanted or state == "ignored":
            status = {{"status": "mismatch", "reason": state}}
        cases[name] = {{"ignored": state == "ignored", "filter-match": status}}
    suite = {{"package-name": "a", "binary-name": "it", "kind": "test", "testcases": cases}}
    print(json.dumps({{"rust-suites": {{"a::it": suite}}}}))
    sys.exit(0)
if "HANGS" in source:
    (record / "hanging").write_text(str(os.getpid()))
    while True:
        signal.pause()
if "BREAKS" in source:
    print("error[E0308]: mismatched types", file=sys.stderr)
    sys.exit(101)
if "BAD FILTER" in source:
    print("error: failed to parse filterset", file=sys.stderr)
    sys.exit(94)
if "OTHER FAILURE" in source:
    print("        FAIL [   0.424s] (1/1) a::it another::test", file=sys.stderr)
    sys.exit(100)
failing = [name for name in wanted if tests[name] == "fails" or "UNDONE" in source]
for name in failing:
    print(f"        FAIL [   0.424s] (1/1) a::it {{name}}", file=sys.stderr)
    print("assertion failed: the target moved")
sys.exit(100 if failing else 0)
"""


def rule(**fields):
    row = {
        "id": "a-failed-check",
        "what": "A failed check refuses the merge.",
        "contract": ["T1"],
        "file": "crates/a/src/lib.rs",
        "find": "if !check {",
        "replace": "if false { // UNDONE",
        "package": "a",
        "tests": ["merging::a_failed_check_is_refused"],
    }
    row.update(fields)
    return "[[rule]]\n" + "".join(f"{key} = {json.dumps(value)}\n" for key, value in row.items())


class Fixture(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name).resolve()
        self.root = self.base / "repo"
        self.temporary = self.base / "tmp"
        self.temporary.mkdir()
        self.write("crates/a/Cargo.toml", '[package]\nname = "a"\n')
        self.write("crates/a/src/lib.rs", SOURCE)
        self.write("crates/a/tests/it.rs", "#[test]\nfn a_failed_check_is_refused() {}\n")
        self.write("docs/durability-contract.md", "| # | Rule |\n|---|---|\n| T1 | Never replayed |\n")
        self.write(".gitignore", "/target\n")
        self.write("target/debug/by", "built")
        self.rules(rule())
        subprocess.run(["git", "init", "-q", str(self.root)], check=True)
        self.record = self.base / "record"
        self.record.mkdir()
        self.nextest_knows({"merging::a_failed_check_is_refused": "passes"})
        fake = self.base / "bin" / "cargo"
        fake.parent.mkdir()
        fake.write_text(FAKE_CARGO)
        fake.chmod(0o755)
        self.env = {
            **os.environ,
            "PATH": f"{fake.parent}{os.pathsep}{os.environ['PATH']}",
            "FAKE_CARGO_DIR": str(self.record),
            "TMPDIR": str(self.temporary),
            # Not followed: the last rule undone would be left in it.
            "CARGO_TARGET_DIR": str(self.root / "target"),
        }

    def write(self, rel, text):
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def rules(self, *rows):
        self.write(check_rules.RULES, "\n".join(rows))

    def nextest_knows(self, states):
        (self.record / "tests").write_text(json.dumps(states))

    def command(self, *argv):
        return [sys.executable, str(ROOT / "tools/check_rules.py"), "--root", str(self.root), *argv]

    def run_tool(self, *argv):
        done = subprocess.run(self.command(*argv), env=self.env, capture_output=True, text=True, timeout=60)
        self.assertEqual(list(self.temporary.iterdir()), [], "the copy was left behind")
        self.assertEqual((self.root / "crates/a/src/lib.rs").read_text(), SOURCE, "the checkout was changed")
        return done.returncode, done.stdout + done.stderr

    def calls(self):
        path = self.record / "calls"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def assert_stale(self, needle, *argv):
        code, out = self.run_tool("--check", *argv)
        self.assertEqual(code, 2, out)
        self.assertIn(needle, out)
        self.assertEqual(self.calls(), [], "--check ran cargo")


class Check(Fixture):
    def test_a_rule_that_applies_passes_and_builds_nothing(self):
        code, out = self.run_tool("--check")
        self.assertEqual(code, 0, out)
        self.assertIn("rules: 1 apply", out)
        self.assertEqual(self.calls(), [])

    def test_text_that_is_gone_or_there_twice_is_stale(self):
        self.rules(rule(find="if unchecked {"))
        self.assert_stale("`find` is in crates/a/src/lib.rs 0 times, not once")
        self.rules(rule(find="check"))
        self.assert_stale("`find` is in crates/a/src/lib.rs 2 times, not once")

    def test_a_missing_file_crate_test_or_contract_rule_is_stale(self):
        self.rules(rule(file="crates/a/src/gone.rs"))
        self.assert_stale("there is no file crates/a/src/gone.rs")
        self.rules(rule(package="b"))
        self.assert_stale("there is no crate crates/b")
        self.rules(rule(tests=["merging::renamed"]))
        self.assert_stale("crates/a has no test merging::renamed")
        self.rules(rule(contract=["T9"]))
        self.assert_stale("docs/durability-contract.md has no rule T9")

    def test_a_replacement_that_changes_nothing_is_stale(self):
        self.rules(rule(replace="if !check {"))
        self.assert_stale("`replace` is the same text as `find`")

    def test_every_stale_rule_is_named_at_once(self):
        self.rules(rule(id="one", find="x9"), rule(id="two", tests=["gone"]))
        code, out = self.run_tool("--check")
        self.assertEqual(code, 2)
        self.assertIn("one: ", out)
        self.assertIn("two: ", out)

    def test_a_malformed_rule_is_refused_by_name(self):
        for text, said in (
            (rule(package=3), "package must be text"),
            (rule(tests=[]), "names no test"),
            (rule(tests="one"), "tests must be a list of strings"),
            (rule(what=""), "what must be text"),
            (rule(note="x"), "missing or unknown: note"),
            (rule().replace('id = "a-failed-check"\n', ""), "rule 1: missing or unknown: id"),
            (rule() + rule(), "a-failed-check is there twice"),
            ("[rules]\n", "expected [[rule]] tables"),
            ("[[rule]\n", "rules.toml"),
        ):
            self.rules(text)
            self.assert_stale(said)

    def test_only_the_chosen_rules_are_checked(self):
        self.rules(rule(), rule(id="stale", find="x9"))
        self.assertEqual(self.run_tool("--check", "--rule", "a-failed-check")[0], 0)
        self.assertEqual(self.run_tool("--check", "--shard", "1/2")[0], 0)
        self.assertEqual(self.run_tool("--check", "--shard", "2/2")[0], 2)

    def test_an_unknown_rule_or_shard_is_refused(self):
        self.assert_stale("no such rule: nope", "--rule", "nope")
        for shard in ("0/2", "3/2", "1", "a/b"):
            with self.subTest(shard), contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                check_rules.main(["--check", "--shard", shard])


class Outcomes(Fixture):
    def test_a_rule_whose_test_fails_is_caught(self):
        code, out = self.run_tool()
        self.assertEqual(code, 0, out)
        self.assertRegex(out, r"caught     a-failed-check \(\d+s\) by merging::a_failed_check_is_refused")
        self.assertIn("rules: 1 of 1 caught", out)

    def test_a_rule_nothing_notices_survives_and_fails_the_run(self):
        self.rules(rule(id="kept"), rule(id="unpinned", replace="if false {"))
        code, out = self.run_tool()
        self.assertEqual(code, 1, out)
        self.assertRegex(out, r"SURVIVED   unpinned \(\d+s\) crates/a/src/lib.rs:2 \[T1\] A failed check refuses")
        self.assertIn("rules: 1 of 2 caught", out)

    def test_a_rule_that_does_not_compile_undone_is_broken_not_caught(self):
        self.rules(rule(replace="if BREAKS {"))
        code, out = self.run_tool()
        self.assertEqual(code, 2, out)
        self.assertIn("BROKEN     a-failed-check", out)
        self.assertIn("error[E0308]: mismatched types", out)
        self.assertIn("rules: 0 of 1 caught", out)

    def test_a_nextest_error_is_not_a_catch(self):
        self.rules(rule(replace="if false { // BAD FILTER"))
        code, out = self.run_tool()
        self.assertEqual(code, 2, out)
        self.assertIn("ERROR      a-failed-check", out)
        self.assertIn("exit 94", out)

    def test_a_failure_of_another_test_is_not_a_catch(self):
        self.rules(rule(replace="if false { // OTHER FAILURE"))
        code, out = self.run_tool()
        self.assertEqual(code, 2, out)
        self.assertIn("ERROR      a-failed-check", out)

    def test_a_failure_without_the_expected_text_is_elsewhere(self):
        self.rules(rule(fails="the target moved"))
        self.assertEqual(self.run_tool()[0], 0)
        self.rules(rule(fails="the worktree is dirty"))
        code, out = self.run_tool()
        self.assertEqual(code, 1, out)
        self.assertIn("ELSEWHERE  a-failed-check", out)
        self.assertIn("failed without printing: the worktree is dirty", out)

    def test_a_run_over_its_time_is_stopped_and_not_a_catch(self):
        self.rules(rule(replace="if false { // HANGS"))
        code, out = self.run_tool("--timeout", "0.02")
        self.assertEqual(code, 2, out)
        self.assertIn("stopped for time", out)


class Baseline(Fixture):
    def undone(self):
        """Whether any rule's tests ran after the baseline."""
        return sum(call["args"][1] == "run" for call in self.calls()) > 1

    def test_a_name_that_matches_no_test_stops_the_run(self):
        # The text is in the crate, so --check passes; nextest knows no such test.
        self.nextest_knows({"elsewhere::a_failed_check_is_refused": "passes"})
        self.assertEqual(self.run_tool("--check")[0], 0)
        code, out = self.run_tool()
        self.assertEqual(code, 2, out)
        self.assertIn("no test of a that runs has this name", out)
        self.assertIn("a-failed-check: merging::a_failed_check_is_refused", out)
        self.assertFalse(self.undone())

    def test_an_ignored_test_pins_nothing(self):
        self.nextest_knows({"merging::a_failed_check_is_refused": "ignored"})
        code, out = self.run_tool()
        self.assertEqual(code, 2, out)
        self.assertIn("no test of a that runs has this name", out)

    def test_a_test_that_already_fails_stops_the_run(self):
        self.nextest_knows({"merging::a_failed_check_is_refused": "fails"})
        code, out = self.run_tool()
        self.assertEqual(code, 2, out)
        self.assertIn("already fail: merging::a_failed_check_is_refused", out)
        self.assertFalse(self.undone())


class Copy(Fixture):
    def test_cargo_runs_in_a_copy_with_a_target_of_its_own(self):
        code, out = self.run_tool()
        self.assertEqual(code, 0, out)
        calls = self.calls()
        self.assertEqual([call["args"][1] for call in calls], ["list", "run", "run"])
        for call in calls:
            self.assertTrue(call["cwd"].startswith(f"{self.temporary}{os.sep}"), call)
            self.assertTrue(call["target"].startswith(f"{self.temporary}{os.sep}"), call)
            for flag in ("--locked", "--offline"):
                self.assertIn(flag, call["args"])
        # Only the binary that holds the test is built.
        self.assertEqual(calls[2]["args"][calls[2]["args"].index("--test") + 1], "it")
        # The baseline reports every failure; with a rule undone, the first is enough.
        self.assertNotIn("--max-fail", calls[1]["args"])
        self.assertEqual(calls[2]["args"][calls[2]["args"].index("--max-fail") + 1], "1:immediate")

    def test_the_copy_has_uncommitted_files_and_not_ignored_ones(self):
        self.write("crates/a/src/new.rs", "// not added yet\n")
        with check_rules.copied(self.root) as base:
            self.assertEqual((base / "tree/crates/a/src/new.rs").read_text(), "// not added yet\n")
            self.assertFalse((base / "tree/target").exists())
        self.assertFalse(base.exists())

    def test_the_copy_is_removed_when_the_block_fails(self):
        with self.assertRaises(ZeroDivisionError), check_rules.copied(self.root) as base:
            raise ZeroDivisionError
        self.assertFalse(base.exists())

    def test_a_target_directory_is_used_and_kept_but_never_the_checkouts_own(self):
        kept = self.base / "kept"
        code, out = self.run_tool("--target-dir", str(kept))
        self.assertEqual(code, 0, out)
        self.assertEqual({call["target"] for call in self.calls()}, {str(kept)})
        code, out = self.run_tool("--target-dir", str(self.root / "target"))
        self.assertEqual(code, 2, out)
        self.assertIn("this checkout's own target", out)

    def test_an_interrupted_run_stops_cargo_and_removes_the_copy(self):
        self.rules(rule(replace="if false { // HANGS"))
        for sent in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(sent):
                hanging = self.record / "hanging"
                hanging.unlink(missing_ok=True)
                tool = subprocess.Popen(self.command(), env=self.env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
                self.addCleanup(tool.kill)
                deadline = time.monotonic() + 60
                while not (hanging.exists() and hanging.read_text()):
                    self.assertIsNone(tool.poll(), "the tool ended before cargo hung")
                    self.assertLess(time.monotonic(), deadline, "cargo never ran with the rule undone")
                    time.sleep(0.01)
                tool.send_signal(sent)
                out, _ = tool.communicate(timeout=60)
                self.assertEqual(tool.returncode, 130, out)
                self.assertEqual(list(self.temporary.iterdir()), [])
                with self.assertRaises(ProcessLookupError):
                    os.kill(int(hanging.read_text()), 0)


class Selection(unittest.TestCase):
    def test_the_shards_cover_every_rule_once(self):
        rules = check_rules.load(ROOT / check_rules.RULES)
        for count in (1, 2, 3):
            parts = [check_rules.select(rules, [], (index, count)) for index in range(1, count + 1)]
            self.assertEqual(sorted(rule.id for part in parts for rule in part), sorted(rule.id for rule in rules))


class Output(unittest.TestCase):
    def test_nextests_result_lines_are_read(self):
        text = (
            "        PASS [   0.069s] (1/5) branchyard it::fine\n"
            "        FAIL [   0.424s] (355/485) branchyard::it durable::one\n"
            "     TIMEOUT [ 300.000s] (3/5) branchyard durable::two\n"
            "     SIGABRT [   0.100s] branchyard::it durable::three\n"
            "        SLOW [> 60.000s] (───) branchyard durable::four\n"
        )
        names = [f"durable::{name}" for name in ("one", "two", "three", "four")] + ["it::fine"]
        self.assertEqual(
            check_rules.not_passed(check_rules.Ran(100, "", text), names),
            ["durable::one", "durable::two", "durable::three"],
        )

    def test_a_library_test_is_built_with_lib(self):
        self.assertEqual(check_rules.binary({"kind": "lib", "binary-name": "branchyard"}), ("--lib",))
        self.assertEqual(check_rules.binary({"kind": "test", "binary-name": "it"}), ("--test", "it"))


class RealRules(unittest.TestCase):
    def test_they_load_and_pin_the_contracts_core(self):
        rules = check_rules.load(ROOT / check_rules.RULES)
        self.assertGreaterEqual(len(rules), 20)
        pinned = {name for rule in rules for name in rule.contract}
        self.assertLessEqual({"T1", "T2", "T3", "T4", "E3", "O1"}, pinned)

    def test_the_help_says_what_each_outcome_means(self):
        out = io.StringIO()
        with (
            contextlib.redirect_stdout(out),
            mock.patch.dict(os.environ, {"COLUMNS": "120"}),
            self.assertRaises(SystemExit),
        ):
            check_rules.main(["--help"])
        for word in ("SURVIVED", "ELSEWHERE", "BROKEN", "ERROR", "Exit 0"):
            self.assertIn(word, out.getvalue())


if __name__ == "__main__":
    unittest.main()
