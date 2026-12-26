# External MCP dispatch comparison for #27425

Baseline `649623cbad03e6a3721dda8e051610801366aeb9`. The comparison covers an external tool call from gateway admission to reply, then inventory and shutdown.

| Step | Python today | Native implementation |
| --- | --- | --- |
| Admit | `ToolProxyService.call_tool` delegates to `tool_execution.call_tool`. Workflow enforcement depends on the admitted request surface. | Keep gateway authority, session binding, policy and effect fencing. Select external dispatch for the final allowed call after built-in dispatch selection. Explicit runtime composition enables it. |
| Resolve | `server_resolution.resolve_server` resolves aliases, then project and global names, with a visible explicit ID as fallback. | Resolve in the gateway-authorized project. Prefer a project row over a global row. Refuse missing or disabled rows and UUIDs outside the caller's scope. Resolve a policy rewrite in the same authorized scope. |
| Prepare | `client_manager/secrets.resolve_secrets_in_config` substitutes references in launch arguments, environment values, and headers at connection time. Missing values fail closed. | Use `registry::spec::build_spec` with the row's own secret scope. Keep resolved values in the transport spec and strip known secret values from upstream replies. Non-stdio `requires_oauth` configurations and stdio configurations that fail native launch admission stay on the Python path until the activation task addresses admission. Trusted home and log directory checks belong to that task. |
| Bound | The REST tool deadline comes from `mcp_client_proxy.tool_timeout` with a 30-second fallback. The per-row connection budget also defaults to 30 seconds. | Start one gateway deadline before native preparation. Pass the remaining time to the pool and honor the connection budget within it. Timeouts and disconnects after submission have unknown outcomes and must never replay. |
| Dispatch and cancel | `tool_execution._execute_tool` calls the manager by resolved server ID, then cleans its result. | Call `mcp_client::Pool` using the row UUID and a private call ID. Bridge cancellation from the gateway's admitted namespace. Keep the request polled until the pool discards its late reply. Cancellation during preparation prevents submission. |
| Shape and complete | The compatibility door returns a tool result or failure envelope and passes the effective session and project into completion. | Reuse the existing MCP and REST reply forms and completion path. Preserve upstream application `isError` results after sanitizing them. Map transport errors to bounded gateway errors. Keep raw upstream error details and authentication challenges out of replies and logs. |
| Cache inventory | `tool_inventory.list_tools_for_server` discovers and filters tools. `cache_discovered_tools` cleans metadata, skips stable entries and persists by server ID. | Reuse `registry::write::replace_tools` and its journal in a transaction bound to the lease captured before discovery. Release DB resources during transport work. Discard stale, expired, cancelled, or failed lists and preserve the previous cache on persistence failure. |
| Report and stop | The Python manager reports connection health and owns transport teardown. | Expose pool status to the runtime. Await shutdown in the runtime owner and reuse supervised stdio process-tree reaping. |

Python source evidence from the baseline:

- `src/gobby/mcp_proxy/services/tool_execution.py:780–804` selects the resolved dispatch ID, calls the manager and cleans the resulting payload. Excerpt hash `3fc0b9d3d1017e9453e6858b502ac29f9b3f257cf299d6c98a58c1fba251d2e2`.
- `src/gobby/mcp_proxy/client_manager/tool_inventory.py:272–295` filters and cleans metadata, then compares it to the cache before replacement. Excerpt hash `114e9772aa3696e4a665aa8a049aa9c95b992873cec97cbc0bd3c6bb28dfa2c2`.

## Implementation sequence

1. Add a focused Rust integration target using isolated fake stdio, streamable HTTP, and legacy SSE servers. Cover gateway completion forms, independent servers and child teardown, scoped cancellation and late responses, policy rewrites across projects, connected row changes and secret rotation, redaction, fenced cache replacement, and default routing. Use a behavior-free injection seam where assertions require a new API.
2. Run to an assertion failure and commit the tests separately. Send the commit and observed failures to gobby#23322 and gobby#23402 for review before production changes.
3. Compose the existing pool, registry read and spec APIs with gateway dispatch and explicit runtime ownership. Use the existing registry write interface and carry its fence across discovery. Registry routes and writes stay with #27428.
4. Rerun the isolated Rust rows, focused gateway and pool checks, and read-only format verification. Use the coordinator build gate. Lease a test hub after compiling the binaries and release it after testing. Send the production commit to both readers, then send the accepted commit to gobby#23332.

Windows compilation is assigned to release CI.

As in Python, a secret interpolated into a stdio launch argument is visible in the child process arguments.

The activation task owns the decision to enable the native path by default. It must account for WebSocket rows, remote rows marked `requires_oauth`, stdio `loopback_browser` hooks without a declared loopback configuration, and stored `runtime_launch` declarations whose config path, contents or ownership fail native admission. It also owns trusted home and log directory admission for the native runtime.

Before enabling external dispatch, route any internal server still served by Python explicitly or finish moving it into the native registry. The external selector otherwise claims server names absent from that registry. Before exposing inventory refresh on a route, admit the caller and bind the project on the route. The internal refresh operation takes only the admitted project and checks its scope and lease before writing.

The daemon signals lifecycle shutdown before waiting for the external pool. The wait ends at the socket teardown deadline or after 12 seconds, whichever comes first. The pool cancels pending requests and initializes, closes connections concurrently, and uses the existing child watchdog for stdio process cleanup.

The gateway constructs its HTTP response from the sanitized tool payload and local response metadata. Transport failures cross the backend boundary as a fixed message and code. Any upstream authentication challenge stays inside the transport and cannot become a response header, an error string, or a log message at that boundary. Daemon logging accepts only Gobby targets, so it excludes the SDK's raw protocol traces even at trace level.
