<!-- markdownlint-disable MD013 -->

# Plan-Coverage Contract

This page is the canonical reading order for the plan-coverage contract:

1. `CLAUDE.md` for repo-wide agent requirements.
2. `src/gobby/install/shared/skills/gobby/references/plan/overview.md` for interactive authoring.
3. `src/gobby/install/shared/skills/gobby/references/plan/drafting.md` for narrative
   authoring and `src/gobby/install/shared/skills/gobby/references/plan/coverage.md`
   for the typed grammar.
4. `src/gobby/install/shared/skills/gobby/references/plan/review.md` for adversarial review.
5. `src/gobby/install/shared/skills/gobby/references/plan/enhancement.md` for the constructive
   pre-adversary enhancement pass.
6. `src/gobby/install/shared/skills/proportionality/SKILL.md` for the shared
   over-engineering / right-sizing criterion used by plan, epic, and leaf review.
7. `src/gobby/install/shared/skills/gobby/references/plan/expansion.md` for expansion obligations.

Parser and coverage implementation surfaces live under `gobby.plans.parser`,
`gobby plan coverage`, and the evidence resolver used by the coverage matrix.

## Canonical Heading Regex

```regex
^#{2,6}\s+(?:§\s*)?(?P<section_id>(?:\d+[a-z]?|[A-Z]+[0-9]+[a-z]?)(?:\.(?:\d+[a-z]?|[A-Z]+[0-9]+[a-z]?))*)(?=\s|[).:-]|$)
```

The regex accepts heading levels `##` through `######`, optional `§`, numeric
section IDs of any depth, alpha-prefixed IDs such as `A10`, and an optional
letter suffix on every segment.

## Section Kinds

Every section carries first-line front matter:

```markdown
`kind: deliverable | framing | verification | deferred`
```

- `deliverable` sections require an `**Acceptance:**` block with at least one
  acceptance item.
- `framing` sections carry context or non-goals and no acceptance items.
- `verification` sections summarize end-to-end checks and no acceptance items.
- `deferred` sections require a typed deferral object.

## Acceptance Items

Acceptance item IDs are formed by appending `.<n>` to the section's own ID.
The section ID is the prefix, verbatim — no synthetic letters are added.
The parser enforces this with `item_id.startswith(f"{section_id}.")` in
`_build_acceptance_item` (`src/gobby/plans/parser.py`).

Concretely:

- Section `A1` (letter-prefixed) emits `A1.1`, `A1.2`, and so on. The `A` in
  the items is **part of the section ID**, not a synthetic prefix added to
  acceptance items.
- Section `A1.7` emits `A1.7.1`, `A1.7.2`, and so on.
- Section `1.1` (purely numeric) emits `1.1.1`, `1.1.2`, and so on — **no `A`
  prefix**. Items like `A1.1.1` for a section `1.1` are rejected by the
  parser because `A1.1.1` does not start with `1.1.`.

The `A<section>.<n>` shorthand used elsewhere in this contract is read as
"section ID dot n" — for purely numeric sections that means a numeric item
ID with no letter prefix.

Each item names at least one artifact kind: `file`, `symbol`, `test`, or
`behavior`. `symbol` values use the code index's `qualified_name` contract:
top-level symbols are leaf names and nested class/type members are
container-qualified within one file, such as `Symbol.make_id`. They are not
module- or package-qualified import paths; include a `file` artifact when a
symbol name needs disambiguation.

A `test` artifact MUST name one test symbol as `path::test_symbol`. A bare test
file path is invalid: the close gate resolves an acceptance test by symbol, so a
file alone names no verifiable obligation. In a manifest-bearing plan the rule is
enforced by `validate_contract_manifest`
(`src/gobby/tasks/expansion/_common.py`), which expansion preflight
(`gobby plans validate --mode expansion`) and the deterministic compiler both
call, so the requirement fails validation before expansion creates anything
rather than after.

```markdown
**Acceptance:**  (under section `A1`, letter-prefixed)

- A1.1 - <prose>. file: `src/module.py`.
- A1.2 - <prose>. symbol: `Symbol`.
- A1.3 - <prose>. test: `tests/test_module.py::test_behavior`.
- A1.4 - <prose>. behavior: "documented behavior" in `docs/contract.md`.
```

```markdown
**Acceptance:**  (under section `1.1`, purely numeric)

- 1.1.1 - <prose>. file: `src/module.py`.
- 1.1.2 - <prose>. symbol: `Symbol.make_id`.
```

## Target Inventory

Every `deliverable` section declares the files it changes in a `Target:` or
`Targets:` inventory in its body, before `**Acceptance:**`. The `target-coverage`
semantic lint (`src/gobby/plans/semantic_lint.py`) fails a section when a
concrete file path appears in the body after a change-intent verb — `add`,
`create`, `delete`, `edit`, `expose`, `extract`, `implement`, `modify`, `move`,
`refactor`, `register`, `remove`, `rename`, `replace`, `split`, `touch`,
`update`, `wire` — or in a `file:`/`behavior:` acceptance ref, and that path is
not in the inventory.

Each inventory entry uses one of these forms:

- `path/to/file.py::qualified_name` targets one exact indexed symbol. The
  qualified name must equal gcode's indexed value for that file. Parsing splits
  only the first `::`, so Rust targets retain names such as `Type::method`.
- `path/to/file.py::*` — `scope-reason: <non-empty explanation>` targets every
  indexed symbol in one file. The reason stays on the same line and is valid only
  for a `::*` target.
- `path/to/file.py` targets a genuinely new file or a file whose fresh index has
  no symbol-bearing records.

Symbol-qualified scope is mandatory whenever the fresh index reports symbols,
including for newly created files after indexing. A file may have multiple exact
symbol targets. It may not mix exact targets with `::*`. Symbol UUIDs and line
numbers are invalid target references.

Fully executed deliverables retain their original bare Targets without a
missing-symbol-scope finding. Every acceptance item must have project-scoped
covering leaves, every covering leaf must be closed, and at least one leaf per
item must have closed as done. Closed no-work leaves
(moot, superseded, or wont_do) do not veto another leaf's
delivery; no-work-only coverage does not qualify. The existing unique-owner
delivered or landed exemption remains available for symbol scope. Explicit
symbol Targets on indexed files still undergo symbol validation. For files
with no index record, symbol validation skips every Target in an exempt section.

