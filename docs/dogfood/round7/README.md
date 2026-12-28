# Dogfood round 7

Written 28 December 2026. Real harnesses under the crashes the [fault sweep](../../durability.md#the-fault-sweep) makes with a fake one: `by`, or the server, killed with `kill -9` while a real harness worked, then recovered and gone on with. Small tasks in scratch repositories; it says that the recovery works with these harnesses, not how good their work is.

## What ran

One Linux container (kernel 6.18, four cores), 28 December 2026, 10:54 to 11:37 UTC, `by` 0.10.0 built from the working tree of the change that adds this page (the server's run from a later build than the others).

| Harness | Version | Model | Credentials |
|---|---|---|---|
| Claude Code (`claude-code`, local mode) | 2.1.358 | its default | the environment's sign-in |
| Gemini CLI (`gemini-cli`, `--isolated`) | 0.74.1, from npm | `gemini-flash-lite-latest` | `GEMINI_API_KEY` as a `--secret` |

The task that was cut off, the same for both: write `one` to a file, run `sleep` for 20 to 45 seconds, write `two` to a second file; leave a file that is already right.

## Result

| What was done | Claude Code | Gemini CLI |
|---|---|---|
| A turn, start to end | `ready`, $0.09 | `ready` (reports no cost) |
| `kill -9` of `by` during the `sleep` | The next `by ls` recovered the branch as `interrupted`, killed the command still running (`killed 1602, 1604`), kept the first file as a candidate and submitted nothing | The same; nothing of the harness was left to kill |
| `by send --retry` | `ready`: it left the first file alone, ran the `sleep` again and wrote the second | `ready`, the same |
| `by run --plan`, then `kill -9` of `by plan approve` right after the approval was logged | The plan stayed approved and the branch was `interrupted`, "the turn never ran"; `--retry` ran the approved plan, `by merge` merged it, and its tests passed | not run |
| `kill -9` of the server in the middle of `by send --auto-resume 1`, then another server on its data directory | The new server recovered the turn, submitted the prompt again within half a second, told the harness that its turn had been cut off, and ended the branch `ready` 26 seconds later. The operation kept its ID | not run |

Two things worth knowing came up:

- The retried turn repeated the `sleep`. Claude Code said why: it could not tell whether the first one had finished. A command that must not run twice needs more than a retry ([what is not guaranteed](../../durability.md#not-guaranteed)).
- Without `--isolated`, Gemini CLI is refused, since its settings would go into the person's own home, and a private home gets a key only when `--secret` names it. Both messages said what to do, except the second: `Gemini API key is missing or not configured` is Gemini CLI's own and does not mention `--secret`.

Not done: a real power cut or a machine restart, a real Docker daemon or remote sandbox, a fan, a fork or a lead with children resumed by a server, a takeover from a second host, and any other harness.
