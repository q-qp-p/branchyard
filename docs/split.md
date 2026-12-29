# Split a task

`by split` divides one task among several agents and gives you one change back. One agent reads your code and plans the pieces. You look at the plan and say go. Every piece runs at the same time on its own branch. Branchyard joins them, runs your check on the joined result, and has the first agent fix what fails.

> **Status.** Implemented in local mode, 29 December 2026. Tested hermetically with the fake ACP agent: the plan and the question, pieces that wait for each other, a failed piece, a failed check, and a `by` killed in the middle and resumed. Run live the same day with Claude Code 2.1.358 and Antigravity 1.6.5 on a small project ([record](dogfood/round8/README.md)): planned, killed, resumed, and finished by the lead when Antigravity went silent. Not done: a large repository, more than two pieces with real agents, and `--remote`.

## Try it

```sh
by split "Add CSV export: the endpoint and the download button" \
  --name csv-export --helpers codex,antigravity --check "cargo test"
```

Branchyard shows you the plan and asks:

```text
csv-export: 2 pieces

  endpoint  codex
    Add GET /invoices/export.csv in src/export.rs, streaming one row per invoice.
    changes  src/export.rs

  button  antigravity
    Add a Download CSV button to the invoice list that calls GET /invoices/export.csv.
    changes  src/button.tsx

Start these 2 pieces? [y/N]
```

Say yes, and wait for one line per piece and the result:

```text
PIECE     HARNESS      RESULT
endpoint  codex        joined
button    antigravity  joined

csv-export: one change, ready to merge; the check passes on the result

next
  by diff csv-export
  by merge csv-export
```

Say no, and nothing starts. Branchyard keeps the plan, and `by split resume csv-export` asks you again.

## Choose who does what

| Option | What it does |
| --- | --- |
| `--harness ID` | The agent that leads. It plans the pieces and fixes the joined result. Without it, your default harness leads. |
| `--helpers ID,ID` | The agents that do the pieces, in turn. Without it, the lead's harness does them all. |
| `--pieces N` | Plan at most N pieces: 4 unless you say otherwise, 16 at most. |
| `--piece TEXT` | A piece you already have in mind. Repeat it for each one. The lead works out the files. |
| `--check CMD` | The command that must pass on the joined result, such as your tests. |
| `--budget-usd USD` | What the whole split may spend. The lead keeps a fifth of it for fixing; the pieces share the rest. |
| `--yes` | Start the pieces without asking. It also allows the agents' tool requests, as it does for `by run`. |

The limits, permissions, isolation and secrets options of [`by run`](cli-reference.md#by-run) work here too, and apply to the lead and to every piece.

## Pick up where you left off

Close the laptop, lose power or stop `by` in the middle. Then run:

```sh
by split resume csv-export
```

Branchyard uses the options you started with. It keeps the pieces that finished, carries on the ones that were cut off, and starts the ones that never ran. It asks again only if you had not said go.

## When a piece goes wrong

- **A piece fails or cannot join.** The lead gets that piece's task and finishes it on the joined branch.
- **The check fails.** The lead gets the output and up to two turns to fix it.
- **An agent goes silent.** Give the split `--max-minutes`. When a piece hits the limit, the lead takes it over.
- **It still fails.** `by split` exits 1, shows the end of the check's output and leaves everything in place. Read `by log csv-export`, tell the lead what to do with `by send csv-export "..."`, or run `by split resume csv-export` for another try.

Nothing touches your own branch until you run `by merge`.

## Split or compete?

Split when the parts touch different files. When you want the best answer to one job, let agents compete with [`by fan`](fleet.md), then merge one or [combine them](fleet.md#combine-attempts). For the same job over a list of inputs, use [`by map`](map.md). For an agent that decides by itself when to hand work out, use [`--delegate`](delegation.md).

## How it works

1. **Plan.** The lead runs one read-only turn and answers with JSON: a shared brief and the pieces, each with a name, a prompt, the paths it owns and the pieces it waits for. It sees the list of files, since a read-only turn cannot run commands. Two pieces cannot own the same path unless one waits for the other. An answer that is not a plan is sent back once with the reason. The plan is recorded in `.branchyard/splits/<name>/split.json`.
2. **Start.** Every piece becomes a child branch of the lead, all or none, named `<name>-<piece>`. A piece that changes a file outside its paths does not join.
3. **Join.** Each piece merges into the lead's branch when it is done. The check does not run on a piece alone, since half a feature often cannot pass. It runs on the joined result.
4. **Finish.** The lead takes over what did not join and fixes what the check found.

A second `by split resume` of a split that is running is refused. The code is [`split.rs`](../crates/branchyard/src/split.rs) and [`split_cmd.rs`](../crates/branchyard-cli/src/split_cmd.rs), tested by [`tests/split.rs`](../crates/branchyard/tests/split.rs) and [the CLI's](../crates/branchyard-cli/tests/split.rs). From Rust, call `Yard::plan_split` and then `Yard::run_split`.