For complete file deletion, add a separate `operation: delete` annotation to
the whole-file entry, for example
`src/obsolete.py::*` — operation: delete — scope-reason: retire the entire file.
This exempts that file from `production-size-growth`: deleting a file cannot
increase its size. Every entry for the file must declare whole-file deletion.
Symbol removal, bare paths, deletion prose in a scope reason, and conflicting
operation annotations do not qualify. Other large files retain their safeguards.

**Partial deletion proof.** A pure partial deletion from a large file can carry
a typed `operation: delete-lines` proof instead of a split. The proof is one
Targets bullet with its fields in this fixed order:

```text
- `<path>::*` — operation: delete-lines — base-blob: <40 hex> — lines: <ranges> — scope-reason: <text>
```

- The separator is an em dash with single spaces. The bullet marker is
  optional, so the header form `Targets: <entry>` also parses.
- `<path>` is a canonical repository-relative POSIX file path: no leading `/`;
  no `.`, `..` or empty component; and no backslash, whitespace, backtick or
  colon.
- `base-blob` is the output of `git hash-object --no-filters <path>` for the
  current file: 40 lowercase hex characters.
- `<ranges>` lists 1-based line numbers from the current file as `N` or `A-B`
  items separated by `, `. Numbers have no leading zero, and `A-B` needs
  `A < B`. Items ascend strictly with at least one kept line between
  neighbours, and at least one line must remain.
- `scope-reason` comes last. It is non-empty, with no backtick and no further
  ` — operation:`, ` — base-blob:`, ` — lines:` or ` — scope-reason:` field.

An entry is a proof candidate in either of two cases. The first is when any
` — `-separated segment starts with `operation: delete-lines`. The second is
when a metadata segment before the first `scope-reason:` segment contains
`delete-lines`. A file or symbol named `delete-lines`, or a mention in
scope-reason prose, stays an ordinary target.

Lines are the base bytes split after each `\n`, and each line keeps its own
terminator. CRLF endings and the final-newline state therefore survive the
projection byte for byte. The base and the projection are both counted with
the production line rule under Validator Lints. The projected count must not
exceed the base count, and it must stay below 1,000.

Every candidate must hold. `production-size-growth` reports a candidate, with
a `proof_error` detail, when any of these is true:

- it does not parse;
- another Targets entry in the deliverable names the same path;
- the path is not an existing hand-maintained production file;
- the path, or a parent directory, is a symlink;
- the file cannot be read;
- the file's blob differs from `base-blob`;
- the file is not strict UTF-8, or has a `\r` outside CRLF;
- a range runs past the end, or the ranges delete every line;
- the count rule fails.

A candidate's path never falls back to the split heuristic, whatever its size.

`<path>::*` is the only proof form, including for a file the code index has no
record for, such as an unindexed script. A bare path does not parse as a proof.
Symbol validation otherwise rejects `::*` on a file with no index record. It
accepts a candidate's `::*` there and leaves the proof to
`production-size-growth`. On an indexed file, symbol validation is unchanged.

**Block format is load-bearing.** `iter_target_block_lines` reads the inventory
as a contiguous block: the `Targets:` line itself, then every immediately
following line. **A blank line ends the block**, as does the next heading, a
`kind:` marker, `**Acceptance:**`, another `Target:` line, or any line that is
neither a bullet nor contains a backtick or `/`. Inventory bullets separated
from their `Targets:` line by a blank line are silently not part of the
inventory, and the section then fails for paths that visually appear to be
listed.

```markdown
Targets:
- `src/gobby/plans/symbol_targets.py::validate_symbol_targets`
- `src/gobby/plans/semantic_lint.py::*` — scope-reason: update every semantic lint
- `docs/contracts/plan-coverage.md`

Update `src/gobby/plans/symbol_targets.py` and
`src/gobby/plans/semantic_lint.py`, then document the contract in
`docs/contracts/plan-coverage.md`.
```

The single-entry form
`Target: \`src/gobby/plans/symbol_targets.py::validate_symbol_targets\`` puts the
target on the header line itself; both forms may appear in one section, and their
entries merge.

The Authoring constraints in `gobby:references/plan/coverage.md` require consumer-sweep evidence
for every exact symbol Target. Record `gcode usages <symbol-id>` or
`gcode blast-radius <name>` results. Place owned production and test consumers that need edits, excluding
vendor and generated files, in deliverable Targets. Record verified no-edit
consumers in the owning deliverable's Consumers unchanged inventory described below.
When the index does not cover the planned branch, including the worktree overlay
gap tracked by #20664, record literal-sweep commands such as
`gcode grep -F "Symbol(" src/ tests/` and `gcode grep -w symbol` with their hit
lists in `## Constraints` or the owning deliverable body, and run them from the
planned branch checkout. This authoring evidence adds no semantic-lint behavior.

**Matching is basename-aware in one direction only** (`_path_covered_by_targets`):

- A mentioned path containing `/` must match a target's normalized file path
  **exactly**. `web/src/app.tsx` is not covered by a target for `app.tsx`.
- A mentioned bare filename matches **any** target file path sharing that
  basename. `expand-task.yaml` is covered by a target for
  `src/gobby/install/shared/workflows/pipelines/expand-task.yaml`.

A bare extension such as `.tsx` is not a path and never requires an entry.

### Validator Lints

Plan validation applies five additional inventory lints:

