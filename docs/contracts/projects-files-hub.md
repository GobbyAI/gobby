# Projects, Files and Hub Documents Contract

Status: normative for the parity inventory of the Projects family (#25043, acceptance
1.1.3 of `.gobby/plans/gdaemon-projects-files-docs-family.md`) and for the native
Projects port (PROJ-2) that replays it.

This contract states what Python answers today, which the corpus records, and which
planned native changes alter that answer, under which stable waiver id and at which
cut. Where the family plan and `docs/port/map-v2.md` or a decision in
`docs/port/record.md` disagree, the map and the decision win (map-v2.md:281). Every
such override is listed in "Plan text this contract overrides" below.

## Inventory and corpus

- `tests/contracts/projects_files_inventory.json` holds exactly 36 source keys.
  - 25 HTTP and MCP keys have recorded cases. The `projects` family owns 12 of them
    (ten `/api/projects` routes, `MCP gobby-hub:list_all_projects` and
    `MCP stdio gobby:init_project`). The `files_hub` family owns the other 13 (seven
    `/api/files` checkout routes, GET and PUT `/api/files/user-md`, and four
    `/api/chat/attachments` routes).
  - 11 CLI keys (`gobby projects ...`, `gobby files`, `gobby files migrate`) are
    pointers. The CLI corpus records them, so this inventory holds no CLI case.
  - `HTTP POST /api/nodes/checkouts` is listed under `excluded`. The node endpoint
    owner records it (D11).
  - The additive routes `HTTP GET /api/projects/_inventory` and
    `HTTP POST /api/nodes/admission` are listed under `additive` with `built: false`.
    Neither has a Python answer, and neither is a Python parity case.
  - The API-docs UI rows (`/docs`, `/redoc`, `/openapi.json`) are not in scope.
- `tests/contracts/projects_files_cases.json` maps each recorded key to its v3 case
  names under `tests/contracts/v3/`. Every case is Python's recorded answer.
- `tests/contracts/test_projects_files_corpus.py` checks acceptance 1.1.1, 1.1.2, 1.1.4
  and 1.1.5. 1.1.4 and 1.1.5 run over the fixture manifest
  `tests/contracts/projects_files_waivers.json`. `docs/contracts/parity-waivers.json`
  holds no entry from this family. Each entry lands in the activation commit that
  flips its surface (D48, D84).

## Local versus hub routing

A daemon is either the hub, which owns `files_home`, or a node, whose bootstrap
`datastore_mode` is `remote` and which names `hub_daemon_url`.

