# Native Memory contract

The Rust memory family (`crates/gmemory`) answers the Memory record rows that it claims at
the front door. This contract records how it admits each caller class. Python's permissions
are the reference on every row.

## Memory admission security gate

Scope: the 11 record rows of MEM-1 (`crates/gport/tests/fixtures/ledger/owners.tsv`), task
#26993 (memory-family 8.1, orders 5187 and 5188). The rows are `GET /api/memories`,
`/search`, `/stats` and `/{memory_id}`; `POST /api/memories`; `PUT` and `DELETE
/{memory_id}`; and `POST /{memory_id}/restore`, `/promote`, `/demote` and `/move`. Memory 2's graph,
job and maintenance rows are outside this record.

### Gate

- Task #26993 carries the persisted `security-review` label. It selects
  `closure-requires-security-approval` and `landing-requires-security-approval`, so landing
  and closure need an approved `security-review` attestation on the exact candidate commit.
  The approving seat is gobby#23402, and the attestation names the candidate's full SHA. A
  later merge or fix needs a fresh approval.
- No pre-dispatch check exists (D106): the label and that attestation are the gate.
- The registered production family keeps `records_bound` false, so every record row stays
  proxied to Python until a later pair binds it. Only the isolated `record_fixture()`
  serves the rows natively.

### Claims

- The family claims a record row only when records are bound, its store has started, its
  readiness gate admits, the method and decoded path name one of the 11 rows, and the front
  door attached an `Admission`. A request with no `Admission` stays with Python, which checks
  credentials itself.
- A first path segment that names another memory route (`graph`, `search`, `stats`,
  `reconcile`, `invalidate`, `embeddings`, `crossrefs`) is a literal and never a record id,
  whatever the method. HEAD and every method that no row serves stay with Python, as does a
  read whose query does not parse.
- The family never verifies a token or cookie. It reads the `Admission` through the shared
  `gobby_core::admission::of` seam. A missing value answers 503 `admission_unavailable`.

### Per caller class

| Caller | Reads | Writes |
| --- | --- | --- |
| API key, break-glass operator, ordinary browser cookie | served, selector as sent | served, every project |
| Managed browser-testing cookie | served, selector as sent; a foreign selector is refused 403 `Browser project mismatch` at the door, as Python's middleware refuses it | 403 `browser_authority_refused` at the door; 403 at the handler |
| Agent token | 401 `route_not_permitted` at the door (no record row is in the agent capability matrix); 403 at the handler | same |
| Agent renewal, runtime grant, in-process (`Internal`, `DaemonOwned`) | 403 | 403 |
| Unauthenticated | 401 `Authentication required` | same |
| Rejected credential | its own refusal | same |
| No `Admission` attached | unclaimed at the door; 503 `admission_unavailable` at the handler | same |

A read with no selector shows every project's memories, and a short id resolves across
projects, for every admitted reader, managed browser included. Stats keeps the
collection-wide `vector_count`.

A refused request reaches no handler. It changes no memory row, surfaced or access
counter, projection journal entry or derived store.

### Limits

- A cross-site write with an ordinary login cookie is not pinned by a test. Neither Python
  nor the door checks `Origin` or `Referer`; both rely on the cookie's `SameSite=lax`. The
  door row sends a foreign `Origin` with the break-glass header and proves only that the
  door adds no origin rule of its own.
- MCP calls are admitted by the shared gateway and keep their own project confinement
  (`crates/gmemory/src/mcp/scope.rs`). This record covers only HTTP.

### Evidence

- RED 5187: `89210a625824d6a9993403ff3cd5aec767c25656`, 6 tests failed and 2 controls
  passed, as forecast, with readers R23418-5187-2ca63a7a and sec-23402-5187-2ca63a7a.
- Tests: `crates/gmemory/tests/admission.rs`, `crates/gmemory/tests/writes.rs`
  (`mutation_refusals_keep_rows_and_derived_stores_unchanged`),
  `crates/gmemory/src/write/policy.rs` (`only_operator_callers_get_a_scope`) and
  `crates/gdaemon/tests/memory_cutover.rs` (`record_door_answers_each_caller_class`,
  `record_write_is_claimed_in_every_mode`).
- GREEN 5188 and its `security-review` attestation are recorded on #26993 by candidate SHA.

## Managed browser graph reads

The graph reads `GET /api/memories/graph`, `/graph/counts`, `/graph/entities`,
`/graph/entities/{entity_key}/neighbors` and `/graph/rebuild/status` take the selector as
sent, as Python does. The native handlers hold no caller, managed browser included, to its
own project, and they use only the inputs the door admitted. With no selector, `/graph`
reads every project, counts are unfiltered, and entities and neighbors read only global
entities. With a selector, those four read that project's rows. Rebuild status is bound to
no project: it reports the one job and checks only `job_id`.

The common door check still refuses a managed browser's foreign or empty selector with 403
`Browser project mismatch`, as it does for the record reads.

Named difference, Rust stricter: when the graph's backing query or the active-memory lookup
fails, entities and neighbors answer every caller the fixed 500 (`Entity graph lookup
failed`, `Entity neighbor lookup failed`). The initial graph read keeps its own answer,
502 `FalkorDB unreachable` when the store cannot be reached. Python logs and serves the unfiltered graph with 200
(`src/gobby/memory/services/knowledge_graph/reader.py`,
`_filter_graph_by_active_memories`), which can show entities backed only by hidden or
missing memories. The memory store decides visibility, so Rust refuses instead (COORD
ruling on GREEN 5207).

Named difference, Rust corrects a Python oversight: with a selector, neighbors drop
foreign-project targets before the 50-row window (`LIMIT 50`), so they never take a place in
it. Python scopes only the center there and drops foreign targets after the window, so a
center with more than 50 edges can lose in-scope neighbors in Python. Targets that the
active-backing check removes later can still take places in Rust's window. Neither query
orders its rows, so which rows the window holds is unspecified in both, and neither promises
50 visible neighbors. At 50 edges or fewer, filtering before the window does not change the
result (`src/gobby/memory/services/knowledge_graph/falkor_client.py`, `graph/reads.rs`).

Entity and neighbor cards carry `memory_count` and `memory_preview` from active memories, as
Python does. A preview collapses whitespace as Python's `str.split()` does, which also
splits on the information separators U+001C..U+001F.

| Caller | Graph, entities, neighbors | Counts, rebuild status |
| --- | --- | --- |
| API key, operator, ordinary or managed browser cookie | served | served |
| Agent token | 403 | served (Python `auth_service.py:158-159`) |
| Every other class | refused as by the record reads | same |

The memory browser scope names the five reads as `ProjectSelector` and no graph write. The
door consults that scope on a claimed request only. No family claims the graph routes yet,
so admitted requests relay to Python, which answers them; the native handlers and gates
above take effect once a family claims the routes.

- RED 5206: `304dfd47c26d76d475d0be942e1993be42001358`, 12 tests failed and 3 controls
  passed, as forecast. Tests: `crates/gmemory/tests/mem2_admission.rs`
  (`managed_browser_reads_as_python`) and `crates/gdaemon/tests/memory_cutover.rs`
  (`graph_door_*`).