| Code | Trigger | Required disposition |
| --- | --- | --- |
| `unresolved-dependency` | A `(depends: ...)` reference on a deliverable heading, or on a phase heading above it, names neither a deliverable section nor a phase that contains deliverables. A cross-plan `#N` task ref is exempt. | Use the bare section id of an existing deliverable or phase, or `#N` for another plan's task. |
| `shared-target-ordering` | The same primary path appears in two or more deliverable Targets inventories. Matching is path-exact and ignores symbol scope. | Every pair of owners must have a dependency path in either direction. When an owner's entry for that path parses as a `delete-lines` proof, every other owner must depend on the proof's deliverable, so the proof binds its base before any other edit. A `(depends: P<N>)` reference expands to every deliverable in that phase, and a `(depends: ...)` annotation on a phase heading applies to every deliverable in that phase. |
| `production-size-growth` | A targeted hand-maintained `.py`, `.ts`, `.tsx`, `.css`, `.rs`, `.js`, `.mjs`, `.cjs`, or `.sh` file currently has at least 850 lines, and its deliverable is not fully executed. | Use the same fully executed deliverable rule as the symbol-scope exemption: every acceptance item has project-scoped covering leaves, every covering leaf is closed, and at least one leaf per item closed as done. Closed no-work leaves do not veto delivered coverage; missing or no-work-only coverage does not qualify. Any open covering leaf, including one with a landed commit, retains the lint. Otherwise, add a new bare-path Target with the same extension and name the split or move in the deliverable body. A pure partial deletion can instead carry a valid `operation: delete-lines` proof (see Partial deletion proof). The production ceiling remains 1,000 lines. Files under `tests/`, `fixtures/`, `vendor/`, or `node_modules/`; files whose stem is `conftest` or `tests`, starts with `test_`, or ends with `_test`, `_tests`, `.test`, or `.spec`; and files whose first five lines carry `@generated`, `DO NOT EDIT`, `auto-generated`, or `Generated by` are excluded. A Rust file's line count stops at its first `#[cfg(test)]` line. |
| `derived-carriers` | A Target matches one of the source rows below. | Target every required carrier in the same deliverable or in a deliverable that transitively depends on it. |
| `consumer-coverage` | An exact symbol Target has owned call or import consumers in the code index. | Declare every same-repository consumer, including tests, in edit Targets or the owning deliverable’s Consumers unchanged inventory. Vendor, `node_modules`, and generated files are excluded. Missing consumers warn for narrative drafts and error for manifest-bearing plans or expansion validation. |

Apart from explicit whole-file deletion and a valid `delete-lines` proof,
`production-size-growth` uses a simple decomposition heuristic. The
exemption is per large file: one body paragraph (lines up to the next blank
line) must contain `split` or `move`, name the large file by path or basename,
and name a new same-extension bare-path Target that does not exist yet. When
validation runs without a project root, the lint is skipped and the validator
emits a `production-size-growth skipped: no project root` warning.

The three inventory lints above read the **primary path** of each Targets entry —
the first backticked span, else the first path token, ignoring anything after
` — ` — so a path mentioned in a scope-reason or a trailing comment never
counts as a Target. `target-coverage` keeps reading every path on the line.

`derived-carriers` uses this static trigger table:

| Source Target | Required carrier Targets |
| --- | --- |
| Any path under `crates/gcore/assets/schema/migrations/`; `crates/gcore/assets/schema/baseline.sql`; or `crates/gcore/src/schema/assets.rs` | `crates/gcore/assets/schema/catalog.manifest.json`; `crates/gcore/src/grant/bundle.rs`; `crates/gcore/tests/schema_contract.rs`; `crates/gdaemon/tests/cli_contract.rs`; `src/gobby/storage/schema_expected_identity.json` |
| Any `.py` under `src/gobby/config/` | `crates/gcore/assets/config/runtime_config_contract.json`; `crates/gcore/assets/config/runtime_config_registry.json` |
| `crates/gcore/assets/config/runtime_config_registry.json` | `crates/gcore/assets/config/runtime_config_contract.json`; `crates/gruntime/assets/runtime_config_validation.json`; `docs/guides/configuration-keys.md` |

Consumer coverage uses active `code_calls` rows plus `code_imports` rows whose
importer mentions the symbol's bare name as a whole word in its indexed content
(which also catches string sites such as `patch("module.symbol")`). Importing
the module alone is not a usage. In a worktree overlay, usages are unioned
across the overlay and parent indexes. When the index is unavailable or its
recorded root does not cover the plan checkout, the validator emits one
non-blocking `consumer-coverage skipped: <reason>` warning and emits no consumer
omissions. Worktree-root mismatches cite the overlay visibility gap tracked by
#20664.

A deliverable can record verified consumers that require no edits in a separate
contiguous inventory before its acceptance block:

```markdown
Consumers unchanged:
- `src/caller.py` — no-edit-reason: The existing call already satisfies the new contract.
```

Each entry requires an exact repository-relative existing file path and a nonempty
`no-edit-reason`. Blank lines terminate the block. Absolute paths, traversal,
symbol scopes, globs, missing files, and conflicts with edit Targets anywhere in
the plan fail validation. Validation requires a project root to verify these files.
These entries satisfy consumer coverage only for exact symbol Targets in their own
deliverable. They never assign edit ownership or participate in shared-edit ordering
or production-size growth. Review snapshots and expanded task descriptions retain
the inventory and reasons. Consumers absent from both edit Targets and the owning
deliverable's unchanged inventory still produce coverage findings.

Known consumer blind spots: a consumer that reaches the symbol through a
re-export from another module (the importer names the re-exporting module, not
the defining one), and dynamic access by string that does not spell the bare
name. The `gobby:references/plan/coverage.md` consumer sweep covers these with literal `gcode grep`
evidence.

## Research Context

Every deliverable's implementation specification includes a **Research context:**
block before `**Acceptance:**`, proportional to the work. Capture findings during exploration
and carry them into the owning section as the plan develops:

- Observed existing behavior and entry points, with file paths and exact indexed
  qualified symbols. Explicitly label proposed symbols as new.
- Relevant call paths, consumers, reusable helpers, and test fixtures, including
  read-only dependencies and the contracts they supply.
- The chosen approach, constraints, and consequential rejected alternatives with
  their reasons. Preserve decisions that would otherwise need rediscovery.
- Focused verification commands and expected outcomes. Label checks already run
  and their observed results separately from planned checks; planned success is
  not evidence of a passing run.

Approximate line locations are optional navigation hints, clearly labeled and
kept outside `Targets:`. End the contiguous inventory with a blank line before
the research block. Read-only references belong in research prose; changes and
consumer coverage still follow the existing Target Inventory rules. Do not use
change-intent wording for a dependency that is only being inspected.

Each section must stand alone: copy necessary shared findings from framing,
constraints, or sibling sections into every owning deliverable. Expansion copies
the section body into the leaf description; context left only elsewhere is not
part of that leaf's implementation specification. Preserve useful conclusions
and evidence, without dumping search transcripts.

