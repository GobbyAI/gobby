# Native task reads

B0-READ owns four HTTP GET routes and fifteen MCP tools. The compiled backend
for these surfaces is Proxy. The per-surface replay inventory maps each ledger
key to a successful case from the frozen Python corpus.
[Read replay inventory](../../tests/contracts/fixtures/b0_read/matrix.json)

## HTTP

The list route uses the verified caller's project for a confined browser
request with no project selector. An explicit selector goes through shared
admission. Detail, comments and dependency reads resolve the task using the
route's existing reference grammar. For an admitted browser confined to a
project, a task in another project returns HTTP 404 with
`{"detail":"Not Found"}`. A dependency read rooted in the caller's project
filters foreign nodes and their incident edges before traversal.

The GET routes retain their existing query parameters, response formats and
error shapes. Method handling is explicit. An admitted HEAD or plain OPTIONS
gets HTTP 405. The shared CORS layer handles preflight.

## MCP

The gateway supplies the verified caller context to the Tasks, Tasks Ops and
Hub read handlers. The handlers use that context for project and machine scope.
The gateway relays browser-confined and break-glass calls to Python when the
caller has no outbound authority. Discovery uses the existing ordered family
fragments.

## Verification and activation

The isolated replay captures Python's answer on each seeded case, then sends
the case through the compiled default, explicit Proxy, Compare and Native.
Proxy and the compiled default relay the read. Compare serves the Python
answer and checks the native leg separately. Native serves the Rust answer.
The replay compares status, recorded headers and parsed JSON after corpus
normalization. It checks relay and native dispatch, database contents and
changes under the Rust fixture home.

The approved HTTP confinement differences follow D84. The isolated checks
exercise the native response alongside the recorded Python behavior. The
activation commit owns the live waiver entries, their corpus citations and the
backend flip.
[Port decisions](../port/record.md),
[Isolated waiver fixture](../../tests/contracts/fixtures/b0_read/parity-waivers.json)

## Activation

B0-READ follows the first-activation runbook with its own names.
[First activation](../guides/configuration.md)

- Dormant carrier. The activation profile names the `tasks` family on `proxy`
  and lists exactly the four owned HTTP GET keys and the fifteen owned MCP read
  keys. Only tests and the cut read it. The compiled `tasks` family keeps the
  trait default, Proxy, and the compiled MCP backend table puts every registered
  tool on Proxy. A daemon with no selection therefore relays every owned read to
  Python.
  [Activation profile](../../tests/contracts/fixtures/b0_read/activation.json)
- Harness mode selection. `crates/gdaemon/tests/tasks_read_activation.rs`
  selects Proxy, Compare or Native per owned key, only in the isolated harness: a
  seeded run database, a fake Python and in-process front doors.
- Compare smoke and backend kill. While Python is up, Compare on each owned GET
  serves Python's answer and records the native read leg. Once Python is killed,
  Compare answers as Proxy does, with the typed backend-down 503, and records the
  read `skipped` with `backend_unavailable`. MCP Compare writes no skipped record,
  so with Python down each owned MCP read under Compare answers as the compiled
  default mount does.
- The way back to Proxy. Each owned GET, and the suggestion read on the native
  mount, goes Proxy, then Native, then explicitly back to Proxy. Native reads
  without reaching Python, and the return answers as the first leg did. For each
  GET, the database census taken after the first Proxy leg is the baseline: the
  Native leg and the return leave it unchanged. For the suggestion read, the
  Native leg changes only its own metrics, as Python's dispatch does. It updates
  or inserts the project's `tool_metrics` aggregate for the tool and inserts one
  `metrics_events` row. The census taken after the Native leg is the baseline
  that the return leaves unchanged.
- Cut. The port coordinator cuts the family once its dormant code has landed and
  its proof is green. The cut turns the profile into compiled defaults: the
  `tasks` family's `default_backend` becomes `native`, and the fifteen MCP reads
  go Native in the compiled backend table on the native gateway mount. The
  change reaches the live daemon only through `gobby cutover`. Two must-settle
  items in the B0-READ status come first. The family also claims the task write
  routes, so a family-wide `native` default would move them as well. On the
  native mount, a Proxy entry with Python down answers 200
  `BACKEND_UNAVAILABLE` where Compare answers 503.
  [B0-READ status](../port/status/B0-READ.json)
