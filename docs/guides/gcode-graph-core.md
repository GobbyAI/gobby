# gcode Graph Core Migration Contract

This guide defines the contract between `gcode` and Gobby daemon consumers while
code graph and vector projection ownership moves into Rust.

## Target Integration

The target architecture is direct Rust linking. A future Rust daemon should call
the `gobby-code` library APIs directly instead of shelling out through the CLI.
The stable daemon-facing boundaries are the library modules that already avoid
CLI output and `clap` types:

- `index::api` for code fact indexing.
- `projection::sync` for graph and vector projection sync reports.
- `graph::code_graph` and `graph::report` for graph lifecycle, graph reads
  (including `callers`, `usages`, `imports`, `path`, and `blast-radius`), and
  project graph reports.
- `vector::code_symbols` for code-symbol vector lifecycle and search helpers.

The CLI commands remain stable wrappers over these APIs. They are useful
for temporary Python shims and operator workflows, but they are not the long-term
daemon integration surface.

## Transitional Python Shims

### Current Implementation And Target Gap

Verified 2026-09-12: `GcodeGateway.incremental_index` invokes per-file indexing
with `--skip-if-locked --format json`, without `--sync-projections`.
`sync_worker.py` subsequently delegates file projection work to native graph
and vector commands. Thus the synchronous trigger integration specified below
is a migration target that the current trigger has not fulfilled. This note
does not relax that target or authorize replacing asynchronous dispatch during
a documentation migration. Operational instructions must describe the current
queue and inspect its completion separately.

The failure-preservation requirement below applies now. A native skipped
missing-file response can still carry degraded cleanup; the worker must keep
that file pending and preserve the error instead of marking it synced.

### Required Migration Integration

Python daemon consumers may temporarily shell out to stable `gcode` JSON
commands while the daemon is still Python-owned.

`CodeIndexTrigger` is the daemon-triggered indexing entry point. During the
transition it should invoke:

```bash
gcode index --sync-projections --format json
```

The JSON response contains indexing counts plus `projections.graph` and
`projections.vector` reports. Deleted-file projection cleanup failures appear in
the top-level `degraded` list and must be surfaced without blocking PostgreSQL
fact deletion. Each projection report includes:

- `status`: `ok`, `degraded`, or `failed`.
- `synced_files`.
- `synced_symbols`.
- `degraded`.
- `error`: `null` or an object with `kind` and `message`.

Python maintenance flows that previously owned projection lifecycle work should
call Rust-owned lifecycle commands, or stable JSON wrapper functions around the
same commands:

```bash
gcode graph overview --limit 100 --format json
gcode graph clear --format json
gcode graph clear --project-id <PROJECT_ID> --format json
gcode graph rebuild --format json
gcode vector clear --format json
gcode vector rebuild --format json
```

Migration points in the Python daemon:

- `CodeIndexTrigger` should call `gcode index --sync-projections` for daemon-triggered
  indexing. Today no Python caller passes that flag; default requests still repair
  missing vectors, and projection sync stays opt-in.
- `sync_worker.py` stops rebuilding graph and vector projections directly and
  delegates clear/rebuild work to Rust.
- `CodeIndexContext` drops projection lifecycle methods once callers route
  through the Rust commands or direct Rust library APIs.
- Python `CodeGraph` is retired after parity with Rust graph lifecycle, read,
  and report behavior.

Temporary shell-out wrappers must parse JSON stdout and preserve failure state.
A non-zero exit, invalid JSON payload, `status: "degraded"`, `status: "failed"`,
or `degraded: true` must become an explicit daemon degraded state with the Rust
`error.kind` and `error.message` attached when available. Shims must not report a
successful daemon sync when graph, vector, or report generation returned a
degraded or failed Rust result.

## Ownership Boundaries

| Surface | Owner | Contract |
|---------|-------|----------|
| PostgreSQL code facts | `gcode` Rust indexing APIs | Rust writes and updates code symbols, indexed files, content chunks, imports, calls, and sync flags. The PostgreSQL hub schema is Gobby-managed and externally migrated; `gcode` validates and uses it but does not create, alter, or drop Gobby-owned tables. |
| FalkorDB code graph projection | `gcode` Rust graph APIs | Rust clears, rebuilds, and syncs the code graph projection from PostgreSQL code facts. Python projection code delegates here during transition and is removed after parity. |
| Qdrant code-symbol vector projection | `gcode` Rust vector APIs | Rust owns collection lifecycle and vector upserts/deletes for code symbols. Projection sync calls OpenAI-compatible embedding endpoints directly from Rust. |
| Daemon embedding service | Gobby daemon, outside code projection sync | Code-index projection sync bypasses the daemon embedding service. Runtime config may still come from Gobby-managed config, but embedding HTTP calls for code vectors are performed by Rust. |
| Symbol summaries | Gobby daemon enrichment | LLM-generated summaries remain daemon-side and optional. `gcode` may read existing summaries for BM25/vector text, but it must treat missing summaries as normal and must not require LLM generation for indexing or projection sync. |
| Memory graph | Gobby memory services | Memory services continue to own memory nodes, memory relationships, and memory lifecycle. |
| Memory vectors | Gobby memory services | Memory vector collections are not part of code-symbol projection lifecycle. `gcode` clears and deletes only `code_symbols_{project_id}` points/collections. |
| `RELATES_TO_CODE` bridge edges | Gobby memory services | Bridge edges are memory-owned hints. `gcode graph report` may read and display them as inferred, optional report input; it must not create, update, or delete them. |
| UI, MCP, and HTTP surfaces | Gobby daemon repo | User-facing daemon APIs, MCP tools, and HTTP routes call daemon services. They should not become `gcode` CLI responsibilities. |