Drafting verification and qualitative review check whether an executor can locate
the work and understand the approach from the section alone. A heading or a list
of paths is insufficient: findings must name the concrete missing reference,
behavior, decision, or verification detail and its implementation consequence.
This is an authoring and review requirement, with no new parser grammar, storage
field, or deterministic validation gate.

Executors read this context, inspect referenced symbols, and check relevant
changes first. When it still matches the code, proceed with the supplied approach
and focused verification. Stale references, contradictory evidence, or missing
required information trigger targeted rediscovery, broadening only as needed.
Correct the execution context before edits; approximate line hints never replace
symbol identity or verification against the current checkout.

## Deferrals

`kind: deferred`

A deferred heading may carry `(depends: ...)` naming the deliverable sections
or phases that gate the deferred work (`## D1 Native default flip (depends: 8.1)`).
The refs resolve under the deliverable rules, so an unknown ref reports
`unresolved-dependency`, and a deferred section is never itself a dependency
target. Deferred headings carry no `[category: ...]`: the created task is
`planning` work until its spec is written.

Typed deferral object:

```yaml
deferral:
  task_ref: "#12345"
  reason: "Why this work is outside the current epic."
  owner: "team-or-agent"
  original_acceptance_items:
    - A7.3
```

The referenced task must carry `deferred-from:<plan-id>:<section-id>` provenance
and must either be open or have closed with its obligation delivered — closure
reason `done`. A deferral names work another task
owns, so that target finishing is the success case: the row stays `deferred` and
the plan's claim is verified rather than stale. Every other closure leaves the
obligation unowned and fails the gate — `wont_do` and `moot`
abandon it, and `superseded` moves it to a task this plan does not
name, so the deferral must be re-pointed at the surviving owner. A closed task
with no recorded closure reason fails closed.

External prerequisites — work gated on another epic, plan, or task — are never
expressed as prose blockers or manifest `depends_on` edges; `depends_on` resolves
only to sibling manifest entries, so an external wait carried in prose is
unenforceable. Work gated on another plan's task is an in-scope deliverable whose
heading carries `(depends: #N)`, naming that task (`## 3.2 Hook consumer
(depends: 3.1, #24150)`). Like any `(depends: ...)` ref, `#N` may sit on a phase
heading and then applies to every deliverable in the phase. Validation accepts
`#N` refs; every other ref still has to resolve to a deliverable or phase. The
manifest's `depends_on` stays sibling-only. Expansion resolves `#N` inside the
apply transaction and gives the created leaf a `blocked-by` edge on that task.
The apply fails when the project has no task `#N`. A cross-plan wait is never a
reason to defer: plans come complete, and gated work stays in scope as a leaf
with a cross-plan dependency (operator plan-scope rule, memory `878d0c35`).
`kind: deferred` stays available for work another task owns, and a deferred
heading's `#N` refs become `blocked-by` edges on its deferral task the same way.

The deferral task is parented under the plan's own epic as tail work; it never
floats as an orphan follow-up. The task carries the actual ordering edges: a
`blocked-by` dependency on each external prerequisite, plus dependencies on the
internal leaves the deferred work needs (for example the audit leaf it follows),
which the heading's `(depends: ...)` names.

