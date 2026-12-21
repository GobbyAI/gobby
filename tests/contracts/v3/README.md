# Schema 3 HTTP, MCP, WebSocket and CLI corpus

This directory holds the schema 3 cases. The manifest lists every case file, in replay order.
The loader refuses any other JSON file here, except the two declared vectors `grant_encoding.json` and `landing_freeze_vector.json`.
Raw templates live in `templates/`, and the loader never reads them. The recorder
(`uv run python -m tests.contracts.recorder_v3`) reads the templates and writes the recorded case files to
its `--out` directory. The manifest and the templates are committed by hand.

## Pilot families

The pilot families are the manifest families that no landed case file belongs to. The
landed families (`config`, `mcp`, `ws`, `cli`, `communications` and `voice`) keep the sections
below. The manifest key `shared_families` names the pilot families whose cases share one
daemon per group, described under Daemon groups.

- `tasks_http`: the task routes of the HTTP API. Shared. Startup keys: `definitions`, `git_histories`.
- `tasks_mcp`: the task tools of the MCP surface. Shared. Startup keys: `definitions`, `git_histories`.
- `hooks`: hook envelopes for session claims, the stop gate and the close gates, with synthetic definitions. Shared. Startup keys: `definitions`.
- `closure`: task closure checks, with a project policy from an installed rule or from a custom rule. Shared. Startup keys: `definitions`, `git_histories`.
- `closure_nodefault`: closure checks without the `default` definition. Its one case is a sessionless close. Shared. Startup keys: `definitions`.
- `gateway`: tool calls, tool schemas and tool lists through the gateway, with output offload, open tool errors and schema leases. Shared. Startup keys: `definitions`, `config`, `mcp_servers`.
- `callers`: the caller classes: cookies, agent tokens and grants, CORS preflight, the files home, API keys and session selectors. Shared. Startup keys: `definitions`, `break_glass`.
- `a1_config`: the runtime config routes. Shared. Startup keys: `sql`.
- `a1_publisher`: the config publisher at daemon start. Not shared, so each case runs in a daemon of its own. The family has no startup key; each case's group carries that case's `sql` file.
- `a1_runtime`: the runtime grant routes, with managed challenge, issuance and rotation, signed requests and renewal. Shared. Startup keys: `definitions`.
- `sessions_http`: the session routes of the HTTP API and their admission matrix. Shared. Startup keys: `definitions`, `git_histories`.
- `sessions_mcp`: the gobby-sessions tools, their schemas and the set_handoff gates. Shared. Startup keys: `definitions`, `git_histories`.
- `agents_http`: the agent and attention routes of the HTTP API and their admission matrix. Shared. Startup keys: `definitions`.
- `agents_mcp`: the gobby-agents messaging, attachment, wait and team tools and recipient admission. Shared. Startup keys: `definitions`.
- `worktrees`: the worktree and clone tools and routes on temporary repositories, with their admission matrix. Shared. Startup keys: `definitions`, `git_histories`. Two replay targets read it: `worktrees` and `worktrees_http`.
- `auth`: the sign-in routes (password login, sign-in links, logout and session status) and the API key routes (bootstrap, mint, list and revoke), with session cookies and browser sessions. Shared. No startup keys.
- `obs`: the observability routes of the HTTP API: admin status, config, stats, usage and usage ledger, metrics, token timeseries, traces and unmodeled observations. Shared. No startup keys.
- `obs_mcp`: the feedback review routes and tools, and the metrics tools (rule, tool, skill, session and usage metrics, retention and cleanup). Shared. Startup keys: `definitions`.
- `projects`: the project routes (list, get, register, init, put, patch, delete, purge and checkouts) and the project tools of the hub and the stdio surface. Shared. Startup keys: `git_histories`.
- `files_hub`: the files routes (tree, read, image, write, git status and diff, projects and user markdown) and the chat attachment routes (upload, content, delete and limits). Shared. Startup keys: `git_histories`.
- `terminal_gap`: the terminal routes (list and get) and the session tools that capture output, send keys, send a wake, and terminate a terminal. Shared. Startup keys: `definitions`.
- `workspace_gap`: the `gobby-workspaces` tools over workspaces, tabs, panes and nodes. Shared. No startup keys.
- `cli_v2`: the `gobby tasks`, `plan` and `plans` commands, each run in a sealed CLI home. Shared. Startup keys: `synthetic_only`, `config`, `loopback_fakes`, `git_histories`.
- `cli_v3`: the `gobby sessions`, `agents`, `worktrees`, `clones`, `merge`, `build-sweep`, `workspaces`, `panes` and `nodes` commands, each run in a sealed CLI home. Shared. Startup keys: `synthetic_only`, `config`, `definitions`, `git_histories`.
- `cli_v4`: the `gobby memory`, `skills`, `embeddings`, `feedback`, `observations`, `test-quality` and `test-types` commands, each run in a sealed CLI home. Shared. Startup keys: `synthetic_only`, `config`, `loopback_fakes`.
- `cli_v1a`: the `gobby start`, `stop`, `restart`, `status`, `health`, `cutover`, `schema`, `service`, `datastores`, `postgres`, `qdrant`, `hub-backup`, `pack`, `unpack` and `rollback` commands, each run in a sealed CLI home. Shared. Startup keys: `synthetic_only`.
- `cli_v1b`: the `gobby install`, `uninstall`, `init`, `sync`, `auth`, `secrets`, `tokens` and `ui` commands, each run in a sealed CLI home. Shared. Startup keys: `synthetic_only`.
- `cli_v5a`: the `gobby rules`, `pipelines`, `variables`, `hooks`, `webhooks` and `cron` commands, each run in a sealed CLI home. Shared. Startup keys: `synthetic_only`, `definitions`, `git_histories`, `config`.
- `cli_v5b`: the `gobby comms`, `mcp-proxy`, `projects` and `files` commands, each run in a sealed CLI home. Shared; a success that changes a server or channel the shared daemon holds runs with `"daemon": "own"`. Startup keys: `synthetic_only`, `config`, `channels`, `secrets`, `mcp_servers`.
- `catalog_skills`: the skill routes and tools, with the skill hub and package installs behind CLI stubs and the vector store and embeddings behind loopback fakes. Shared. Startup keys: `config`, `definitions`, `loopback_fakes`.
- `catalog_plans`: the plan routes and tools, with plan expansion against a held loopback model. Shared. Startup keys: `definitions`, `git_histories`.
- `catalog_ai`: the LLM, embedding, voice status, model inventory, decision and usage routes, against loopback provider fakes and CLI stubs. Shared. Startup keys: `config`, `definitions`, `loopback_fakes`.
- `catalog_tpl`: the template routes for installed rules, prompts and other bundled definitions. Shared. Startup keys: `definitions`.
- `catalog_cron`: the cron job routes and tools. Shared. Startup keys: `definitions`.
- `catalog_src`: the source control routes and tools: status, branches, merges, merge resolution and conflict prediction. Shared. Startup keys: `definitions`, `git_histories`.
- `mcp_cors`: CORS preflights on `/mcp` for POST, GET and DELETE. Not shared, so each case runs in a daemon of its own. No startup keys.

`--pins` writes each family's pin module under `tests/contracts/v3_pins/`. `a1_config`,
`a1_publisher` and `a1_runtime` share the `a1` module, and `closure_nodefault` shares the
`closure` module (`PIN_MODULES` in `tests/contracts/recorder_v3_pins.py`).

## Daemon groups

A daemon group is one run database and one daemon. `group_key` in `tests/contracts/pilot_replay.py`
gives each case its group:

