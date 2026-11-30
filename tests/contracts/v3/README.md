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
- `catalog_skills`: the skill routes and tools, with the skill hub and package installs behind CLI stubs and the vector store and embeddings behind loopback fakes. Shared. Startup keys: `config`, `definitions`, `loopback_fakes`.
- `catalog_plans`: the plan routes and tools, with plan expansion against a held loopback model. Shared. Startup keys: `definitions`, `git_histories`.
- `catalog_ai`: the LLM, embedding, vision, voice status, model inventory, decision and usage routes, against loopback provider fakes and CLI stubs. Shared. Startup keys: `config`, `definitions`, `loopback_fakes`.
- `catalog_tpl`: the template routes for installed rules, prompts and other bundled definitions. Shared. Startup keys: `definitions`.
- `catalog_cron`: the cron job routes and tools. Shared. Startup keys: `definitions`.
- `catalog_src`: the source control routes and tools: status, branches, merges, merge resolution and conflict prediction. Shared. Startup keys: `definitions`, `git_histories`.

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
- The `catalog_src` groups `merge_offline`, `merge_start_offline`, `merge_ai_unavailable`, `merge_ai_resolved`, `merge_ai_empty` and `merge_ai_mismatch` set the merge resolution candidates and point the resolver endpoint at a loopback fake with that group's replies.
- The `catalog_ai` groups set config keys and `loopback_fakes`, the loopback provider fakes and their replies. A `@loopback:<name>@` value is the base URL of the fake of that name. A group with `qdrant` starts a disposable vector store of its own. The groups are `llm_baseline`, `llm_binary_images`, `llm_voice_disabled`, `llm_stt_disabled`, `llm_vision_limit`, `llm_vision_cli`, `llm_status_whisper`, `llm_status_audio`, `llm_qdrant`, `llm_switch_lms_loaded`, `llm_switch_lms_empty`, `llm_switch_dimension`, `llm_switch_multiple`, `llm_switch_single`, `llm_wire`, `llm_held_timeout`, the decision groups `llm_dec_model_card`, `llm_dec_noul`, `llm_dec_score`, `llm_dec_shared`, `llm_dec_equal`, `llm_dec_split`, `llm_dec_partial`, `llm_dec_cooldown`, `llm_dec_limits`, `llm_dec_long_context`, `llm_dec_transport_failure`, `llm_dec_response_version_identity`, `llm_dec_openrouter_choice`, `llm_dec_retry_429`, `llm_dec_retry_503`, `llm_dec_nonretry_413`, `llm_dec_nonretry_400`, `llm_dec_invalid_answers`, `llm_dec_truncation`, `llm_dec_endpoint_timeout` and `llm_dec_caller_timeout`, the embedding groups `embed_one`, `embed_pair`, `embed_400`, `embed_401`, `embed_429`, `embed_ungranted`, `embed_cloud_nokey`, `lms_reload`, `lms_recover` and `lms_cooldown`, and the model and usage groups `cli_all`, `agy_probe_error`, `agy_old`, `models_matrix`, `models_snapshot`, `models_pending`, `models_context`, `models_lms`, `models_ollama`, `models_vllm`, `models_responses`, `endpoints`, `usage_agy` and `usage_agy_fail`. The embedding-switch groups `llm_switch_abort_flipping`, `llm_switch_complete`, `llm_switch_legacy_bare`, `llm_switch_legacy_resumed`, `llm_switch_gc_legacy_alias` and `llm_switch_gc_generation_ack` preload their disposable vector store before the daemon starts: `qdrant` then names `collections`, which map collection names to vector dimensions, and `aliases`, which map alias names to declared collections.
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
uv run python -m tests.contracts.recorder_v3 --family catalog_skills
uv run python -m tests.contracts.recorder_v3 --family catalog_plans
uv run python -m tests.contracts.recorder_v3 --family catalog_ai
uv run python -m tests.contracts.recorder_v3 --family catalog_tpl
uv run python -m tests.contracts.recorder_v3 --family catalog_cron
uv run python -m tests.contracts.recorder_v3 --family catalog_src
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
  `invalid:grant_wrong_api_contract`, `invalid:grant_stale_epoch`, `invalid:grant_expired` and
  `invalid:grant_revoked`: the grant forms, described below.

Every invalid form other than the grant forms is sent without the operator bearer. The grant forms
present the operator bearer with a runtime grant that the daemon mints and then refuses: the
grant's signature is tampered, one field is re-signed wrong under the run's grant signing secret,
or the grant is revoked after it was minted (`INVALID_GRANT_FORMS` in the same module).
`INVALID_GRANT_FORMS` in `tests/contracts/pilot_policy.py` lists the same seven as `invalid:` names.

Each grant form has one recorded refusal. All seven send `GET /api/runtime/config`:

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
- `team`: an admitted claim-flow team on a fresh task, with one principal per seat under its label (`tests/contracts/recorder_v3_team.py`).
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
availability and warmup fields, the TTS provider's detail keys (its reference-audio path, which
holds the daemon's home, its device and its token cap) and the audio capability flags. A mask hides
a value, not a key, so a replay must still answer the same key set; the TTS provider's detail key
names (`tts_chatterbox_max_generation_tokens` among them) are part of the recorded contract.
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