A deferral target satisfies ownership by one of two routes, checked against the
recovery epic (the plan's registered root task):

1. Dependency closure. The target is in the recovery epic's `blocked-by`
   closure, usually by the edge root-blocked-by-target.
2. Cited parent. Use this when that edge would cycle or would block an earlier
   stage on a later one. The target carries the label `cited-parent:<P>`, and
   task P is open, outside the recovery epic's `blocked-by` closure, and labeled
   `out-of-scope-for:<epic>`. Both refs use the `#N` form
   (`cited-parent:#21542`, `out-of-scope-for:#21478`), because the validator
   normalizes a bare number to `#N` and matches the label exactly. Use the
   target's own parent epic as P.

A target with neither route reports `missing_dependency_or_cited_parent`.

The task is created at expansion or finalization, never while the plan is being
drafted, enhanced, or adversarially reviewed — plans may change or be abandoned
before then. A dangling `task_ref` in an unfinalized plan is expected and does
not fail base validation. Expansion-mode validation (`gobby plans validate
--mode expansion`) does not check deferral ownership either: it runs before the
root epic is created and registered, so no recovery epic exists to check the
target against. The first deferral gate is expansion coverage QA
(`run_expansion_qa_coverage`, run by the `expand-task` pipeline). After a
plan edit, refresh the plan hash, regenerate coverage and rerun QA. QA applies the
open-task, provenance, acceptance-duplication and ownership checks above
against the registered root's live task tree, and any `invalid` deferral row
fails QA.

Expansion apply creates the task for every deferred section whose `task_ref` is
a placeholder (anything that is not a bare `#N`): one `planning` task under the
plan's epic, labeled `deferred-from:<plan-id>:<section-id>` and `needs-planning`,
with validation criteria that list the original acceptance items, a `blocked-by`
edge to the leaf created for each section the heading depends on, and a
`blocked-by` edge from the epic. The task is a ledger entry for work the plan
could not specify: a task carrying a hold label (`needs-decision`, `clean-window`,
`needs-planning`) stays on hold even once its blockers close. It is planned or expanded by
hand when the gate passes. The run checkpoint `deferral_task_map` names the
created refs. Until
the coordinator writes those refs over the plan placeholders, the provenance
label is the identity: coverage resolves a placeholder `task_ref` through it
and reports the resolved ref as the deferral target. A dangling numeric
`task_ref` is never resolved by label; it stays `task_missing`.

## Planning Route and Draft Authority

Interactive planning investigates the repository and maps the delivery graph
before choosing a workflow. An atomic deliverable is independently closeable,
has concrete scope and validation criteria, and is reasonably expected to fit
one implementation session. It goes through the existing task workflow and
does not enter plan drafting, review, registration, or expansion. Multiple
dependent deliverables use the plan workflow. This rule applies uniformly to
bugs, maintenance, features, and refactors; duration is an estimate, never the
routing discriminator.

When provider writes are allowed, the plan lives at
`.gobby/plans/<slug>.md`. That file is the canonical narrative authority; reference
its project-relative path in handoffs. When writes are unavailable, the planner
keeps the complete latest conversational draft in the existing session handoff
at compaction only when all rendered sections fit the shared 10,000 JSON-escaped
character cap:

- `current_state`: the full Markdown draft, including code fences.
- `key_decisions`: decisions and stage approvals.
- `notes`: unresolved questions.
- `next_steps`: the concrete continuation point.

If the complete draft cannot fit and writing is prohibited, surface the preservation
conflict before initiating compaction. Never truncate the draft or repeatedly submit
oversized content. Provider permissions also apply to working-context files. Keep those
in the agent workspace folder, not the checkout; committed plan artifacts stay under
`.gobby/plans/`.

The planner calls `set_handoff()` and the resumed session
consumes it with argumentless `get_handoff`. This staging state is not a second
plan format and has not passed deterministic validation. Do not create a
scratch store, draft-storage tool, autosave path, planning task, or indirect
MCP/agent write to evade provider permissions. Resolve material questions by
elicitation and retain the staged draft until writes become available.

Once permitted, materialize the entire staged draft to the canonical path and
use that file as the sole authority. The file-only `validate_plan(plan_file)`
gate runs after materialization and before any review or approval. Enhancement
and adversarial review are recommended optional stages; deterministic base
validation and explicit user approval remain mandatory before expansion. If
the user skips adversarial review, the coordinator uses
`derive_plan_handoff_manifest` and `apply_plan_handoff_manifest`, followed by
expansion-mode validation. It does not synthesize adversary evidence.

The team-planning runbook spawns the Plan Writer, Plan Enhancer, and Plan Adversary
as live seats. The interactive flow has no numbered review rounds: the Writer
drafts and presents the live Enhancer's edits, the Program Director disposes
each enhancer edit or puts the product decision to
Josh, the Writer edits, the Adversary reviews and converses with the Writer by
`send_message` to consensus, the Writer records one dated prose consensus
entry under `## V1 Plan Changelog`, and the Adversary then derives and applies
M1 from those bytes through `derive_plan_handoff_manifest` and
`apply_plan_handoff_manifest`, followed by expansion-mode validation; the
Writer commits the rendered bytes unchanged. Any edit after derivation
requires fresh hashes. The Program Director then reviews the stamped plan and
Josh approves it. Josh's approval gates expansion, not the manifest write:
the Adversary stamps M1 before approval, and nothing expands until Josh
approves the stamped bytes. The evidence-round
protocol in this contract serves the static-seat rounds.

Before review evidence is minted, the service runs the shared deterministic
validator against the exact captured snapshot bytes. Manifest-bearing plans use
blocking consumer coverage, matching CLI/MCP validation and the final expansion
recheck. Narrative drafts without manifests remain reviewable with advisory
consumer coverage. A failed check returns structured diagnostics and creates no
evidence row; correct edit Targets or the owning unchanged-consumer inventory
before preparing a new round.

Plan registration also waits for a real expansion root. `create_plan` requires
`root_task_ref` and generates the initial coverage manifest, so the coordinator
must not invent a planning task merely to register a draft. Manual expansion
registers against its real epic.

## Coverage Records

Leaves emit structured labels:

```text
covers:<plan-id>:<section-id>:<item-id>
```

Free-form `plan-ref:` labels are not honored; only structured `covers:` labels
are valid coverage signal.

## Retired Classification Escape Hatches

Grandfather and legacy classification escape hatches are retired. The typed
plan-coverage contract is the single routing source for plan expansion,
coverage evidence, and plan-kind interpretation.

No install-shared state file may override that contract. Reintroducing hidden
grandfather state or legacy classification files under `src/gobby/install/shared/`
is a contract violation and must fail pre-flight validation.

## Task Manifest

### Leaf Granularity

The plan author owns leaf sizing. Each deliverable must have one independently
verifiable outcome. Apply the Author and Constraints sections of
`gobby:references/plan/drafting.md` before review and after scope revisions.
More than 6 acceptance items, more than 6 distinct hand-maintained production
Target files, or 2 independently testable state machines/lifecycle owners
trigger a recorded **Granularity:** decision. These are qualitative inspection
triggers, not parser limits or runtime estimates. Independently closeable parts
must become separate deliverable sections even below those counts.

Preserve every acceptance obligation, give split items IDs under their new
owning sections, order shared Targets, and re-derive the manifest through the
normal approval path. Expansion preserves the 1:1 section/entry/leaf invariant;
it does not split a section. Deterministic validation checks grammar and
coverage, while authoring and qualitative review check atomicity. Optional
review does not exempt the author from the decomposition pass.

### Manifest Format

Implementation plans carry a single `## M1 Task Manifest` section at the end of
the document. The manifest is the typed bridge between the plan's deliverable
sections and the leaves the deterministic compiler emits at expansion time. The
section heading uses the canonical ID `M1` so it satisfies the section-ID
regex; `kind: manifest` exempts it from the `**Acceptance:**` requirement.

````markdown
## M1 Task Manifest
`kind: manifest`

```yaml
- title: <human-readable title>
  category: <code|config|docs|refactor|test>
  task_type: <feature|bug|chore|...>
  depends_on: [<section-id>, ...]
  validation_criteria: <one-line pass/fail>
  labels:
    - covers:<plan-id>:<section-id>:<item-id>
  implementation_domain: <backend|frontend|fullstack>  # required for code
  assigned_agent: <agent-name>  # optional privileged/manual override
  tdd: <true|false>
  source_section: <section-id>
```
````

Entry schema (one entry per `kind: deliverable` section):

| Field | Type | Notes |
| --- | --- | --- |
| `title` | str | Human-readable title for the synthesized leaf |
| `category` | enum | One of the development-forward categories: `code`, `config`, `docs`, `refactor`, `test` |
| `task_type` | enum | Task-type tag for the synthesized leaf |
| `depends_on` | list[str] | References `source_section` IDs of other manifest entries |
| `validation_criteria` | str | One-line pass/fail |
| `labels` | list[str] | Exactly one `covers:<plan-id>:<section-id>:<item-id>` label per acceptance item in the source section |
| `implementation_domain` | enum\|null | Required for `category: code`; one of `backend`, `frontend`, `fullstack` |
| `assigned_agent` | str\|null | Optional privileged/manual route override |
| `tdd` | bool | True adds `test-driven-development`, `tdd:required`, and TDD evidence criteria on the leaf |
| `source_section` | str | Must reference a `kind: deliverable` section ID |

`depends_on` values name leaf deliverable dependencies by manifest
`source_section` ID. They must resolve to another manifest entry. Phase IDs
such as `P0` are invalid because phases are not implementation leaves.

### Phase Sub-Epic Titles

For multi-phase Plan-Coverage expansion, compiled `phases[].title` values and
created phase sub-epic titles preserve the canonical marker in the exact format
`P<N>: <parsed title>`. The stable phase ID remains `phase-p<N>`. The visible
marker does not add a task label; generated phase sub-epics retain only their
existing expansion provenance label. This applies to future compilation and
apply runs without backfilling existing task trees.

A phase heading may end with `(#N)` to declare the task its phase sub-epic is
created under: `## P1: Node hook ingress (#24150)`. Compilation strips the
marker from the phase title and records it as `phases[].root_task_ref`. A
multi-phase apply creates that phase sub-epic with task `#N` as its parent
instead of the expansion root, and gives `#N` a `blocked-by` edge on the
sub-epic. The expansion root keeps its own edge on every sub-epic. Apply locks
declared roots after the phase epics and before the root, and fails when the
project has no task `#N`. In a multi-phase plan, compilation drops a phase's
declared root from the `(depends: #N)` refs of that phase's leaves: the root
already waits on the sub-epic, so a leaf blocked by it would be a cycle. A
reused phase sub-epic keeps its existing parent. A single-phase plan creates no
phase sub-epic, so a declared root there has no effect and its leaves keep every
`#N` blocker.

### Category/TDD Policy

The single category policy is:

- `code` entries must include `implementation_domain`. Expansion selects the
  unique enabled spawn definition whose `task_categories` includes the entry's
  category and whose `implementation_domains` is empty or includes its code
  domain. Explicit privileged/manual overrides remain available. Missing or
  ambiguous matches leave the task unassigned with an Agent Selection diagnostic.
- The manifest emitter derives `implementation_domain` from Targets paths.
  `web/` and `crates/gclient/` are frontend. `src/gobby/` and every other
  `crates/` path are backend. The root `Cargo.toml` and `Cargo.lock` carry no
  signal, because every shipped crate change lists them for its version bump.
  Targets of both kinds make `fullstack`. Keyword signals decide only when no
  Target classifies. Non-code entries carry no `implementation_domain`; a
  `category: test` entry uses its declared category route whatever its Targets.
- `code` and `config` are TDD-eligible. Manifest entries for these categories
  may set `tdd: true`, which makes expansion emit one implementation leaf with
  `additional_skills: ["test-driven-development"]`, label `tdd:required`, and
  validation criteria requiring red, green, refactor/final-green, exact command,
  and test-quality audit evidence.
- `test`, `refactor`, and `docs` are not TDD-eligible. Manifest entries for
  these categories must use `tdd: false`.
- `research`, `planning`, and `manual` are valid direct task categories, but
  expansion manifests reject them.
- `category: test` is valid for standalone test infrastructure,
  characterization, parity, or regression suites that are deliverables in
  their own right. These entries expand as single tasks and must carry their
  own acceptance criteria.
- Filler tasks such as "write tests for X" are rejected when they duplicate
  TDD work required on a `code` or `config` deliverable.

### Parser-Enforced Invariants

When the manifest is present, these invariants are checked regardless of mode:

- Schema-check every entry against the table above.
- Reject `category: code` without `implementation_domain`.
- Reject `tdd: true` unless the entry category is `code` or `config`.
- Every `kind: deliverable` section has exactly one manifest entry referencing
  it via `source_section` (1:1 invariant).
- Every `depends_on` value resolves to another manifest entry's
  `source_section` ID.
- Every `covers:` label resolves to a real acceptance item under the entry's
  `source_section`.
- No orphan manifest entries — every entry's `source_section` resolves to a
  real deliverable section.

A malformed manifest fails the parser in any mode. Only the missing-manifest
behavior differs by mode.

### Parser Modes

`gobby.plans.parser.parse_plan` accepts a `parse_mode` parameter that selects
validation strictness:

| Mode | Manifest | Used by | Behavior |
| --- | --- | --- | --- |
| `parse_mode="draft"` | optional | `validate_plan_file` (file-only planner gate run after materialization and before every review round); interactive canonical plans; `gobby plan coverage` against drafts | Manifest tolerated absent. If present, schema and 1:1 invariants still apply — a malformed draft manifest still fails. |
| `parse_mode="expansion"` | required | `gobby expand` deterministic compile path; adversary/coordinator post-approval self-check | Raises `PlanParseError("missing manifest")` if the section is absent or any deliverable has no entry. |
| `parse_mode="strict"` (default) | required | callers that want full validation regardless of context | Same strict invariants as `expansion`; default so any caller that omits `parse_mode` keeps full validation. |

The deadlock between "review the plan" and "manifest must exist" is resolved by
construction: after materialization, the planner-side `validate_plan_file` gate
parses in `draft` mode before each review round. The adversary then
runs qualitative review without re-parsing and, on clean review, returns exact
server-derived routing decisions and manifest entries without editing the plan.
After user acceptance, the coordinator applies those entries through
`apply_plan_review_manifest`; that apply re-derives and expansion-parses before
its atomic write. Downstream `gobby expand` parses the now-manifest-bearing plan
in `expansion` mode. A staged conversational draft cannot enter this sequence.

### Manifest-on-Approval Contract

First drafts are narrative-only. An approving `plan-adversary` review
returns server-derived manifest entries; the coordinator writes
`## M1 Task Manifest` through the review-evidence apply path. When the user
skips that optional review, the interactive coordinator uses the explicit
human-handoff derive/apply path after base validation and user approval. If the
planning agent already supplied complete category and implementation-domain
decisions, preserve them. The deterministic manifest emitter is fallback only
for missing manifests or legacy drafts where planning agents did not assign
enough category/domain data.

Sequence on clean review (no blocking findings):

1. The adversary returns `verdict: approved` with exact server-derived routing
   decisions, manifest entries, and coverage attestation. It does not edit the
   plan.
2. After the user accepts the result, the coordinator calls
   `apply_plan_review_manifest` with that complete approval payload.
3. The apply path re-derives the manifest, verifies evidence and source
   freshness, expansion-parses the rendered plan, and writes atomically.
4. If apply returns typed diagnostics, preserve them and leave the plan
   unchanged. Do not hand-edit a manifest or synthesize review evidence; repair
   through a fresh review round.
5. After apply succeeds, the coordinator runs expansion-mode validation before
   expansion.

On rejection rounds the adversary MUST NOT edit the plan file — plan edits
between rounds are the parent planner's responsibility. Findings are recorded in
`## V1 Plan Changelog` by the coordinator via the `append_plan_changelog_round`
gobby-plans tool, which renders the canonical round fence daemon-side and
atomically inserts the round entry (prose + fence) at the end of the changelog;
coordinators never hand-edit round fences.

Repair-class findings (`traceability`, `bad-sequencing`, `weak-testability`,
and `gobby-format`, per the category matrix in `gobby:references/plan/review.md`) may carry typed
`repairs` — `add_targets`, `add_dependency`, or `add_acceptance` payloads whose
every `section_id` comes from the evidence manifest. Those repairs are payload,
never writes: the adversary only returns them, and the coordinator's
`apply_plan_review_repairs` gobby-plans tool is the sole writer. It runs only
after the interactive vote and only on a finalized `needs_review` checkpoint,
so the checkpoint records the reviewed artifact and the next round's snapshot
records the repaired one. The tool is idempotent and all-or-nothing — repairs
already present are skipped, a repair that would leave the plan unparseable or
change an unrepaired section's hash fails with `invalid_repair` and leaves the
file untouched — and it returns the unified diff with the plan hashes before
and after. Design-class findings stay prose; the planner owns those edits.

### Enhancement And Over-Engineering Vocabulary

A constructive `plan-enhancer` pass is recommended and optional for interactive
planning. It loads `gobby:references/plan/enhancement.md` and `proportionality` and
emits ranked Better/Bigger suggestions. The enhancer is advisory only: it never
approves, rejects, edits the plan file, or writes the manifest. Fold-ins are the
planner's or coordinator's responsibility. When adversarial review is selected,
every accepted enhancement still passes that review. The enhancer never owns
the manifest.

The adversary's review vocabulary gains an `over-engineering` dimension, scored
against the shared `proportionality` justification test: flag mechanism with no
concrete consumer or stated requirement in the work under review (speculative
abstraction, a subsystem where a function would do, single-value config or
flags, indirection without payoff) and name the simpler alternative. Size,
ambition, and large-but-justified epics are never findings on their own.
Structural over-engineering is `blocking` ("simplify before expansion");
ceremony is a `nit`. This dimension only *adds* to review — when selected, the
adversary keeps sole qualitative-review authority and its write-scope
invariant. Base validation and user approval remain separate mandatory gates.

## Review Severity and Approval

A plan with any unresolved question may not be stamped, approved or expanded.
An Open Questions section, TBD or to-decide markers, an unchosen either/or, and
a choice left to the implementer are blocking findings. Resolve the decisions
in the plan text before review; optional review never waives this requirement.

The adversary rejects the plan and bounces it to the writer. The writer sends
each open question to the operator as a decision with options and a
recommendation, following the project's operator communication route. After
the operator answers, the writer resolves every question in the plan text.
The adversary re-reviews the corrected plan and only then reaches consensus
and stamps it. A prior consensus or manifest does not waive this requirement.

The active plan-review protocol uses `blocking` and `nit`. A blocking finding
names a concrete violated obligation and a repair; it must be resolved before
approval. A nit is cosmetic or advisory and does not block approval. Every finding
still receives an explicit disposition and remains in the canonical round result.

This restores the baseline protocol explicitly approved in task #19368 (commit
`a2b779f60f`), which removed the convergence experiment's four-severity quality
ledger. The earlier four-severity text survived that cleanup in this contract;
it does not define an additional runtime ledger or an alternate wire schema.
`gobby.plans.review_findings.FINDING_SEVERITIES` and the registered finding schema
carry the two supported values. Regardless of optional review, explicit user
approval remains mandatory before expansion.