- A case with `"daemon": "own"` gets a group of its own.
- A case of a family that is not in `shared_families` gets a group of its own, named by the case.
- A case whose seed names `terminal_context` (in an `sql` file or in an inline step) gets a group
  of its own. The liveness monitor expires such a session row on its 30 s poll, so on a shared
  daemon the expiry would land in a later case's `db_delta`. On its own daemon the case must
  close before the monitor's first poll: the harness reads the monitor's logged start
  (`SessionLivenessMonitor started` in the daemon's `logs/daemon.log`) and raises
  `LivenessWindowError` when the case ends one poll interval or more after it, or when the log
  holds no readable start.
- A case that gets a group of its own by any rule above cannot also name a `"group"`; `group_key`
  refuses it, because its startup is looked up by the case name and the named group would not
  apply. Put that setup in a `groups` entry named by the case.
- A case with `"group": "<name>"` in a shared family joins the family's group `<name>`.
- Every other case of a shared family joins the family's main group.

A named group's startup is the family's startup plus the group's entry in the manifest `groups`
block. Its definitions are added to the family's kind by kind. For an own-daemon group its `sql`
files run after the family's; for a named group on a shared daemon its `sql` replaces the
family's. Its other keys replace the family's values. An own group with no entry of its own
uses the family's startup as it is (`group_startup` in the same module).

The manifest declares these groups:

- `configured_origins`, under `tasks_http` and under `callers`, sets `keep_cors_origins` to `true`.
- `open_children`, under `tasks_http`, adds a synthetic definition that blocks a close while children are open.
- `policy_installed`, under `closure`, adds a synthetic rule from an installed source that sets `project_policy` at session start.
- `policy_untrusted`, under `closure`, adds the same rule from a custom source.
- `store_failure`, under `gateway`, has an empty entry. Its two cases are the inline store-failure cases, and it adds nothing to the family startup.
- `feedback`, under `obs_mcp`, has an empty entry, so it adds nothing to the family startup.
- `metrics_off`, under `obs`, sets the startup config key `telemetry.metrics_enabled` to `false`.
- `prometheus_off`, under `obs`, sets the startup config key `telemetry.exporter.prometheus_enabled` to `false`.
- `traces`, under `obs`, has an empty entry, so it adds nothing to the family startup.
- `small_limit`, under `files_hub`, sets the startup config keys `chat.attachment_max_file_bytes` to `16` and `chat.attachment_max_total_bytes_per_message` to `320`.
- `consumer_replay`, under `catalog_skills`, has an empty entry, so it adds nothing to the family startup.
- `node_stubs` and `hub_stubs`, under `catalog_skills`, set `stubs`: CLI stubs placed on the daemon's path, each with its canned replies by argv (`node` and `npm`, and the skill hub CLI).
- `held_expansion`, under `catalog_plans`, points the expansion endpoint at a loopback fake that holds its replies.
- `reads` and `prompts`, under `catalog_tpl`, have empty entries, so they add nothing to the family startup.
- The `catalog_src` groups `catalog_src_mcp_merge_apply_dirty_tree_refused`, `catalog_src_mcp_merge_apply_fast_forward_reused_resolution`, `catalog_src_mcp_merge_apply_restore_detached_head`, `catalog_src_mcp_predict_conflicts_clean_pair` and `catalog_src_mcp_predict_conflicts_conflicting_pair` each set `startup_git`: a named history built in the checkout before the daemon starts, with the staged files or detached head the entry names.
- The `catalog_src` groups `catalog_src_confined_status_no_selector`, `catalog_src_confined_status_other_checkout_first`, `catalog_src_confined_branches_no_selector`, `catalog_src_confined_branches_other_checkout_first`, `catalog_src_confined_commits_no_selector`, `catalog_src_confined_commits_other_checkout_first`, `catalog_src_confined_diff_no_selector` and `catalog_src_confined_diff_other_checkout_first` have empty entries. Each is the group of the case of the same name, a confined caller's read of the status, branches, commits or diff route with no selector or with the caller's project registered after another project, so each case runs in a daemon of its own.
- The `catalog_src` groups `merge_offline`, `merge_start_offline`, `merge_ai_unavailable`, `merge_ai_resolved`, `merge_ai_empty` and `merge_ai_mismatch` set the merge resolution candidates and point the resolver endpoint at a loopback fake with that group's replies.
- The `catalog_ai` groups set config keys and `loopback_fakes`, the loopback provider fakes and their replies. A `@loopback:<name>@` value is the base URL of the fake of that name. A group with `qdrant` starts a disposable vector store of its own. The groups are `llm_baseline`, `llm_binary_images`, `llm_voice_disabled`, `llm_stt_disabled`, `llm_vision_limit`, `llm_vision_cli`, `llm_status_whisper`, `llm_status_audio`, `llm_qdrant`, `llm_switch_lms_loaded`, `llm_switch_lms_empty`, `llm_switch_dimension`, `llm_switch_multiple`, `llm_switch_single`, `llm_wire`, `llm_held_timeout`, the tool chat groups `llm_tool_chat` (tool_chat endpoints whose fakes script a tool call, a repeating tool call, a plain answer and a 500, with `gcode` and `grok` stubs), `llm_tool_chat_held` (one tool_chat endpoint whose fake holds its reply, for the loop timeout), `llm_tool_chat_cli` (`claude`, `codex` and `droid` stubs that hold each CLI's stdio dialogue, with a `gcode` stub) and `llm_tool_chat_cli_tool` (a `claude` stub whose dialogue calls the SDK's in-process MCP tool and checks the `gcode` stub's output in the answer), the decision groups `llm_dec_model_card`, `llm_dec_noul`, `llm_dec_score`, `llm_dec_shared`, `llm_dec_equal`, `llm_dec_split`, `llm_dec_partial`, `llm_dec_cooldown`, `llm_dec_limits`, `llm_dec_long_context`, `llm_dec_transport_failure`, `llm_dec_response_version_identity`, `llm_dec_openrouter_choice`, `llm_dec_retry_429`, `llm_dec_retry_503`, `llm_dec_nonretry_413`, `llm_dec_nonretry_400`, `llm_dec_invalid_answers`, `llm_dec_truncation`, `llm_dec_endpoint_timeout` and `llm_dec_caller_timeout`, the embedding groups `embed_one`, `embed_pair`, `embed_400`, `embed_401`, `embed_429`, `embed_ungranted`, `embed_cloud_nokey`, `lms_reload`, `lms_recover` and `lms_cooldown`, and the model and usage groups `cli_all`, `agy_probe_error`, `agy_old`, `models_matrix`, `models_snapshot`, `models_pending`, `models_context`, `models_lms`, `models_ollama`, `models_vllm`, `models_responses`, `endpoints`, `usage_agy` and `usage_agy_fail`. The embedding-switch groups `llm_switch_abort_flipping`, `llm_switch_complete`, `llm_switch_legacy_bare`, `llm_switch_legacy_resumed`, `llm_switch_gc_legacy_alias` and `llm_switch_gc_generation_ack` preload their disposable vector store before the daemon starts: `qdrant` then names `collections`, which map collection names to vector dimensions, and `aliases`, which map alias names to declared collections. The embedding-switch recovery cases each run in a daemon of their own, under a group named after the case: `catalog_ai_switch_start_crash_staging_journal`, `catalog_ai_switch_start_crash_stage_checks`, `catalog_ai_switch_start_crash_build_before_names`, `catalog_ai_switch_start_crash_flip_before_alias`, `catalog_ai_switch_start_crash_flip_after_memory_alias`, `catalog_ai_switch_start_crash_flip_after_tool_alias`, `catalog_ai_switch_start_crash_promote_staged_vectors`, `catalog_ai_switch_start_crash_complete_before_active` and `catalog_ai_switch_start_crash_gc_delete`. A case that kills its daemon does so with the `restart_daemon` seed; the others resume from seeded persisted state.
- The `a1_publisher` groups are `a1_publisher_empty_store_ok`, `a1_publisher_removed_key_dropped`, `a1_publisher_restart_key_ok`, `a1_publisher_stored_revision_ok`, `a1_publisher_stored_template_ok` and `a1_publisher_stored_value_ok`. Each is the group of the case of the same name, and adds that case's `sql` file.
- `machine_wide`, under `agents_http`, has an empty entry. Its cases are the machine-wide admission cells, which answer from a daemon with no seeded row.
- `daemon_project`, under `worktrees`, adds `worktrees_group_daemon_project.sql`: one stale active clone in the daemon's own project.

## Recording a family

Each pilot family has a record command of its own. Without `--out`, the command writes the
family's case files into `tests/contracts/v3/`:

```
uv run python -m tests.contracts.recorder_v3 --family tasks_http
uv run python -m tests.contracts.recorder_v3 --family tasks_mcp
uv run python -m tests.contracts.recorder_v3 --family hooks
uv run python -m tests.contracts.recorder_v3 --family closure
uv run python -m tests.contracts.recorder_v3 --family closure_nodefault
uv run python -m tests.contracts.recorder_v3 --family gateway
uv run python -m tests.contracts.recorder_v3 --family callers
uv run python -m tests.contracts.recorder_v3 --family a1_config
uv run python -m tests.contracts.recorder_v3 --family a1_publisher
uv run python -m tests.contracts.recorder_v3 --family a1_runtime
uv run python -m tests.contracts.recorder_v3 --family sessions_http
uv run python -m tests.contracts.recorder_v3 --family sessions_mcp
uv run python -m tests.contracts.recorder_v3 --family agents_http
uv run python -m tests.contracts.recorder_v3 --family agents_mcp
uv run python -m tests.contracts.recorder_v3 --family worktrees
uv run python -m tests.contracts.recorder_v3 --family auth
uv run python -m tests.contracts.recorder_v3 --family obs
uv run python -m tests.contracts.recorder_v3 --family obs_mcp
uv run python -m tests.contracts.recorder_v3 --family projects
uv run python -m tests.contracts.recorder_v3 --family files_hub
uv run python -m tests.contracts.recorder_v3 --family terminal_gap
uv run python -m tests.contracts.recorder_v3 --family workspace_gap
uv run python -m tests.contracts.recorder_v3 --family cli_v2
uv run python -m tests.contracts.recorder_v3 --family cli_v3
uv run python -m tests.contracts.recorder_v3 --family cli_v4
uv run python -m tests.contracts.recorder_v3 --family cli_v1a
uv run python -m tests.contracts.recorder_v3 --family cli_v1b
uv run python -m tests.contracts.recorder_v3 --family cli_v5a
uv run python -m tests.contracts.recorder_v3 --family cli_v5b
uv run python -m tests.contracts.recorder_v3 --family catalog_skills
uv run python -m tests.contracts.recorder_v3 --family catalog_plans
uv run python -m tests.contracts.recorder_v3 --family catalog_ai
uv run python -m tests.contracts.recorder_v3 --family catalog_tpl
uv run python -m tests.contracts.recorder_v3 --family catalog_cron
uv run python -m tests.contracts.recorder_v3 --family catalog_src
uv run python -m tests.contracts.recorder_v3 --family memory
uv run python -m tests.contracts.recorder_v3 --family memory_engines
uv run python -m tests.contracts.recorder_v3 --family chat_ws
uv run python -m tests.contracts.recorder_v3 --family mux
uv run python -m tests.contracts.recorder_v3 --family code_index
uv run python -m tests.contracts.recorder_v3 --family comms_ext
uv run python -m tests.contracts.recorder_v3 --family chat_history
uv run python -m tests.contracts.recorder_v3 --family mcp_cors
uv run python -m tests.contracts.recorder_v3 --family admin_lifecycle
```

Before the corpus is written, a family is recorded twice into scratch directories outside the
checkout, once in forward order and once reversed:

```
uv run python -m tests.contracts.recorder_v3 --family <family> --out <scratch A>
uv run python -m tests.contracts.recorder_v3 --family <family> --reverse --out <scratch B>
diff -r <scratch A> <scratch B>
```

The `diff -r` must print nothing. The two passes compare two schedules only, so an empty diff
does not prove that the answers are independent of every order. Then:

1. Record the family into `tests/contracts/v3/` with its record command.
2. Run the same command with `--pins`. This writes the family's pin module, reads the manifest and the templates only, and starts no daemon.
3. Add the family's case names to `tests/contracts/v3/manifest.json` by hand.

The flags:

- `--reverse`, `--cases` and `--pins` need `--family`. `--reverse` reverses the case order inside
  each group and keeps the group order (`select_plan` in `tests/contracts/pilot_replay.py`).
- `--cases` takes a comma-separated list of case names of that family. A name that is unknown, or
  that belongs to another family, stops the run before any daemon starts. A group none of whose
  cases is named starts no daemon.
- `--out` is the directory for the case files. It defaults to `tests/contracts/v3/`. Outside the
  writer's target directories, the writer accepts a path only under a scratch root outside the
  checkout, which is where the comparison runs write. It refuses any path inside the checkout that
  is not under a target (`TARGET_DIRS` in `tests/contracts/pilot_writer.py`).
- `write_committed` in `tests/contracts/pilot_writer.py` is the one writer. Every file the recorder
  commits goes through it. It refuses a payload that still holds a registered secret or a refused
  shape, writes nothing when it refuses, and replaces the target with a staged file.
- Each recorded case carries a `head:` tag in its `tags`, holding the checkout HEAD at recording time.

## Credential recipes

A case names its credential in `credential`. A name is a bare name, `<kind>:<label>` or
`invalid:<form>` (`parse_credential` in `tests/contracts/recorder_v3_credentials.py`). A label is
lowercase snake case. Every value a recipe builds is generated with `secrets`, is at least 24
characters long and is registered when it is built. Every other value is minted from keys of the
run home, never from the user's home directory. The template's own request headers apply last.

The bare names:

- `none`: no credential headers.
- `operator`: the operator bearer.
- `grant`: the operator bearer with a runtime grant header.
- `break_glass`: the break-glass header, with the value read from the run home.

The kinds, each named with its label:

| Kind | What it sends |
|---|---|
| `cookie` | A session cookie from a sign-in link that the operator key mints, with the allowed origin. |
| `cookie_revoked` | The `cookie` session after it has logged out. |
| `browser` | A browser session cookie, minted from the labelled principal's session credential. |
| `api_key` | An API key minted for the label in the run database. |
| `machine` | The same key as `api_key`. The label `bootstrap` makes it the operator bearer instead. |
| `session` | A session token, with the session header and the caller project header. |
| `session_unbound` | A session token, with the session header and no project header. |
| `agent_run` | A run token, with the run and session headers and the caller project header. |
| `agent_run_unbound` | A run token, with the run and session headers and no project header. |
| `agent_run_expired` | A run token an hour past its expiry, with the run, session and project headers. |
| `managed` | The same headers as `agent_run`. |
| `maintenance` | A maintenance token. |
| `tool` | A tool token, with the execution id, session and project headers. |
| `signed` | Signed request headers for the principal, over the request's method, path, query and body. |
| `grant_for` | A run token and a runtime grant minted for the principal. |
| `issued` | A bearer minted at send time from the family's issued token declaration of that label, with the run's own key for it. |

## Invalid forms

`invalid:<form>` presents a credential the daemon must refuse. `INVALID_FORMS` in
`tests/contracts/recorder_v3_credentials.py` lists them in the corpus loader's order:

- `invalid:bearer_garbage`: a bearer value the daemon never issued.
- `invalid:bearer_empty`: the scheme with no value.
- `invalid:basic`: a Basic header whose password is a value the daemon never issued.
- `invalid:agent_bad_mac`: an agent token whose MAC does not match.
- `invalid:agent_expired`: a session token that expired a minute ago.
- `invalid:cookie_unknown`: a session cookie the daemon does not hold.
- `invalid:api_key_unknown`: an API key the daemon does not hold.
- `invalid:front_door_forged`: a forged front door header.
- `invalid:break_glass_wrong`: a wrong break-glass value.
- `invalid:grant_foreign`: a runtime grant the daemon did not mint.
- `invalid:signed_bad_mac`: signed headers whose MAC is under a key the daemon does not hold.
- `invalid:signed_reused_nonce`: signed headers that reuse a nonce.
- `invalid:grant_tampered`, `invalid:grant_wrong_deployment`, `invalid:grant_wrong_schema`,
  `invalid:grant_wrong_api_contract`, `invalid:grant_stale_epoch`, `invalid:grant_expired`,
  `invalid:grant_revoked` and `invalid:grant_wrong_capability`: the grant forms, described below.

Every invalid form other than the grant forms is sent without the operator bearer. The grant forms
present the operator bearer with a runtime grant that the daemon mints and then refuses: the
grant's signature is tampered, one field is re-signed wrong under the run's grant signing secret,
the grant is revoked after it was minted, or one capability is withdrawn and the grant re-signed
(`INVALID_GRANT_FORMS` in the same module). `INVALID_GRANT_FORMS` in
`tests/contracts/pilot_policy.py` lists the same eight as `invalid:` names.

`invalid:grant_wrong_capability` withdraws the capability that the case's route requires in the
daemon's grant route table (`match_grant_route` in `src/gobby/servers/grant_auth.py`). The capability
is made unavailable and the grant is re-signed, so the daemon answers `wrong_capability`. The form
only withdraws a capability that the minted grant holds. `check_capability_removal` refuses a
changed grant that holds a capability or broker operation the mint did not issue, that withdraws
nothing, or that changes a field outside its capabilities. The recipe raises `CredentialError`, so
the case is not sent, when the case has no request, when its route is not a grant route, or when the
minted grant does not hold the capability that the route requires.

The first seven grant forms each have one recorded refusal, and all seven send
`GET /api/runtime/config`. That route is not a grant route, so `invalid:grant_wrong_capability`
has no case there:

| Form | Case file under `tests/contracts/v3/` | Status | Code |
|---|---|---|---|
| `invalid:grant_tampered` | `a1_runtime_config_grant_invalid_signature.json` | 403 | `invalid_signature` |
| `invalid:grant_wrong_deployment` | `a1_runtime_config_grant_wrong_deployment.json` | 403 | `wrong_deployment` |
| `invalid:grant_wrong_schema` | `a1_runtime_config_grant_wrong_schema.json` | 403 | `wrong_schema` |
| `invalid:grant_wrong_api_contract` | `a1_runtime_config_grant_wrong_api_contract.json` | 403 | `wrong_api_contract` |
| `invalid:grant_stale_epoch` | `a1_runtime_config_grant_stale_epoch.json` | 409 | `stale_epoch` |
| `invalid:grant_expired` | `a1_runtime_config_grant_expired.json` | 401 | `expired` |
| `invalid:grant_revoked` | `a1_runtime_config_grant_revoked.json` | 403 | `revoked` |

The status and code are the recorded response. The revoked case runs in a daemon of its own,
because its template sets `"daemon": "own"`.

## Seeds

A case's `seed` list holds one object per step, applied in order (`apply_seed` in
`tests/contracts/recorder_v3.py` and `apply_case_seeds` in `tests/contracts/recorder_v3_seeds.py`).
`SEED_KINDS` in the seeds module lists the kinds:

- `http`: a request sent to the daemon as its own step.
- `sql`: a `.sql` file from the seed directory, run on the run database.
- `project`: the case's project. A case seeds its project once. A `project` step with `as` seeds a second project under that alias.
- `principal`: a principal under a label, of kind `session`, `agent_run`, `tool` or `maintenance`. Its `project` key names the alias of the project it belongs to.
- `git`: a named history from the startup's `git_histories`, built in the case checkout, with the linked worktrees and dirty files that the step names (`tests/contracts/recorder_v3_git.py`).
- `files`: a step with `root` and `entries`. The root is `files_home` (the files directory of the run home) or `checkout` (the seeded checkout). Each entry has a `path`, a `mode` and one payload of `text`, `base64` or `symlink`. Every entry is checked before the first is written, so a refused step writes nothing (`apply_files_seed` in `tests/contracts/recorder_v3_files_seed.py`).
- `file`: one file in the case checkout, with a `path`, an aware ISO 8601 `mtime` and exactly one of `text` or `content_base64` (`apply_file_seed` in the seeds module).
- `symlink`: one symlink in the case checkout, with a `path`, a `target` that resolves inside the checkout and an `mtime`.
- `wait_held`: waits until the named loopback fake holds `count` requests, or fails after `timeout_seconds` (`wait_held` in the seeds module).
- `hold_qdrant`: arms the disposable vector store's holdable proxy to hold the `nth` request whose method is `method` and whose path starts with `path_prefix`. The hold is dropped when the case ends (`qdrant_hold_problem` in `tests/contracts/catalog/harness_startup.py`).

The `project`, `principal`, `git`, `team`, `file` and `symlink` seeds are applied when the case is
prepared. The `http`, `sql`, `wait_held` and `hold_qdrant` steps run in order, and the `files` steps are written last, in order. All seeds run after the daemon is ready and before the
before-snapshots. Every seed id is derived from the case name. A case's project id is the same in every run, but
its agent-run ids carry a per-run token, so they differ between runs (`recorder_v3_seeds.py`, and
`run_token` in `recorder_v3_case.py`). Templates name principals by label, and the send path resolves the
placeholders listed under Secrets and placeholders.

## Send policy

The send policy is the check that every request passes before it leaves the process. The one
pilot client in `tests/contracts/pilot_send.py` hands each final request to `check_send` in
`tests/contracts/pilot_policy.py` immediately before it is sent. `check_send` refuses a request unless all of
these hold: its destination is the fixed loopback origin; its canonical path equals the case's
declared path and matches a route in the inventory; its effective credential equals the declared
credential; and every inventory rule for that route admits it.

The inventory is the data file `pilot_policy.json`, read through `POLICY_PATH`. It holds:

- `routes`: the route blocks. A route the pilot restricts as refusal-only or never sent is listed
  there, and a success on it is admitted only through a family's `admits` entry.
- `tools`: the MCP tool entries, by server.
- `activation`: a block inside `routes`, the route block for the activation routes. On a path that this block covers, the
  check counts only this block's pairs, so no family admit or other block reaches it.
- `global_state`: the cases that read or write state outside their own project and session.
- `cannot_record`: the items the corpus cannot record, each with its reason and owner.
- `RESPONSE_SECRET_FIELDS`: the response fields whose values are registered as secrets before
  normalization.

Run `python -m tests.contracts.pilot_policy --landed-block` to print the block generated from the
landed templates.

## Family policy files

Each recording family may own one hand-written file, `tests/contracts/family_policy/<family>.json`.
`FAMILY_POLICY_DIR` in `tests/contracts/pilot_policy.py` names the directory, and its README gives
the file shape and the load rules. The directory holds `a1_publisher.json`, `a1_runtime.json` and
`gateway.json`. The `--pins` run never writes these files.

## Normalizers

`tests/contracts/normalizers_v3.py` defines the closed set of normalizer names. A rule names a
pointer, and every normalization unit has its own counters, so ordinals never leak between units.
A rule must match at least one value in its unit, or the unit fails.

- `uuid_ordinal`: a UUID becomes `@uuid:<n>@`, numbered by first appearance in the unit.
- `monotonic`: an integer, or a decimal string, becomes `@seq@`, and the values must strictly increase. Only sequence units use it: rows declared `as_recorded`, and captures.
- `timestamp`: an ISO-8601 string with an offset becomes `@ts@` when it lies in the run window. The optional `after` names a sibling column that the value must not precede. `after` is legal only on db_delta rules.
- `ts_rank`: an in-window timestamp becomes `@ts:<r>@`, where `r` is its dense rank among the unit's `ts_rank` values.
- `seq_rank`: a number or a decimal string becomes `@seq:<r>@`, where `r` is its dense rank among the unit's `seq_rank` values.
- `alias`: a string that is not a UUID becomes `@alias:<n>@`, numbered by first appearance.
- `run_home`: each isolated replay home prefix in a string becomes `@run@`.
- `pattern`: declared as `"name": "pattern"` with a regex and a sample. Every match of the regex inside a string becomes `@pattern@`. It is a case-level rule on `/response` pointers of http or mcp cases.
- `skill_reference_pointer`: each skill reference path token in a string (`<skill-name>:references/<path>.md`) becomes `@skill_reference@`, and the rest of the string is kept. A string without a token is unchanged.
- `bytes`: the identity. It marks terminal, envelope and grant fields.
- `none`: the identity.
- `unordered`: a collection rule on a list pointer, declared as `"name": "unordered"` with the `key` field. The list is sorted by the JSON text of each item's key before the field rules run.

A db_delta table with `"order": "set"` is sorted by its key before its unit is normalized. `set`
is an order, not a normalizer. Database values take their JSON form before normalization: a UUID
becomes its lowercase string, a timestamp its ISO-8601 string with an offset, bytes the `\x`
prefix and lowercase hex, and jsonb its parsed value.

## Secrets and placeholders

`SecretRegistry` in `tests/contracts/recorder_v3_redact.py` holds every secret a run mints or
reads, and every secret a response returns in a declared field. Each registered value is replaced
by `@redacted:<kind>@` wherever it appears: raw, URL-encoded and base64, and for a compound token,
by each dot-separated component. `<kind>` is the name the value was registered under, such as
`session_cookie`, `sign_in_link`, `api_key`, `agent_token`, `break_glass` or
`grant_signing_secret`.

The registry is filled from these places:

- The run home, read when the run starts (`seed_from_run_home`).
- The `deployment_runtime` table of the run database. Its grant signing secret is registered, and its deployment token is confined.
- The test user's password and password hash, registered when the group daemon starts.
- Each value a recipe builds, registered when it is built.
- The response fields declared in `RESPONSE_SECRET_FIELDS` of `pilot_policy.json`, registered before normalization.

A value that the code forces below the minimum length is never registered. It is confined to its
listed fields and refused anywhere else. The deployment token is confined to the places listed in
`CONFINED_FIELDS` of `pilot_policy.json`. `GRANT_FILE_SECRET_LEAVES` in the same file lists the
leaves of the grant file that are secret.

The writer refuses any payload that still holds a registered value (see Recording a family). The
shape scan covers every JSON, SQL, CSV, YAML and Markdown file under the writer's target
directories, so the examples in this README are scanned too. Table deltas consult the column
denylist in `secret_dispositions.json` (`tests/contracts/recorder_v3_delta.py`).

A startup channel's config may hold a `$secret:<name>` reference. The corpus loader refuses a
reference to a name that the startup's `secrets` entry does not declare (`tests/contracts/corpus_v3.py`).

Request placeholders, resolved on the send path (`resolve_placeholders` in
`tests/contracts/recorder_v3_seeds.py`):

- `@run_id:<label>@` and `@session_id:<label>@`: the run id and session id of the labelled principal.
- `@run_payload:<label>@`: the payload of the labelled principal's run token.
- `@fail_once_key@`: the case name.
- `@checkout@`: the case's seeded checkout.
- `@secret_value@`: the value the run generates for the case.

## Ordering rules

- Manifest order is the replay order. A group's cases run in manifest order, and the groups keep
  the order of their first case. `--reverse` reverses the case order inside each group and keeps
  the group order.
- A group starts one run database and one daemon. Its startup is applied before the daemon starts.
  A started daemon that holds a definition row its startup does not declare is refused,
  but only when the startup declares definitions (`check_started_inventory` in `tests/contracts/pilot_replay.py` returns early otherwise).
- Within a case, the order is: seeds after the daemon is ready, the before-snapshot of each
  `db_delta` table, the capture listeners, the request, the drain of the captures, and the
  after-snapshot. Every observed value is normalized before it is compared or recorded.
- A shared family's templates are recorded only by that family's run. A run without `--family`
  skips them, and records every other template in a daemon of its own.
- A case that reads or writes state outside its own project and session has an entry in the
  `global_state` block of `pilot_policy.json`. The entry's `handling` is `isolated` or `scope`, or
  one of two exemption values, `case_project_exempt` and `grant_status`. An `isolated` entry may
  list the `groups` that isolate it.
  `test_global_state_cases_scoped_or_isolated` in `tests/contracts/test_corpus_tasks.py` checks
  the list.
- The forward and reverse passes must produce identical files, which `diff -r` checks.
- `--pins` reads the manifest and the templates only, and starts no daemon.

## Communications enablement

The communications cases run in a daemon whose startup block enables communications. The manifest
key `startup.communications` holds three entries, applied before that daemon starts: `config`
(`communications.enabled` set to `true`), `channels` (one Slack row with a fixed id) and `secrets`
(names only). The routes answer 503 `Communications manager not available` when no manager is
running, so the block is what lets the list, send and channel cases answer at all. The voice family's startup entry
(`startup.voice`) holds only `config`, with `voice.enabled` and `voice.stt_enabled` set to `true`.
The config, mcp, ws and cli families have no startup entry. The startup keys of the pilot families are listed under Pilot families.

## Seeded channel

The startup channel is `corpus-slack`, a Slack channel with the fixed id
`5b0c7a1e-3f2d-4c8a-9e61-0c0a0c0a0001` and the destination `C0CORPUS0001`. The channel's
`default_destination` is required: a Slack send with no destination in its metadata or attached
session fails without it (`enrich_metadata` in `src/gobby/communications/outbound.py`, which applies the default destination, and `platform_destination` in `src/gobby/communications/adapters/base.py`, which refuses a missing one). Its bot token and signing secret are
`$secret:` references. The recorder generates each secret value at run time and writes it under
the daemon's home, so the recorded config shows the `$secret:` reference, not the value. The
gobby_chat row that a communications-enabled daemon creates at every start is recorded too, with
its random id normalized and its timestamps masked.

## Provider captures and message rows

Provider hits go through the loopback edge in `tests/contracts/comms/`, which logs each request's
host, method, path and sanitized `semantic` fields (`destination`, `text`, `filename`,
`payload_sha256`). A case's `provider_edge` side effect is that ordered list for the capture
window, compared entry by entry, so a replay that reaches a different endpoint, skips a step, or
sends a different destination, text or attachment with the same reply is a difference. The Slack
channel is checked for `active` and quiet before a capture window opens, so the channel's own
initialization is never recorded as a case side effect.

The three persisted sends (`comms_send`, `comms_attachment`, `comms_mcp_send_message`) also
declare a `comms_messages` table delta and record the one outbound row each writes.
`comms_send_missing_channel`, the refused send, declares the same Slack capture and table delta
and records both empty: a refusal reaches no provider and writes no row.

## Unordered collections

The channel list answers (`comms_channels_list`, `comms_mcp_list_channels`) come from a read with
no `ORDER BY` (`list_channels` in `src/gobby/storage/communications.py`), so row order is not part of the contract. Each declares the collection rule
`{"name": "unordered", "key": "name"}` on its list pointer. The Python and Rust normalizers sort
that list by the JSON text of the key field, on the recording and the replay alike, before the
case's positional normalizers and masks apply. A reversed list matches; a changed channel is a
difference. The rule is legal only among a case's own normalizers, not in a table delta or a side
effect.

## Route coverage

A v3 http case earns ledger coverage only for the route its request reaches. The Python loader
(`tests/contracts/corpus_v3.py`) matches the request path to the ledger key's route template one
segment at a time: a literal segment must be equal and a `{parameter}` segment matches exactly one
non-empty segment, so a response relabelled onto another route of the same method is refused. The
Rust loader does not apply this check.

## What the proxy self-replay proves

`v3_cases_proxy_self_replay` (`crates/gdaemon/tests/http_replay/mod.rs`) replays every case
through the Rust front door to a stub target that answers with the recorded response, and its
observed table deltas and side effects are the recorded ones. It therefore proves that the Rust
loader accepts every case, that the normalize and compare plumbing returns no difference for an
unchanged recording, and that the comms and voice paths route to the proxy. It does not prove
native parity: no Rust implementation of these routes runs, and nothing is observed from one.
Native parity needs a replay against a native route whose response, table deltas and provider-edge
capture are observed from the Rust code, not served from the recording.

## Voice masks

The voice cases run with voice and speech-to-text enabled by the voice startup entry. The voice
routes are grant-gated, and the grant carries the `audio_transcribe` capability when both keys are
on, or when an OpenAI-compatible audio binding has transcription enabled
(`_audio_transcribe_enabled` in `src/gobby/runtime_grants/service.py`). The corpus configures no
such binding, so here the two keys decide it. The three HTTP voice cases present a runtime
grant (`X-Gobby-Runtime-Grant`) that the daemon's own handshake issues for the recording machine and
project. No speech engine is installed or downloaded for the corpus: nothing warms a model, so the
warmup statuses are `idle`.

`voice_status` and `voice_status_want_tts` answer 200. Every key of the status body is masked under
`/response/body/` except the three flags `enabled`, `stt_enabled` and `tts_enabled`, which a replay
must match. The masked keys are the engine-naming values (`whisper_model`, `tts_provider`), the
availability and warmup fields, the TTS provider's reported capabilities, and the audio
capability flags. A mask hides a value while still requiring its key in the replayed response.
`voice_transcribe_missing_file` answers 422 with the request-validation envelope for the missing
`file` field, before any engine runs.

No case records the voice routes with voice disabled. With voice off the grant carries no audio
capability and the routes refuse with a 401 `wrong_capability` envelope; that refusal was recorded once and dropped when the voice cases moved to a voice-enabled daemon,
so it is not part of this corpus.

## Uncovered voice WebSocket rows

The voice WebSocket rows `tts_stop`, `voice_audio`, `voice_mode_toggle`, `voice_prepare` and
`voice_status_request` are not in any HTTP or MCP case. No case in this directory covers them. The
VOICE chunk's oracle in `docs/port/map-v2.md` records their frame sequences in its own first
checkpoint, under `tests/contracts/voice/`.

## Memory HTTP cases

The `memory` family covers the 25 memory HTTP rows of the ledger (`/api/memories` and
`/memory/dream`). Its startup entry turns on the memory, graph and dream engines
(`tests/contracts/recorder_v3_engines.py`): each daemon gets its own FalkorDB graph and Qdrant
collection prefix on the docker test stack, named from a run token, and embeddings come from the
loopback fake edge (`tests/contracts/llm_edge.py`). The recording process deletes every store it issued when it exits.
The graph counts answer names the run graph, so `/response/body/graph` is masked.

The family's routes are listed in its family policy file, `tests/contracts/family_policy/memory.json`,
never in the pilot policy. The `POST /api/auth/keys` route its minted API key recipe sends belongs to
the auth family's policy file: each route is listed once across every policy file.

The family is shared: the cases without a group run on one daemon. Four named groups run on their
own daemons: `seeded` (cases that change seeded memories and dream runs, each seeded by SQL with
fixed ids and timestamps), `jobs` (graph rebuild, invalidate and a dry-run dream, which start
in-process jobs that a later rebuild status read would observe), `no_graph` (memory and dream on,
graph off, for the "FalkorDB not configured" and "KnowledgeGraphService not initialized" answers)
and `graph_clear` (the graph clear success, which requeues its project's seeded memory for graph
extraction).

Each row has a success case and a failure case. `POST /api/memories/graph/clear` answers 200 with
the graph on and the memories it marked pending, and 400 with the graph off.
`POST /api/memories/invalidate` records its success only: it takes an optional project id and
reports vector and crossref errors inside its 200 body, and its one unguarded step, the FalkorDB
clear, fails only on a store fault mid-request. Its failure side closes by a cannot-record row of
the family policy file (owner MEM-1).

The admission matrix (`tests/contracts/memory_admission.py`) records each row once per caller
class: no credential, a minted second API key (`api_key:minted`), the local operator, a CLI cookie, a managed browser cookie, a
session token presenting another session's id (`agent_token`) and a session token for its own
session. Every cell of a row sends the same request: an absent id (404), an invalid typed
parameter or body (422), an absent project id, or a read. An admitted invalidate cell still clears
the absent project's (empty) indices and starts a background index rebuild; no other case on the
shared daemon observes it, and the two recording schedules agree. Agent tokens are admitted only on the agent capability
matrix rows (graph counts and graph rebuild status), and a managed cookie gets 403 on every
mutation.

## Memory MCP cases

The `memory` family also covers the 32 `gobby-memory` and `gobby-review-learning` MCP rows of the
ledger. The tools are listed in the family policy file's `tools` blocks. Each tool has a success
case and a failure case on the REST tool route, sent with a session token of a seeded session.
The session's agent is the synthetic seat the family startup defines, which selects no rule. Each
case seeds its own project (`{"project": {}}`), and its memories, dream runs and tasks are SQL
rows of that project with fixed ids and timestamps, so cases that share a daemon never observe
each other. The failure is always the tool's own refusal, never the proxy's argument check, which
answers before the tool runs: an absent memory or run id, an invalid memory type or project id, a
blank rationale, the graph turned off (the `no_graph` group), a review-learning value the service
rejects or a review-learning call with no project to read, the backups and the dream trigger
turned off (the `mcp_off` group), or a fault seeded state produces in the store (a memory whose
`created_at` is `infinity` for the statistics, and a trigger refusing the rebuilt row's update
for the embedding reindex). A tool none of these
reaches has a `cannot_record` row in `tests/contracts/family_policy/memory.json`, named
`<ledger key> failure`, with its reason: `surface_memories`, which answers empty rather than
failing, and `search_knowledge_graph`, whose reader turns every graph error into an empty result.

The behaviour cases run on the `mcp` group's daemon. Six groups hold the cases whose answers,
effects or seeded state cross projects or engines: `mcp_global` (the promote and demote
successes, which make a memory global or project-only), `mcp_reindex` (the embedding reindex,
which counts every memory of the database), `mcp_stats` (the statistics success, whose vector
count is the whole run collection's), `mcp_off` (the backup, restore and dream refusals) and one
group for each seeded fault (`mcp_stats_fault`, `mcp_reindex_fault`). One listing case per
server records `list_tools`, and one `get_tool_schema` case per tool records its description and
input schema, on the family's main daemon.

`surface_memories` is recorded at the turn prompt floor: a one-word and a five-word prompt answer
empty without a search, a substantive six-word prompt is searched, and a six-word skill-load
prompt and a missing prompt search the session's last agent reply. That reply is seeded as the
embedded text (content and rationale) of the memory the case's http step creates, so the fallback
search finds it at the surface score floor. `review_task_memories` is recorded on a task closed by
the caller and by its spawned child (accepted), and by its parent, by an unrelated session of the
project and with no recorded session (`foreign_session_closure`).

## Memory engine cases

The `memory_engines` family records the memory graph, dream and surfacing engines on one daemon
whose startup turns memory, graph, dream and `completions` on. The `completions` engine switch
writes one generation endpoint at the loopback LLM edge (`tests/contracts/llm_edge.py`), routes
`memory.kg.candidates` and `memory.dream.candidates` to it, and syncs the bundled prompts the
model-backed features render. The startup config pins `memory.kg.max_rebuild_concurrency` to 1, so
one rebuild worker meets the pinned pages in memory order, and
`memory.temporal_decay_half_life_days` to 0, so ranking reads no wall clock.

A case that reaches the model declares an `llm_edge` side effect whose `match.script` names a
script under `tests/contracts/llm_edge/`: completion routes with ordered pages, and optional
`embeddings` groups that pin texts to an axis (optionally leaning `toward` a second axis), so
entity names form two clean clusters and surfaced memories sit near their query without
collapsing as duplicates. The recorder loads the script before the case's first seed step and
records each completion request (route, page, status, response format, never a prompt digest)
until every page is served, the optional `match.settle` predicate holds and the edge log is quiet.

Every case is self-contained, because `--reverse` reverses the cases of a daemon: each seeds its
own project, memories and, for a dream reader, a restart-interrupted run with a fixed id whose
options cover the seeded trigger, so the trigger reopens that run instead of minting a random id.
A seed http step may declare a `status` other than 200 or 201 (the trigger's 202) and a `settle`
predicate in the seeds directory that the recorder polls after the answer. The pinned relation
pages keep each malformed relation on a page with no well-formed relation, because the generation
call refuses a page that breaks the relation schema whole. `GET /api/cron/jobs` is listed in
`tests/contracts/family_policy/memory_engines.json`.

## Memory waiver baselines

The memory plan's waiver inventory names 64 behaviours whose Python answer the native port
changes. `tests/contracts/memory_waivers.py` maps each one this corpus records to its `memory`
case, and that case carries the tag `debt:<inventory id>`; a test checks that the map and the
tags name each other. The four CLI behaviours map to the operator CLI corpus's cases. The map is
hand-written, so it lives outside `v3_pins`, whose modules the recorder regenerates.

Each internal-error redaction baseline but one records the raw store error reaching the caller,
produced by the case's own seeded state, never by a stopped store: a memory of the case project
whose `created_at` is `infinity` for a read, or a scoped trigger on `memories` that refuses the
case's insert, update or delete for a write. The cases run on the `redaction` group's daemon, and
the restore fault on `redaction_restore`, whose config points the backup file into the case
checkout so the backup a seed step writes is the one the restore reads. The rebuild status baseline reads
the failed job a seed step's foreground rebuild (answered 500) leaves behind. A raising
review-learning tool is answered from the proxy's exception path, whose `fallback_suggestions`
quote the live tool registry rather than the tool, so those cases mask that field. The crossref
rebuild's reported processing and the forfeited dream revert run on `waiver_branches`.

The prompt-syntax baselines run on `prompt_overrides`, whose engines match the memory engine
family's. Each case seeds an override of `memory/extract_relations` (global) or `memory/dream`
(the case project) holding a Jinja conditional block, and the rebuild or the dream renders it
against the case's scripted pages over at least one memory. The edge matches routes on the system
message only, so the recorded proof is the seeded override and the completed answer. A dream run
writes its project's daily report after it turns terminal, so each dream case settles on its own
run once the summary names the report (or the reason it could not be written).

The one exception is the embeddings reindex redaction, the
`memory_embeddings_reindex_absent_project` case. It seeds nothing: a request argument
(`project_id=not-a-uuid`) produces it on an unseeded run. The project write fence refuses a
project id it cannot find before the service's own catch, so the route answers 500 with the raw
text.

Eight inventory behaviours close by `cannot_record` rows in
`tests/contracts/family_policy/memory.json`, and a test refuses a row for any other one. Two of
them are excused handler redactions, invalidate and reconcile, reached only by a fault no seeded
state produces: the invalidate's one unguarded step is the FalkorDB graph clear, which fails only
on a store fault mid-request, and reconcile's are two id selects, which the hub's superuser test
role, which has bypassrls, reads past every trigger, grant and row policy. Every later store error
of either is caught into the 200 report. Each of their rows names the Python oracle for its 500
path, and a test requires it; no Python test drives either 500 today, so each row says so, and
the memory leaf that ports the route proves the redacted 500 by unit test. The six graph-store
redactions (graph counts, entities and neighbors, and the recluster, densify and graph search
tools) need a graph store that fails while the graph is on. A startup group naming a closed
FalkorDB port cannot produce one: with the graph switch on, the engines write the test stack's
address after the group's config, so the store answers; with it off, no FalkorDB password resolves
and the graph is off, and a group cannot supply the password reference, because its config is
patched before its secrets are written. Entities, neighbors and graph search would not reach their
raw error even then, because the reader turns an unreachable store into a 502 or an empty result.

## WS chat family

The `chat_ws` family records the 17 chat message types of the daemon's WS dispatch table, each
with its success path and, where the handler has one, its inline `error` frame. Its startup entry
holds two keys that the daemon start applies around the family startup
(`tests/contracts/recorder_v3_agents.py`):

- `engines` turns the web chat sandbox off (`web_chat_sandbox.enabled` false), so the daemon runs
  the agent binary it finds on its PATH and not an srt wrapper.
- `fake_agents` maps `claude`, `codex` and `grok` to a session script under `agents/`. The agent
  wire family's launcher for each binary (`tests/contracts/agent_wire/`) is written into the run's
  `path-bin`, which leads the daemon's PATH, with the script beside it. The daemon's own binary
  lookups find the fakes by name; no real agent CLI runs. A script is walked in order and ends
  with a read that waits until the daemon closes the agent's stdin.

A daemon that runs fake agents is ready for its first case only after it has sent its back notice
(the `Daemon notice sent:` line of its log). The notice reaches every live session as a wake
turn, so a session a case had already started would take a second turn in one recording order
and not the other.

The three `chat_message` stream cases and `chat_ws_continue_in_chat` start agent sessions and run
on daemons of their own (`daemon: own`): the welcome frame lists the conversations a daemon holds
live, so every other case shares one daemon on which no session is live and its welcome lists
none. A case whose reply is not an inline error carries `until` in its invocation, a set of
frame field values: the recorder collects replies until one frame holds all of them, then until
the stream is quiet. An agent session's start, and the git lookup behind `worktree_switched`,
can take longer than the quiet period, which would otherwise end the capture first. Only the Python recorder reads `until`;
both loaders accept and ignore it. The streamed reply's message id and the session ref are
per-run values and are aliased. The `chat_messages` delta of a stream case compares each row's
conversation, sequence and text; it leaves out the role column, whose reply value is a bundled
definition name that the name scan refuses in a case file. The `set_mode` refusal's message embeds a Python set, whose order varies
with the interpreter's hash seed, so that message is aliased too.

`POST /api/sessions/web-chat` is the sessions family's row (REC-SESSIONS-AGENTS, `sessions_http`).
No case here records it: a `chat_message` registers its own web chat session.

## External MCP pool family

The `mux` family records the external MCP pool over two scripted fixture servers
(`tests/contracts/fixtures/mcp/`): `mux-stdio` over stdio and `mux-http` over streamable HTTP,
plus `mux-stdio-refusing`, a stdio server scripted to exit before its handshake. Its startup
entry's `mcp_fixtures` key (`tests/contracts/recorder_v3_mcp_fixtures.py`) writes a launcher for
each stdio fixture into the run's `path-bin`, so a server row names the bare command; starts each
http fixture on a free loopback port under the run root; and registers every fixture as a global
server row whose id is fixed by its name. A case names an http fixture's URL with the send-time
token `@mcp_fixture_url:<name>@`, so no case holds a port, and the one listing that echoes the URL
masks it. The daemon start stops each http fixture in its teardown, after checking that the pid
still runs that fixture with its ready file, and before the run-process check.

Every case runs on a daemon of its own, so the lazy first connect and the circuit breaker start
from a fresh pool. `mux_status_pending` shows the fixtures unconnected and
`mux_status_after_first_connect` connected after one call each. The refusing server's first call
answers the connect failure; after a refresh has spent its connect attempts, the next call answers
the open breaker, whose remaining time is normalized inside the message by `seconds_text`.

The stdio `add_mcp_server`, `remove_mcp_server` and `import_mcp_server` tools record Python's
refusals only, for a session-bound CLI (`route_not_permitted`) and an unbound one
(`session_credential_unbound`), each tagged `known_bad_candidate`: the port admits them for an
agent with a session. The network-bound github_url and query imports are `cannot_record` rows in
`tests/contracts/family_policy/mux.json`.

The `mux_gated_*` cases record output repair on `mux-gated` instances of the openapi template
whose spec is `tests/contracts/fixtures/mcp/openapi_spec.json`: strict, repair and off, each with
the drop and empty null policies, plus an error result that repair skips. In
`mux_gated_repair_loop_falls_open` the tool's schema is a list of itself and the fixture answers
with lists nested 1842 deep. The trigger is that value depth: repair descends one level per
nested list, gives up, and the daemon answers the unrepaired text with no deviations. The exact
depth at which repair gives up is implementation-defined, so a port must fall open on a value this
deep and need not match the threshold.

## Code index

The `code_index` family records the ten `/api/code-index/` routes, each with a success and a
failure, and the BM25 startup verification on `GET /api/admin/status`. Its startup turns the code
index and the graph on (`engines`), so the daemon's FalkorDB and Qdrant are the docker test
stack's, under run-unique names where the product takes a name. The code graph's FalkorDB name is
fixed by gcode, so the family's project id is fixed too, and each daemon clears that project's
code graph before it indexes.

- `code_index_project` names the fixture project's files. Before the daemon starts, the recorder
  seeds the project (a fixed id, its checkout under the run home, a git repository with no
  commit, since gcode indexes only a git checkout). Once the daemon is up, the run's own gcode
  build, copied into the run's `native-bin`, indexes the checkout against that daemon with its
  graph and vector projections written synchronously. gcode gets its grant from the run's daemon
  through the run home and an allowlisted environment.
- The reads, the three refusals of the grant-gated POSTs and the prune refusal run on the shared
  daemon. Each mutating success (`graph/clear`, `graph/rebuild`, `invalidate`) runs on a daemon
  of its own. The grant-gated POSTs present the daemon's own runtime grant (`grant`).
  `family_policy/code_index.json` lists the reads and the status route in its own routes blocks
  and admits the four POSTs' successes for this family only.
- The global prune's success (`code_index_prune_ok`, operator credential, `force: true`) runs on
  a daemon of its own. Pruning the indexed project opens a maintenance launch, which mints a
  maintenance database role (`gobby_mnt_`), so `family_policy/code_index.json` lists that case,
  and only that case, under `role_issuers.gobby_mnt_`. The prune is scoped to the run's indexed
  project, so it touches no other collection or graph on the docker test stack.
- The file route is recorded on a one-segment file path (`main.py`). A multi-segment path depends
  on the pilot's route segment grammar, whose placeholder matches one segment.
- `code_index_bm25_startup_degraded` runs in the `bm25_degraded` group, whose startup `sql`
  replaces `pdb.verify_index` in the run database with a function that raises a sentinel error.
  The startup repair then cannot verify the indexes, so it reports `healthy: false` and marks the
  `code_index_bm25` service degraded. The indexes stay in the catalog: the front door refuses to
  start on a schema whose BM25 index is missing.
- `code_index_bm25_startup_repaired` runs in the `bm25_repaired` group. Its startup `sql` keeps
  the extension's verifier under another name and puts in its place one that answers the
  corruption SQLSTATE `XX001` while an index still has the storage it had before the start. The
  startup repair sees both indexes damaged, REINDEXes them (new storage), and the second
  verification is the extension's own answer, so the status reports `healthy: true`. Which
  indexes were rebuilt reaches only the daemon log.
- The status cases mask every host-dependent value (`status`, `degraded_services`, process,
  server, sessions, MCP servers, the run database name, `verified_at` and the rest) and keep the
  PostgreSQL extensions and the code-index BM25 block; the degraded case keeps `status`.
- The operator CLI row `gobby postgres repair-code-index` belongs to the CLI family.
- The recorder's redaction replaces a search result's `signature` value with `@secret@`, since
  it redacts every key of that name.

## Communications behaviours left unrecorded

The `comms_ext` family records, through the comms routes and the `gobby-communications` tools,
what the communications family records only as a refusal or not at all. It is not a shared
family: every case starts its own daemon from the family startup, which holds the `corpus-slack`
channel, a `corpus-telegram` channel whose `allow_from` enrolls one operator, and three synthetic
agent definitions (a plain seat, a seat with `communications_admin`, and a seat with
`operator_messaging` and the operator auto-attach capability). `communications.webhook_base_url`
keeps the Telegram channel in webhook mode, so it never polls. Record it with
`--family comms_ext`; each case's daemon runs behind its own provider edge.

- Attachment refusals: a bad filename (400), content over the 64 KiB cap (413, through
  `@large_body:65537@`), and a failed delivery (502: the Telegram channel has no default
  destination, so the adapter refuses before any provider request).
- The `communications_event` pushes `comms.message_sent` and `comms.attachment_sent`, captured
  from `POST /api/comms/send` and `POST /api/comms/attachment`.
- Tool successes: `add_channel`, `remove_channel` and `set_channel_project` by the admin seat;
  `attach_conversation` and `detach_conversation` by a seat in the project the Telegram
  channel's `operator_project_id` names (set by a `PUT` seed with the case's fixed project id);
  `link_identity` and `resolve_operator_conversation` on seeded identities; `send_attachment` of
  the case checkout's `project.json`; and `send_operator_message` and `send_operator_attachment`
  by the operator seat to the operator's recorded DM.
- `comms_ext_operator_message_recovery`: two operator DMs are seeded pending, one with the
  mailbox row Python writes for it. The `PUT` that binds the Telegram channel to the project
  reactivates it, and the activation's drain settles the first through the join with
  `inter_session_messages` and delivers the second through Python's mailbox, so both tables
  change.
- Signed Slack webhooks: `family_policy/comms_ext.json` declares the `X-Slack-Signature` and
  `X-Slack-Request-Timestamp` headers on `POST /api/comms/webhooks/{channel_name}`. Each run
  generates its own signing key, gives the daemon its half as `corpus_slack_signing_secret`, and
  signs each request's wire body as it leaves, so no case, template or log holds a signature.
  `comms_ext_webhook_url_verification` records the text/plain challenge;
  `comms_ext_webhook_message_received` records `{"status": "ok", "messages": 1}`, the stored
  inbound row, the sender's new identity and the `comms.message_received` push; and
  `comms_ext_webhook_message_redelivered` seeds the same signed delivery first, so the repeat
  answers `messages: 1` with no new row and no push. The event users differ from the bot user the
  edge's `auth.test` names, so no recorded event is the bot's own.
- `comms_ext_pipeline_compose_report` records the `compose_status_report` success, which only a
  daemon-run pipeline step may reach, through `POST /api/pipelines/run`. It is the one family
  case off the comms surfaces. The family startup defines the synthetic pipeline
  `synthetic-compose-report` (one compose step, `operator_messaging` granted), and
  `family_policy/comms_ext.json` declares that pipeline name and its compose step. The case binds
  the Telegram channel to its project and seeds the operator's DM, as the operator-tool cases do.
  The step's load threshold is set far above any host load, so the verdict is nominal and the
  report snapshot holds no load entry; a first compose has no baseline, so its mode is `full` at
  any minute. The report path (the run's checkout and a random file suffix), the step input's
  checkout path and the report digest (its text holds the clock and the host load) are masked.
  No request reaches the Telegram edge.
- `comms_ext_webhook_interaction_ping` records the Discord interaction ping: `{"type": 1}`
  answered as JSON `{"type": 1}`, with no stored row and no push. The family startup holds a
  `corpus-discord` channel with `enable_gateway: false`, so it opens no provider gateway, and the
  startup sql `seeds/comms_ext_discord_public_key.sql` points its webhook secret at
  `corpus_discord_public_key`. `family_policy/comms_ext.json` declares the `X-Signature-Ed25519`
  and `X-Signature-Timestamp` headers on the webhook route; each run generates its Ed25519 key,
  gives the daemon the raw public key in hex under that secret, and signs `{timestamp}{body}` as
  the request leaves. Both declarations share the webhook route, so every webhook request carries
  both signatures; each adapter reads only its own headers.
- `comms_ext_decision_answer_block` and `comms_ext_decision_answer_claim` record the two ends of
  a Telegram decision answer's delivery. Each seeds a session with source `comms` (only a comms
  asker's answer is delivered by the responder) and its Telegram identity, then has that session
  send a decision through the `send_message` tool with an inline keyboard. The seed's
  `capture_edge` binds the callback token the daemon put in the `sendMessage` body to
  `@decision_token@`, and the case clicks it with a `callback_query` webhook on the keyboard's
  message (the edge answers every `sendMessage` with message id 5001). The startup Telegram
  channel's webhook secret points at `corpus_telegram_webhook_secret` (startup sql
  `seeds/comms_ext_telegram_webhook_secret.sql`), and `family_policy/comms_ext.json` declares the
  `X-Telegram-Bot-Api-Secret-Token` static token on the webhook route, so every webhook request
  now carries all three signatures. Block runs on the startup config, whose responder is off:
  the answer ends `blocked`, its mailbox row is closed, and the decision shows the status. Claim
  turns the responder on for the synthetic persona `synthetic-comms-responder` with the `claude`
  provider: the answer is claimed (an epoch, masked) and its agent turn runs through the fake
  `claude` of `agents/comms_ext_claude.json`, so the family startup also sets `fake_agents` and
  turns `web_chat_sandbox.enabled` off. The turn returns no text, because a second
  `sendMessage` to the same chat would get id 5001 again and fail the stored message's unique
  platform id; the reply delivery is therefore not recorded. The claim case waits for the
  turn's end through the `llm_edge` capture's settle predicate
  (`seeds/comms_ext_decision_answer_claim_settled.sql`) with an empty script; the family is
  never pointed at that edge, so its recorded `[]` proves nothing about model calls. The claim
  case keeps no provider-edge capture, because the turn's typing action races the webhook's own
  callback answer. Every Telegram edge path carries the run's bot token, so block masks those
  paths (each call's recorded text still tells them apart), and both cases mask the mailbox
  row's content, which embeds the decision's random row id.
- `comms_ext_mcp_send_proactive_message_ok` records the `send_proactive_message` success. Teams
  keeps a conversation reference only after a verified inbound, so the case seeds a Teams channel
  (`POST /api/comms/channels`, app id `corpus-teams-app-id`) and then a Teams inbound whose
  credential is `issued:comms_ext_teams_webhook`. `family_policy/comms_ext.json` declares that
  issued token on the webhook route: the run mints an RSA key pair, the run's provider edge
  serves its public half at `https://login.botframework.com/v1/.well-known/keys` in place of the
  static key set in `../comms/edge/teams.json`, and the recorder issues the RS256 bearer (audience
  the channel's app id, the Bot Framework issuer, and the body's `serviceUrl`) just before the
  seed leaves. The key and the token stay in memory; the case holds only the credential name. The
  inbound's `serviceUrl` is `https://api.botframework.com/corpus/`, a Teams edge host. The
  daemon's proxy environment routes its provider requests to the loopback edge. The case
  captures only the activities POST, so the OAuth token request and the key-set fetch are not
  recorded evidence. The Rust self-replay sends no seed, so it reads the
  credential name only, as a known credential kind.
- The `comms_ext_messages_*` cases record the stored message row and its list read for the
  native port. Three row captures watch all 13 `comms_messages` columns: a Slack send
  (`row_outbound_sent`), a signed Slack inbound in a thread (`row_inbound_threaded`, with
  identity, session, thread id and event metadata) and a Telegram send that fails before any
  provider request (`row_failed`, with its error). The list cases seed rows through the same
  sends: a failed Telegram send stores a row with no platform message id, so any number of them
  stay clear of the platform-id index, and a seed declares its 502 in `expected_status`. They
  record each filter (`channel_id`, `session_id` on a fixed-session principal, `direction`),
  `limit` with `offset`, a filter with a page, `created_at` descending order, the default limit
  of 50 over 55 rows, the four query refusals (422) and Python's answer to a `channel_id` that is
  not a UUID. The channel's rate limiter (burst 5, 30 a minute) spaces the seeded sends, so the
  default-limit case takes about two minutes. `family_policy/comms_ext.json` lists
  `GET /api/comms/messages` in its `comms_reads` block.
- The retention job runs on a 24-hour clock, so it is recorded as in-process vectors in
  `../comms/retention_vectors.json`, not as cases.

## Chat history

The `chat_history` family records `GET` and `DELETE /api/chat/{conversation_id}/messages` on a
local daemon. It is not a shared family: every case starts its own daemon. Record it with
`--family chat_history`.

- Reads: the whole conversation (`chat_history_get_full`, with tool calls, content blocks and
  metadata decoded, and another conversation's row left out), a page after a seq with a limit
  (`chat_history_get_page`, whose `max_seq` is past the page), and the 422 for `limit=0`.
- Deletes: the conversation's messages, with another conversation's row kept
  (`chat_history_delete_local`), and the attachment sweep (`chat_history_delete_attachment_sweep`):
  one attachment bound to the conversation and one bound to its message lose their rows and their
  bytes. The family startup's `files_home_files` writes those bytes under the run home's files
  root before the daemon starts, at the locator the sweep rebuilds from project id, attachment id
  and file name; the case's `files_home_write` capture records both removals.
- The Rust self-replay does not observe those removals. It returns each case's recorded captures
  unchanged (`self_side_effects`, `crates/gdaemon/tests/http_replay/mod.rs:672-678`), and no Rust
  code reads `files_home_files`, so a green self-replay of the sweep is no evidence of the file
  removals. The chat port's full-daemon replay must seed `files_home_files` before the daemon
  starts and check that both files are gone.
- The message rows' JSON columns are typed, so the read's fallback for undecodable JSON is not
  reachable from state and no case records it.
- The remote-files branch is not recorded. An isolated daemon cannot run in remote files mode
  (the bootstrap refuses a loopback hub there, and the owner forward ignores a proxy), so the
  remote read, the forward to the owner hub and the owner refusal each have a cannot-record row
  in `../family_policy/chat_history.json`, owned by the chat port, which proves them by unit test
  against a fake owner hub.

## Admin lifecycle cases (R6)

The `admin_*` cases record Python's `POST /api/admin/restart`, `POST /api/admin/shutdown` and
`POST /api/admin/lease/handoff` through the recording daemon's own front door, one daemon per
case, because an admitted case stops or restarts it. The family key is `admin_lifecycle`.

Credential recipes. Besides `none`, `operator` and `grant`, these cases name recipes that only
the recorder materializes, at send time, from the run's home and database
(`tests/contracts/recorder_admin.py`); no value is ever persisted, and the schema 2 sender refuses
them. `api_key` mints a key in the run database. `break_glass` reads the run home's file, and
`break_glass_wrong` sends a well-formed wrong value. `cookie_live` and `cookie_expired` create an
auth session that expires in an hour or expired an hour ago. `browser_cookie_live` is minted by a
live seat through Python's own sign-in link. `agent_bearer` and `holder_bearer` are live managed
tokens for two synthetic definitions created for the run, `corpus-plain-seat` (no
`activate_daemon`) and `corpus-activation-holder` (holds it), sent with the project and session
headers. `signed_restart` takes a nonce from the public nonce route and Python's MAC helper over
the case request, for the holder seat. `signed_restart_bad_mac` sends the same payload and nonce
with an all-zero MAC, so no case commits a signed header. A remote break-glass cannot be
recorded, because the
recorder's client is loopback; that case is a native test.

Fixture seed steps. A seed step `{"fixture": "<name>"}` runs a recorder fixture before the
snapshot: `handoff_pending` (a live `set_handoff_pending` marker), `agent_blocker`,
`cron_blocker` and `both_blockers` (running rows on this machine), `protected_run` (a synthetic
restart-protected shell cron job whose run the recording daemon's scheduler holds, awaited in
`GET /api/admin/cron/protected-runs`), `stub_schema_plan_refusal` (the run home's native-bin
`gdaemon` replaced by a new inode whose `schema plan` exits 1, so the start proof refuses),
`prime_restart` (one admitted restart before the case's own) and `spend_signed_restart` (the
case's signed restart sent once, so the case replays its nonce).

The shutdown marker. The `shutdown_marker` side effect captures the `shutdown_source.json`
marker of the request. Python's route writes it before it answers, so the recorder reads it as
soon as the answer arrives. gdaemon's stop driver writes it on its own, so it can land before or
after the answer. When the recording holds a marker, a replay therefore waits for it, for at most
`PROTECTED_RUN_WAIT_SECONDS` in `tests/contracts/recorder_admin.py`. After a `prime_restart` seed
the first new marker belongs to the seed's restart, and only a later one counts as the case's. The
replay waits the same time for the seed's marker, and one that never arrives is a recorder error.
The marker is never
consumed, unlike `shutdown_intent_active.json`. An admitted lease handoff writes one too, with
source `lease_handoff`. A refusal records an empty capture. The marker's `sender_pid`,
`timestamp` and `sender_*` details are masked. Restart answers mask `backend_pid`
and `response_time_ms`, shutdown answers `response_time_ms`, and a protected-run refusal masks
each run's `run_id`, `job_id`, `started_at`, `elapsed_seconds` and `remaining_seconds`.

Notice rows. The restart cases carry the marker and the answer, not the daemon's HOLD and BACK
notice rows: Python sends HOLD later in the stop and BACK after the next start, outside the
case's window. The Rust full-daemon suite asserts BACK; the HOLD row and its order are R5's.

Recording configuration. Both sandbox flags are off in the recording daemon. Its start runs with
`GOBBY_ALLOW_DIRTY_BUNDLED_CONTENT=1`, set by the recorder only while an `admin_lifecycle`
daemon starts, so the restart route's start proof does not refuse a worktree whose bundled content
differs from its index.

## Operator CLI corpus

The seven `cli_<chunk>` families record the operator CLI, one family per verb chunk of the port
map: `cli_v1a`, `cli_v1b`, `cli_v2`, `cli_v3`, `cli_v4`, `cli_v5a` and `cli_v5b`. Together they own
the 342 `CLI gobby` ledger rows that the chunks' ledger selectors match (V1A 44, V1B 34, V2 55,
V3 68, V4 61, V5A 44, V5B 36): 53 group rows and 289 leaves. The one other `CLI gobby` row,
`gobby mcp-server`, belongs to the MCP crate chunk and has no CLI golden. The landed `cli` case
`cli_schema_help` is unchanged. A case records stdout, stderr and the exit code, plus its
`db_delta` and side effects, against its family's isolated daemon and per-run database.

### Pins

- Each family has its pin test module, `tests/contracts/test_corpus_cli_<chunk>.py`, and its
  recorder-written case list, `tests/contracts/v3_pins/cli_<chunk>.py`.
- `tests/contracts/test_corpus_cli_rows.py` spans all seven families. Every owned row has a golden
  in its owner's family and in no other cli family. Every leaf has a success golden (a run that is
  not `--help` and exits 0, or one tagged `known_bad_candidate:<slug>`) or a
  `<row> success path` entry in the `cannot_record` list of
  `tests/contracts/family_policy/cli_<chunk>.json`, with its reason and a settled owner. Each family
  pin module declares that list exactly, as `DEFERRED_ROWS` or `UNRECORDABLE`.
- Group rows record `--help` and an unknown subcommand. A leaf records a success and, where one
  exists, a refusal.
- Each family pin module also runs the drift check, `tests/contracts/cli_golden_drift.py`. A golden
  is current only when its template, every SQL seed it applies and the family's manifest startup
  block were committed, unchanged, at the head its `head:` tag names. A drifted family is
  re-recorded whole at one head, and its pin module is regenerated with `--pins`.

### Key and invocation

A ledger key is `CLI gobby <words>`, and the case's argv starts with those words. An invocation
may give only these keys; both loaders and the send policy refuse any other:

- `argv`, `stdin` (the empty string when absent; the child never inherits the recorder's stdin)
  and `timeout_s` (expiry is recorded as a failure, never a crash).
- `sandbox`: `live` (the default), `stub` (requires an `external_argv` side effect), `test_hub`
  (the only mode whose argv may name the run database) or `help` (requires `--help`).
- `cwd`: a fixture from `tests/contracts/cli_cwd_fixtures.json`: `scratch`, `project`, `git`,
  `archive`, `plan` or `checkout`.
- `archive` and `plan`: a variant key that the fixture file lists, given only beside the cwd
  fixture of the same name.
- `transcript_archive` and `aged_build_cache`: fixture variants written under the sealed home.
- `reset_service_start`: clears the sealed home's service start reservation before the case.
- `uninstalled_home`: `true` only, and it names no path. The case runs in its family's sealed home
  with `bootstrap.yaml` and `bin/gdaemon` removed.

### Sandbox

`tests/contracts/recorder_v3_cli.py` seals one CLI home per family. HOME and GOBBY_HOME point at
it, and its `bootstrap.yaml` names the family daemon's ports, the per-run database URL on the
isolated test hub and a credential minted at run time. The home also holds a copy of the daemon's
envelope key, a fixed machine id that matches the isolated daemon's, and the checkout's own
gdaemon build at `<home>/.gobby/bin/gdaemon`, never anything under the real home.
GOBBY_DAEMON_URL names the family daemon, the env is scrubbed of inherited `GOBBY_*` and `PG*`
variables, and the child's outbound HTTPS goes through the run's provider edge.

PATH starts with the sandbox's own `stub-bin` directory, then the checkout's venv, then fixed
system directories. For every tool that `tests/contracts/cli_stubs/tools.json` lists, the
recorder writes a generated `#!/bin/sh` wrapper into `stub-bin` that execs
`tests/contracts/cli_stubs/argv_stub.py` with the tool's name and the sandbox's capture file. The
stub writes its argv to that file, and the case records it as the `external_argv` side effect. A
run is refused when a listed tool resolves anywhere but `stub-bin`. File and
directory changes under the sealed home and the cwd are recorded as `cli_files_write`.

`tests/contracts/cli_send_policy.py`, with its data file `cli_send_policy.json`, checks every case
before the child starts. It expands `@root:home@`, `@root:cwd@` and `@run:database_url@`, keeps
every path argument under the home or the cwd, admits only loopback URLs off the reserved ports,
and admits the run database only in `test_hub` mode. The Rust replay reads the same file
(`crates/gdaemon/tests/http_replay/cli_send_policy.rs`) and spawns only the expanded argv.

### Text aliases

`tests/contracts/cli_text_aliases.py` and `crates/gdaemon/tests/http_replay/text_alias.rs` alias
values inside stdout, stderr and recorded argv. UUIDs, SHAs and printed tokens get aliases
numbered in order of first appearance, and timestamps get aliases ranked by instant, so equality
and order survive. Declared ports, the run database and its hub user, and the run, cwd, checkout,
venv and interpreter roots get aliases named for what they are. Three
masks are constants and keep no identity: a printed response time becomes `@elapsed@`, the
account uid in a captured stub call's launchctl domain becomes `@account:uid@`, and the pack dry
run's bootstrap row size and estimated total become `@bytes:bootstrap@` and `@bytes:pack_total@`.
Both read the shared vectors in `tests/contracts/cli_text_alias_vectors.json`, and the pack sizes
also in `tests/contracts/cli_pack_size_vectors.json`.

### Waivers

No CLI case in this directory cites a waiver, and docs/contracts/parity-waivers.json holds no CLI
entry. A citation lands only in the activation commit that flips its surface, and until then a
verb chunk replays over a fixture copy. `tests/contracts/test_corpus_cli_cited.py` proves the rule
with one synthetic cited cli case over a fixture waiver manifest: `native_response` is required
exactly when a case cites a waiver, and both loaders shape-check it.

### Replay

- Python: the e2e targets `tests/contracts/test_corpus_cli_v1a_replay.py`,
  `test_corpus_cli_v1b_replay.py`, `test_replay_cli_v2.py`, `test_replay_cli_v3.py`,
  `test_replay_cli_v4.py`, `test_corpus_cli_v5a_replay.py` and `test_corpus_cli_v5b_replay.py`
  re-run every case of the family against a fresh isolated daemon and compare it with its golden.
  Run them serially, without `-n`.
- Rust: `v3_cases_proxy_self_replay` answers each cli case from its recording. A run against a
  named daemon (`crates/gdaemon/tests/http_replay/cli_observe/`) spawns the CLI in a fresh sealed
  home with that daemon's URL and observes stdout, stderr, the exit code, the file changes,
  `external_argv` and `db_delta` from the run itself. It refuses a URL on the operator daemon's
  default port and never falls back to it.
