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