## Coverage CLI

```bash
gobby plan coverage \
  --plan <path> \
  --plan-id <id> \
  --plan-hash <sha256> \
  --task-tree <db|matrix-file> \
  [--root-task <ref>] \
  [--project-id <id>] \
  [--matrix-file <path>] \
  [--evidence <kind>] \
  [--manifest <path>] \
  [--regenerate]
```

Required flags: `--plan`, `--plan-id`, `--plan-hash`, `--task-tree`.

Optional flags: `--root-task`, `--project-id`, `--matrix-file`, `--evidence`,
`--manifest`, `--regenerate`.

Task-tree modes:

- `db` reads the live task database. It requires `--root-task <ref>` and
  `--project-id <uuid>` and evaluates tasks in that root's scoped tree plus
  every project task carrying a `covers:<plan-id>:...` label, so leaves
  re-parented under another epic still count.
- `matrix-file` reads `--matrix-file <path>`. The file is a YAML or JSON
  coverage matrix with a `header` (including the current `plan_hash`) and
  `rows`; do not pass DB-only root or project scope flags in this mode.

Both modes write the canonical coverage manifest, either to `--manifest` or
under `.gobby/plans/coverage/<project>/<root>/<plan>.coverage.yaml`, print that
path, and use the exit-code contract below. `jsonl` and arbitrary path values
are not task-tree modes; task JSONL is export material, not coverage input.

