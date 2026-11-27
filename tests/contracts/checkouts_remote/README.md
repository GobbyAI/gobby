# Remote checkout vectors

In-process vectors for the hub calls that reach a node's checkout through the node-command
client, recorded from Python against the frame-recording node double
(`tests/contracts/node_double.py`). Every `expect` block is written by the recorder, never
by hand.

## Kinds

- `remote_get`, `remote_merge`, `remote_remove`: one wrapped worktree or clone tool
  (`get_*`, `merge_*`, `delete_*`) called as the seeded user, who owns the remote machine,
  on a row that machine owns. The registries are wrapped as the hub wraps them
  (`gobby.hub.remote_workspaces.route_node_workspace_tools`).
- `routing_code`: the same calls with a routing code scripted on the node.
- `checkout_status`: one `_node_status` read of the remote machine's checkout
  (`gobby.servers.routes.source_control`).
- `checkout_read`: one or more reads of a node-origin delivery through `checkout.read`
  (`gobby.hooks.checkout_reads`): `files` reads go through `path_facts` from a worker thread,
  `git` reads through `run_git_async` on the loop.
- `reference`: one mutating worktree or clone tool called with an owned reference (a row on
  the remote machine the seeded user owns), a foreign one (`caller: "foreign"`, a user who
  owns neither machine), a full id that names no row, or a worktree id prefix two rows share;
  the tools that take no reference are called by the foreign user against the hub's own
  machine. One more case runs on a hub whose machine has no `machines` row. These cells are
  generated from the tool and reference-class constants of
  `tests/contracts/test_checkouts_remote_ownership_corpus.py`; their `expect` blocks are
  recorded like every other case.

The worktree and clone registries get a git manager for the hub's own checkout, as the hub
gives them one; it answers only `repo_path`, and any other use fails the case. Replay runs on a
frozen clock: the workspace stores' `utc_now` and the status cache's `time.time` read it.

## Case input

- `seed`: `worktrees` and `clones` by name (`machine`, `branch`, `base_branch`, `status`),
  `sessions` (the launch family's session seeds), `workspace_sessions` (session name to the
  worktree whose path it holds) and `remote_checkout: false` to drop the remote machine's
  checkout, `tasks` (the launch family's task seeds) and `hub_machine: "unregistered"` for a
  hub machine id with no `machines` row. Seeded rows take fixed ids and creation times; tokens
  `@worktree:<name>@` and `@clone:<name>@` resolve to their ids.
- `tool` and `args` for a tool case; `caller: "unbound"` runs it as hub-internal work and
  `caller: "foreign"` as a user who owns no seeded machine.
- `script`: the node's answer for `command`: one `result`, `results` in order, or a `code`
  raised with its `stage`.
- `connected` and `cached` for a status case; `reads`, `args` (one git read) and `latched`
  for a read case.

## Recorded output

`result` or `error`, the `frames` sent, the `worktrees`, `clones` and `sessions` rows after
the call, and for a read case the delivery's `latched` code. UUIDs are ordinals or seeded role
names and row times are one placeholder token.

## Re-recording

```
GOBBY_CORPUS_RECORD=1 DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test \
  GOBBY_TEST_PROTECT=1 uv run --no-sync python -c \
  "from tests.contracts import checkouts_remote_corpus as c; c.record_corpus(c.CORPUS_DIR)"
```
