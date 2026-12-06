# Cron native service contract

The hub owns Cron rows, raw captures and the recovered scheduler. Callers supply the
project authorized at their entry point. Mutations pass through the existing row locks,
and a manual run enters the same scheduler and dispatch path as a scheduled run.

| CLI verb | Native operation | Input and output |
| --- | --- | --- |
| `add` | `Jobs::create` | Project and name, cron/interval/once schedule, action type and config. Returns the full job. |
| `edit` | `resolve_job`, `Jobs::patch` | ID or name and supplied fields. Returns the committed job. |
| `list` | `Jobs::list` | Project and enabled filters. Follow each page cursor and render the resulting collection. |
| `park` | `resolve_job`, `Jobs::park` | ID or name. Clears the next eligible run of a system job. |
| `remove` | `resolve_job`, `Jobs::delete` | ID or name. Returns deletion success and uses the hub's held capture root. |
| `run` | `resolve_job`, `ManualRunner` | ID or name. Returns the admitted run or a typed refusal. |
| `runs` | `resolve_job`, `Runs::list` | ID or name and the CLI's history limit. Returns hydrated run history. |
| `toggle` | `resolve_job`, `Jobs::toggle` | ID or name. Returns the new state of an ordinary job. |
| `wake` | `resolve_job`, `Jobs::wake` | ID or name. Recomputes the next eligible run of a system job. |
| `output` | Native output read service | Run UUID, offset and maximum length. Write the resulting bytes to stdout. |

| MCP tool | Native operation | Successful result |
| --- | --- | --- |
| `create_cron_job` | `Jobs::create` | Full job. Resolve numbered pipeline task references within the admitted project. |
| `delete_cron_job` | `Jobs::delete` | Success flag. |
| `get_cron_job` | `resolve_job` | Full job by UUID. |
| `list_cron_jobs` | `Jobs::list` | Brief jobs, returned-page count and next cursor. |
| `list_cron_runs` | `Runs::list` | Brief runs, returned-page count and next cursor. |
| `run_cron_job` | `ManualRunner` | The scheduler's admitted run. |
| `toggle_cron_job` | `Jobs::toggle` | Brief job and enabled or disabled state. |
| `update_cron_job` | `Jobs::patch` or `Jobs::patch_non_shell` | Full committed job. |
| `get_cron_run_output` | `mcp::read_output` | Run UUID, requested offset, base64 bytes, returned and total byte counts, and next offset. |

MCP list tools accept an optional cursor and limit from 1 through 200, defaulting to 50.
The cursor orders rows by descending `created_at` and UUID. A null cursor means the
last page. HTTP history retains its own limit from 1 through 100, defaulting to 20.
Agent credentials can create and edit admitted non-shell jobs. They cannot mutate a
shell job, convert jobs to shell, or manually run, toggle or delete jobs. Protected
job policy applies inside the write transaction.

A session cookie reaches every Cron HTTP route as its user. A browser-testing cookie,
which confines its caller to one project, passes the shared front door's credential,
liveness, loopback and selector checks and then reaches only the five reads: the job
list, a job, a job's runs, a run and a run's output. Each read runs inside the
confinement's project, so the list holds only that project's jobs. Another project's
job, run history, run or output answers 404.
The five writes and the protected-runs admin read answer 403. No Cron MCP tool serves
a confined caller.

An omitted patch field leaves the stored value intact. Explicit null clears eligible
nullable fields. Schedule edits validate the merged row under lock, and toggle-on
requires a valid future occurrence. HTTP maps these rules through the exact schedule,
presence, atomic-edit and future-schedule decisions in the
[Cron family plan](../../.gobby/plans/gdaemon-cron-family.md#32-job-mutations-and-immediate-execution-routes-category-code-depends-31a).

The raw read service admits the run within the project before resolving its capture.
The default is 65,536 bytes and the maximum per request is 1,048,576 bytes. MCP reports
a null next offset at EOF. HTTP accepts a single byte Range and the CLI writes the
selected bytes directly. Missing capture is 404, active unpublished capture is 409,
and known capture or storage failure is 503. The prepared schema carrier supplies the
durable capture metadata used by the hub.

The MCP owner takes over the eight original tools and the output extension. The CLI
owner takes over command parsing, paging and rendering, including output on stdout,
then removes the retired Python adapters at the assigned checkpoint. Both consume
the shared safe-error adapters. Their exact ledger surfaces and approved
`.safe-errors`, `.pagination` and `.native-extension` decisions are listed in the
[Cron family plan](../../.gobby/plans/gdaemon-cron-family.md#34-native-service-contract-for-cli-and-mcp-owners-category-code-depends-33-24970).