Read role for `db` mode. A developer seat's login holds the sanctioned read
role `gobby_gcode_capability`. That role has `SELECT` on `tasks` and
`task_dependencies` and nothing else, with no write grant. Row-level security
(migration 490) narrows it to the seat's current project:

- `tasks` rows where `project_id = gobby_agent_auth.current_project_id()`.
- `task_dependencies` rows whose dependent task is in that project.

Coverage loads only the project's task set and its blocker edges, so this grant
covers what coverage reads and nothing more. The narrower `current_project_id()`
is deliberate: coverage evaluates one project, and the wider
`current_read_code_project_ids()` set used by the code-index policies is not
needed. A seat asking for another project's tasks gets no rows, so coverage
reports those rows as uncovered; it does not read them. The daemon role and the
existing read roles keep their grants.

Exit codes: `0`, `2`, `3`, `4`, `5`, `6`, `7`, `8`.

Evidence kinds: `commits | task-diff | worktree-diff | coverage-matrix | none`.

## Plan Storage

The `plans` table is the authoritative registry of plan state. The file system
holds plan markdown content; `gobby-plans` MCP tools and the `gobby plans` CLI
are the read/write surfaces for plan metadata. Each row carries:

- `plan_id` — stable identifier matching the plan filename stem.
- `project_id` — owning project UUID.
- `root_task_ref` — the epic seq_num as a string.
- `plan_path` — path relative to the project root.
- `plan_hash` — sha256 of the current plan file content.
- `plan_kind` — one of `implementation`, `strategy`.
- `state` — one of `active`, `archived`.