| Surface | Served where | On a node, Python today |
|---|---|---|
| `/api/files/projects`, `tree`, `read`, `image`, `write`, `git-status`, `git-diff` | The checkout registered for this daemon's own machine | Served locally from the node's own checkout. These routes never read remote files mode and never relay. |
| GET, PUT `/api/files/user-md` | The hub's `files_home/USER.md` | The node's own GET and PUT answer 409 `{"detail": {"error": "remote_target", "message": "this daemon is not the files owner"}}` before reading or writing anything (`hub_files_proxy.py:36-77`; the route raises `HTTPException` with a dict `detail`, which FastAPI's default handler wraps). Two node-side callers reach the hub's `/api/files/user-md`, and both send only a GET with the `X-Gobby-Files-Proxy-Hop: 1` header: the daemon's session-start profile seed (`profile.py:30-51`, `:91-109`), and the installer's remote preflight probe (`src/gobby/cli/installers/remote_preflight.py:369-393`, sent with the machine's API key from `run_remote_preflight` at `:506`). The installer sends it only during a full install with remote datastores and a `database_url` (`src/gobby/cli/_install_daemon.py:94-101`), and only once the credential pre-check passes (`remote_preflight.py:503-504`), `hub_daemon_url` is set (`:505`) and `bootstrap.yaml` holds an API key (`:373-380`). The PUT relay in `profile.py:54-63` is reached only through the PUT route, which refuses first, so no node code writes USER.md. |
| POST `/api/chat/attachments`, GET `.../{attachment_id}/content`, DELETE `.../{attachment_id}` | The hub's `files_home` | Relayed to the hub by `proxy_owner_request`. Upload streams its body. Content accepts 200, 206 and 304 from the hub. |
| GET `/api/chat/attachments/limits` | Local configuration | Answered from the local daemon's limits, with no relay. |
| `/api/projects` routes and `list_all_projects` | The hub database | The hub answers. Its project list for a foreign machine shows only the projects that machine has a checkout for, and reads none of that checkout's files. |

A relay refuses a repeated hop: a request that already carries the hop header on a
node answers 409 `{"detail": {"error": "hop_refused", "message": "repeated files proxy hop"}}`
(`src/gobby/files_home_proxy.py:35-39`). The
hub accepts the hop header. A relay authentication failure answers 401, and any other
relay client error answers 502.

The native port keeps this split. A node serves its local checkout browser in its own
native family branch and never relays a node-local path to the hub. Hub documents
and attachments stay on the hub, and a node opens no hub datastore.

## Credential rules

Python today:

- Every route in this contract is under `/api/`, behind the auth middleware. An
  unauthenticated request gets 401 from the middleware before any route runs, so an
  unauthenticated probe of a removed path answers 401, not 404.
- A browser-testing cookie is confined. It may use only GET, HEAD and OPTIONS (plus
  GET `/api/auth/status` and POST `/api/auth/logout`), so it cannot upload, write or
  delete.
- Project selectors: the query `project_id`/`projectId` and the headers
  `x-gobby-project-id` and `x-gobby-caller-project-id` must equal the cookie's bound
  project, or the request answers 403 `Browser project mismatch`. For
  `/api/projects/{x}` the path segment `x` joins them, except `init` and `register`
  (`src/gobby/servers/middleware/auth.py:120-129`, `:150-151`). `register` is not a
  route: `/api/projects/register` reaches the `{project_id}` routes with `register` as
  the id, unchecked against the bound project.
- A mismatched `x-gobby-session-id` header answers 403 `Browser session mismatch`
  (`auth.py:130-134`).
- JSON bodies differ by transport.
  - HTTP (`auth.py:135-149`): a non-empty body must be a JSON object with a JSON
    media type, or the request answers 403 `Browser body refused`. Its `project_id`
    and `projectId` keys must match the bound project at every nesting depth. Body
    session selectors are not checked, because the middleware calls
    `browser_selectors_match` with the project only.
  - Websocket (`src/gobby/servers/websocket/server.py:500-510`): a message must be one
    of the browser message types, and its `project_id`/`projectId` and
    `session_id`/`sessionId`/`conversation_id` keys must match the bound project and
    session at every nesting depth, or it answers `Browser message refused`.
  - Declared divergence: the HTTP body session-selector gap is documented here from
    the source, with no corpus case, and carries no waiver id. The native port
    (PROJ-2, with the shared cookie verifier #24967) decides whether a native HTTP
    handler checks body session selectors as the websocket does.
- An ordinary sign-in cookie keeps the per-route permissions of its user.
- Recorded cases use the anonymous credential (`none`) or the harness operator key.
  No browser-cookie case is recorded for these families.

Native target (plan 2.1 and 2.2): cookies enter the family only through the shared
verifier (#24967), managed bearer tokens through the managed capability verifier
(#24452), and preflight and CORS only through the outer front door (#24964). A native
handler requires an explicit admitted caller. Header sanitization or an
unauthenticated continuation is never an admission. Unavailable authority answers a
typed 503 and never falls back to cached or anonymous authority. Until those
verifiers are installed, cookie traffic stays proxied to Python.

## Node-write authority

| Write | Who may make it | Python today |
|---|---|---|
| A checkout file (`POST /api/files/write`) | The daemon whose machine owns the checkout, on its own disk | Local only. `.git` targets answer 403, the parent must exist, and the body is written as UTF-8. |
| A node's checkout registration | The node, through its machine-bound key | `POST /api/nodes/checkouts`: the hub derives `machine_id` from the verified key, refuses a local-machine caller with 403 `machine_is_local`, and never opens the node's filesystem. This row is owned by the node endpoint chunk (D11). Its handler calls PROJ-2's native checkout service. |
| Register or rebind a checkout through `/api/projects/{project_id}/checkouts...` | The hub, for its own machine only | Register (`POST /api/projects/{project_id}/checkouts`) takes only `root_path` and always registers this daemon's own machine, so it has no foreign-machine answer; a daemon with no machine id answers 409 `MissingMachineContextError` (`src/gobby/servers/routes/projects.py:79-82`, `:387-426`). Rebind (`POST /api/projects/{project_id}/checkouts/{machine_id}/rebind`) names a machine in its path, and a foreign `machine_id` answers 409 `MachineOwnershipMismatchError` before the root is validated (`projects.py:428-459`, `src/gobby/storage/workspace_machine_scope.py:54-69`). |
| USER.md | The hub only | A node's own GET and PUT `/api/files/user-md` answer 409 `remote_target` (`hub_files_proxy.py:36-38`, `:49-51`, `:68-77`). Two node-side callers reach the hub's route, and both only read with a GET: the daemon's session-start profile seed (`profile.py:30-51`) and the installer's remote preflight probe (`src/gobby/cli/installers/remote_preflight.py:369-393`). The node creates no local profile copy. |
| Chat attachments | The hub only | A node's upload and delete are relayed to the hub. |

A node never writes another machine's checkout rows, and a hub never reads a node's
checkout bytes. Native acceptance 4.5.4 keeps this: node-key authority writes only its
own machine rows.

## Namespace replacements

Native acceptance 3.5 adds canonical hub routes. No compatibility alias is installed.

| Source key (recorded as Python answers) | Canonical native route | Waiver id | Old path stops answering |
|---|---|---|---|
| `HTTP GET /api/files/user-md` | `GET /api/hub/user` | `projects.user-get.hub-namespace` | POST-CLEAN's activation commit |
| `HTTP PUT /api/files/user-md` | `PUT /api/hub/user` | `projects.user-put.hub-namespace` | POST-CLEAN's activation commit |
| `HTTP POST /api/chat/attachments` | `POST /api/hub/chat/attachments` | `projects.attachment-upload.hub-namespace-layout` | CP-WAVE3-CUT's activation commit |
| `HTTP GET /api/chat/attachments/limits` | `GET /api/hub/chat/attachments/limits` | `projects.attachment-limits.hub-namespace` | CP-WAVE3-CUT's activation commit |
| `HTTP GET /api/chat/attachments/{attachment_id}/content` | `GET /api/hub/chat/attachments/{attachment_id}/content` | `projects.attachment-content.hub-namespace-layout` | CP-WAVE3-CUT's activation commit |
| `HTTP DELETE /api/chat/attachments/{attachment_id}` | `DELETE /api/hub/chat/attachments/{attachment_id}` | `projects.attachment-delete.hub-namespace-layout` | CP-WAVE3-CUT's activation commit |

- `/api/files` stays the local checkout browser.
- From CP-WAVE1-CUT the native family serves the attachment routes on their old paths
  and old layout. From CP-WAVE3-CUT the old attachment paths answer the ordinary 404,
  and an attachment's `content_url` is serialized under `/api/hub/chat/attachments/`.
  Stored conversation metadata is normalized through that serializer, not rewritten.
- GET and PUT `/api/files/user-md` keep serving with the handler of `/api/hub/user`
  behind a compiled default until POST-CLEAN. The live node's Python still names the
  old path until CP-NODE-CUT updates the node (D48).
- Each replacement keeps its payload, status and security semantics. Only the path
  changes, plus the layout for the three `-layout` entries. The recorded cases
  therefore keep `content_url` and every error body unmasked.
- The web consumers, the two skill intro references and the docs that name the old
  paths move in a prepared commit that CP-WAVE3-CUT lands. Python's own consumers are
  not edited (D48).

## Attachment layout

- Python today writes and reads
  `_personal/attachments/<safe project id>/<id[:2]>/<id>/<safe filename>` under
  `files_home`, with a sibling temporary locator `<safe filename>.tmp`. The content
  and delete routes rebuild this path from the row's project, id and filename and
  ignore the stored `local_path`. The recorded case `content_stored_host_path` pins
  that: a row whose `local_path` is `/etc/passwd` serves the locator's bytes.
- The final layout is `attachments/<project-id>/<id-prefix>/<attachment-id>/<safe-filename>`
  (plan D6). The relocation runs once, at CP-WAVE3-CUT, after that cut's backup. Its
  only undo is the backup restore.
- After the relocation, every reader resolves the row's stored locator on either
  layout and never rebuilds a path from project, id and filename. That covers native
  content and deletion, and the chat chunk's attachment sweep and message-history
  deletion.
- Safe names: NUL bytes are dropped, `/` and `\` become `_`, leading dots are
  stripped, every character outside `A-Za-z0-9.-` becomes `_`, and a name over 255
  UTF-8 bytes is cut to a prefix that keeps its extension. The recorded upload of
  `../../etc/passwd.txt` is stored as `_.._etc_passwd.txt`.

## Publication and deletion states

An attachment row has `published`, `claim_token` and `claimed_at`, plus the binding
columns `conversation_id`, `message_id` and `target_session_id`.

| State | Meaning | Visible to content | Leaves it by |
|---|---|---|---|
| Staging | Bytes in a private temp file. There is no row yet. | No | Size, MIME, UTF-8 or disk check failure (413, 415, 507), which removes the temp file |
| Unpublished, claimed | Row inserted with `published = false` and an upload `claim_token` | No (404) | Durable replace into the locator, then a compare-and-set to published. A failure compensates by removing the bytes and answers 507. |
| Published, unbound | `published = true`, no claim, no binding | Yes | Binding to a message, or an HTTP delete claim |
| Published, bound | A conversation, message or target session is set | Yes | Conversation or chat clearing only. HTTP delete answers 409. |
| Claimed for delete | `claim_token` held for `http_delete`, `conversation`, `clear_chat` or `stale_upload` | Yes, until the row is deleted | Unlink of the final and temporary locators, then a token-checked row delete |

- Leases: an upload claim lasts 900 s (`UPLOAD_LEASE_SECONDS`) and a deletion claim
  60 s (`DELETION_LEASE_SECONDS`). An expired claim can be taken over, so a stale
  deleter cannot remove a row that has since been rebound or reclaimed.
- Delete outcomes: a missing row answers 404, and a bound or live-claimed row 409
  `Only unbound queued attachments can be deleted`. Missing bytes count as already
  unlinked, so the answer is 200 `{"ok": true}` and the row is removed. Any other
  unlink failure releases the claim, keeps the row and answers 200 `{"ok": false}`. An
  unsupported platform answers 501.
- Content outcomes: a malformed id answers 404 `Invalid attachment_id`, an unknown or
  unpublished row 404 `Attachment not found`, a missing or non-regular locator 404
  `Attachment content not found`, a symlink at the locator 409
  `Attachment storage unavailable`, and an unsupported platform 501.
- USER.md has no row. PUT publishes `USER.md` by durable replace. GET answers `""`
  for a missing file and strips surrounding whitespace. PUT echoes the unstripped
  value. The limits are 6,291,470 wire bytes and 1,048,576 decoded UTF-8 bytes.

## Migration refusal and retry matrix

`gobby files migrate` (`src/gobby/files_migrate.py`) is a one-shot, hub-local
campaign. The CLI prints the report as JSON on success. On a refusal it prints the
message (not the code) and exits 1. Every refusal before the first publish leaves
sources, destinations and rows unchanged.

| Code | When | Mutation |
|---|---|---|
| (hub-local) | `datastore_mode` is `remote`. The CLI prints `files migrate is hub-local only`. | None |
| `daemon_running` | The maintenance pid claim fails because the hub daemon or another campaign runs | None |
| `root` | `files_home` is a filesystem root | None |
| `special` | A legacy source holds a symlink, FIFO, socket, device, hard-linked file or other special entry | None |
| `collision` | Two different sources map to one destination with divergent bytes | None |
| `overlap` | `files_home` and a legacy source contain one another | None |
| `prefix` | Two planned destinations overlap by path prefix | None |
| `unrecognized` | `files_home` holds content other than `USER.md` and `_personal/**`. This includes an already relocated `attachments/` tree, so a rerun after the relocation refuses before any publish. | None |
| `identity` | A held source's device or inode changed before the first publish | None |
| `divergent` | A source and an existing destination both exist with different bytes | None before the first publish. During publication it stops the run with earlier classes already published. |
| `verify`, `copy` | A cross-device copy failed I/O (`copy`), or a cross-device file copy's bytes differ from its source (`verify`). A directory copy is never compared, so outside the test hooks `verify` comes only from a file source. The partial destination is removed. | Earlier classes stay published |
| `partial` | Raised only by the test hooks (`after_class`, `before_locator_rewrite`, and the identity recheck that `swap_after_class` turns on, `src/gobby/files_migrate.py:186-190`, `:412-425`, `:585-587`). The production CLI sets no hook, so it never answers `partial` and never rechecks a source's identity after the first publish. | Earlier classes stay published |

Retry states: classes publish in the order `profile`, `personal_marker`, `leftover`,
`attachments`, then baseline seeding. A rerun converges on content equality. A
destination already holding the same bytes as its source retires the source and is
reported under `skipped`. Duplicate equal sources retire too. Divergent bytes are
never overwritten. Publication is a rename. On `EXDEV` a file source is copied, its
destination bytes are compared with the source, and the source is retired only when
they match. A directory source on `EXDEV` is copied file by file and then retired with
no byte comparison (`src/gobby/files_migrate.py:470-511`). Debt not to port: Python
does not recheck a source's identity after its first publish, and does not verify a
cross-device directory copy before it deletes the source. The report
fields are `status`, `published`, `skipped`, `seeded`, `rewritten_attachments` and
`unrewritten_attachments`.

The production CLI passes no database to the campaign, so Python's
`gobby files migrate` rewrites no persisted locator: it reports
`rewritten_attachments: 0` and no unrewritten ids. Today that does not matter,
because readers rebuild the locator from the row. The native relocation (plan 3.4)
commits locator rewrites only after the bytes exist, and never rolls a locator forward
to absent bytes. `comms_attachments` is neither read nor moved.

## Ownership of attachment consumers

- #21592 (the chat family, CHAT-1) consumes this family's attachment API and creates
  no second storage implementation. From CP-WAVE3-CUT it runs the storage hygiene
  attachment sweep natively, reading each row's stored locator. Its message-history
  deletion removes bytes only through this family's lease-safe deletion. Python's chat
  keeps serving until that cut. That is why the relocation and the namespace cutover
  wait for it: Python's cleanup rebuilds the old-layout path and counts a missing file
  as success.
- #21576 (the comms family, COMMS-2, by D21) owns `comms_attachments` and its
  producers. It moves them onto this family's `files_home` documents and migrates their
  bytes itself. This family's migration never reads or moves `comms_attachments`.
- The node checkout registration row belongs to the node endpoint chunk (D11). The
  checkout service it calls belongs to this family.

## Divergences and their waiver ids

Each id is recorded with Python's answer, unmasked. Its entry lands in the activation
commit that flips its surface, never with a chunk landing.

| Id | Surface | Lands in |
|---|---|---|
| `projects.projects-put.cross-store-recovery`, `projects.projects-patch.cross-store-recovery` | PUT and PATCH `/api/projects/{project_id}` | CP-FINAL-CUT (D47) |
| `projects.projects-put.metadata-refusal`, `projects.projects-patch.metadata-refusal` | PUT and PATCH `/api/projects/{project_id}` | No entry. Python now answers 422 `{"detail": "Project metadata is invalid"}` and 503 `{"detail": "Project metadata is unavailable"}` itself (D64), so the cases are exact. |
| `projects.attachment-content.held-descriptor`, `projects.files-tree.held-descriptor`, `projects.files-read.held-descriptor`, `projects.files-image.held-descriptor`, `projects.files-write.held-descriptor` | content, tree, read, image, write | CP-WAVE1-CUT |
| `projects.files-tree.nul-membership`, `projects.files-tree.non-utf8-refusal` | GET `/api/files/tree` | CP-WAVE1-CUT |
| `projects.files-read.safe-io-error`, `projects.files-write.safe-io-error`, `projects.files-write.atomic-publication` | read, write | CP-WAVE1-CUT |
| `projects.files-git-status.safe-spawn-error`, `projects.files-git-diff.safe-spawn-error` | git-status, git-diff | CP-WAVE1-CUT |
| The six namespace entries above | user-md and attachments | CP-WAVE3-CUT (attachments), POST-CLEAN (USER.md) |
| `projects.files-migrate.final-layout` | `CLI gobby files migrate` | CP-PREDELETE-CUT, commit A |

`projects_files_inventory.json` lists every id above under `divergences`, each with its
surface and the commit that lands it. The waiver fixture holds only the project-route
cross-store ids; the file-route and namespace ids are cited by the native leaves'
fixture manifests.

## Plan text this contract overrides

- Plan D1, 4.5.5 and 6.3.5 move `POST /api/nodes/checkouts` to this family. D11 keeps
  the row with the node endpoint chunk, so the inventory excludes it and holds 36 keys
  with `MCP stdio gobby:init_project` instead.
- Plan 3.5.2 makes the old USER.md paths answer 404 at the namespace cutover. D48 keeps
  them serving until POST-CLEAN. Only the attachment paths answer 404 from
  CP-WAVE3-CUT.
- Plan 4.1.6 (`GET /api/projects/_inventory`) and its native-extension entry are not
  built (map, PROJ-2 goal).
- Plan 2.2's `projects.nodes-admission.native-extension` entry is not added. The
  native test of `POST /api/nodes/admission` is its readiness evidence
  (`docs/port/plan-drift.md`).
- Plan 3.5's Python consumer edits are not built (D48).
- Plan 4.6 (:1192-1199) has its leaf add four entries: two cross-store-recovery and
  two metadata-refusal. The two cross-store-recovery entries land in CP-FINAL-CUT's
  activation commit (D47), and D64 retires the two metadata-refusal entries, so the
  cases are exact (the first two rows of the divergence table;
  `docs/port/plan-drift.md:103`).
- Plan S1 and 3.5 (:95-109, :655-671, :679) have the leaf add the six namespace
  entries and prove them in the leaf. They land in CP-WAVE3-CUT's activation commit
  (attachments) and POST-CLEAN's (USER.md), and PROJ-2's 3.5.4 validates a fixture
  copy (`docs/port/plan-drift.md:104`).
- Plan S1 (:105) has each owning leaf add its entries: 3.3 (:556), 4.2 (:761-762,
  :771-772, :776), 4.3 (:818-833) and 4.4 (:863-864). The twelve file and attachment
  entries in the divergence table land in CP-WAVE1-CUT's activation commit, and 3.4's
  `projects.files-migrate.final-layout` (:592) in CP-PREDELETE-CUT's commit A. Leaf
  proofs read a fixture copy (`docs/port/plan-drift.md:105`).
- Plan 1.1.4 and 1.1.5 run over a fixture copy of the waiver manifest, not the shared
  manifest (map-v2.md:281, :402).
