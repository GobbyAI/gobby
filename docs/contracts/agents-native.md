# Native Agents contract

This contract records how the Rust agents family behaves where other parts of Gobby depend on
it. Differences from Python are listed in `docs/port/record.md`, under the task named in each
section.

## Relaunch of interrupted runs

Scope: #27435, the native half of D78 that resumes a run in its provider's own session after a
daemon stop. The code is `crates/gdaemon/src/agent_spawn/relaunch.rs`, its `plan.rs`, and the
stored transitions in `crates/gagents/src/runs/relaunch.rs`.

**Status: dormant.** Nothing in production calls it. Python relaunches parked runs until the
cutover.

### Terms

- **Parked run (the original):** a run with status `cancelled` and reason `daemon_stop` that
  still owns its session. No successor has consumed it and the orphan reaper has not claimed it.
- **Successor:** the new run that resumes the original's provider session. Both share one Gobby
  session.
- **Hand-off:** the transaction that consumes the original and moves its session, waiters and
  spawn lease to the successor.

### Entry points

| Function | Work |
|---|---|
| `relaunch` | Relaunches one parked run. |
| `settle_relaunches` | Settles the successors that an earlier daemon left unfinished. |
| `retry_parked` | Relaunches parked runs that no task owns. |

### Order of a relaunch

1. The checks that need no successor run: write grant, provider, provider session id, stored
   launch facts, agent definition, daemon credentials, sandbox. A refusal here creates no
   successor.
2. The original's credential is revoked.
3. The successor is written as `prepared`. The same transaction checks again that the original
   is unchanged and parked, and that its definition and write grant still allow the launch.
   Locks keep every definition unchanged until the commit.
4. The successor becomes `launch_requested`, with its terminal, before the launch.
5. Once its process runs, its pid and status `running` are stored.
6. Its prompt, if it has one, is delivered. It becomes `runtime_persisted` only when no prompt
   is left to confirm.
7. The hand-off makes it `finalized`, and the parent is told once.

If the pane holds text that an operator typed, no prompt is typed. The process goes on without
it, the session is handed over and the parent is told. A prompt that fails otherwise stops the
process and parks the successor.

The successor's first hook may finish the hand-off before the launch is recorded. The start is
still recorded, the prompt is still delivered, the parent is still told, and the phase stays
`finalized`. A different successor stays refused.

### Outcomes

| Outcome | Meaning |
|---|---|
| `Started` | The successor owns the session and its process is live. |
| `Refused` | Nothing runs. The answer carries the reason, and the successor when one was created. |
| `InDoubt` | The launch has no proved outcome. It is not repeated until its terminal is proved dead. |

A run without a provider session id is refused with `provider_native_session_id_missing`. A run
whose definition is gone or disabled is refused. When step 1 finds that, the run also goes to
the orphan reaper, which releases what it holds.

### After a daemon stop

`settle_relaunches` goes on from the stored phase:

| Found | Result |
|---|---|
| `prepared` | The successor is rolled back and the original is parked again. |
| Process live, prompt confirmed or none due | The hand-off is finished once. |
| Process live, prompt unconfirmed | The process is stopped and the successor is parked, then relaunched unless 3 relaunches have failed. |
| Process proved dead | The successor is parked, then relaunched unless 3 relaunches have failed. |
| Process state uncertain | With no prompt due, nothing changes and a later pass decides. With an unconfirmed prompt, a stop is tried first; the successor is left alone only when the stop is not proved. |

When the prompt was never sent, the pane may hold text that an operator typed. Unless its
composer is proven empty, a live pane stays open, no prompt is typed, the session is handed
over, the run ends with an error and the parent is told.

### Guarantees

- **One live run:** two relaunches of one run launch once. Every transition first takes the
  original's resume key, which Python takes too.
- **Lease loss:** a daemon whose lease was lost or replaced writes nothing and launches nothing.
- **Ownership:** the task claim stays with the session. The dispatch lease follows the live
  run. The successor uses the original's worktree and gets its own credential; the original's
  stays revoked.
- **Credentials:** a successor with an unrevoked credential, or with a remote stop still held,
  is not deleted. The rollback is repeated later.

### Retry limits

`retry_parked` takes at most 20 runs of its own machine per pass, oldest first. It skips a run
after 3 failed relaunches, or when the first run of its chain was parked more than 24 hours ago.
A parked successor carries both the failure count and the original parked time. As in Python,
there is no further backoff: the time between two attempts is the interval of the agent monitor.

### Before activation

The conditions stand in `docs/port/record.md`, in the #27435 section and in the activation line
of #27548. They include a test in which a session start finalizes a relaunch through ingress,
and the native renewal of dispatch leases (#27256).