## Lifecycle Boundaries

`gcode graph clear` and `gcode graph clear --project-id <PROJECT_ID>` delete only
FalkorDB nodes with code-index labels (`CodeFile`, `CodeSymbol`, `CodeModule`,
`UnresolvedCallee`, `ExternalSymbol`) for the target project id. They must not
match memory graph labels or memory-owned `RELATES_TO_CODE` bridge queries.

`gcode vector clear` deletes points from `code_symbols_{project_id}` filtered by
`project_id`; with `--drop-collection` it deletes that one collection outright
(project purge). It must not list, drop, or mutate memory vector collections.

`gcode index` handles a deleted file by removing this machine's
`code_indexed_file_states` row for it (`api::file_state::delete_file_state`),
for missing explicit files and for whole-project orphan paths alike. Content
versions, their facts, and their code graph and Qdrant projections stay for
other machines that reference them and for `gcode prune` content GC, which
deletes a version's projections before its hub rows. An overlay (worktree)
namespace is the exception for the code graph: while it still holds the lock,
the index pass that deletes an overlay selector, or replaces it with a
tombstone, deletes the path's graph versions that no selector on any machine
and no pin references, and resets their `graph_synced`. That holds for a
`gcode index` run and for a read's freshness refresh alike; a retire failure
degrades the index run or the read. A graph sync of an
edited overlay file does the same for the version the edit replaced, and so
does a sync handed an overlay path that lost its selector. Pins work the same
way: `gcode pin` retires the copies of the versions its new pins no longer
name, under each path's lock (a busy path keeps its copy and a retire failure
is logged, so neither fails the pin), the pinned graph sync of a path retires
the copies its current pin replaced, and the vector step that retires the pin
of a source missing from the checkout deletes that pin's copy.

`gcode repair` backstops what those events miss. For a registry project it
retires, under the exclusive project lock and with no snapshot suspension, up
to 500 graph versions per run (DEFINES or IMPORTS) that no selector on any
machine and no pin references, and reports the rest as deferred in
`graph_reconcile.backstop`. A live overlay retires nothing here. When the
session's binding claims the repaired overlay, repair also marks its projected
pins whose copy the graph lacks as not projected; under any other grant that
step is skipped.

`gcode graph cleanup-orphans` is the graph-only reconciliation command. It
compares project-scoped `CodeFile.path` and `CodeSymbol.file_path` values
against PostgreSQL `code_indexed_files`, deletes file-scoped graph projection
data for missing paths, and then runs project-wide graph orphan cleanup once.
`gcode vector reconcile` is the Qdrant counterpart. By default it is a
read-only dry run: it scrolls `code_symbols_{project_id}`, reads PostgreSQL,
and reports orphan points (IDs absent from `code_symbols`) and content versions
with missing points, with an `inventory_digest`. `--apply --expect-digest
<digest> --receipt <file>` deletes those orphans and resets `vectors_synced` on
synced versions with missing points, under the maintenance lease and only
while the digest still matches. See the
[user guide](./gcode-user-guide.md#projection-reconciliation) for the classes
and receipt rules.

`gcode prune` sweeps no projection orphans. It invalidates stale projects and
runs content GC, which deletes each collected version's graph and vector
projections before its hub rows and then runs one graph orphan sweep per
project whose graph facts it deleted.

## Report And Degradation Contract

`gcode graph report --format json` is the daemon-readable report surface for
code graph summaries. Missing required graph services fail the command instead
of returning a fake empty report. Optional inputs, such as memory-owned
`RELATES_TO_CODE` bridge data, appear as report degradation details when they are
unavailable.

Daemon consumers should preserve three states:

- `ok`: Rust completed the requested operation and no degraded flag is present.
- `degraded`: Rust completed part of the operation or produced a report with
  unavailable optional input; callers should surface the degraded reason.
- `failed`: Rust could not complete the required operation; callers should keep
  the previous projection/report state or mark it stale.

The Python shim period ends when the daemon can link the Rust APIs directly and
all callers have moved off Python `CodeGraph`, Python graph/vector projection
code in `sync_worker.py`, and projection lifecycle methods on
`CodeIndexContext`.

_Last verified: 2026-11-06_
