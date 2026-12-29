# Dogfood round 8

Written 29 December 2026. `by split` and `by combine` with real agents, in a scratch repository. One small task each: this says that the commands work with these agents, not how good their work is.

## What ran

One Linux container (kernel 6.18, four cores), 29 December 2026, 07:52 to 08:26 UTC, local mode, `by` built from the working tree of the change that adds this page.

| Agent | Version | Model | Credentials |
|---|---|---|---|
| Claude Code (`claude-code`) | 2.1.358 | its default | the environment's sign-in |
| Antigravity (`antigravity`, over ACP) | 1.6.5 | its default (Gemini 4 Neon, High) | `GEMINI_API_KEY`, chosen with `by harnesses login antigravity --yes` |

The repository was a Python project of three files: an invoice list, a page and a test.

## Split

The task: add CSV export, a function and a download link, and test both. Claude Code led; Antigravity and Claude Code were the helpers; the check was the unit tests.

| Step | What happened |
|---|---|
| Plan | Claude Code read the four tracked files and planned two pieces with separate files and a shared brief: function name, columns, line endings, link markup. $0.14, about 30 seconds |
| No terminal, no `--yes` | `by` showed the plan, started nothing and exited 0 |
| `by split resume --yes`, then `kill -9` of `by` after 20 seconds | The link was already joined. The function was cut off before Antigravity had answered |
| `by split resume` | It left the link alone and carried on the function. Antigravity loaded its old session and stayed silent until `--max-minutes 6` stopped it. The lead wrote the function and its tests on the joined branch, and the check passed |
| Result | One branch, 4 files, +95 -2, 8 tests passing, merged with `by merge`. $0.40 reported in all; Antigravity reports no cost |

## Combine

The task: a parser for amounts of money, with tests, as a `by fan` of the two agents. Both passed the check. `by combine total --note "keep the simpler parser"` then took 15 seconds and $0.14. The answer kept Claude Code's parser unchanged and added nine test cases from Antigravity's attempt. It said what it left out of that attempt, and why. The check passed.

## What we changed because of it

- The planner could not list the repository. A planning turn is read-only, so `ls` and `git ls-files` were refused, and it guessed 16 file names to find two. Its prompt now has the list of tracked files, or of directories when the list is long.
- It answered a small task with one piece, which was right, and the plan did not say why. It does now, and names `--piece`.
- `by rm` left the split's record behind, so the name stayed taken. It goes with the branch.

## Worth knowing

Antigravity went silent once after its session was cut off before its first answer. In a second try, killed while a command ran, the same version carried on with `by send --retry` and wrote the second file; we stopped it after a minute, before its turn ended. Give a split `--max-minutes`, so that a silent agent costs you minutes and not the job.

Not done: a large repository, more than two pieces, pieces that depend on each other, other agents, and a piece that Antigravity finished in a split.
