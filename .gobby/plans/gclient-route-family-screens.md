Plan artifact: `.gobby/plans/gclient-route-family-screens.md`

# gclient screens for the route families

**Plan ID:** gclient-route-family-screens

## Overview
`kind: framing`

gclient shows terminals, agents, projects and attention prompts today. Everything else the daemon
serves over HTTP (tasks, MCP servers, memories, skills, rules and more) is reachable only from the
web UI or the command line. This plan adds one shared screen pattern to gclient for list, search,
detail, create, edit and delete, and maps every route family onto it. It also designs the hub picker
of #27097, which lets one gclient window connect to a chosen hub.

Task #27096 owns this plan. It is design only. Every implementation section waits for the port epic
#21542 to close, which is what "the port is proven" means in this plan. The implementation root task
must sit outside #21542, because a child of that epic could never wait for it to close.

The private design canvas shows every family screen in this plan with its forms, menus and dialogs,
the shared states, the narrow layout and both themes, all with synthetic data:
https://claude.ai/artifact/ENCx9xcYmD3UC5tL1KJ3Pm

Operator directions this plan follows, verbatim:

- "We will also need to build guis in gclient for the route families. We can start planning the
  design of that now right, starting with crud operations/search."
- "We also need a way for gclient to connect to different hubs. Post port."
- "1. Yes. We already have a way to browse machines connected to a hub. This is just an extension of
  that."
- "The idea is we're building the web ui's route family capabilities in the tui, like being able to
  manage mcp servers, skills, tasks, etc."

## Constraints
`kind: framing`

- `.impeccable.md` is the design contract: the deutan-safe palette, WCAG 2.2 AA, and the CLI / TUI
  surface rules. The visitor mode is Operate.
- `overlay0` and `overlay1` draw rules and idle glyphs only, never text. New footers use `subtext0`,
  although `render_footer` in the navigator uses `overlay0` today.
- State is shown by glyph and word first, lightness second and hue third.
- A drawn control works. A key that the family or the row does not support is left out of the footer,
  the menu and the hit map. It is never drawn disabled without a reason beside it.
- The daemon's HTTP contract is unchanged. No section adds or alters a route. Section 3.5 adds one
  `gdaemon node` verb and one refusal in the node's relay.
- Everything in P3 is native Rust. Nothing calls or needs the Python worker.
- Production files stay below 1,000 lines. New behavior goes into new modules.
- Paths and symbols were read on `0.9.0` on Dec 22, 2026. The port replaces the Python route files
  with native handlers and gives the `gclient` binary the name `gobby` (S3-NAME). The crate directory
  `crates/gclient` stays. An executor resolves each route by its HTTP path, not by its Python file.

## Decision Record
`kind: framing`

