# Internal MCP family contract

Internal `gobby-*` servers belong to the hub. Family crates publish descriptors
through `gobby_core::mcp`; gdaemon composes one `ToolRegistry` and owns the gateway.
This contract defines that shared seam. It does not activate a server or implement
gateway policy, backend selection, transport, or node execution.

## Family-author checklist

1. Keep handlers beside the family's manager and REST service in its existing
   family crate. Depend inward on `gobby-core`, never on gdaemon.
2. Implement `ToolFamily::server` to return one `ToolServer` with its public name,
   description, and the tools this family contributes to that server. Preserve
   existing public server and tool names. Names must be nonempty and contain no
   whitespace, control characters, or `/`.
3. Define each request with `Deserialize` and `schemars::JsonSchema`. Bind it with
   `ToolDefinition::new(name, description, |context, request| async { ... })`.
   Return a JSON value or structured `ToolError`; do not implement gateway policy
   inside the handler. Inject the same service used by the REST routes through
   the handler's closure.
4. Supply brief text and a derived output schema where applicable. Mark a tool
   read-only only when running it cannot cause an externally visible mutation.
   The default is false. This flag controls safe comparison eligibility.
5. Construct the registry once at startup. Several families may contribute tools
   to one server. A duplicate server:tool, contributors that name different
   descriptions for one server, invalid names, caller-context schema exposure, and
   invalid input schemas fail construction. The registry consumes descriptors
   and exposes shared references, stable discovery ordering (family order, then
   each family's declared tool order), and cached identity.
6. Prove discovery/schema equality, argument rejection before deserialization,
   result/error parity, and read-only classification with focused contract tests
   before requesting activation. Keep parity fixtures committed.

## Schema and compatibility

The request type is the schema source of truth. The shared generator emits
Draft 7 JSON Schema and removes the root `$schema` and generated `title`.
Input schemas follow Serde deserialization; output schemas follow serialization,
including directional skip and rename attributes. Nested definitions and
constraints remain intact. Discovery returns the exact
normalized value compiled into the startup validator. Every call validates the
raw JSON before Serde deserialization or handler execution; failures return
`ToolError::InvalidArguments`. Custom deserializers may reject further constraints
and return the same error category. Unknown routes return `UnknownTool`.

Before moving an existing Python server to Rust, make the derived schema
JSON-object-equal to the current Python discovery schema, including optionality,
defaults, descriptions, and constraints. Adjust request annotations rather than
maintaining a second handwritten schema. Preserving argument meaning and result
envelopes is also required. A deliberate schema or description change changes
identity and requires the normal freshness/lease update; there is no independent
numeric schema version.

Definition identity matches Python `compute_schema_hash`: SHA-256 over canonical
`{"description":description,"input_schema":schema}` JSON, truncated to the first
16 lowercase hexadecimal characters. Keys sort recursively; arrays retain order;
separators are compact. Strings use Python `ensure_ascii` escapes, including
UTF-16 surrogate pairs, and floats use Python's JSON number formatting. Brief
text, output schemas, read-only metadata, and server names do not enter the hash.
The registry caches both canonical JSON and hash once at startup.

## Caller context and policy ownership

`ToolContext` carries the resolved caller session, project/scope, authenticated
principal, agent run, machine, intent, and origin. It deliberately implements
neither serialization nor schema derivation. Supply it as the handler's separate
first argument; never embed caller context in request or output types. Startup
also rejects schemas exposing a `ToolContext` definition, title, or reference.

A request body's `session_id` or `project_id` remains ordinary target input and
may identify a different session or project. The gateway authenticates the
caller, supplies omitted schema-required context defaults, runs one before-policy
pass, re-resolves and revalidates modified arguments, dispatches once, and runs
one after-policy pass. Missing required agent caller context fails closed. The
registry itself neither authenticates callers nor grants authority. Gateway
adapters translate these typed errors into the existing public MCP error shape.

## Per-tool backend states

Each registered `server:tool` has its own backend in the gateway's compiled table
(`crates/gdaemon/src/mcp/routing.rs`). A tool with no entry is Proxy. A server can
therefore mix backends, and its native entries never prove that Python serves no
other tool of that server. The table takes no Native entry without a bound policy
pass. Bootstrap `front_door.routes` selects route families, not tools.

This model applies on the gateway's native mount. On the Proxy mount, the compiled
default, no gateway row is registered and Python's own `/mcp` and REST routes answer.

| State | Dispatch and comparison |
| --- | --- |
| `proxy` | Call Python's loopback compatibility endpoint. |
| `compare` | Return Python's result, taken from the same endpoint for calls. Compare native discovery, schema and read-only calls off the reply path; mutations execute only in Python. Prove mutation parity in isolated tests. |
| `native` | Dispatch only to the Rust family handler. |

The compatibility endpoint reaches the internal registries, external servers through
`MCPClientManager`, and tools named through the `gobby` proxy namespace. It runs no rule
pass. Discovery of a Proxy tool does not call it: on REST and on `/mcp`, listing a server and
reading a schema still go to Python's own routes. Discovery of a Compare tool depends on the
surface. On REST it goes to Python's own routes. On `/mcp` the gateway calls the endpoint's
`tools/list` and `tools/schema`, and falls back to Python's `/mcp` when that fails. Native
entries are laid over Python's list, and a Native schema is answered from the registry.

Move tools in steps that preserve the public server name. A move that goes wrong is
fixed forward. Remove Python registration only after native activation smoke passes.

### One call

1. The caller context is derived once: by the endpoint's `tools/context` on REST, and by
   the gateway's caller resolution on `/mcp`. The endpoint derives it again from the same
   forwarded credential and refuses a call whose context changed.
2. When the surface enforces policy for the caller, the gateway runs the pass once, before
   dispatch and on every backend, through the worker op `mcp_tool_policy`. `/mcp` calls always
   run it. A REST call runs it when the request carries the MCP wrapper marker or an agent's
   credential.
3. Before every effect the gateway checks that the worker generation that decided the call
   is still published and its exchange is open. A stale decision authorizes no dispatch and
   no schema-lease write.
4. The call is dispatched once.
5. Completion follows in a fixed order: output repair (in the endpoint, for a Python tool),
   the after phase with the outcome tracker, and then offload of a large result. A failed
   result is never offloaded.

A decided Proxy call is a prepared call. The op issues a single-use policy ticket, held in
the deciding worker process, that binds the decided names, arguments, scope and concrete
target. The endpoint redeems the ticket, runs no pre-pass step again, and refuses a target
that was removed or replaced since the decision.

The reply to a decided call must name the decided server and tool and carry every decided
argument unchanged. It may add `session_id` and `project_id`. On `gobby-agents:spawn_agent`
and `gobby-agents:evaluate_spawn` it may also fill an absent or falsy `parent_session_id` with
the effective session. Any other difference answers `DISPATCH_IDENTITY_MISMATCH`. A REST call
that no policy pass decided has no decided target: Python resolves its server, tool and
arguments, and the gateway completes the call the reply names.

### Trust model of the compatibility endpoint

- The front door answers `/api/internal/mcp-compat` and every path under it with an empty
  404, on both doors. Only gdaemon's own client reaches the endpoint.
- In Python, `CompatGate` requires a loopback peer and the per-boot secret before any cookie,
  credential or body is read, and answers an empty 404 otherwise.
- It then bounds the request body at 16 MiB, before parsing, and answers 413 above it.
- AuthMiddleware's ordinary checks follow, on the caller's own forwarded credential.
- The daemon-owned execution fields are accepted only on a daemon-owned call, which gdaemon
  sends with no caller credential through a forward whose destination is fixed.

## Hub-only placement

In standalone mode the local daemon is both hub and node. In hub mode the hub
serves every internal family, including worktrees, clones, merge, agents, and
config. Nodes expose no local `gobby-*` registry and hold no hub datastore
credentials. `gmcp` uses the existing node relay to reach the hub. When a hub
handler needs filesystem, terminal, checkout, or process effects, it sends the
bounded typed command to the selected node; authority, records, policy, and
caller context remain hub-owned.