Registration begins only when a real implementation root exists. The
`gobby-plans:create_plan` surface requires that `root_task_ref` and generates
the initial coverage manifest. Drafting and review therefore create no
synthetic planning task or registry row; the canonical file remains the sole
plan authority until manual expansion supplies the real root.

`plan_kind` controls how the plan participates in coverage verification:

- `implementation` — parsed in strict mode; every active entry MUST have a
  generated manifest at the canonical scoped path, the manifest's `plan_hash`
  MUST match the on-disk plan, and every row MUST resolve to
  `status: covered`. This is the default for new epic plans.
- `strategy` — parsed in permissive mode (canonical headings without `kind:`
  default to `framing`). No manifest is required or permitted; manifests
  pointing at strategy entries fail orphan detection.

Plan archive is system-managed: archiving flips `state` to `archived`, moves
the plan file to `.gobby/plans/completed/`, records `archived_at`, and removes
the managed coverage manifest.

### Linked Checkouts

A project can have several checkouts on one machine: the primary checkout and
registered linked worktrees or clone overlays. Each has its own plan file and
its own coverage manifest.

- `gobby-plans:update_plan_hash` and `gobby-plans:regenerate_coverage_manifest`
  act on the checkout they name. The default is the primary checkout. A linked
  checkout must be one that `resolve_operation_root` accepts for the plan's
  project on this machine. An unregistered path, or a checkout of another
  project, is refused with `invalid_project`, and nothing is read or written.
- The manifest is written under the checkout that was read, at the canonical
  scoped path. A refresh from a linked checkout does not touch the primary
  checkout's manifest or plan file. `update_plan_hash` writes a manifest only
  when that checkout's plan hash differs from the registry. When the hashes
  already match it changes nothing, and `regenerate_coverage_manifest` writes
  the named checkout's manifest.
- The `plans` row is one per project and plan, not one per checkout. Its
  `plan_hash` is the hash of the checkout that `update_plan_hash` refreshed
  last. A linked refresh therefore moves the registry hash that every checkout
  sees, and the primary checkout's record can change to a branch hash. This is
  the accepted behaviour, for three reasons:
  - Each consumer of the registry hash checks it against the file of the
    checkout it reads, and fails closed on a mismatch. Coverage evaluation
    raises `StaleHashError` when the supplied hash does not match the parsed
    file. Expansion QA reports plan-hash drift. Neither passes against another
    checkout's file.
  - A linked refresh rewrites no primary file and no primary manifest.
  - The primary checkout recovers by refreshing itself: `update_plan_hash` with
    the primary checkout restores the registry hash to the primary's file.

  Until that refresh runs, primary-checkout operations that read the registry
  hash are refused with a freshness mismatch. They are not silently satisfied.
  A per-checkout registry row would change the `plans` identity and the
  expansion authority that this contract defines. That is a separate contract
  change, not part of linked-checkout support.

## Re-expansion Reconciliation

Re-running expansion apply on an epic that already has output reconciles the
new manifest with that output when every leaf in both specs carries
`source_section_id`. Apply does not refuse, reset, or duplicate those leaves.
Specs with no section identity keep the previous refusal: reset the output
before applying, which still refuses closed, claimed, committed, or in-progress
targets.

Reconciliation records a `reconciliation` checkpoint on the new run.
Classification reads closure, claim, commit, and escalation metadata with
`SELECT … FOR UPDATE` on the apply transaction.
A reuse write runs in that same transaction, so the row lock is held until
commit. A claim or close that commits first leaves the leaf untouched or
preserved. A reuse that commits first is what a later claim or close observes.

- **Preserve.** Any closed prior leaf whose section remains is that
  section's leaf, except one closed as moot. Apply does not reopen it,
  edit it, or create another leaf for the section. Coverage QA counts the
  preserved leaf when its `covers:` label still matches the section.
- **Reuse.** An open prior leaf that is unclaimed, has no linked commits, and
  is not escalated is updated in place when the section text changes. No second
  task is created.
  Its labels are the same set a newly created leaf would receive, including
  `parallel:<execution_group>` when the section names one.
- **Create.** A section new to the manifest gets a new leaf. Dependency edges
  in the new spec are wired to preserved and reused leaves as well as to new
  ones. A phase epic created by the prior run is reused when that phase remains.
  When the amended spec places a new leaf or a reused open leaf under a
  closed-done phase epic, apply reopens that epic in the same transaction
  before the child is written. A phase whose leaves stay preserved is not
  reopened. A section that moves to another phase keeps its current parent;
  apply does not change `parent_task_id`. The destination phase epic may gain
  a blocker edge on that leaf.
- **Report.** A prior leaf whose section was removed is listed under `removed`
  and left in place, including when it is closed. An open leaf that is claimed,
  has linked commits, or is escalated is listed under `untouched` and is not
  reset, reassigned, or edited.
  Outgoing blockers of preserved and untouched leaves stay as they are. A spec
  edge that would add one is listed under `skipped_edges` and is not written.
  New and reused leaves may still depend on those leaves. Closed moot
  leaves are not matches; a later apply may create a new leaf for that section.
  Coverage QA ignores their covers labels for both matching and invalid-label checks.
  A placeholder deferral is reused when the prior run's `deferral_task_map`
  still names a live task, so a second holder is not created. A reused open
  holder gains the amended spec's blocker edges; its text is not refreshed.
  A placeholder whose section
  is no longer deferred is listed under `removed` and left in place.

## Table-Row Decomposition

Any `deliverable` section whose body uses a markdown table to enumerate work
items MUST emit one acceptance item per table data row with stable IDs.
Plan-adversary qualitatively rejects deliverables that enumerate work in tables
without per-row acceptance items. This rule closes the #12725 missing-section
failure mode for future plans.