| # | Decision | Reason |
| --- | --- | --- |
| D1 | A family screen takes over the content column. The menu bar, sidebar and status line stay, and terminals keep running behind it. | A list with detail needs the width. A popup hides context, and a pane would mix two kinds of content in the layout tree. |
| D2 | One descriptor per family drives one shared state machine and one shared renderer. | Nineteen families must not become nineteen hand-built screens. |
| D3 | Create and edit are forms in the detail area. Only discard, conflict and destructive prompts are dialogs. | The design contract refuses a modal where focus needs no protection. |
| D4 | List and detail sit side by side when the content column is at least 100 cells wide. Below that, detail replaces the list. | At 100 cells the list keeps 45 and the detail 54, with one rule between them. |
| D5 | Screen requests run on their own channel beside the live loop. | A slow list must never delay terminal input or frames (#25653). |
| D6 | Delete wording states what the route really does. | The families differ: some deletes can be restored, some cascade and some are final. |
| D7 | A save sends changed fields only, after a refetch that compares `updated_at`. | The routes have no version check, so a blind save overwrites a concurrent edit silently. |
| D8 | Each saved hub has its own directory under `hubs/` in the Gobby home, laid out as a node home. | `node enroll` refuses to re-home a node, so a second enrollment needs a fresh home. The layout reuses the enrollment flow unchanged, keeps credentials apart, and gives `node switch` a verified enrollment to move to. |
| D9 | A hub switch connects the new hub first and drops the old connection only after success. | A failed switch must leave the window as it was. |
| D10 | A node belongs to one hub at a time. `gdaemon node switch` moves it between saved enrollments, and `node enroll` still never re-homes. | Moving is a deliberate act with its own checks. No password is needed, because the new hub's key was verified when it was added. |
| D11 | The node service is stopped while its enrollment changes. | A running node keeps the old hub's address in memory but reads the key from disk at each connect, so changing the file under it would send the new key to the old hub. |
| D12 | Work state that belongs to a hub is put away with that hub's enrollment and comes back with it. | Queued hook events and run reports of the old hub must never reach the new one. |

## Shared pattern
`kind: framing`

### Layout
`kind: framing`

```text
 Gobby  File  Edit  View  Window  Help
┌ sidebar ─┐ Tasks                               project: demo  ·  214 tasks
│          │ / Search titles          open ×  priority ≤ 1 ×   f filters
│          │ ─────────────────────────────┬──────────────────────────────────
│          │ › ▶ #104 Rotate the log files │ Rotate the log files
│          │   ‖ #103 Add a retry budget   │ #104 · task · high · in progress
│          │     #101 Split the parser     │ ...
└──────────┘ n new  e edit  d delete  x actions  / search  esc back
 status line
```

- Row 1 is the title: family name in bold `text`, scope and count in `subtext0`.
- Row 2 is search and the active filter chips. Each chip names its field and value and ends in `×`.
- The body is the list, the rule, and the detail.
- The last row is the footer. It lists only keys that work for this family, this row and this focus.
- Below 60 cells the footer keeps `esc`, the primary key and `?`. `?` lists the rest.
- Below 40 cells or 10 rows the screen shows "Widen the window to use this screen." and `esc` works.

### Keys
`kind: framing`

| Key | List focused | Detail focused | Form focused |
| --- | --- | --- | --- |
| `j` `k` and arrows | Move the selection | Scroll | Arrows move inside the field; letters type |
| `g` `G`, `home` `end` | First or last row | Top or bottom | `home` and `end` move inside the field |
| `pgup` `pgdn` | One page | One page | One page of a multi-line field |
| `enter` | Open the detail and focus it | Follow the selected link | Next field; a new line in a multi-line field |
| `/` | Focus search | Focus search | Types |
| `f` | Open the filters | none | Types |
| `n` `e` `d` | New, edit, delete | Same | Types |
| `x` | Open the other actions as a menu | Same | Types |
| `r` | Refresh | Refresh | Types |
| `tab` `shift+tab` | Next or previous region | Next or previous region | Next or previous field |
| `ctrl+s` | none | none | Save |
| `esc` | Close the screen | Back to the list | Leave the form; asks first if it changed |
| `?` | Keys for this screen | Same | Types |

The client prefix keeps working in every state, so tabs, panes and the sidebar stay reachable.
`prefix+f` opens the family switcher, a filterable list of families. The View menu lists the same
families below its existing entries and scrolls when it is taller than the window.

### Focus order
`kind: framing`

Search, filter chips, list, detail, and back to search. The focused region's title is bold `accent`
and its rule is drawn in `accent`; the other titles are `subtext0`. The selected row has a `›`
marker, bold text and the `surface1` fill, so it survives a greyscale screenshot. Closing a dialog
or a form returns focus to the control that opened it.

### Search and filters
`kind: framing`

- The search box names what it searches: "Search titles", "Search memories" or "Find in 50 loaded
  sessions". It never claims a wider search than the route performs.
- A family with a search route or parameter queries the daemon 250 ms after the last keystroke, or at
  once on `enter`. Each request has a sequence number, and a late answer to an old query is dropped.
- A family without one filters the loaded rows on the client and says so in the box.
- `esc` in the search box first clears the text, then returns to the list.
- `f` opens the filters in the detail area as a short form. Filters combine with AND. `backspace` on
  a chip removes it. Filters are kept per family while the window is open and are not saved to disk.
- Paging loads the next page when the selection comes within 10 rows of the end. The title shows
  "50 of 214" while more rows remain. A route without a total shows "50 loaded, more available".

### States
`kind: framing`

| State | What the screen shows | Keys offered |
| --- | --- | --- |
| First load | "Loading tasks…" after 150 ms, in the list area. Nothing is drawn before that. | `esc` |
| Refresh | The old rows stay. The title gains "refreshing". | All |
| Empty family | "No tasks in this project yet." and the create key if the family has one | `n`, `esc` |
| No match | "No task title matches 'parser'." and the active filters | `esc` clears |
| Daemon away | The old rows stay, titled "Last updated 14:02". Writing keys are left out of the footer. | `r`, `esc` |
| Request timed out | "The daemon did not answer in time." | `r`, `esc` |
| Not allowed (401, 403) | "The daemon refused this request." and the daemon's reason if it sent one | `esc` |
| Gone (404) | The detail shows "This task no longer exists." and the row leaves the list | `esc` |
| Refused input (400, 422) | The message sits under the field it names. A message without a field sits above the form. The form keeps its text. | `ctrl+s`, `esc` |
| Conflict (409) | The daemon's reason in the dialog, with the choices that resolve it | Per dialog |
| Save outcome unknown | "The daemon did not confirm the save. Refresh to see what it stored." The form keeps its text, and its fields are read-only until the refresh, so `r` is a command here. | `r`, `esc` |

A write is never retried automatically. A success shows the existing toast, which names the item.

### Create and edit
`kind: framing`

- One form serves both. Required fields carry the word "required", not an asterisk alone.
- Field kinds are text, multi-line text, choice, multi-choice, yes/no, number and read-only.
- `ctrl+s` saves from any field. While the save runs, the fields are read-only and the title says
  "Saving…". A second `ctrl+s` does nothing.
- An edit refetches the row before it saves. If `updated_at` changed, a dialog says "This task
  changed after you opened it." The choices are Keep editing (default), Load their version, and
  Save mine over it. A change that lands between the refetch and the save can still be overwritten,
  because the routes have no version check.
- A family without `updated_at` compares the fields the form loaded.
- Leaving a changed form asks "Discard your changes?" with Keep editing as the default.

### Delete and other destructive actions
`kind: framing`

The dialog names the item, says what will happen and offers verbs, never Yes and No. Cancel holds the
focus, so `enter` alone never deletes. `esc` cancels. The destructive button uses the `destructive`
colour and names its action, so it does not depend on the colour.

| Class | Families | Wording |
| --- | --- | --- |
| Restorable | Memories, skills, agent definitions, pipeline definitions, projects | "Delete 'x'? You can restore it." with a Show deleted filter and a Restore action where the restore route exists. Projects have no restore route, so their dialog says "It leaves every list. Its data stays in the hub." |
| Second delete is final | Skills already deleted | "Delete 'x' permanently? This cannot be undone." The user types the name to confirm. |
| Cascading | Tasks | A plain delete goes first. On 409 the dialog shows the daemon's reason and offers Delete all of them, which sends `cascade=true` after the user types the task number. |
| Protected | Bundled rules, system cron jobs, internal MCP servers | The delete key is left out, and the detail says why. |
| Not restorable here | Rules the user made, variables | "Delete 'x'? You cannot restore it here." The daemon keeps the row, but no route brings it back. |
| Final | MCP servers, cron jobs, comments, channels, secrets, API keys, worktrees, clones | "Delete 'x'? This cannot be undone." |
| Kills a terminal | Expiring a session | "Expire this session? Its terminal closes and running work stops." |

### Colour and text roles
`kind: framing`

| Element | Role |
| --- | --- |
| Names, titles, field values | `text` |
| Separators, counts, labels, footer words | `subtext0` |
| Footer keys and the focused region title | bold `accent` |
| Refs, branches, IDs | identifier hue 315, text only |
| Needs you `⍾`, active `▶`, paused `‖`, no live agents `✕` | The existing sidebar glyphs and colours |
| Error text | `destructive` with the existing `×` cue and a word |
| Warning text | `warning` with the existing `△` cue and a word |
| Selected row | `surface1` fill, `›` marker, bold |

Every text role reads at 4.5:1 on the ground and on the selected fill. Where a hue falls below that on
a fill, it falls back to `subtext0`, then `text`, as the sidebar does.

## Family map
`kind: framing`

Paths omit the `/api` prefix. "Local" search filters loaded rows.

| # | Family | List and search | Detail | Create | Edit | Delete | Other actions | Does not fit |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | Tasks | `GET /tasks`, paged, `search` matches titles | `GET /tasks/{id}`, comments, dependencies | `POST /tasks` | `PATCH /tasks/{id}` | `DELETE /tasks/{id}`, 409 without cascade | Close, reopen, release claim, escalate, de-escalate, add comment, add or remove dependency | Claiming needs a session, so it is not offered |
| 2 | Sessions | `GET /sessions`, cursor paged, many filters, Local search | `GET /sessions/{id}`, messages, changes | none | none | none | Go to terminal, stop, expire, summarize, release composer | A session starts in a terminal, so there is no create form. Registration, status line and terminal binding are agent plumbing |
| 3 | Memories | `GET /memories`, paged; `GET /memories/search` | `GET /memories/{id}` | `POST` | `PUT` | `DELETE`, restorable | Restore, promote, demote, move | Graph, reindex, reconcile and dream are maintenance |
| 4 | Skills | `GET /skills`, paged; `GET /skills/search` | `GET /skills/{id}`, files | `POST` | `PUT`, file `PUT` | `DELETE`, soft then final | Restore, move to project or installed, export; install from a skill hub | Scan and restore-defaults are maintenance |
| 5 | Rules | `GET /rules`, Local search, group and event filters | `GET /rules/{name}` | `POST` | `PUT` | `DELETE`, bundled ones protected | Toggle | Bulk toggle is left to the web UI |
| 6 | Variables | `GET /variables`, Local search | From the list row | `POST` | `PUT` | `DELETE` | Toggle, restore from template | none |
| 7 | Agent definitions | `GET /agents/definitions`, Local search | `GET /agents/definitions/{name}` | `POST` | `PUT` | `DELETE`, restorable | Restore, export | Rule, selector and variable patches are fields of the edit form |
| 8 | Agent runs | `GET /agents/runs`, status filter, Local search | `GET /agents/runs/{id}` | none | none | none | Cancel | Spawning stays in the sidebar flow |
| 9 | Pipeline definitions | `GET /pipelines/definitions`, Local search | `GET .../{id}` | `POST` | `PUT` | `DELETE`, restorable | Toggle, duplicate, move, restore, restore from template, run | none |
| 10 | Pipeline executions | `GET /pipelines/executions`, paged; `/executions/search` | `GET /pipelines/{id}` | none | none | none | Approve, reject | Approve and reject use the token in the execution |
| 11 | Cron jobs | `GET /cron/jobs`, Local search | `GET .../{id}`, runs | `POST` | `PATCH` | `DELETE`, system jobs protected | Toggle, run now | none |
| 12 | Projects | `GET /projects`, Local search | `GET /projects/{id}`, checkouts | Existing New project dialog | `PATCH` | `DELETE`, soft | Go to project, rebind a checkout | Purge is left out (question 5) |
| 13 | Worktrees and clones | `GET /source-control/worktrees`, `/clones`, Local search | From the list row | Existing worktree dialog | none | `DELETE` | Sync | Branches, commits and diffs are read-only lists in the detail |
| 14 | Channels and messages | `GET /comms/channels`, `/comms/messages`, paged | From the row, channel status | `POST /comms/channels` | `PUT` | `DELETE` | Send a message | Webhook endpoints are for providers |
| 15 | Configuration, prompts, secrets | `GET /config/values` with `/config/schema`, `/config/prompts`, `/config/secrets` | Value, default and source; prompt text | Secret `POST` | Value `PATCH`, prompt `PUT` | Prompt override, secret | none | Secret values are never returned or shown. Import, export and the raw template stay in the web UI |
| 16 | API keys | `GET /auth/keys`, Local search | From the list row | `POST`, shown once | none | `DELETE` | none | Login, logout and bootstrap belong to enrollment |
| 17 | Activity: traces, feedback, unmodeled observations | `GET /traces`, `/feedback/entries`, `/observations/unmodeled` | `GET /traces/{id}`, or the row | none | none | none | none | Read-only |
| 18 | Hubs | Local profiles | Address, account, last connected | Enroll | Rename | Remove | Connect, make this machine a node of it | Not a daemon route family. P3 owns it |
| 19 | MCP servers | `GET /mcp/servers`, Local search | From the list row, with tools from `GET /mcp/{server}/tools` | `POST /mcp/servers`, from a template or by hand | `PUT /mcp/servers/{name}` | `DELETE /mcp/servers/{name}`, internal ones protected | Turn on or off, refresh tools, run a tool, import | Bridge, embed, recommend and tool search are agent plumbing |

Families that get no screen, with the reason:

| Family | Reason |
| --- | --- |
| Terminals, attention | gclient already shows them in panes, the sidebar and the respond dialog |
| Admin health, status, stats, usage, metrics, providers | Status numbers without items to manage. They need a dashboard, not this pattern |
| Admin restart, shutdown, lease, testing | Lifecycle controls. A client that restarts its own daemon needs its own design |
| Code index and memory graphs | Graph views do not fit a list and detail |
| Files | A file tree and editor, which a terminal pane already gives |
| Plans | The web UI's Plans tab has no daemon route behind it, so there is nothing for gclient to list |
| Chat, attachments, voice, LLM | Conversational or model endpoints |
| Embeddings | One switch operation with progress, run by an operator |
| Hooks, webhooks, the MCP bridge, internal, node, runtime handshake, signed request, browser sign-in | Machine-to-machine routes |

## Product decisions for the operator
`kind: framing`

Questions 1 to 8 and 10 are settled. Question 9 is open, and 11 and 12 have defaults. An answer that differs changes only the named sections.

1. Should a family screen take over the area where the terminals are shown, with the terminals still
   running behind it? Default: yes (D1, section 1.3).
   Status: confirmed by the operator, Dec 23, 2026.
2. Should `prefix+f` open the family switcher? It is unbound today. Default: yes (section 1.3).
   Status: confirmed by the operator, Dec 23, 2026.
3. Should the Sessions screen be able to start a new session? Default: no. New terminal and the
   existing agent flow already start sessions (section 2.2).
   Status: confirmed by the operator, Dec 23, 2026.
4. Should gclient be able to set and delete secrets, given that it can never show a stored value?
   Default: yes, with the value hidden while it is typed (section 2.11).
   Status: confirmed by the operator, Dec 23, 2026.
5. Should gclient offer the permanent project purge? Default: no. It offers the soft delete only, and
   the purge stays in the existing tools (section 2.8).
   Status: confirmed by the operator, Dec 23, 2026.
6. Should task search stay limited to titles, which is all the daemon route searches today?
   Default: yes, and the search box says "Search titles". Searching descriptions needs a separate
   daemon change (section 2.1).
   Status: confirmed by the operator, Dec 23, 2026: "Yes, though we should be able to expand that
   later". Searching descriptions is a later expansion and is not built here.
7. What is the build order after the shared pattern? The hub picker comes first (all of P3), then
   tasks, sessions, MCP servers, memories, skills, rules and variables, agents, pipelines, projects
   and source control, cron, channels, configuration and keys, activity.
   Status: changed by the operator, Dec 23, 2026: "Hub picker first".
8. Which hub should a new window open when several are saved? Default: this machine's own hub, unless
   the user starts gclient with `--hub NAME` (section 3.4).
   Status: confirmed by the operator, Dec 23, 2026.
9. How does a user prove, when adding a hub, that it is the right hub? The operator asked: "Why not
   username and password, or api key?" The form already asks for the account email and password. They
   prove the user to the hub. The fingerprint proves the hub to the user, so that the password is not
   sent to an impostor. An API key proves only the user too, and a key belongs to one machine, so a
   key copied from another machine is refused. Options (section 3.3):
   - A. Email, password and fingerprint. This is the current text and needs no hub change.
   - B. One enrollment code, copied from the hub and pasted here. It carries the address, the
     fingerprint and a single-use credential, so the form has one field. It needs a new hub route and
     a place in the hub that shows the code, which is a separate daemon task.
   Status: open. The operator has not chosen.
10. Can this laptop change which hub it is a node of? Yes. It is a node of one hub at a time, and the
    user can move it to another saved hub (D8, D10 to D12, sections 3.5 and 3.6).
    Status: changed by the operator, Dec 23, 2026: "I should be able to switch hubs as a node".
11. Should choosing a hub in the picker also move this machine to it? Default: no. `enter` changes what
    the window shows. A separate action, "Make this machine a node of studio…", moves the machine.
    Looking at another hub must not stop work here (section 3.6).
    Status: default, operator not yet confirmed.
12. What happens to agents that still run here when the user moves the machine? Default: the move is
    refused and names them. The user lets them finish or stops them. There is no forced move, because
    the old hub would lose track of them and the new hub would receive their events (section 3.5).
    Status: default, operator not yet confirmed.

## P1: Shared screen pattern
`kind: framing`

P1 builds the pattern with tasks as its read-only first user, so every part is proven on real rows
before a second family uses it.

### 1.1 Resource requests with typed errors [category: code] (depends: #21542)
`kind: deliverable`

Targets:
- `crates/gclient/src/daemon/resources.rs`
- `crates/gclient/src/daemon/rest.rs::*` — scope-reason: shares the URL builder and authorized client with the new module
- `crates/gclient/src/daemon/live.rs::*` — scope-reason: exposes one resource request method on the live daemon
- `crates/gclient/Cargo.toml`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/requests.rs`

Add `crates/gclient/src/daemon/resources.rs` with a request (method, path segments, query pairs,
optional JSON body) and a `ResourceError`. The variants are `Refused { detail }` for 401 and 403,
`Gone { detail }`, `Conflict { detail }`, `Invalid { fields, detail }` for 400 and 422, `Away`,
`TimedOut` and `Unreadable`. The error reads the daemon's `detail`, as text or as a list of field
locations with messages. The MCP routes report many failures as HTTP 200 with `"success": false` and an
`error` text, and that answer is an error here too. A write that times out or loses its connection after it was sent returns
`Unconfirmed`, and nothing retries it. Path segments are percent-encoded one by one, so a rule name
containing `/` stays one segment. Existing callers keep `DaemonError` and `status_error` unchanged.

Research context:
- `RestClient::send` in `crates/gclient/src/daemon/rest.rs` applies the bearer token and the request
  deadline. `status_error` folds 401 and 403 into `Unauthorized`, drops the 404 detail and returns any
  other 4xx body as raw text in `Protocol`, so a form cannot place a message on a field.
- `RestClient::url` already pushes path segments through `Url`. The client follows no redirects, which
  keeps the token on one origin. That must stay so.
- `crates/gclient/src/daemon/mod.rs` has 924 lines. This section leaves it alone apart from what the
  module tree needs: `rest.rs` declares the new module with a `path` attribute.
- `crates/gclient/Cargo.toml` sets `autotests = false`, so the `resource_screens` test binary needs a
  `[[test]]` entry. Later sections add modules to it.
- Rejected: widening `DaemonError`. Every existing match on it would need a new arm for no benefit.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 1.1.1 - A 422 with field locations yields one message per field, and a 400 with plain text yields a form-level message. test: `crates/gclient/tests/resource_screens/requests.rs::invalid_input_maps_to_fields`.
- 1.1.2 - 401, 403, 404 and 409 each keep the daemon's reason in their own variant. test: `crates/gclient/tests/resource_screens/requests.rs::refusals_keep_the_daemon_reason`.
- 1.1.3 - A write whose answer is lost returns `Unconfirmed` and is sent once. test: `crates/gclient/tests/resource_screens/requests.rs::lost_write_is_unconfirmed_and_not_retried`.
- 1.1.4 - A name with a slash, a space or a percent sign reaches the daemon as one segment. test: `crates/gclient/tests/resource_screens/requests.rs::path_segments_are_encoded`.
- 1.1.5 - An HTTP 200 answer with `"success": false` is an error that keeps the daemon's text. test: `crates/gclient/tests/resource_screens/requests.rs::unsuccessful_answer_is_an_error`.

### 1.2 Family descriptor and screen state machine [category: code] (depends: 1.1)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/mod.rs`
- `crates/gclient/src/screens/spec.rs`
- `crates/gclient/src/screens/state.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/src/screens/families/tasks.rs`
- `crates/gclient/src/lib.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/state.rs`

Add a pure module with no drawing and no I/O. `spec.rs` holds the family descriptor: names, scope
(project or global), columns, filters, form fields, actions, paging kind (offset, cursor, none),
search kind (parameter, route, loaded rows) and delete class. `state.rs` holds the state machine. It
takes keys and answers, and returns requests to send. It owns the selection, focus, query sequence
numbers, loaded pages, filters and the load state. A refresh keeps the selected row by ID, and moves
to the nearest row when that row is gone. `families/mod.rs` is the registry, and `families/tasks.rs`
is the first entry with its read-only half.

The state machine follows this contract:

- Focus order is search, filter chips, list, detail. `tab` and `shift+tab` move through the regions
  that exist.
- A parameter or route search is sent 250 ms after the last keystroke, or at once on `enter`. An
  answer whose sequence number is not the newest is dropped.
- The next page is requested once when the selection is within 10 rows of the end.
- `esc` clears a non-empty search, then leaves the search box, then leaves the detail, then closes the
  screen.
- "Loading" is reported after 150 ms. A refresh keeps the old rows.

Research context:
- `NavigatorState`, `navigator_key` and `navigator_rows` are the closest existing pattern: one query,
  one selection, `j`, `k`, arrows, `/`, `enter` and `esc`. Their state filter keys are specific to
  terminals, so this module follows the keys and does not reuse the types.
- `GET /api/tasks` takes `limit`, `offset`, `search` (title only), `state`, `priority`, `task_type`,
  `label`, `parent_task_id`, `claimed`, `closed`, `sort_by` and `sort_order`. It returns `tasks`,
  `total`, `stats`, `limit` and `offset`. Its default limit is 50.
- `GET /api/sessions` pages with `cursor_updated_at` and `cursor_id`, and returns `next_cursor`. Rules,
  cron jobs, projects, variables and agent definitions take no limit and have no search.
- Rejected: a trait per family. The families differ in data, and a descriptor keeps them reviewable
  side by side.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 1.2.1 - `tab`, `shift+tab` and `esc` move through the regions in the stated order. test: `crates/gclient/tests/resource_screens/state.rs::focus_order_and_escape_ladder`.
- 1.2.2 - An answer to an older query never replaces the rows of a newer one. test: `crates/gclient/tests/resource_screens/state.rs::stale_search_answer_is_dropped`.
- 1.2.3 - Offset, cursor and unpaged families each load every row once, without a repeat or a gap. test: `crates/gclient/tests/resource_screens/state.rs::paging_kinds_load_each_row_once`.
- 1.2.4 - A refresh keeps the selected ID, and falls to the nearest row when it is gone. test: `crates/gclient/tests/resource_screens/state.rs::refresh_keeps_the_selection`.
- 1.2.5 - Each load state in the plan's table is reachable and reports only the keys that work in it. test: `crates/gclient/tests/resource_screens/state.rs::load_states_offer_only_working_keys`.

### 1.3 Open, draw and leave a family screen [category: code] (depends: 1.2)
`kind: deliverable`

Targets:
- `crates/gclient/src/ui/screens/mod.rs`
- `crates/gclient/src/ui/screens/list.rs`
- `crates/gclient/src/ui/screens/detail.rs`
- `crates/gclient/src/ui/screens/switcher.rs`
- `crates/gclient/src/ui/mod.rs`
- `crates/gclient/src/ui/chrome.rs::*` — scope-reason: adds the screen mode and the open screen to the chrome state
- `crates/gclient/src/ui/chrome_render.rs::*` — scope-reason: draws the open screen in the content column
- `crates/gclient/src/ui/status.rs::*` — scope-reason: names the screen mode in the status line
- `crates/gclient/src/ui/keymap/names.rs::*` — scope-reason: adds the open-screens action and its default chord
- `crates/gclient/src/app/live_loop/screens.rs`
- `crates/gclient/src/app/live_loop.rs::*` — scope-reason: polls screen answers beside the existing jobs
- `crates/gclient/src/app/live_loop/actions.rs::*` — scope-reason: dispatches the open-screens action
- `crates/gclient/src/app/live_loop/modal_input.rs::*` — scope-reason: routes keys to the open screen
- `crates/gclient/src/app/live_loop/menu/items.rs::*` — scope-reason: lists the families in the View menu
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/draw.rs`

**Granularity:** one leaf with more than six production files. Most of them gain a few lines of
wiring. A mode that cannot be opened, drawn or left is not independently testable.

Add `Mode::Screen` and an action named `open_screens` with the default chord `prefix+f`. The action
opens the family switcher. Choosing a family opens its screen, and the View menu opens the same
families. While a screen is open, `render_content_column` draws it in place of the tab surface. The
panes keep their attachments and size, and `esc` returns to the same focused pane.

`app/live_loop/screens.rs` owns an unbounded answer channel and starts each request as a task. The
live loop polls that channel as one more branch of its `select!`. Pasted text goes to the focused
search box or field and never to a pane.

Draw the layout at two widths. At 100 cells or more, the list takes 45 percent and the detail takes
the rest. Below that, one of them fills the column. Columns give way in the order the descriptor
lists them, and the title column never drops below 16 cells. A cut value ends in `…`.

Research context:
- `render_content_column` in `crates/gclient/src/ui/chrome_render.rs` draws the tabs and panes into
  `chrome.view.terminal_area`. The sidebar, menu bar and status line are drawn elsewhere and stay.
- `BINDINGS` in `crates/gclient/src/ui/keymap/names.rs` has no `prefix+f` today. Action names are a
  second table in the same file, and the keybinding help reads both.
- `route_modal_key` in `modal_input.rs` dispatches by `Mode`. `mode_name` in `status.rs` must gain an
  arm, because its match is exhaustive.
- The live loop's rule (#25653): daemon work is polled beside input and frames, and never awaited
  inside those branches.
- `render_footer` in the navigator draws its words in `overlay0`. The contract reserves that for rules
  and idle glyphs, so the new footer uses `subtext0`.
- `crates/gclient/src/app/live_loop/jobs.rs` is not used. Its ledger retires jobs by connection
  generation, and a screen keeps its rows across a reconnect.
- Draw tests use ratatui's `TestBackend`, as `status_terminal` does in `status.rs`.
- Planned checks: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'` and the existing
  `keymap`, `menu_bar` and `keybind_help` test binaries. Nothing has run.

**Acceptance:**

- 1.3.1 - The chord and the View menu open the switcher and a family, and `esc` returns to the pane that had focus. test: `crates/gclient/tests/resource_screens/draw.rs::open_and_leave_restores_the_pane`.
- 1.3.2 - The task list and detail draw side by side at 100 cells and one at a time at 99. test: `crates/gclient/tests/resource_screens/draw.rs::layout_switches_at_one_hundred_cells`.
- 1.3.3 - Terminal frames and input keep flowing while a list request hangs. test: `crates/gclient/tests/resource_screens/draw.rs::hung_request_does_not_stall_the_loop`.
- 1.3.4 - Every key drawn in the footer changes the screen's state when pressed, in every focus and load state. test: `crates/gclient/tests/resource_screens/draw.rs::every_drawn_key_works`.
- 1.3.5 - Every text role reaches 4.5:1 on the ground and on the selected fill in each offered theme. test: `crates/gclient/tests/resource_screens/draw.rs::text_roles_meet_contrast_in_each_theme`.
- 1.3.6 - The empty, no-match, away, timed-out and refused states draw the plan's wording. test: `crates/gclient/tests/resource_screens/draw.rs::state_screens_use_the_planned_wording`.

### 1.4 Live updates [category: code] (depends: 1.3)
`kind: deliverable`

Targets:
- `crates/gclient/src/daemon/live.rs::*` — scope-reason: subscribes to the events that families use
- `crates/gclient/src/screens/state.rs`
- `crates/gclient/src/screens/spec.rs`
- `crates/gclient/src/app/live_loop/screens.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/events.rs`

Add `task_event`, `mcp_event`, `skill_event`, `workflow_event`, `pipeline_event`, `cron_event`,
`communications_event`, `trace_event` and `config_event` to `SUBSCRIBED_EVENTS`. A descriptor names the event that marks its rows stale. An
event for the open family starts one refresh, and events that arrive during it start at most one more.
An event for any other family is ignored. An open form is never changed by an event. It shows "This
task changed after you opened it." above the fields. A family without an event refreshes on open, on
`r`, after its own writes and after a reconnect.

Research context:
- `SUBSCRIBED_EVENTS` in `crates/gclient/src/daemon/live.rs` lists five events: terminal, agent,
  project, worktree and session. `subscribe_events` in `live_connect.rs` sends the list on connect.
- The daemon broadcasts the event types above from `src/gobby/servers/websocket/broadcast.py`. No
  memory, API key or feedback event was found there.
- `Coalescer` in `crates/gclient/src/app/live_loop/jobs.rs` already implements "one running, one
  waiting" and can be reused for refreshes.
- Existing tests may assert the exact subscription list. Search for `SUBSCRIBED_EVENTS` under
  `crates/gclient/tests` first.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 1.4.1 - A burst of 50 task events causes at most two list requests. test: `crates/gclient/tests/resource_screens/events.rs::event_burst_is_coalesced`.
- 1.4.2 - An event leaves an open form's text alone and shows the notice. test: `crates/gclient/tests/resource_screens/events.rs::event_never_changes_an_open_form`.
- 1.4.3 - A reconnect refreshes the open screen once and keeps the selection. test: `crates/gclient/tests/resource_screens/events.rs::reconnect_refreshes_once`.

### 1.5 Create and edit forms [category: code] (depends: 1.4)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/form.rs`
- `crates/gclient/src/screens/text_area.rs`
- `crates/gclient/src/screens/mod.rs`
- `crates/gclient/src/screens/state.rs`
- `crates/gclient/src/screens/spec.rs`
- `crates/gclient/src/ui/screens/form.rs`
- `crates/gclient/src/ui/screens/mod.rs`
- `crates/gclient/src/app/live_loop/screens.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/forms.rs`

**Granularity:** one leaf. The field editor, the save and the conflict check share one form state, and
a form that cannot save is not a usable outcome.

Add the form model with the field kinds text, multi-line text, choice, multi-choice, yes/no, number,
hidden text and read-only. Add a multi-line editor with wrapping, a cursor that moves by displayed
character, and paste. `ctrl+s` validates required fields, refetches an edited row, compares
`updated_at` (or the loaded fields where a family has none) and sends only the changed fields. A
changed row opens the conflict dialog: Keep editing (default), Load their version, Save mine over it.
An unconfirmed save keeps the text, holds the fields read-only and offers a refresh on `r`, after which
the fields can be edited again. Leaving a changed form asks "Discard your changes?" with Keep editing as
the default. Dialogs reuse `render_modal_shell` and `render_action_button`.

Research context:
- `edit_text` in `crates/gclient/src/app/live_loop/modal_input.rs` edits one line by character index.
  It suits short text fields. No multi-line editor exists in the crate.
- `unicode-width` is already a dependency and gives display widths.
- `PATCH /api/tasks/{id}` applies only the fields present and has no version check. Its model also
  accepts unknown fields, so a misspelled field name would be ignored silently. Tests must compare the
  exact body.
- Hidden text is for secrets and passwords. It is drawn as dots, cleared from memory when the form
  closes, and never logged.
- Rejected: opening `$EDITOR`. It would suspend the client and every visible terminal.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 1.5.1 - A save sends only the changed fields, once, even when `ctrl+s` is pressed twice. test: `crates/gclient/tests/resource_screens/forms.rs::save_sends_changed_fields_once`.
- 1.5.2 - A row changed elsewhere opens the conflict dialog, and each of its three choices does what it says. test: `crates/gclient/tests/resource_screens/forms.rs::conflict_choices_work`.
- 1.5.3 - A refused save places each message under its field and keeps every typed value. test: `crates/gclient/tests/resource_screens/forms.rs::refused_save_keeps_the_text`.
- 1.5.4 - Leaving a changed form asks first, and an unchanged form closes at once. test: `crates/gclient/tests/resource_screens/forms.rs::discard_asks_only_when_changed`.
- 1.5.5 - The multi-line editor handles wrapping, wide characters, combining marks and a pasted block. test: `crates/gclient/tests/resource_screens/forms.rs::multi_line_editor_handles_wide_text`.
- 1.5.6 - A hidden field never appears in the drawn buffer or the log. test: `crates/gclient/tests/resource_screens/forms.rs::hidden_text_is_never_shown_or_logged`.

### 1.6 Delete and row actions [category: code] (depends: 1.5)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/actions.rs`
- `crates/gclient/src/screens/mod.rs`
- `crates/gclient/src/screens/state.rs`
- `crates/gclient/src/screens/spec.rs`
- `crates/gclient/src/ui/screens/confirm.rs`
- `crates/gclient/src/ui/screens/mod.rs`
- `crates/gclient/src/app/live_loop/screens.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/actions.rs`

Add the delete classes and the `x` menu. A delete dialog names the item and states the outcome.
Cancel holds the focus, `enter` alone never deletes, and `esc` cancels. The classes are:

- Restorable: "You can restore it." The family gains a Show deleted filter and a Restore action.
- Not restorable here: "You cannot restore it here."
- Final: "This cannot be undone."
- Cascading: the plain delete goes first. On 409 the dialog shows the daemon's reason and offers
  Delete all of them, after the user types the item's reference.
- Second delete is final: the user types the name.
- Protected: the key is left out and the detail says why.

An action in the `x` menu declares when it applies, whether it asks first, and its wording. An action
that does not apply to the row is left out of the menu. After a successful delete the selection moves
to the next row.

Research context:
- `render_confirm_close`, `primary_button_style`, `secondary_button_style` and the widgets
  `render_modal_shell` and `action_button_row_rects` give the dialog its look.
- The context menu types in `crates/gclient/src/ui/context_menu.rs` draw and route a menu already.
- `DELETE /api/tasks/{id}` returns 409 when children or dependents exist unless `cascade=true`. A
  bundled rule is refused without `force`, and gclient never sends `force`. A system cron job is
  refused with 403.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 1.6.1 - `enter` on a freshly opened delete dialog cancels, for every delete class. test: `crates/gclient/tests/resource_screens/actions.rs::enter_alone_never_deletes`.
- 1.6.2 - A cascade is sent only after a 409 and the typed reference. test: `crates/gclient/tests/resource_screens/actions.rs::cascade_needs_the_typed_reference`.
- 1.6.3 - Protected rows offer no delete key and state the reason. test: `crates/gclient/tests/resource_screens/actions.rs::protected_rows_explain_themselves`.
- 1.6.4 - The `x` menu lists only actions that apply to the row, and each sends its declared request. test: `crates/gclient/tests/resource_screens/actions.rs::menu_lists_only_working_actions`.

### 1.7 Mouse support [category: code] (depends: 1.6)
`kind: deliverable`

Targets:
- `crates/gclient/src/ui/hit.rs::*` — scope-reason: adds screen regions to the hit map
- `crates/gclient/src/ui/chrome.rs::*` — scope-reason: stores the screen's hit areas in the view state
- `crates/gclient/src/ui/screens/mod.rs`
- `crates/gclient/src/ui/screens/list.rs`
- `crates/gclient/src/ui/screens/detail.rs`
- `crates/gclient/src/ui/screens/form.rs`
- `crates/gclient/src/ui/screens/confirm.rs`
- `crates/gclient/src/app/live_loop/mouse/screen.rs`
- `crates/gclient/src/app/live_loop/mouse/mod.rs::*` — scope-reason: routes mouse events to the open screen
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/mouse.rs`

**Granularity:** one leaf. The files each expose their own rectangles, and the outcome is one behavior:
a click does what the matching key does.

Rows, chips, footer keys, fields, dialog buttons and menu entries become hit areas. A click on a row
selects it and a second click opens it. The wheel scrolls the region under the pointer. A click
outside a dialog does nothing, so a stray click never discards text. Every pointer action has a key.

Research context:
- `hit_test` in `crates/gclient/src/ui/hit.rs` resolves a cell to a `Hit`. `route_mouse` in
  `mouse/mod.rs` dispatches by mode, with one function per dialog, such as `settings_mouse`.
- The screen covers the panes, so a click there must never reach a pane or start a selection.
- A key drawn in the footer is a control, so the drawn-control rule covers clicking it.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 1.7.1 - Clicking each drawn control has the same effect as its key. test: `crates/gclient/tests/resource_screens/mouse.rs::every_drawn_control_is_clickable`.
- 1.7.2 - No click, drag or wheel event over a screen reaches a pane. test: `crates/gclient/tests/resource_screens/mouse.rs::panes_behind_a_screen_get_no_mouse`.

## P2: Route families
`kind: framing`

Each section fills one or more descriptors and adds only what the shared pattern lacks. The sections
form a chain because each one registers its family in the same file. That chain is also the proposed
build order (question 7): all of P3 first, then 2.1, 2.2, 2.13, and then 2.3 to 2.12.

### 2.1 Tasks [category: code] (depends: 3.6)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/families/tasks.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/tasks.rs`

Complete the tasks descriptor. The list columns are state glyph, reference, title, priority word, type
and owner. The filters are state, priority, type, label, claimed and closed. The search box says
"Search titles". The detail shows the fields, description, validation criteria, dependencies and
comments.

- Create: title (required), description, type, priority, category, implementation domain (required
  when the category is code), parent, labels and validation criteria.
- Edit: the same fields, sending changed ones only.
- Delete: the cascading class.
- Actions: close with a reason, reopen, release claim, escalate with a reason, de-escalate, add a
  comment, delete a comment, add a dependency, remove a dependency. The daemon decides whether a close
  is allowed, and its refusal is shown as text.

Research context:
- Routes: `GET`, `POST /api/tasks`; `GET`, `PATCH`, `DELETE /api/tasks/{id}`; `/comments`,
  `/dependencies`, `/close`, `/reopen`, `/release-claim`, `/escalate` and `/de-escalate` under a task.
- `search` matches titles only. The list returns `total` and `stats`, which give the count and the
  state totals. Priorities run from 0 (critical) to 4 (backlog).
- Claiming takes a session ID. The operator is not a session, so the screen offers no claim action.
- The task type and category choices come from the request schema's enumerations. Read them from the
  native handler when this is built, and do not copy them from this plan.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 2.1.1 - Search, each filter and paging send the documented parameters, and the count comes from `total`. test: `crates/gclient/tests/resource_screens/tasks.rs::list_sends_filters_and_pages`.
- 2.1.2 - Create requires a title, requires a domain for code, and opens the new task. test: `crates/gclient/tests/resource_screens/tasks.rs::create_checks_required_fields`.
- 2.1.3 - Edit, delete with a cascade, and each listed action send the documented request and refresh the row. test: `crates/gclient/tests/resource_screens/tasks.rs::writes_match_the_routes`.
- 2.1.4 - A refused close shows the daemon's reason and leaves the task open on screen. test: `crates/gclient/tests/resource_screens/tasks.rs::refused_close_is_explained`.

### 2.2 Sessions [category: code] (depends: 2.1)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/families/sessions.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/src/app/live_loop/screens.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/sessions.rs`

Add sessions as a family without create, edit or delete. The columns are state glyph, reference, title,
CLI, model, machine and last activity. The filters are status, CLI, model, machine, interactive or
spawned, session number range, task number range and created date. The box says "Find in 50 loaded
sessions", because the route has no text search. The detail shows the summary fields, linked tasks,
recent messages and changed files.

Actions: Go to terminal (only when gclient has a pane for it), Ask it to stop, Expire, Summarize and
Release composer. Expire says "Its terminal closes and running work stops."

Research context:
- Routes: `GET /api/sessions` with `cursor_updated_at` and `cursor_id`; `GET /api/sessions/{id}`,
  `/messages`, `/changes`, `/changes/diff`; `POST .../stop`, `/expire`, `/generate-summary` and
  `/release-composer`.
- `POST /api/sessions/{id}/expire` kills the tracked terminal before it marks the session expired.
- Both cursor values must be sent together. `include_resumability=true` turns the cursor off, so the
  list never sends it.
- `WorkspaceView::pane_for_terminal` finds the pane, and `Chrome::reveal_pane` shows it. Going to a
  terminal closes the screen first.
- `LIVE_SESSION_STATUSES` in `crates/gclient/src/daemon/rest.rs` is the client's list of live statuses.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 2.2.1 - Cursor paging loads each session once, and the box states how many loaded rows it searches. test: `crates/gclient/tests/resource_screens/sessions.rs::cursor_paging_and_honest_search`.
- 2.2.2 - No create, edit or delete key is drawn or accepted. test: `crates/gclient/tests/resource_screens/sessions.rs::has_no_create_edit_or_delete`.
- 2.2.3 - Go to terminal closes the screen and focuses the pane, and is absent when there is none. test: `crates/gclient/tests/resource_screens/sessions.rs::go_to_terminal_focuses_the_pane`.
- 2.2.4 - Expire asks first with the terminal warning, and each other action sends its documented request. test: `crates/gclient/tests/resource_screens/sessions.rs::actions_match_the_routes`.

### 2.3 Memories [category: code] (depends: 2.13)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/families/memories.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/memories.rs`

Add memories with full create, edit, restorable delete and search. The columns are type, first line,
scope and updated time. The filters are type and visibility. A text query uses the search route and
shows its ranking. An empty query returns to the paged list. Actions: Restore, Promote to every
project, Demote to this project, Move to another project.

Research context:
- Routes: `GET`, `POST /api/memories`; `GET /api/memories/search?q=`; `GET`, `PUT`,
  `DELETE /api/memories/{id}`; `POST .../restore`, `/promote`, `/demote` and `/move`.
- The search route has a limit and no offset, so its results do not page. The title says "top 20".
- No memory event is broadcast, so the list refreshes on open, on `r` and after its own writes.
- Graph, reindex, reconcile and dream routes are maintenance and stay out.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 2.3.1 - A query uses the search route, and clearing it returns to the paged list at the old selection. test: `crates/gclient/tests/resource_screens/memories.rs::search_and_list_switch`.
- 2.3.2 - Create, edit, delete, restore, promote, demote and move send the documented requests. test: `crates/gclient/tests/resource_screens/memories.rs::writes_match_the_routes`.

### 2.4 Skills [category: code] (depends: 2.3)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/families/skills.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/skills.rs`

Add skills. The columns are name, category, source, version and enabled. The filters are category,
enabled and Show deleted. The detail lists the skill's files, and `enter` on a file opens it for
reading and editing. The first delete can be restored. Deleting an already deleted skill is final and
needs the typed name. Actions: Restore, Move to this project, Move to installed, Export and Install
from a skill hub. "Skill hub" is always written in full, because P3 uses "hub" for a Gobby hub.

Research context:
- Routes: `GET`, `POST /api/skills`; `GET /api/skills/search`; `GET`, `PUT`,
  `DELETE /api/skills/{id}`; `/files` and `/files/{path}`; `/restore`, `/move-to-project`,
  `/move-to-installed` and `/export`; `/api/skills/hubs`, `/hubs/search` and `/hubs/install`.
- `DELETE` is soft the first time and purges on the second call.
- Export writes to a file path the user types. An existing file is never overwritten without asking.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 2.4.1 - The first delete is restorable, and the second needs the typed name. test: `crates/gclient/tests/resource_screens/skills.rs::second_delete_needs_the_name`.
- 2.4.2 - A skill file opens, edits and saves through the file route. test: `crates/gclient/tests/resource_screens/skills.rs::edits_a_skill_file`.
- 2.4.3 - Create, edit, moves, export and install from a skill hub send the documented requests. test: `crates/gclient/tests/resource_screens/skills.rs::writes_match_the_routes`.

### 2.5 Rules and variables [category: code] (depends: 2.4)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/families/rules.rs`
- `crates/gclient/src/screens/families/variables.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/rules.rs`

Add both families. Each loads every row and searches on the client, and its box says "Filter 214
rules". Rule filters are group, event and enabled. Turning a rule on or off is an action in the `x`
menu, and the row shows "on" or "off" as a word. A bundled rule offers no delete key, and its detail
says "Bundled rules can be turned off but not deleted here." Variables add Restore from template.

Research context:
- Routes: `GET`, `POST /api/rules`; `/api/rules/groups` and `/tags`; `GET`, `PUT`,
  `DELETE /api/rules/{name}`; `PUT /api/rules/{name}/toggle`; the same verbs under `/api/variables`
  by reference, with `/restore-from-template`.
- Neither list takes a limit or a search parameter.
- Deleting a bundled rule is refused unless `force=true`, which gclient never sends.
- `workflow_event` marks both stale.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 2.5.1 - Local search and the group, event and enabled filters combine, and the box states the number of rows searched. test: `crates/gclient/tests/resource_screens/rules.rs::local_filters_combine`.
- 2.5.2 - Create, edit, toggle and delete match the routes for both families, and `force` is never sent. test: `crates/gclient/tests/resource_screens/rules.rs::writes_match_the_routes`.

### 2.6 Agent definitions and runs [category: code] (depends: 2.5)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/families/agent_definitions.rs`
- `crates/gclient/src/screens/families/agent_runs.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/agents.rs`

Add definitions with create, edit, restorable delete, restore and export. Add runs as a read-only list
with a status filter and one action, Cancel this run, which asks first. A run's detail links to its
session on the Sessions screen.

Research context:
- Routes: `GET`, `POST /api/agents/definitions`; `GET .../{name}`; `PUT`, `DELETE .../{id}`;
  `PATCH .../{id}/rules`, `/rule-selectors` and `/variables`; `POST .../{id}/restore`;
  `GET .../{name}/export`; `GET /api/agents/runs`, `/runs/{id}` and `POST /runs/{id}/cancel`.
- Reads use the name, and writes use the ID. The descriptor needs both.
- The edit form groups rules, selectors and variables with the other fields. A save that touches them
  sends the matching `PATCH` after the `PUT`. If the second request fails, the form says which part was
  saved.
- Starting an agent stays in the sidebar flow and is out of this section.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 2.6.1 - Definition writes use the ID, reads use the name, and restore and export work. test: `crates/gclient/tests/resource_screens/agents.rs::definition_writes_match_the_routes`.
- 2.6.2 - A partly failed save names what was saved and what was not. test: `crates/gclient/tests/resource_screens/agents.rs::partial_save_is_reported`.
- 2.6.3 - Runs filter by status, open their session, and cancel only after asking. test: `crates/gclient/tests/resource_screens/agents.rs::runs_open_sessions_and_cancel`.

### 2.7 Pipelines [category: code] (depends: 2.6)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/families/pipeline_definitions.rs`
- `crates/gclient/src/screens/families/pipeline_executions.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/pipelines.rs`

Add definitions with create, edit, restorable delete, toggle, duplicate, move, restore, restore from
template and run. Add executions with a paged list, the search route and a detail that lists each step
with its state word. An execution that waits for approval sorts first and shows `⍾`. Its actions are
Approve and Reject, and both ask first and name the step.

Research context:
- Routes: the definitions router with `/toggle`, `/duplicate`, `/move-to-project`,
  `/move-to-global`, `/restore` and `/restore-from-template`; `GET /api/pipelines/executions` and
  `/executions/search`; `GET /api/pipelines/{id}`; `POST /api/pipelines/run`, `/approve/{token}` and
  `/reject/{token}`.
- The approval token is a capability. It is never drawn, copied or logged.
- Run opens a form with one field per declared pipeline input.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 2.7.1 - Definition writes and actions match the routes, and Run builds its form from the declared inputs. test: `crates/gclient/tests/resource_screens/pipelines.rs::definitions_and_run_match_the_routes`.
- 2.7.2 - Execution search and paging work, and waiting executions sort first. test: `crates/gclient/tests/resource_screens/pipelines.rs::executions_search_and_sort`.
- 2.7.3 - Approve and Reject ask first and never show the token. test: `crates/gclient/tests/resource_screens/pipelines.rs::approval_hides_the_token`.

### 2.8 Projects and source control [category: code] (depends: 2.7)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/families/projects.rs`
- `crates/gclient/src/screens/families/worktrees.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/src/app/live_loop/screens.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/projects.rs`

Add projects. `n` opens the existing New project dialog. Edit covers the fields the route accepts. The
delete dialog says "It leaves every list. Its data stays in the hub." Actions: Go to project, and
Rebind a checkout. Add worktrees and clones as one family with a kind filter. `n` opens the existing
worktree dialog, and clones have no create. Delete shows the daemon's refusal when a tree has
uncommitted work. Sync is the only other action. A project's detail lists branches and recent commits.

Research context:
- Routes: `GET /api/projects`, `GET`, `PATCH`, `DELETE /api/projects/{id}`, `/checkouts` and
  `/checkouts/{machine}/rebind`; `/api/source-control/worktrees`, `/clones`, `/branches`,
  `/branches/{name}/commits` and each `/sync`.
- `POST /api/projects/{id}/purge` is a separate, immediate and permanent delete. gclient does not
  offer it (question 5).
- The project and worktree dialogs live in `crates/gclient/src/ui/dialogs/project.rs` and are opened
  through `project_operations.rs`. This section calls them and does not copy them.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 2.8.1 - `n` opens the existing dialogs, and the new row is selected when they finish. test: `crates/gclient/tests/resource_screens/projects.rs::create_reuses_the_existing_dialogs`.
- 2.8.2 - Project edit, soft delete and rebind match the routes, and purge is never requested. test: `crates/gclient/tests/resource_screens/projects.rs::project_writes_never_purge`.
- 2.8.3 - A refused worktree delete shows the daemon's reason and keeps the row. test: `crates/gclient/tests/resource_screens/projects.rs::refused_worktree_delete_is_explained`.

### 2.9 Cron jobs [category: code] (depends: 2.8)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/families/cron.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/cron.rs`

Add cron jobs. The columns are on or off, name, schedule, last result and next run. Times are shown in
the local time zone with its abbreviation. The detail lists recent runs, and `enter` opens a run. A
system job offers no delete key, and its detail says why. Actions: Turn on or off, and Run now. Run now
asks first.

Research context:
- Routes: `GET`, `POST /api/cron/jobs`; `GET`, `PATCH`, `DELETE /api/cron/jobs/{id}`; `/toggle`,
  `/run` and `/runs`; `GET /api/cron/runs/{id}`.
- The list takes no limit or search. Deleting a system job returns 403. `cron_event` marks it stale.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 2.9.1 - Create, edit, toggle, run and delete match the routes, and system jobs offer no delete. test: `crates/gclient/tests/resource_screens/cron.rs::writes_match_the_routes`.
- 2.9.2 - Times show the local zone, across a daylight saving change. test: `crates/gclient/tests/resource_screens/cron.rs::times_show_the_local_zone`.

### 2.10 Channels and messages [category: code] (depends: 2.9)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/families/channels.rs`
- `crates/gclient/src/screens/families/messages.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/channels.rs`

Add channels with create, edit, final delete and a connection status in the detail. Add messages as a
paged, read-only list with channel, session and direction filters. One action on a channel, Send a
message, opens a form that names the destination. Credential fields are hidden text and are never read
back. An unchanged hidden field is left out of the save.

Research context:
- Routes: `GET`, `POST /api/comms/channels`; `PUT`, `DELETE .../{id}`; `GET .../{id}/status`;
  `GET /api/comms/messages` with `limit` and `offset`; `POST /api/comms/send`.
- `communications_event` marks both families stale.
- Sending reaches people outside this machine, so an unconfirmed send is never repeated for the user.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 2.10.1 - Channel writes match the routes, and an unchanged credential is left out of the body. test: `crates/gclient/tests/resource_screens/channels.rs::credentials_are_write_only`.
- 2.10.2 - A send names its destination and goes out once, even when the answer is lost. test: `crates/gclient/tests/resource_screens/channels.rs::send_goes_out_once`.

### 2.11 Configuration, prompts, secrets and API keys [category: code] (depends: 2.10)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/families/configuration.rs`
- `crates/gclient/src/screens/families/prompts.rs`
- `crates/gclient/src/screens/families/secrets.rs`
- `crates/gclient/src/screens/families/api_keys.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/configuration.rs`

**Granularity:** one leaf. The four families are small, and they share one risk: a sensitive value
must never be shown. One test file proves that for all of them.

Configuration lists each key with its value, default and source, and builds its form from the schema.
Prompts edit their text, and deleting an override says "The built-in prompt returns." Secrets list
names only. Set uses hidden text, and delete is final. API keys list the label, hint, machine and
dates. A new key is shown once, with a Copy action and the words "You will not see this key again."
Revoking a key says which machine loses access. Revoking the key this window uses is refused in the
client, with the reason.

Research context:
- Routes: `GET /api/config/schema`, `/values`, `/effective`; `PATCH /api/config/values`;
  `/api/config/prompts` and `/prompts/{path}`; `/api/config/secrets` and `/secrets/{name}`;
  `GET`, `POST /api/auth/keys` and `DELETE /api/auth/keys/{id}`.
- `GET /api/config/secrets` returns names and metadata, not values. The schema marks sensitive keys.
- `config_event` marks configuration stale.
- Raw template editing, import and export stay in the web UI.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 2.11.1 - A configuration form follows the schema, and a refused value is explained under its field. test: `crates/gclient/tests/resource_screens/configuration.rs::values_follow_the_schema`.
- 2.11.2 - No secret, password or stored key appears in a drawn buffer or the log, and a new API key is shown once. test: `crates/gclient/tests/resource_screens/configuration.rs::sensitive_values_stay_hidden`.
- 2.11.3 - Prompt, secret and key writes match the routes, and the window's own key cannot be revoked. test: `crates/gclient/tests/resource_screens/configuration.rs::writes_match_the_routes`.

### 2.12 Activity [category: code] (depends: 2.11)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/families/activity.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/activity.rs`

Add three read-only families: traces, feedback entries and unmodeled observations. Traces filter by
status and session, and their detail draws the spans as an indented list with durations in digits.
Feedback filters by kind, frequency, disposition and unreviewed. No write key is drawn.

Research context:
- Routes: `GET /api/traces` with `limit` and `offset`, `GET /api/traces/{id}`,
  `GET /api/feedback/entries` and `GET /api/observations/unmodeled`. The last two have a limit and no
  offset, so their titles say "latest 50".
- `trace_event` marks traces stale. The other two refresh on open and on `r`.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 2.12.1 - Each family lists, filters and opens its rows, and draws no write key. test: `crates/gclient/tests/resource_screens/activity.rs::read_only_families_offer_no_writes`.

### 2.13 MCP servers [category: code] (depends: 2.2)
`kind: deliverable`

Targets:
- `crates/gclient/src/screens/families/mcp_servers.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/mcp_servers.rs`

Add MCP servers. The columns are state glyph, name, transport, scope and a state word: connected, not
connected, off or needs a secret. The list loads every row, and its box says "Filter 6 servers". The
filters are scope, transport and enabled. The detail shows the address or command, the template, the
names of missing secrets and the server's tools. `enter` on a tool opens its description and inputs.

- Create: `n` first asks for a template or By hand. A template builds the form from its parameters. By
  hand needs a name and a transport, then an address or a command.
- Edit: every field except the name, which cannot change. Fields owned by the template are read-only.
- Delete: the final class. The dialog names the scope, because a project server and a global server
  can share a name.
- Actions: Turn on or off, Refresh tools, Run a tool and Import. Run a tool builds its form from the
  tool's inputs and shows the answer below it. Import takes another project, a repository address or a
  search text, and then lists what was imported, skipped and refused.

A header or environment value is shown only as the secret reference the daemon returns. An internal
server offers no edit, delete or toggle, and its detail says "This server is part of Gobby."

Research context:
- `src/gobby/servers/routes/mcp/tools.py` registers these routes by call and without decorators:
  `GET`, `POST /api/mcp/servers`; `PUT`, `PATCH`, `DELETE /api/mcp/servers/{name}`;
  `POST /api/mcp/servers/import`; `GET /api/mcp/templates`; `GET /api/mcp/{server}/tools`;
  `POST /api/mcp/tools/schema`, `/tools/call` and `/refresh`.
- `GET /api/mcp/servers` has no search or paging. Name and scope together identify a row, so each write
  sends the scope. Internal servers have transport `internal` and no ID.
- `PATCH` takes `enabled` for the toggle. `PUT` refuses a new name, and refuses template-owned fields
  with 400 and a `fields` list.
- A tool can change data outside this machine, so an unconfirmed run is never repeated for the user.
- `mcp_event` reports added, updated and removed servers and marks the rows stale.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 2.13.1 - Create from a template and by hand, edit, toggle, delete and import match the routes and send the row's scope. test: `crates/gclient/tests/resource_screens/mcp_servers.rs::writes_match_the_routes`.
- 2.13.2 - Internal servers offer no edit, delete or toggle, and a refused template field is explained under that field. test: `crates/gclient/tests/resource_screens/mcp_servers.rs::protected_rows_and_fields_are_explained`.
- 2.13.3 - A tool runs once from a form built from its inputs, and its answer or error is shown. test: `crates/gclient/tests/resource_screens/mcp_servers.rs::runs_a_tool_once`.
- 2.13.4 - A plain header or environment value is never drawn or logged. test: `crates/gclient/tests/resource_screens/mcp_servers.rs::values_show_only_references`.

## P3: Hub profiles and the hub picker (#27097)
`kind: framing`

One window shows one hub. The picker extends the Machines section, as the operator directed:

```text
 Machines
 home                      connected
   ▶ this-laptop
   └ ‖ build-box
 studio                not connected
```

- With one saved hub, the Machines section looks exactly as it does today. The Hubs screen and the
  View menu offer Add a hub.
- With two or more, each hub is a row. The connected hub comes first with its machines below it. The
  others follow in name order. "connected" and "not connected" are words, so no colour is needed.
- gclient does not probe the other hubs in the background, so it never shows a guess about them.
- `enter` or a click on another hub connects to it. While it connects, the row says "connecting…"
  and the window keeps working on the old hub. `esc` cancels.
- On success the window changes to the new hub, and a toast names it. Terminals on the old hub keep
  running.
- On failure the row says "not connected", the window stays on the old hub, and a toast gives one of
  the fixed errors.
- The status line names the hub when two or more are saved.
- The Hubs screen is the shared pattern with local rows: `n` adds, `e` renames, `d` removes, `enter`
  connects, and `x` offers "Make this machine a node of studio…" for a hub that is not home.
- Two facts are kept apart in words: the hub a window shows ("connected"), and the hub this machine
  works for ("this machine works for home" in the detail).

Fixed errors: "Could not reach studio.", "studio refused this machine's key. Enroll again.", "The
certificate of studio does not match the saved one. Nothing was sent.", "studio runs a version this
client cannot use." and "studio has no saved key. Enroll again."

### 3.1 Hub profile store [category: code] (depends: 1.7)
`kind: deliverable`

Targets:
- `crates/gclient/src/hubs/mod.rs`
- `crates/gclient/src/hubs/store.rs`
- `crates/gclient/src/lib.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/hub_store.rs`

Add the profile store. The home hub is always present and comes from the existing bootstrap. It cannot
be removed or stored twice. Added hubs are listed in `client/hubs.toml` under the Gobby home, with a
random ID, name, address and last connected time. Their credentials are not in that file. Each added
hub has a directory `hubs/<id>/` in the Gobby home with mode 0700. It is laid out as a node home, with
`bootstrap.yaml`, `machine_id` and `tls/hub.pem`, each with mode 0600.

Names are unique without regard to case, 1 to 40 characters, with no control characters. Files are
replaced atomically under a lock, so two windows can both save. An unreadable `hubs.toml` leaves the
home hub usable and shows an error that names the file. Removing a hub deletes its row and its own
directory only, and refuses a directory that is a symbolic link or lies outside `hubs/`.

On a node, a saved row whose address equals `hub_daemon_url` in the active bootstrap is the home hub.
It is shown once, and its key is read from the active bootstrap, never from its directory. This makes
the list correct at every moment of a move (3.5), without a second record of which hub is home. The
home hub shows its saved name. Without a saved row it shows "home", a name that no saved row can use.

Research context:
- `prefs_path`, `load_prefs` and `save_prefs` in `crates/gclient/src/prefs.rs` show the existing client
  file handling under `client/`.
- `resolve_probe_env_at` in `crates/gclient/src/startup.rs` reads the home hub's address and key
  through `gobby_core::local_token::read_api_key_for(home)`. The same call reads an added hub's key
  from its own directory.
- `gobby_core::bootstrap` parses `hub_daemon_url`, `api_key`, `api_key_id` and `hub_cert`.
- Rejected: keys in `hubs.toml`. One file per hub makes it impossible to read the wrong key by a wrong
  index.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 3.1.1 - Two or more hubs save, load, rename and remove, and two writers lose no row. test: `crates/gclient/tests/resource_screens/hub_store.rs::profiles_round_trip_under_two_writers`.
- 3.1.2 - The home hub cannot be removed, renamed onto, or added a second time. test: `crates/gclient/tests/resource_screens/hub_store.rs::home_hub_is_protected`.
- 3.1.3 - A damaged list leaves the home hub usable and names the file. test: `crates/gclient/tests/resource_screens/hub_store.rs::damaged_list_keeps_the_home_hub`.
- 3.1.4 - Directories are 0700, files are 0600, and removal never leaves the hub's own directory. test: `crates/gclient/tests/resource_screens/hub_store.rs::removal_stays_inside_the_hub_directory`.
- 3.1.5 - A saved row that matches the active bootstrap's hub is shown once, as home, and uses the active key. test: `crates/gclient/tests/resource_screens/hub_store.rs::home_follows_the_active_bootstrap`.

### 3.2 Connect with one hub's credential [category: code] (depends: 3.1)
`kind: deliverable`

Targets:
- `crates/gclient/src/hubs/connect.rs`
- `crates/gclient/src/hubs/tls.rs`
- `crates/gclient/src/hubs/mod.rs`
- `crates/gclient/src/daemon/rest.rs::*` — scope-reason: accepts a client built for one hub's certificate
- `crates/gclient/src/daemon/live.rs::*` — scope-reason: keeps the hub's connection settings with the daemon
- `crates/gclient/src/daemon/live_connect.rs::*` — scope-reason: builds the daemon from one hub's settings
- `crates/gclient/src/daemon/live_reader.rs::*` — scope-reason: opens the WebSocket with the pinned certificate
- `crates/gclient/src/startup.rs::*` — scope-reason: health probe uses the same settings
- `crates/gclient/Cargo.toml`
- `Cargo.lock`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/hub_connect.rs`

**Granularity:** one leaf. HTTP, WebSocket and the health probe must take the same settings together,
or one of them could still use another hub's key.

Add one value, the hub connection, that holds the address, the key and the pinned certificate of a
single hub. HTTP, WebSocket and the health probe all take it. Nothing takes an address and a key
separately any more, so a key cannot be paired with another hub's address. For https, the only trusted
certificate is that hub's saved PEM, and the name is still checked. A mismatch fails before the key is
sent. A missing key is an error and never falls back to the home hub's key.

An added hub always uses proxied frames, because a direct attachment would reach this machine's own
terminal host.

Research context:
- `LiveDaemon::unconnected(url, token)` builds a `RestClient` and keeps the address and key for
  `connect_socket`. `connect_async_with_config` in `live_reader.rs` opens the WebSocket.
- `HttpHealthClient` in `startup.rs` probes `/api/health` without a key.
- `reqwest` uses `rustls-tls` and `tokio-tungstenite` uses `rustls-tls-webpki-roots`. Neither trusts a
  self-signed hub certificate today. `pinned_client_config` in
  `crates/gdaemon/src/front_door/tls.rs` shows the rustls configuration that the node uses. gclient
  does not depend on that crate, so it needs its own small version and a direct `rustls` dependency.
- About 20 existing tests call `LiveDaemon::unconnected` with two arguments. Keep that function for
  the home hub and for tests, built on the new value.
- `RestClient::new` follows no redirects. Keep that.
- Planned checks: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'` and the existing
  `daemon_live` test binary. Nothing has run.

**Acceptance:**

- 3.2.1 - With two isolated test hubs, each one only ever receives its own key, over HTTP, WebSocket and the health probe. test: `crates/gclient/tests/resource_screens/hub_connect.rs::no_key_reaches_another_hub`.
- 3.2.2 - A changed certificate or a wrong host name fails before any key is sent. test: `crates/gclient/tests/resource_screens/hub_connect.rs::certificate_mismatch_sends_nothing`.
- 3.2.3 - A hub without a saved key is refused locally, with no request. test: `crates/gclient/tests/resource_screens/hub_connect.rs::missing_key_never_falls_back`.
- 3.2.4 - An added hub uses proxied frames under every `--frame-delivery` value, and says so for `direct`. test: `crates/gclient/tests/resource_screens/hub_connect.rs::added_hub_uses_proxied_frames`.

### 3.3 Add a hub by enrolling [category: code] (depends: 3.2, #26059)
`kind: deliverable`

Targets:
- `crates/gclient/src/hubs/enroll.rs`
- `crates/gclient/src/hubs/mod.rs`
- `crates/gclient/src/screens/families/hubs.rs`
- `crates/gclient/src/screens/families/mod.rs`
- `crates/gclient/src/app/live_loop/screens.rs`
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/hub_enroll.rs`

Add the Hubs family with its Add a hub form: name, address, account email, password (hidden) and
certificate fingerprint (required for https). gclient creates the hub's directory, copies this
machine's `machine_id` into it, and runs the installed `gdaemon node enroll` with `GOBBY_HOME` set to
that directory. The password goes through standard input and never through an argument, the environment
or a file. The profile row is written only after enrollment succeeds. A failure or a cancel removes the
new directory and keeps the form's text, except the password.

Plain http is accepted only for a loopback address. Enrolling again on a saved hub updates its key in
place and leaves the old key untouched if it fails. Removing a hub says "This machine forgets the hub
and its key. The key stays valid on the hub until someone revokes it there."

Alternative, not chosen (question 9, option B): the form has one field for an enrollment code. The hub
shows the code to a signed-in user. It carries the address, the fingerprint and a single-use
credential that expires soon. gclient decodes it, pins the certificate, and passes the credential to
`node enroll` through standard input. This needs a hub route that issues and redeems codes, a place
that shows them, and a `node enroll` option to redeem one. If the operator chooses it, a daemon task
comes first and this section's form and acceptance items change. Nothing else in P3 changes.

Research context:
- Epic #26059 and `.gobby/plans/node-install-enrollment.md` section 2.3 define `node enroll` with
  `--hub`, `--email`, `--fingerprint`, `--label` and `--insecure`. An empty home gets a remote
  bootstrap, a pinned certificate and a verified key. A home that is enrolled with another hub is
  refused, and local and hub bootstraps are refused. That is why each hub has its own directory.
- Enrollment reads an existing `machine_id` and creates one only when it is absent. Copying it keeps
  one machine identity across the hubs.
- Enrollment accepts a piped password. Its messages for a wrong password, an unreachable hub, a
  mismatched fingerprint and an uncovered host name are fit to show as they are.
- The command's path is the sibling `gdaemon` in the installed binary directory, never one found on
  `PATH`.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 3.3.1 - Adding a second hub creates a separate key in its own directory and leaves the home bootstrap byte for byte. test: `crates/gclient/tests/resource_screens/hub_enroll.rs::second_hub_leaves_home_untouched`.
- 3.3.2 - The password is absent from the arguments, environment, files, log and drawn buffer. test: `crates/gclient/tests/resource_screens/hub_enroll.rs::password_goes_only_through_stdin`.
- 3.3.3 - A failure or a cancel leaves no profile and no directory, and keeps the other fields. test: `crates/gclient/tests/resource_screens/hub_enroll.rs::failed_enrollment_leaves_nothing`.
- 3.3.4 - A failed second enrollment on a saved hub keeps its working key. test: `crates/gclient/tests/resource_screens/hub_enroll.rs::failed_reenrollment_keeps_the_key`.

### 3.4 Switch hubs from the Machines section [category: code] (depends: 3.3)
`kind: deliverable`

Targets:
- `crates/gclient/src/hubs/switch.rs`
- `crates/gclient/src/hubs/mod.rs`
- `crates/gclient/src/ui/sidebar_rows/kind.rs`
- `crates/gclient/src/ui/sidebar_rows.rs::*` — scope-reason: moves the row kind out and draws the hub row
- `crates/gclient/src/ui/sidebar/machines.rs::*` — scope-reason: lists the hub rows around the machine rows
- `crates/gclient/src/ui/status.rs::*` — scope-reason: names the hub when several are saved
- `crates/gclient/src/ui/chrome.rs::*` — scope-reason: holds the hub list the sidebar draws
- `crates/gclient/src/ui/hit.rs::*` — scope-reason: adds the hub row to the hit map
- `crates/gclient/src/app/live_loop.rs::*` — scope-reason: polls the candidate connection and returns the switch
- `crates/gclient/src/app/live_loop/actions/sidebar.rs::*` — scope-reason: connects from a selected hub row
- `crates/gclient/src/app/live_loop/mouse/pointer.rs::*` — scope-reason: connects from a clicked hub row
- `crates/gclient/src/app/live_loop/menu/items.rs::*` — scope-reason: adds the Hubs entry to the View menu
- `crates/gclient/src/views/mod.rs::*` — scope-reason: rebuilds the workspace for the chosen hub
- `crates/gclient/src/startup.rs::*` — scope-reason: adds the `--hub` flag
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/hub_switch.rs`

**Granularity:** one leaf. The rows, the candidate connection and the workspace change form one
behavior. A drawn hub row that cannot connect would be a dead control.

Move `RowKind` and its label helpers from `crates/gclient/src/ui/sidebar_rows.rs` into the new
`crates/gclient/src/ui/sidebar_rows/kind.rs`, which makes room for a `Hub` kind in a file that is
already near the line limit.

With two or more saved hubs, `machine_rows` puts the connected hub's row above today's machine rows and
the other hubs below them. The machine rows keep their nesting. The machine filter applies inside the
connected hub and resets to this machine after a switch.

A switch runs in this order: probe the new hub, connect, attach a workspace, read the roster, and only
then swap. The swap detaches the old hub's panes, closes its connection, and builds a new workspace
from the connected candidate. Until the swap, the old hub keeps its input, frames and layout. If the
hub changes while a form has unsaved text, the discard dialog comes first. Only one switch runs at a
time, and choosing another hub cancels the first.

`--hub NAME` opens a window on that hub. An unknown name lists the saved names and exits. Without the
flag the window opens on the home hub. `--hub` with `--daemon-url` or `--token-file` is refused.

Research context:
- `machine_rows` lists the local machine first and nests the others below it. `SidebarRow` has one
  nesting level, so hub rows sit at the top level and no second level is needed.
- `cycle_machine_filter` and `next_machine_filter` change what the Agents section lists. They do not
  change the connection and keep working.
- `run_ready` in `crates/gclient/src/views/mod.rs` builds the daemon, workspace and chrome once and
  runs the live loop. A switch returns from the loop with the connected candidate, and `run_ready`
  builds the next workspace without leaving raw mode or restarting the input reader.
- `connect`, `attach` and `roster` in `crates/gclient/src/app/live_loop/startup.rs` are the staged
  launch steps to reuse for the candidate.
- No new limit is needed, because the probe and the requests use the existing deadlines. If one is
  added after all, it must be a gobby-config key (#27097, criterion 5).
- Existing sidebar behavior is covered by the `parity` and `roster_machines` test binaries.
- Planned checks: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`, `parity` and
  `roster_machines`. Nothing has run.

**Acceptance:**

- 3.4.1 - With one hub the Machines section draws exactly as before, and with two it draws the planned rows. test: `crates/gclient/tests/resource_screens/hub_switch.rs::machines_section_gains_hub_rows`.
- 3.4.2 - A successful switch shows the new hub's machines, projects and terminals and nothing of the old hub. test: `crates/gclient/tests/resource_screens/hub_switch.rs::switch_replaces_the_whole_view`.
- 3.4.3 - Unreachable, refused, certificate, version and missing-key failures each show their fixed error and leave the old connection, panes and input working. test: `crates/gclient/tests/resource_screens/hub_switch.rs::failed_switch_keeps_the_old_hub`.
- 3.4.4 - Terminals on the old hub are detached and not closed. test: `crates/gclient/tests/resource_screens/hub_switch.rs::old_hub_terminals_keep_running`.
- 3.4.5 - `--hub` opens the named hub, and an unknown name or a conflicting flag is refused before raw mode. test: `crates/gclient/tests/resource_screens/hub_switch.rs::hub_flag_selects_the_launch_hub`.

### 3.5 Move a node to another saved hub [category: code] (depends: 3.4, #26060)
`kind: deliverable`

Targets:
- `crates/gdaemon/src/node_setup/mod.rs`
- `crates/gdaemon/src/node_setup/switch.rs`
- `crates/gdaemon/src/node_setup/switch/tests.rs`
- `crates/gdaemon/src/node_setup/service.rs`
- `crates/gdaemon/src/front_door/relay.rs::*` — scope-reason: refuses a key saved for another hub
- `crates/gdaemon/src/state.rs::*` — scope-reason: gives the relay the other saved keys' digests
- `crates/gdaemon/tests/node_switch.rs`
- `crates/gdaemon/Cargo.toml`
- `Cargo.lock`

**Granularity:** one leaf. The verb and the relay refusal ship together, because a move without the
refusal lets an open client send the old hub's key to the new hub.

Add `gdaemon node switch --to <id> --keep <id>`. Both IDs name directories under `hubs/`: `--to` holds
the verified enrollment of the new hub, and `--keep` receives the current one. The steps run in this
order, under the bootstrap lock that `node enroll` uses:

1. Check without changing anything. The active bootstrap is a node's (a hub or local bootstrap is
   refused by name), the new directory holds a complete enrollment for this `machine_id`, and the new
   hub accepts its key over the pinned certificate. The old hub's `GET /api/sessions` for this machine
   and the local `node/agents.json` show no live session and no accepted, preparing or launched run.
   If any is live, the verb names them and stops. If the old hub does not answer, the verb stops
   unless `--old-hub-unreachable` is given, and local runs still refuse the move.
2. Stop the node service, take the node's PID claim, and read `node/agents.json` again. A run accepted
   in between starts the service again and refuses.
3. Write a journal file that names both IDs. Copy the current hub fields and certificate into the
   `--keep` directory. Move `hooks/inbox` and `node/` there, and bring back the ones that the new hub's
   directory holds, if any.
4. Replace `hub_daemon_url`, `api_key`, `api_key_id`, `hub_cert` and the pinned certificate in the
   active home, and keep every other bootstrap key. This replacement is the commit point.
5. Start the service, remove the journal, and wait for the new hub to list this machine as connected,
   as `node install` does.

A failure before step 4 puts everything back and starts the service on the old hub. After an
interruption, the next `node switch` or `gdaemon serve` reads the journal and finishes or undoes the
move: the hub named in the bootstrap decides which. If the new hub does not list the machine in time,
the verb says so and exits 1. The move stands, and switching back is the same command with the IDs
exchanged.

The node's relay refuses a request that carries a key saved for another hub under `hubs/`, with 401
`key_of_another_hub`, and sends nothing. The refusal covers every local client that still holds the
old key in memory.

The move does not touch checkouts, worktrees or terminals. Projects must be registered on the new hub
before agents can work in them there, as for any new node. The new hub may ask for another gdaemon
release, and the node then follows it through the existing update path.

Research context:
- `connect_client` in `crates/gdaemon/src/nodes/channel.rs` calls `read_api_key_at` at every connect,
  while `NodeServices::prepare_claimed` builds the relay's address and certificate once. That is the
  reason for D11.
- `FileRunStateStore` keeps `node/agents.json` under the home, with runs, workspace removals and exits
  that the hub has not acknowledged. `AgentState::live_and_accepted` counts the live runs.
- The hook ledger is `hooks/inbox` under the home, and `drain_once` in
  `crates/gdaemon/src/nodes/hooks/drain.rs` replays it to whatever hub the relay names. That is the
  reason for D12.
- `has_node_key` in `crates/gdaemon/src/nodes/hooks/ingress.rs` compares key digests in constant time.
  Use the same comparison. `NodeServices` loads the digests once, because a move restarts the node.
- #26060 owns the service files, their stop and start steps and the wait for the hub. #26059 owns
  `node enroll`, `replace_file` and the bootstrap lock. If `gobby node stop` and `start` from
  `.gobby/plans/node-mode.md` 2.5 exist by then, use their functions.
- `GET /api/sessions` filters by `machine_id`.
- Rejected: rewriting the bootstrap and letting the running node notice, because of D11. Rejected: two
  node daemons on one machine, which the operator did not ask for and which needs a second port, home
  and terminal host.
- Release ownership follows the rule in force when this is built. Today a version is bumped in the
  cutover that promotes it, not in this section.
- Planned check: `CARGO_BUILD_JOBS=3 cargo nextest run -p gobby-daemon -E 'binary(node_switch)'`.
  Nothing has run.

**Acceptance:**

- 3.5.1 - With two isolated test hubs, a move makes the new hub list the machine as connected and the old hub list it as disconnected, and a move back needs no password. test: `crates/gdaemon/tests/node_switch.rs::node_moves_and_moves_back`.
- 3.5.2 - Neither hub ever receives the other hub's key, queued hook events or run reports, also from a client that still holds the old key. test: `crates/gdaemon/tests/node_switch.rs::nothing_crosses_between_hubs`.
- 3.5.3 - A live session, a live run, a run accepted during the stop, a hub or local bootstrap, and an enrollment that the new hub rejects each refuse the move and leave the node working for the old hub. test: `crates/gdaemon/tests/node_switch.rs::refused_move_keeps_the_old_hub`.
- 3.5.4 - An unreachable old hub refuses the move unless the flag is given, and a local live run refuses it even then. test: `crates/gdaemon/tests/node_switch.rs::unreachable_old_hub_needs_the_flag`.
- 3.5.5 - An interruption at every step ends with one complete enrollment and that hub's own queue and run state. test: `crates/gdaemon/src/node_setup/switch/tests.rs::every_interruption_recovers`.

### 3.6 Move this machine from the Hubs screen [category: code] (depends: 3.5)
`kind: deliverable`

Targets:
- `crates/gclient/src/hubs/node_move.rs`
- `crates/gclient/src/hubs/mod.rs`
- `crates/gclient/src/hubs/store.rs`
- `crates/gclient/src/screens/families/hubs.rs`
- `crates/gclient/src/app/live_loop/screens.rs`
- `crates/gclient/src/command.rs::*` — scope-reason: routes `node switch NAME` to the sibling gdaemon
- `crates/gclient/tests/resource_screens/main.rs`
- `crates/gclient/tests/resource_screens/hub_node_move.rs`

Add the action "Make this machine a node of studio…" to the Hubs actions menu. It is left out for the
home hub, and on a machine that runs its own hub, where the detail says "This machine runs its own
hub, so it cannot be a node of another one." The dialog names both hubs and says that new agents on
this machine will come from the new hub. `Cancel` has the focus.

gclient saves a row for the current home hub if it has none, named after the host in its address, runs
the sibling `gdaemon node switch`, and shows its step in words: "Checking studio…", "Moving…", "Waiting
for studio…". That dialog has no control and says that the move cannot be stopped. When agents still
run, the dialog lists them and offers no way to force the move. When the old hub does not answer, a
second dialog says that its sessions could not be checked, and only its confirm button passes the
flag. A failure shows the verb's message, and the machine stays with the old hub.

After a move, each window that shows the home hub gets the relay's `key_of_another_hub` or a closed
connection. It reads the home hub again and changes to it through 3.4, with a toast "This machine now
works for studio." Windows on an added hub are not affected. Removing the home hub stays refused.

`gobby node switch NAME` does the same from a shell. It resolves the saved name and runs the verb.

Research context:
- 3.3 already runs the sibling `gdaemon` and maps its messages. Reuse that path.
- The dialog, menu and progress words follow the shared pattern of 1.5 and 1.6.
- Planned check: `cargo nextest run -p gobby-client -E 'binary(resource_screens)'`. Nothing has run.

**Acceptance:**

- 3.6.1 - The action moves the machine, the home row changes, and the window shows the new home hub. test: `crates/gclient/tests/resource_screens/hub_node_move.rs::action_moves_the_machine`.
- 3.6.2 - Connecting a window to another hub never runs the move. test: `crates/gclient/tests/resource_screens/hub_node_move.rs::connecting_does_not_move_the_machine`.
- 3.6.3 - Running agents are listed with no forced move, and an unreachable old hub needs the second confirmation. test: `crates/gclient/tests/resource_screens/hub_node_move.rs::blocked_moves_explain_themselves`.
- 3.6.4 - The action is absent for the home hub and on a machine that runs its own hub. test: `crates/gclient/tests/resource_screens/hub_node_move.rs::action_appears_only_where_it_works`.
- 3.6.5 - Another open window on the home hub changes to the new home hub and never sends the old key again. test: `crates/gclient/tests/resource_screens/hub_node_move.rs::other_windows_follow_home`.

## P4: Documentation
`kind: framing`

### 4.1 User guide [category: docs] (depends: 2.12)
`kind: deliverable`

Targets:
- `docs/guides/gclient-user-guide.md`

Update `docs/guides/gclient-user-guide.md` with the screens, their keys, the families, what each delete
does, adding, switching and removing hubs, and moving this machine to another hub. State that task search covers titles only and that a
removed hub's key stays valid until it is revoked on the hub.

Research context:
- The guide has a table of default keys and action names, where `cycle_machine_filter` is listed. The
  new `open_screens` action belongs there.
- Follow the final wording in the code, not this plan, where they differ.
- Planned check: compare each documented key with the keybinding table. Nothing has run.

**Acceptance:**

- 4.1.1 - The guide covers the screens, the keys and the delete outcomes. behavior: "family screens" in `docs/guides/gclient-user-guide.md`.
- 4.1.2 - The guide covers adding, switching and removing a hub, with the key's remaining validity. behavior: "hub profiles" in `docs/guides/gclient-user-guide.md`.

## V1 Verification
`kind: verification`

- Each section runs its focused test binary. P3 ends with two isolated test hubs and the key isolation
  test. No check uses the production hub.
- Before the pattern spreads to P2, look at the tasks screen in Dark, Light and System at 80x24,
  120x40 and 200x60, and in a greyscale screenshot.
- Compare the built screens with the design canvas after 1.7 and again after 3.6.
