Plan artifact: `.gobby/plans/native-config-schema-27164.md`

# Native runtime config registry and contract generator (#27164)

**Plan ID:** native-config-schema-27164

Status: narrative draft, revision 3, 2026-12-24 (static reader 23379's
review B1 to B3, N1 and N2 applied). No manifest. Josh answered
the five J1 decisions on 2026-12-24 (relayed by COORD 23332), and the text
follows those answers. Base validation status is in V1. Expansion waits on
COORD's review.

## C1: Context
`kind: framing`

Task #27164 (parent #21542, blocks #26055 S3-DELETE). Operator, 2026-12-23:
"Nothing is being left to python after the port, so python config won't be
canonical at the conclusion". Constraints relayed by COORD from Josh:

- Nothing is left to Python after the port.
- No new native dependency on the Python worker.
- Limits are config keys.

Observed today (base `27f6bffac0`):

- The canonical registry is `src/gobby/config/registry.py::CONFIG_REGISTRY`.
  `_build_registry` walks the pydantic model tree under
  `src/gobby/config/app.py::DaemonConfig` (`_walk_daemon_model`) and applies
  the policy tables in the same file: `_RESTART_PATHS`, `_RESTART_PREFIXES`,
  `_RESTART_NESTED_PATHS`, `_MANAGED_EMBEDDING_PATHS`,
  `_SECRET_REFERENCE_PATHS`, `_MACHINE_EXPORT_KEYS`, `_MAPPING_PATTERNS`,
  `_supplemental_key_specs`, `_REMOVED_STORED_KEYS`,
  `_REMOVED_STORED_SECTIONS` and `BOOTSTRAP_RUNTIME_PATHS`.
  `ConfigRegistry._validate` enforces the registry invariants.
- `scripts/generate_runtime_config_contract.py` writes four artifacts:
  1. `crates/gcore/assets/config/runtime_config_contract.json` (231 KB):
     532 exact keys, 10 patterns, the codec block and `removedKeys`. It is
     rendered by `render_contract` (`json.dumps(indent=2, sort_keys=True,
     ensure_ascii=False)` plus a newline). Each entry carries `type`,
     `namespace`, `secrecy`, `visibility`, `activation`, `machineExport`,
     `default`, `description`, `pattern`, `fields`, `daemonKey` and
     `identityField`.
  2. `crates/gruntime/assets/runtime_config_validation.json` (349 KB):
     `pydantic`, `pydanticCore`, 545 `specs` (the 542 contract entries plus 3
     restricted keys: `ai.embeddings.completed_switch`,
     `ai.embeddings.switch_run` and
     `mcp.tool_embeddings.scoped_payload_version`), `candidate` (the whole
     `DaemonConfig` core schema) and `functions` (88 validator IDs). Each spec
     is the pydantic-core schema serialized by `CarrierSerializer`.
     `render_validation_carrier` writes one compact spec per line.
  3. `crates/gcore/src/config/tests/fixtures/contract_policy_vectors.json`
     (115 KB). These are Python's own answers for activation, export, public
     projection, identity field and removed status for every probe key
     (`build_policy_vectors`).
  4. `web/src/api/runtimeConfigCodecVectors.gen.ts`
     (`DYNAMIC_SEGMENT_CODEC_VECTORS` and
     `INVALID_DYNAMIC_SEGMENT_TEXT_VECTORS` from
     `src/gobby/config/registry_key_encoding.py`).
- Native consumers:
  - `crates/gcore/src/config/runtime_contract.rs::CONTRACT_JSON`
    `include_str!`s artifact 1. So do `crates/gai/src/config/snapshot.rs`,
    `crates/gcore/tests/tool_results_config.rs` and
    `crates/gcore/src/config/tests/runtime_contract.rs`.
    `crates/gdaemon/tests/http_replay/corpus_startup.rs` reads it.
  - `crates/gruntime/src/validation/mod.rs::CARRIER` `include_str!`s
    artifact 2 and interprets the pydantic-core dialect natively.
    `crates/gruntime/src/validation/ports/` holds 1,615 lines of hand ports,
    looked up by validator ID (`ports::lookup` and the per-file `lookup`
    functions).
  - `crates/gcore/src/config/tests/runtime_contract.rs` (`typed_contract`)
    replays artifact 3. `web/src/api/__tests__/runtimeConfigSegments.test.ts`
    imports artifact 4.
- Python drift tests:
  - `tests/config/test_runtime_config_contract.py` regenerates all four
    artifacts and byte-compares them, and pins several per-key behaviors.
  - `tests/config/test_config_authority_audit.py::test_cross_language_registry_coverage`
    regenerates the contract and pins Rust and web test names.
  - `tests/config/test_config_validation_corpus.py` and
    `tests/config/test_candidate_validation_corpus.py` record Python's
    validation answers into `crates/gruntime/tests/fixtures/config_validation_corpus.json`,
    `casefold_python.json` and `candidate_validation_corpus.json`. gruntime
    replays those fixtures (`crates/gruntime/tests/validation.rs`,
    `crates/gruntime/tests/candidate.rs`).
- Plan lint: `src/gobby/plans/semantic_lint.py::_CONFIG_DERIVED_CARRIERS` and
  `crates/gplans/src/semantic_lint/ordering.rs::CONFIG_DERIVED_CARRIERS`
  require the contract as a carrier for any `.py` under `src/gobby/config/`
  (`docs/contracts/plan-coverage.md`, derived-carriers table).
- One native limit is held out of the registry:
  `crates/gcore/src/config/plan_file_limit.rs` (`KEY` =
  `gobby-tasks.plan_file_max_bytes`, `DEFAULT` 8 MiB, `MINIMUM` 1, `MAXIMUM`
  64 MiB). Its doc comment defers admission to S3-DELETE "after the last
  Python reader that refuses unknown shared configuration keys is withdrawn".
  `crates/gcore/src/config/tests/runtime_contract.rs::plan_file_limit_is_dormant_until_python_config_readers_are_withdrawn`
  pins the dormancy.
- Port checkpoints: S3-FREEZE is #26051 ("Re-record every Python-produced
  oracle at the 0.9.0 head ... and freeze them as the contract").
  CP-PREDELETE-CUT is #26054 (the live daemon runs without Python). S3-DELETE
  is #26055. Its brief covers only the schema catalog manifest generator, and
  it already lists #27164 as a blocker.

## C2: Decision record and constraints
`kind: framing`

D1. **Registry home.** The canonical source is one hand-maintained data file,
`crates/gcore/assets/config/runtime_config_registry.json`, with one entry per
line. Each entry merges the contract entry and the carrier spec for one key or
pattern. The top-level members are:

- `version`
- `codec`, holding `safe`, `vectors` and `invalid`
- `invalidText`, holding rows of UTF-16 code units
- `removedKeys`
- `bootstrapPaths`
- `candidate`
- `pydantic` and `pydanticCore`

The generator derives `namespace`, `placeholders` and the `functions`
inventory and does not store them.

Rejected alternatives, with reasons:

- *Rust code tables.* 542 entries with nested schema trees would need about 30
  files to stay under the 1,000-line ceiling and recompile on every
  description edit. Data files are exempt from the ceiling, and a one-line
  entry keeps diffs per key, as the carrier already does.
- *Promote the two existing artifacts to hand-maintained sources.* That keeps
  two copies of activation, visibility, secrecy and default per key, so one
  fact would have two sources.
- *A new native schema dialect.* gruntime already interprets the pydantic-core
  dialect and reproduces pydantic's error messages byte for byte, and clients
  and recorded corpora depend on those messages. A new dialect would rewrite a
  proven interpreter for no behavior gain.
- *YAML or TOML.* TOML has no null, and nullable defaults exist. JSON needs no
  new dependency.

D2. **Generator.** The generator is a Rust integration test in gcore:
`crates/gcore/tests/runtime_config_registry.rs` with modules under
`crates/gcore/tests/runtime_config_registry/`.

- It follows the `UPDATE_GCORE_SCHEMA_MANIFEST` precedent in
  `crates/gcore/tests/catalog_manifest_freshness.rs`.
- Without `UPDATE_GCORE_CONFIG_REGISTRY` it byte-compares the outputs. With
  the variable set it rewrites them and puts the registry file in canonical
  form.
- Runtime consumers keep `include_str!` of the generated artifacts, so no
  runtime code path changes.
- The artifacts stay where they are, so no consumer path moves. The generator
  writes the gruntime carrier through a workspace-relative path, as
  `crates/gcore/src/ai/tests.rs` already reads workspace paths.

D3. **Validator IDs** stay the existing strings, such as
`gobby.config.ai.AIConfig.validate_model_metadata_aliases`, as opaque stable
identifiers (J1 answer 4: no rename now).

- About 416 of them appear inside the frozen
  `crates/gruntime/tests/fixtures/config_validation_corpus.json`. Renaming
  them would edit a frozen oracle and buy no behavior.
- A validator added after P2 takes a new ID of the same dotted shape that
  names its namespace and purpose. Its port is added to
  `crates/gruntime/src/validation/ports/`.

D4. **Lockstep window.** From 1.1 until 2.1, the registry file is canonical
and the Python models still feed the live Python worker. So a config change
edits both the Python model and the registry entry.

- The Rust freshness test (Rust output equals the checked-in bytes) and the
  Python drift test (Python output equals the checked-in bytes) both hold at
  every commit. That makes the Python generator the running per-key parity
  oracle.
- The window ends at #26054. The live daemon then runs without Python, so no
  Python reader can refuse a key the native registry adds.
- Retiring the Python side any earlier is unsafe. The Python worker still
  starts before #26054 and refuses unknown stored keys.

D5. **Policy vectors and validation corpora** are re-recorded from Python at
the head by #26051 and frozen as the contract. Rust keeps replaying them.

- Keys added after the freeze have no Python answer, and none is needed.
- New native invariant tests cover every key: the registry invariants and the
  default-validates check in 1.1.

D6. **Limits are config keys.** Every native constant that stands in for a
config value is a registry key.

- The sweep found one such limit, `gobby-tasks.plan_file_max_bytes`. 1.4
  admits it through the normal lockstep path: a Python model field plus a
  registry entry, inside the window, so no Python reader refuses it.
- J1 answer 5: the key is public and live, with minimum 1 and no maximum. The
  compiled 64 MiB ceiling is removed.
- Native code reads its default from the contract. Its minimum lives only in
  the registry.
- Sweep evidence, run from the main checkout at `27f6bffac0`:
  `rg -o 'const [A-Z_]*KEY[A-Z_]*: &str = "<dotted key>"' crates` (excluding
  tests) found 55 native key constants. Each was compared against the contract
  exact keys, patterns and carrier specs, and 6 are absent:
  - four `ai.*.api_key` names in `crates/gcore/src/config/types.rs`
    (secret-reference names, not registry keys);
  - `databases.postgres.dsn` (bootstrap-owned);
  - `gobby-tasks.plan_file_max_bytes` (the one held-out limit).
- Native code that mirrors a registered key's default, such as
  `crates/gcore/src/config/regex_cap.rs::DEFAULT`, is already guarded by
  per-consumer tests. It is outside this plan.

D7. **Docs.** Descriptions live in registry entries. They project into the
contract, then into `GET /api/config/schema`, then into the settings UI. They
also project into the generated key reference page (1.2).

- `docs/guides/configuration.md` gains the authoring procedure.
- J1 answer 2: the registry generates a key-reference page,
  `docs/guides/configuration-keys.md` (deliverable 1.2). The native generator
  writes it, and a freshness test refuses a stale page, as for the contract and
  carrier.
- J1 answer 3: `docs/audits/configuration-audit.md` is kept, and its
  registration check is ported to Rust (2.1).

Constraints:

- Rule 16 holds; no bundled definition is named.
- Adding a public key changes the recorded contract corpora listed in memory
  e2c389d4. The changed files are:
  - `tests/contracts/http/config_schema.json` and `config_values.json`;
  - two lines of `tests/contracts/http/v2_digests.json`;
  - the v3 `a1_config_*` and `a1_publisher_*` cases;
  - the public-key count in
    `crates/gruntime/tests/config.rs::schema_serves_the_public_contract_projection`.

  Record these files with the existing recorders and never hand-edit them.
- Other sessions keep landing config keys while 1.1 is in flight. 1.1
  converts from the artifacts at its own base and rebases before landing. Any
  key that landed meanwhile shows up as a freshness failure, which is fixed by
  adding its entry.

## J1: Decisions (Josh, 2026-12-24)
`kind: framing`

Josh answered the five decisions on 2026-12-24, relayed by COORD 23332
(message 147f531f). Verbatim: "1. Now / 2. Yes. No cutting corners on
documentation / 3. Yes / 4. Not now / 5. Public, no max". The plan applies
them as follows:

1. **When the native registry lands: now.** P1 lands as soon as the plan is
   approved, with the lockstep window (D4) until #26054.
2. **Key-reference page: yes.** The registry generates
   `docs/guides/configuration-keys.md` (deliverable 1.2), with a freshness test
   and links from the configuration guide, the guides index and the config
   schema skill reference. This overrides the earlier recommendation of no
   page.
3. **Configuration audit page: kept.** `docs/audits/configuration-audit.md`
   stays, and its registration-claim check
   (`tests/config/test_config_authority_audit.py::test_audit_registration_claims_match_runtime_contract`)
   is ported to Rust in 2.1 (acceptance 2.1.5).
4. **Validator IDs: not renamed now.** The 88 IDs stay as opaque keys into the
   frozen corpus (D3).
5. **Plan-file limit: public, no maximum.** `gobby-tasks.plan_file_max_bytes`
   is public and live, with minimum 1 and no maximum (1.4). The compiled
   64 MiB ceiling is removed.

## P1: Native registry source while Python still runs
`kind: framing`

### 1.1 Native registry file and Rust generator for the contract and carrier [category: code]
`kind: deliverable`

Targets:
- `crates/gcore/assets/config/runtime_config_registry.json`
- `crates/gcore/tests/runtime_config_registry.rs`
- `crates/gcore/tests/runtime_config_registry/source.rs`
- `crates/gcore/tests/runtime_config_registry/render.rs`
- `crates/gcore/assets/config/runtime_config_contract.json::*` — scope-reason: rewritten by the native generator; its bytes must not change
- `crates/gruntime/assets/runtime_config_validation.json::*` — scope-reason: rewritten by the native generator; its bytes must not change
- `crates/gcore/src/config/runtime_contract.rs::*` — scope-reason: the module doc comment says the asset comes from the Python registry; it now names the native registry file
- `docs/guides/configuration.md`

**Research context:**

- Copied from C1:
  - The contract is built by
    `scripts/generate_runtime_config_contract.py::build_contract` from
    `CONFIG_REGISTRY.json_schema` over the public and machine visibilities.
    It is rendered by `render_contract`.
  - The carrier is built by `build_validation_carrier` and `_carrier_spec`
    (each spec: `key`, `pattern`, `visibility`, `activation`, `secrecy`,
    `sourcePath`, `placeholders`, `referenceFields`, `schema` and `fields`).
    It is rendered by `render_validation_carrier`, which writes the members
    in declaration order with one compact spec per line.
- Contract entry metadata comes from
  `src/gobby/config/registry.py::_schema_metadata`. `type` comes from
  `_json_type`, which maps `Literal` and `Enum` to their value type, a union
  to a deduplicated list, models and mappings to `object`, and sequences to
  `array`.
- Contract and carrier contain no bounds. Bounds (`ge` and `le`), patterns and
  validators live only in the carrier `schema` nodes.
- Converting the data (one time, not committed): build the registry file by
  merging, per key, the checked-in contract entry (or the restricted spec for
  the 3 carrier-only keys) with its carrier spec. Copy the top-level `codec`
  and `removedKeys` from the contract. Copy `candidate`, `pydantic` and
  `pydanticCore` from the carrier. Take `invalidText` from
  `registry_key_encoding.INVALID_DYNAMIC_SEGMENT_TEXT_VECTORS`, as rendered
  in the `.gen.ts`. Take `bootstrapPaths` from the sorted
  `BOOTSTRAP_RUNTIME_PATHS`. The converter is scratch tooling outside the
  repository. The proof is the freshness test, never the converter.
- Generator, new in `render.rs`:
  - The contract projection keeps entries whose visibility is public or
    machine, or which are machine-exported. It applies the
    `json_schema(MACHINE)` selection rule from
    `src/gobby/config/registry.py::ConfigRegistry.json_schema`.
  - It splits entries with a `pattern` into `patterns` and the rest into
    `exactKeys`. It drops the carrier-only members and serializes with sorted
    keys, two-space indent, UTF-8 without escaping, and a trailing newline.
  - The carrier projection emits every entry, restricted ones included, in
    Python declaration order. The registry keeps that order in a `seq` member,
    because `CONFIG_REGISTRY.specs` order is not key order. Each spec is
    rendered compactly, with `,`/`:` separators and no spaces.
  - `functions` is the sorted set of validator IDs reachable from the specs
    and `candidate`. The executor checks that this ordering reproduces the
    current 88-entry list byte for byte. If Python's order differs, the
    registry stores the inventory in Python's order and the invariant test
    asserts set equality with the reachable IDs.
- Invariants, new in `source.rs`. These are ported from
  `src/gobby/config/registry.py::ConfigRegistry._validate` and
  `_build_registry`:
  - exact keys are unique;
  - no exact key matches a pattern, and patterns do not overlap (port
    `_patterns_overlap`);
  - a restricted entry is never machine-exported;
  - a secret-bearing entry is never machine or machine-exported;
  - `payload` secrecy implies restricted;
  - a structured-reference entry has exactly one identity field;
  - no key or pattern matches a `bootstrapPaths` entry;
  - no registered key is a removed key or lies under a removed section;
  - each entry's `type` agrees with its schema's outer node kind;
  - every entry with a default validates that default against its own schema
    through `gobby_core` alone (structure and type only). Full validation
    stays in gruntime.
- Failure messages name the key and tell the author to edit
  `runtime_config_registry.json` and rerun with
  `UPDATE_GCORE_CONFIG_REGISTRY=1`.
- Guide: add the section "Defining a configuration key" to
  `docs/guides/configuration.md`, after "Reactive runtime configuration
  contract". It states:
  - the registry file is canonical;
  - the regeneration command;
  - the lockstep rule of D4 until #26054;
  - limits are keys (D6);
  - the corpora to re-record for a public key (C2 constraints).
- Rejected: generating at build time (`build.rs`). It hides artifact diffs
  from review and makes every crate build depend on the registry parse.
- Planned checks:
  `cargo nextest run -p gobby-core --test runtime_config_registry`, which
  passes, and with `UPDATE_GCORE_CONFIG_REGISTRY=1`, `git diff --exit-code`
  on both artifacts. Also
  `GOBBY_TEST_PROTECT=1 uv run --no-sync pytest tests/config/test_runtime_config_contract.py`,
  which still passes because the bytes are unchanged.

**Acceptance:**
- 1.1.1 - The registry file holds every contract entry and every carrier spec (545 entries) plus `codec`, `removedKeys`, `bootstrapPaths`, `candidate`, `pydantic` and `pydanticCore`. file: `crates/gcore/assets/config/runtime_config_registry.json`.
- 1.1.2 - The native contract projection equals the checked-in contract byte for byte. test: `crates/gcore/tests/runtime_config_registry.rs::generated_contract_matches_checked_in_bytes`.
- 1.1.3 - The native carrier projection equals the checked-in carrier byte for byte. test: `crates/gcore/tests/runtime_config_registry.rs::generated_validation_carrier_matches_checked_in_bytes`.
- 1.1.4 - The registry file is in canonical form, and the update mode rewrites the registry and both artifacts with no other change. test: `crates/gcore/tests/runtime_config_registry.rs::registry_source_is_canonical`.
- 1.1.5 - Every invariant listed above holds, and each one has a negative case that fails with a message naming the key. test: `crates/gcore/tests/runtime_config_registry.rs::registry_invariants_hold`.
- 1.1.6 - The configuration guide documents the authoring procedure and the lockstep rule. behavior: "Defining a configuration key" in `docs/guides/configuration.md`.

### 1.2 Generated configuration key reference page [category: code] (depends: 1.1)
`kind: deliverable`

Targets:
- `crates/gcore/tests/runtime_config_registry.rs`
- `crates/gcore/tests/runtime_config_registry/docs.rs`
- `docs/guides/configuration-keys.md`
- `docs/guides/configuration.md`
- `docs/guides/README.md`
- `docs/reference-audit/config.json::*` — scope-reason: the config capability's guide list gains the generated page and its two stable anchors
- `src/gobby/install/shared/skills/gobby/references/config/schema.md`

**Research context:**

- J1 answer 2 (Josh, verbatim): "Yes. No cutting corners on documentation".
  The registry generates a key-reference page, and the page is held to the
  same freshness rule as the contract and carrier.
- Copied from D1 and 1.1: the registry file
  `crates/gcore/assets/config/runtime_config_registry.json` is canonical. The
  native generator is the gcore integration test
  `crates/gcore/tests/runtime_config_registry.rs`. Without
  `UPDATE_GCORE_CONFIG_REGISTRY` it byte-compares its outputs, and with the
  variable set it rewrites them. 1.2 adds a third output, rendered by the new
  module `crates/gcore/tests/runtime_config_registry/docs.rs`. That keeps
  `render.rs` focused on the two runtime artifacts and each file under the
  ceiling.
- Page path: `docs/guides/configuration-keys.md`. There is no
  `docs/reference/` directory. Guides live under `docs/guides/`, which
  `docs/guides/README.md` indexes. The Python generator never writes the page,
  so the Python drift test is unaffected.
- Entries on the page: every entry in the contract projection (public,
  machine and machine-exported, as 1.1's contract projection selects them).
  The 3 restricted carrier-only keys are internal and are left out. The page
  documents no more than the checked-in contract already publishes.
- Page layout, rendered deterministically:
  - A title, `# Configuration key reference`, and an intro paragraph. The
    intro says the page is generated from
    `crates/gcore/assets/config/runtime_config_registry.json`, must not be
    edited by hand, and is regenerated with
    `UPDATE_GCORE_CONFIG_REGISTRY=1 cargo nextest run -p gobby-core --test runtime_config_registry`.
    It links to the configuration guide for sources, activation and the
    HTTP API.
  - `## Exact keys`, then one `### <namespace>` heading per namespace in
    sorted order. Under each heading is one table with the columns Key, Type,
    Default, Allowed values, Activation, Visibility and Description. Rows are
    sorted by key.
  - `## Key patterns`: one table with the columns Pattern, Placeholders, Type,
    Allowed values, Activation, Visibility and Description, sorted by pattern.
- Cell rules:
  - Key, pattern, type and default are code spans. The fence is one backtick
    longer than the longest backtick run in the value.
  - Default is the compact JSON of the entry's default. When the entry's
    secrecy is anything other than none, Default shows `(secret reference)`
    and no value. An entry without a default shows `(none)`.
  - Allowed values come from the carrier schema's outer node, after
    unwrapping the default and nullable wrappers:
    - a literal or enum node lists its values;
    - an int or float node shows its `ge`, `gt`, `le` and `lt` bounds;
    - a str node shows `min_length`, `max_length` and `pattern`;
    - a union joins its members' renderings with "or";
    - a nullable wrapper appends "or null";
    - a function validator adds "plus a custom validation rule" and never
      prints the validator ID;
    - an object entry lists its `fields` names;
    - any other node shows `—`.
  - The description is the entry's description, with newlines collapsed to
    spaces and `|` escaped as `\|`.
- Stable anchors: `#exact-keys` and `#key-patterns`. Namespace anchors change
  as namespaces are added, so links and the audit use only the two stable
  ones.
- Links and audits:
  - `docs/guides/configuration.md`: the "Defining a configuration key" section
    from 1.1 states that regeneration also writes the page. See Also gains
    `[configuration-keys.md](./configuration-keys.md)`.
  - `docs/guides/README.md` gains a table row for the page beside
    `configuration.md`.
  - `src/gobby/install/shared/skills/gobby/references/config/schema.md`
    links to `configuration-keys.md#exact-keys`. Its version goes from 1.0.0
    to 1.0.1 (rule 17, PATCH: wording only).
  - `tests/skills/reference_library_helpers.py::documentation_errors` refuses
    a skill-reference link to a guide or anchor that no audit lists. It also
    runs the local-link check over every audited guide. So
    `docs/reference-audit/config.json` adds the page under the config
    capability's `guides`, with anchors `exact-keys` and `key-patterns` and
    the existing evidence IDs.
- Lockstep (D4): while Python runs, a config change regenerates the page with
  the other outputs. The freshness test refuses a stale page, so a key added
  by another session shows up as a page diff.
- Rejected: a hand-written page (it goes stale), and documenting the
  restricted keys (they are internal and absent from the contract).
- **Granularity:** 7 targets. Two are generator test files, one is the
  generated page, and four are the links and audit entry that make the page
  reachable. They form one outcome: the page is useless unlinked, and a link
  without the page fails the reference-library audit. So this is one commit.
- Planned checks:
  - `cargo nextest run -p gobby-core --test runtime_config_registry`;
  - with `UPDATE_GCORE_CONFIG_REGISTRY=1`, `git diff --exit-code` on the page,
    the contract and the carrier;
  - `GOBBY_TEST_PROTECT=1 uv run --no-sync pytest tests/skills/test_reference_library.py -k test_reference_contract_3_2_1`.

**Acceptance:**
- 1.2.1 - The native generator writes the key reference page, and the checked-in page matches it byte for byte. test: `crates/gcore/tests/runtime_config_registry.rs::generated_key_reference_matches_checked_in_bytes`.
- 1.2.2 - Every contract exact key and pattern has exactly one row, no restricted key appears, and no secret-bearing entry prints a default value. test: `crates/gcore/tests/runtime_config_registry.rs::key_reference_covers_the_contract_projection`.
- 1.2.3 - The allowed-values and escaping rules render correctly for synthetic entries covering each schema node kind, a backtick in a value and a `|` in a description. test: `crates/gcore/tests/runtime_config_registry.rs::key_reference_cells_render_each_node_kind`.
- 1.2.4 - The configuration guide, the guides index and the config schema skill reference link to the page, and the reference-library audit accepts the links and anchors. test: `tests/skills/test_reference_library.py::test_reference_contract_3_2_1`.

### 1.3 Plan lint names the native registry as a derived carrier [category: code] (depends: 1.2)
`kind: deliverable`

Targets:
- `crates/gplans/src/semantic_lint/ordering.rs::CONFIG_DERIVED_CARRIERS`
- `crates/gplans/tests/semantic_lint_ordering.rs::*` — scope-reason: the carriers-config-triggers fixtures and expectations gain the registry rows
- `docs/contracts/plan-coverage.md`

**Research context:**

- `crates/gplans/src/semantic_lint/ordering.rs` (the trigger at about line
  225) returns its carrier set for any `.py` under `src/gobby/config/`. The
  set holds only the contract. The Python lint
  (`src/gobby/plans/semantic_lint.py`, about line 831) has the same rule.
- The Python lint stays unchanged. It is 997 lines, at the production
  ceiling, and #26055 deletes it. Splitting a retiring file would be
  mechanism with no consumer. In the window, the native lint carries the
  rule, and 1.1's freshness test independently refuses any Python config
  edit that leaves the registry stale.
- Change the native lint so that:
  - a `src/gobby/config/*.py` Target requires
    `crates/gcore/assets/config/runtime_config_registry.json` and the
    contract (the lockstep window);
  - a Target on the registry file requires the contract,
    `crates/gruntime/assets/runtime_config_validation.json` and the key
    reference page `docs/guides/configuration-keys.md` (from 1.2).
- Add both rows to the derived-carriers table in
  `docs/contracts/plan-coverage.md`.
- 2.2 later removes the native Python-config row.

**Acceptance:**
- 1.3.1 - A Target on a `src/gobby/config/` Python file without the registry file as a carrier is refused by the native lint. test: `crates/gplans/tests/semantic_lint_ordering.rs::carriers_config_triggers`.
- 1.3.2 - A Target on the registry file without all three generated outputs (contract, carrier and key reference page) is refused by the native lint. test: `crates/gplans/tests/semantic_lint_ordering.rs::carriers_registry_triggers`.
- 1.3.3 - The derived-carriers table lists both rows. behavior: "derived-carriers" table in `docs/contracts/plan-coverage.md`.

### 1.4 Admit the plan-file byte limit as a registry key [category: code] (depends: 1.3)
`kind: deliverable`

Targets:
- `src/gobby/config/tasks.py::GobbyTasksConfig`
- `crates/gcore/assets/config/runtime_config_registry.json`
- `crates/gcore/assets/config/runtime_config_contract.json::*` — scope-reason: regenerated with the new key
- `crates/gruntime/assets/runtime_config_validation.json::*` — scope-reason: regenerated with the new key
- `docs/guides/configuration-keys.md`
- `crates/gcore/src/config/tests/fixtures/contract_policy_vectors.json::*` — scope-reason: regenerated by the Python generator with the new key
- `crates/gcore/src/config/plan_file_limit.rs::*` — scope-reason: the doc comment, `DEFAULT`, `MINIMUM` and `MAXIMUM` go (J1 answer 5 removes the ceiling), and `effective` reads the contract default
- `crates/gcore/src/config/tests/runtime_contract.rs::*` — scope-reason: the dormancy test becomes the registered-key test
- `crates/gruntime/src/validation/plan_file_limit_tests.rs::*` — scope-reason: the dormant-key tests become registered-key tests
- `crates/gruntime/tests/config_write.rs::dormant_plan_limit_refuses_mixed_patch_atomically`
- `crates/gruntime/tests/config.rs::schema_serves_the_public_contract_projection`
- `tests/config/test_tasks.py::*` — scope-reason: adds the default and bounds cases for the new field
- `tests/contracts/http/config_schema.json::*` — scope-reason: re-recorded with the new public key
- `tests/contracts/http/config_values.json::*` — scope-reason: re-recorded with the new public key
- `tests/contracts/http/v2_digests.json::*` — scope-reason: the two digest lines of the re-recorded config corpora
- `tests/contracts/v3/a1_config_schema_ok.json::*` — scope-reason: re-recorded with the new public key
- `tests/contracts/v3/a1_config_values_ok.json::*` — scope-reason: re-recorded with the new public key
- `tests/contracts/v3/a1_config_mcp_get_config_schema.json::*` — scope-reason: re-recorded with the new public key
- `tests/contracts/v3/a1_config_mcp_get_config_values.json::*` — scope-reason: re-recorded with the new public key
- `tests/contracts/v3/a1_publisher_empty_store_ok.json::*` — scope-reason: re-recorded with the new public key
- `tests/contracts/v3/a1_publisher_removed_key_dropped.json::*` — scope-reason: re-recorded with the new public key
- `tests/contracts/v3/a1_publisher_restart_key_ok.json::*` — scope-reason: re-recorded with the new public key
- `tests/contracts/v3/a1_publisher_stored_revision_ok.json::*` — scope-reason: re-recorded with the new public key
- `tests/contracts/v3/a1_publisher_stored_value_ok.json::*` — scope-reason: re-recorded with the new public key
- `crates/gruntime/tests/fixtures/config_validation_corpus.json::*` — scope-reason: re-recorded by its Python recorder with the new key
- `crates/gruntime/tests/fixtures/candidate_validation_corpus.json::*` — scope-reason: re-recorded by its Python recorder with the new key

Consumers unchanged:
- `crates/gtasks/src/mcp/ops_plan.rs` — no-edit-reason: calls `plan_file_limit::effective` with the active value, and the signature is unchanged.
- `crates/gtasks/tests/plan_file_route.rs` — no-edit-reason: uses only `plan_file_limit::KEY`, which is unchanged.
- `src/gobby/config/app.py` — no-edit-reason: `DaemonConfig.gobby_tasks` already nests `GobbyTasksConfig`, and a new field needs no change there.
- `tests/config/test_app_config.py` — no-edit-reason: builds `DaemonConfig` with defaults, and an added defaulted field keeps every assertion true.

**Research context:**

- Copied from C1 and D6: the limit is compiled in
  `crates/gcore/src/config/plan_file_limit.rs` and held out of the registry.
  No Python code reads it (`gcode grep -F plan_file_max_bytes src/ tests/
  web/src` returns nothing).
- The namespace `gobby-tasks` already exists (18 keys, from
  `src/gobby/config/app.py::DaemonConfig.gobby_tasks` aliasing
  `GobbyTasksConfig`).
- J1 answer 5 (Josh, verbatim): "Public, no max". Add the field
  `plan_file_max_bytes: int` to `GobbyTasksConfig`: default 8,388,608, `ge=1`
  and no `le`. Its description says "Maximum bytes the native plan reader
  accepts for one plan file".
- Add the matching registry entry: public, live, secrecy none, minimum 1 and
  no maximum. Regenerate with both generators. The native generator rewrites
  the contract, the carrier and the key reference page (1.2), which gains the
  key's row. In this window the Python generator still writes the policy
  vectors and web vectors.
- Removing the compiled 64 MiB `MAXIMUM` is a behavior change: a stored value
  above 64 MiB is now accepted and used. The dormant-key tests that pin the
  ceiling are rewritten as registered-key tests with no upper bound.
- `effective(value)` returns `value.as_u64()` when present, else
  `exact_key_default(KEY)` (`crates/gcore/src/config/runtime_contract.rs`).
  No numeric constant stays in gcore.
- Integers above `u64::MAX` (N2). Python admits any integer of at least 1,
  and `as_u64` returns None for a JSON integer above `u64::MAX`. A plain
  fallback would silently use the 8 MiB default for a huge value, which
  contradicts "no max". So `effective` saturates: a JSON number that is a
  positive integer too large for `u64` (`as_u64` is None and `as_f64` is at
  least 2^64) yields `u64::MAX`. The contract default applies only when the
  value is missing. A non-integer cannot pass validation, but if one reaches
  `effective` it also gets the default. No upper bound is added to the
  carrier, because a type limit stated as a schema `le` would be the numeric
  cap Josh declined.
- Out-of-range stored values, settled from code at `27f6bffac0`. No fix is
  needed, and 1.4 adds no snapshot-path file.
  - Write path: a native config write passes the patched key through the
    carrier (`crates/gruntime/src/validation/candidate.rs::validate_candidate`
    and `validate_candidate_in`), so a value below `ge=1` is refused before it
    is stored. 1.4.3 proves this.
  - Publish path: native code never writes `active_values`. gruntime only
    reads the published document
    (`crates/gruntime/src/config.rs::StateDocument`, read by
    `active_reads.rs`, `config_patch.rs` and `grant_lifetime.rs`).
    `rg -l config_active_state crates` finds only readers, tests, the schema
    migration and the catalog. The one production writer is Python's
    `src/gobby/config/runtime_active_state.py::ActiveStatePublisher`. It
    publishes a `ConfigSnapshot` built from `ConfigRuntime._read_projection`
    (`src/gobby/config/runtime.py`). That method validates every stored
    override through `repository.runtime_candidate`, which builds a
    `DaemonConfig` via pydantic, before `_initialize` (start) or
    `project_activation` (refresh) can run. Its three call sites are lines
    186, 250 and 457. `project_activation` also re-validates the active
    overrides (`src/gobby/config/runtime_activation.py`, about line 156).
  - So with `ge=1` on the Python field (1.4.5), a stored 0 fails that
    validation, and the publisher keeps the prior snapshot. The invalid row
    never reaches `active_values`. `desired_config` (candidate.rs, lines 113
    to 115) is used only by the generation-endpoint activation route
    (`crates/gruntime/src/activation.rs::prepare`) and is not on the publish
    path.
  - At #26054 a native publisher replaces Python's. That port chunk owns its
    validation, and this key needs only the carrier bound it validates
    against. `effective` never grows a second copy of the bounds.
- Record the corpora as memory e2c389d4 says:
  - http with
    `GOBBY_RECORD_HTTP_CONTRACTS=1 ... pytest tests/contracts/test_http_corpus.py -k test_record_http_contracts`,
    then restore `health_ok.json` (ruling 131);
  - a1_config with `python -m tests.contracts.recorder_v3 --family a1_config`;
  - a1_publisher with `--templates`, re-adding the `head:` tag;
  - offloaded MCP previews cut back to 2,000 characters.

  Re-record the validation corpora by running
  `tests/config/test_config_validation_corpus.py` and
  `tests/config/test_candidate_validation_corpus.py` as scripts (memory
  9490ccb8).
- **Granularity:** 8 acceptance items, and many targets that are almost all
  re-recorded corpora and regenerated artifacts. These are one lifecycle
  owner, the admission of one key. A partial landing fails the freshness,
  digest or replay tests, so this is one commit. The hand-maintained
  production files are only `tasks.py`, `plan_file_limit.rs` and the
  registry entry.
- Planned checks:
  - `cargo nextest run -p gobby-core -E 'test(plan_file_limit)'`;
  - `cargo nextest run -p gobby-runtime -E 'test(plan_limit) | test(schema_serves)'`;
  - `cargo nextest run -p gobby-core --test runtime_config_registry`;
  - focused pytest on `tests/config/test_tasks.py`,
    `tests/config/test_runtime_config_contract.py`,
    `tests/contracts/test_pilot_replay_a1.py`,
    `tests/contracts/test_corpus_v3.py` and
    `tests/contracts/test_http_corpus.py`.

**Acceptance:**
- 1.4.1 - `gobby-tasks.plan_file_max_bytes` is a registered public, live key with default 8,388,608, minimum 1 and no maximum. test: `crates/gcore/src/config/tests/runtime_contract.rs::plan_file_limit_is_a_registered_key`.
- 1.4.2 - `effective` returns the contract default for a missing value, returns the value for an integer of at least 1, returns `u64::MAX` for an integer above `u64::MAX`, and carries no numeric constant. test: `crates/gcore/src/config/tests/runtime_contract.rs::plan_file_limit_effective_reads_default_and_saturates`.
- 1.4.3 - A value below the minimum (0 or negative) is refused on write, and a value above 64 MiB is accepted. test: `crates/gruntime/tests/config_write.rs::plan_limit_below_minimum_is_refused_and_large_values_accepted`.
- 1.4.4 - A mixed patch that sets the limit is accepted atomically, as for any other key. test: `crates/gruntime/tests/config_write.rs::plan_limit_patch_applies_atomically`.
- 1.4.5 - The Python model accepts the key with default 8,388,608 and refuses 0, so the live Python worker reads a stored row and its publisher never activates an invalid one. test: `tests/config/test_tasks.py::TestGobbyTasksConfigDefaults::test_plan_file_max_bytes_default_and_minimum`.
- 1.4.6 - The re-recorded a1 corpora carry the key and replay. test: `tests/contracts/test_pilot_replay_a1.py::test_replay_case`.
- 1.4.7 - The re-recorded http config corpora replay equal. test: `tests/contracts/test_http_corpus.py::test_case_replays_equal`.
- 1.4.8 - The v2 corpus bytes match the re-taken digests in `v2_digests.json`. test: `tests/contracts/test_corpus_v3.py::test_v2_corpus_bytes_match_the_digests_taken_at_head`.

## P2: Retire the Python generator after the live daemon drops Python
`kind: framing`

### 2.1 Rust owns every generated artifact; delete the Python generator and recorders [category: code] (depends: 1.4, #26054)
`kind: deliverable`

Targets:
- `crates/gcore/tests/runtime_config_registry.rs`
- `crates/gcore/tests/runtime_config_registry/render.rs`
- `web/src/api/runtimeConfigCodecVectors.gen.ts::*` — scope-reason: header names the native generator; vectors unchanged
- `web/src/api/runtimeConfigSegments.ts::*` — scope-reason: doc comment names the native generator
- `crates/gcore/src/config/tests/runtime_contract.rs::*` — scope-reason: the `typed_contract` module doc says the vectors are frozen at #26051, and the new coverage test sits beside it
- `crates/gruntime/tests/validation.rs::*` — scope-reason: doc comments name the frozen corpus, and the coverage and retired-case tests are added
- `crates/gruntime/tests/candidate.rs::*` — scope-reason: doc comment names the frozen corpus
- `scripts/generate_runtime_config_contract.py::*` — operation: delete — scope-reason: the Python generator retires
- `tests/config/test_runtime_config_contract.py::*` — operation: delete — scope-reason: replaced by native freshness and per-key tests
- `tests/config/test_config_validation_corpus.py::*` — operation: delete — scope-reason: its corpus is frozen by #26051; native coverage tests replace its checks
- `tests/config/test_candidate_validation_corpus.py::*` — operation: delete — scope-reason: its corpus is frozen by #26051
- `tests/config/test_config_authority_audit.py::*` — scope-reason: drop `test_cross_language_registry_coverage` and `test_audit_registration_claims_match_runtime_contract`, which moved to Rust; the Python-only audits stay until #26055
- `src/gobby/guard_set_g.py::GROUP_1_PYTEST`
- `docs/guides/gterminal-development-guide.md`
- `docs/reference-audit/config.json::*` — scope-reason: the `generated-contract` command names the native freshness test
- `docs/guides/configuration.md`

**Research context:**

- Copied from D4 and D5. After #26054 nothing live runs Python, and #26051
  has frozen the policy vectors and the validation corpora. The Python
  generator and recorders no longer guard anything, so the native generator
  takes over the two artifacts Python still wrote.
- Web vectors: render `DYNAMIC_SEGMENT_CODEC_VECTORS`,
  `INVALID_DYNAMIC_SEGMENTS` and `INVALID_DYNAMIC_SEGMENT_TEXT_VECTORS` from
  `codec.vectors`, `codec.invalid` and top-level `invalidText`, respectively.
  Match the literal escaping of Python's `render_web_vectors` and preserve
  the existing header while the Python freshness test is live. At Python
  retirement, update the header to name
  `crates/gcore/tests/runtime_config_registry.rs`. Use `git diff` to verify
  that the retirement changes only the header.
- Policy vectors stay checked in, frozen, and replayed by `typed_contract`.
  The generator never writes them.
- Python test coverage moves as follows:
  - `test_checked_in_contract_matches_registry` and
    `test_checked_in_validation_carrier_matches_registry` became 1.1.2 and
    1.1.3.
  - `test_checked_in_web_codec_vectors_match_registry` becomes 2.1.1.
  - `test_checked_in_policy_vectors_match_python` becomes the frozen replay.
  - `test_contract_carries_private_carrier_metadata` and
    `test_public_schema_is_the_public_contract_projection` are covered by the
    1.1.5 invariants and the existing `typed_contract` and
    `crates/gruntime/tests/config.rs::schema_serves_the_public_contract_projection`.
  - `test_spawn_cap_default_and_minimum`, the `test_workflow_tdd_skill_*`
    pair, `test_workflow_ownership_release_timeout_contract` and
    `test_workflow_checkout_root_cache_contract` become 2.1.4, which uses the
    same values and invalid inputs:
    - `max_active_agents`: default 20, accepts 1 and 1000, refuses 0 and
      1001;
    - `workflow.tdd_skill`: accepts a string and null;
    - both ownership-release timeouts (defaults 1000 and 5000) and
      `checkout_root_cache_max_entries` (default 1024): accept 250 or 3,
      refuse 0, -1, 2.5, a string, null and true.
  - `test_task_protection_validate_roots_still_enforced_by_its_loader` tests
    the project.json loader, not the registry. It goes with Python, and its
    native owner is the project-policy port.
  - From the corpus recorders, `test_corpus_covers_every_function_free_key`
    becomes 2.1.3, and `test_port_corpus_covers_every_row` is already
    replayed by gruntime.
- Audit check: 2.1.5 reads `docs/audits/configuration-audit.md` (a
  seven-column table). It asserts no duplicate rows, no registered key whose
  row claims "unregistered" (the `UNREGISTERED_RUNTIME_CLAIM` regex), and the
  `auth.username` retired row. This applies J1 answer 3 (keep the page and
  port the check).
- `src/gobby/guard_set_g.py::GROUP_1_PYTEST` lists the deleted
  `tests/config/test_runtime_config_contract.py`. Drop that line.
  `docs/guides/gterminal-development-guide.md` (about line 306) and
  `docs/reference-audit/config.json` (the `generated-contract` command)
  name the deleted script and test. Point both at the native freshness test.
  The configuration guide drops the lockstep rule.
- Consumer sweep, run from the main checkout. These literal-sweep commands
  found the hits listed in C1 and nothing else:
  - `gcode grep -F "generate_runtime_config_contract" src/ tests/ crates/ docs/ web/ scripts/ .github/`
  - `rg -ln "test_config_validation_corpus|test_candidate_validation_corpus|test_runtime_config_contract|test_config_authority_audit" src tests crates docs .github scripts`

  The study CSVs under `docs/evidence/` are historical records and stay
  unchanged.
- Retirement test (2.1.6), new in `runtime_config_registry.rs`:
  - It asserts that these four paths do not exist:
    `scripts/generate_runtime_config_contract.py`,
    `tests/config/test_runtime_config_contract.py`,
    `tests/config/test_config_validation_corpus.py` and
    `tests/config/test_candidate_validation_corpus.py`.
  - It asserts that none of their names appears in
    `docs/guides/gterminal-development-guide.md`,
    `docs/reference-audit/config.json` or `docs/guides/configuration.md`.
  - It asserts the same for `src/gobby/guard_set_g.py` while that file
    exists, because #26055 deletes it.
  - It replaces the file artifact on a deleted path. The literal-sweep
    commands above stay as the executor's evidence.
- Byte stability (2.1.7, 2.1.8): the two freshness tests from 1.1 still pass
  after the deletion. The registry file is not a 2.1 target, so passing means
  the bytes did not change. `git diff --exit-code` on both artifacts across
  the commit is recorded as supporting evidence.
- **Granularity:** 16 targets, all retiring the same generator and its tests.
  This is one lifecycle owner and one commit, because a partial landing leaves
  either two generators or an unguarded artifact. Splitting it would create
  ordering hazards on shared files and no independent value.
- Planned checks:
  - `cargo nextest run -p gobby-core --test runtime_config_registry -E 'all()'`;
  - `cargo nextest run -p gobby-core -E 'test(typed_contract)'`;
  - `cargo nextest run -p gobby-runtime --test validation --test candidate --test config`;
  - `npm --prefix web run test -- runtimeConfigSegments`;
  - `git diff --exit-code` on the contract and carrier across the commit.

**Acceptance:**
- 2.1.1 - The native generator writes the web codec vectors, and the checked-in file matches it byte for byte. test: `crates/gcore/tests/runtime_config_registry.rs::generated_web_codec_vectors_match_checked_in_bytes`.
- 2.1.2 - Every key in the frozen policy vectors resolves in the registry with identical activation, export, public, identity-field and removed answers. test: `crates/gcore/src/config/tests/runtime_contract.rs::frozen_policy_vectors_cover_every_frozen_key`.
- 2.1.3 - Every function-free key present at the freeze has at least one row in the frozen validation corpus, and every validator ID reachable from the carrier has a port. test: `crates/gruntime/tests/validation.rs::corpus_covers_every_function_free_key`.
- 2.1.4 - The per-key cases from the retired Python contract test hold through native validation. test: `crates/gruntime/tests/validation.rs::retired_python_contract_cases_hold`.
- 2.1.5 - The configuration audit page makes no registration claim that contradicts the registry. test: `crates/gcore/tests/runtime_config_registry.rs::audit_registration_claims_match_registry`.
- 2.1.6 - The Python generator and the three Python config drift and recorder tests are absent, and none of the repointed files names them. test: `crates/gcore/tests/runtime_config_registry.rs::python_generator_and_drift_tests_are_retired`.
- 2.1.7 - After the deletion, the native contract projection still equals the checked-in contract byte for byte. test: `crates/gcore/tests/runtime_config_registry.rs::generated_contract_matches_checked_in_bytes`.
- 2.1.8 - After the deletion, the native carrier projection still equals the checked-in carrier byte for byte. test: `crates/gcore/tests/runtime_config_registry.rs::generated_validation_carrier_matches_checked_in_bytes`.

### 2.2 Native plan lint drops the Python-config trigger [category: code] (depends: 2.1)
`kind: deliverable`

Targets:
- `crates/gplans/src/semantic_lint/ordering.rs::CONFIG_DERIVED_CARRIERS`
- `crates/gplans/tests/semantic_lint_ordering.rs::*` — scope-reason: the Python-config trigger fixtures go and the registry row stays
- `docs/contracts/plan-coverage.md`

**Research context:**

- After 2.1, editing a `src/gobby/config/*.py` file changes nothing canonical.
  The native lint keeps only the registry-file row from 1.3 and drops the
  `src/gobby/config/` trigger at about line 225.
- The Python lint (`src/gobby/plans/semantic_lint.py`) is left as it is,
  because #26055 deletes it with the rest of Python.
- The plan-coverage table drops the Python row.
- Planned check: `cargo nextest run -p gobby-plans --test semantic_lint_ordering`.

**Acceptance:**
- 2.2.1 - A `src/gobby/config/` Python Target no longer requires any carrier, and the registry row still does. test: `crates/gplans/tests/semantic_lint_ordering.rs::carriers_registry_triggers`.
- 2.2.2 - The derived-carriers table lists only the registry row for configuration. behavior: "derived-carriers" table in `docs/contracts/plan-coverage.md`.

## V1: Parity proof and verification
`kind: verification`

The parity proof for every existing key has four layers:

1. **Byte identity, continuously (1.1 to 2.1).** For all 542 contract entries,
   all 545 carrier specs, `candidate` and `functions`, the Rust-generated
   bytes equal the checked-in bytes (1.1.2, 1.1.3). The Python-generated
   bytes equal them too (`tests/config/test_runtime_config_contract.py`).
   Both hold at every commit in the window, so every key's type, default,
   description, visibility, activation, secrecy, machine export, identity
   field, schema, bounds and validator references match the Python registry.
2. **Behavioral oracles, frozen by #26051.** Python's own answers are replayed
   natively:
   - the policy vectors (`typed_contract`; 2.1.2 proves they cover every key);
   - `config_validation_corpus.json` and `casefold_python.json`
     (`per_key_core_cases_match_python`);
   - `candidate_validation_corpus.json`;
   - the http and a1 recorded corpora.
3. **Coverage closure, native.** 2.1.3 covers every function-free key and
   every reachable validator port, 2.1.4 carries the hand-written per-key
   cases, and 1.1.5 enforces the registry invariants for keys added after the
   freeze.
4. **Retirement does not change bytes.** 2.1.7 and 2.1.8 show that the
   contract and carrier are unchanged by the commit that deletes the Python
   generator.

Documentation freshness: from 1.2 on, 1.2.1 keeps the key reference page
equal to the registry at every commit, and 1.2.2 proves that it covers every
contract key and pattern without exposing secret defaults.

Validation status: revision 3 passed base validation (exit 0, "Phases: 2")
through COORD's offline command (GO aa05a394):
`env CARGO_NET_OFFLINE=true /opt/homebrew/bin/uv run --no-sync --offline gobby plans validate .gobby/plans/native-config-schema-27164.md`.
Static reader 23379 passed revision 3. The narrative draft has no manifest, so
expansion validation is unrun.

## O1: Ordering against the Python-retirement checkpoint
`kind: framing`

- 1.1, 1.2, 1.3 and 1.4 land in that order as soon as the plan is approved
  (J1 answer 1: now). They are independent of every port checkpoint. 1.1 to
  1.3 change no runtime path. 1.4 changes one key's admission through the
  normal lockstep path and removes its compiled ceiling.
- #26051 S3-FREEZE re-records and freezes the policy vectors and validation
  corpora. Its brief already covers "every Python-produced oracle", so it
  needs no change.
- 2.1 is gated on #26054 CP-PREDELETE-CUT, through a `(depends: #26054)`
  blocked-by edge. 2.2 follows 2.1.
- #26055 S3-DELETE is blocked by this plan's leaves through #27164's existing
  blocks edge. When #26055 starts, no Python generator, Python registry
  authority or Python config drift test remains. Its deletion of
  `src/gobby/config/` and the Python plan lint then removes only dead code,
  and the contract keeps a native source and generator.

## M1 Task Manifest
`kind: manifest`

```yaml
- title: Native registry file and Rust generator for the contract and carrier
  category: code
  task_type: feature
  depends_on: []
  validation_criteria: '1.1.1: The registry file holds every contract entry and every
    carrier spec (545 entries) plus `codec`, `removedKeys`, `bootstrapPaths`, `candidate`,
    `pydantic` and `pydanticCore`. file: `crates/gcore/assets/config/runtime_config_registry.json`.

    1.1.2: The native contract projection equals the checked-in contract byte for
    byte. test: `crates/gcore/tests/runtime_config_registry.rs::generated_contract_matches_checked_in_bytes`.

    1.1.3: The native carrier projection equals the checked-in carrier byte for byte.
    test: `crates/gcore/tests/runtime_config_registry.rs::generated_validation_carrier_matches_checked_in_bytes`.

    1.1.4: The registry file is in canonical form, and the update mode rewrites the
    registry and both artifacts with no other change. test: `crates/gcore/tests/runtime_config_registry.rs::registry_source_is_canonical`.

    1.1.5: Every invariant listed above holds, and each one has a negative case that
    fails with a message naming the key. test: `crates/gcore/tests/runtime_config_registry.rs::registry_invariants_hold`.

    1.1.6: The configuration guide documents the authoring procedure and the lockstep
    rule. behavior: "Defining a configuration key" in `docs/guides/configuration.md`.'
  labels:
  - covers:native-config-schema-27164:1.1:1.1.1
  - covers:native-config-schema-27164:1.1:1.1.2
  - covers:native-config-schema-27164:1.1:1.1.3
  - covers:native-config-schema-27164:1.1:1.1.4
  - covers:native-config-schema-27164:1.1:1.1.5
  - covers:native-config-schema-27164:1.1:1.1.6
  tdd: true
  source_section: '1.1'
  implementation_domain: backend
- title: Generated configuration key reference page
  category: code
  task_type: feature
  depends_on:
  - '1.1'
  validation_criteria: '1.2.1: The native generator writes the key reference page,
    and the checked-in page matches it byte for byte. test: `crates/gcore/tests/runtime_config_registry.rs::generated_key_reference_matches_checked_in_bytes`.

    1.2.2: Every contract exact key and pattern has exactly one row, no restricted
    key appears, and no secret-bearing entry prints a default value. test: `crates/gcore/tests/runtime_config_registry.rs::key_reference_covers_the_contract_projection`.

    1.2.3: The allowed-values and escaping rules render correctly for synthetic entries
    covering each schema node kind, a backtick in a value and a `|` in a description.
    test: `crates/gcore/tests/runtime_config_registry.rs::key_reference_cells_render_each_node_kind`.

    1.2.4: The configuration guide, the guides index and the config schema skill reference
    link to the page, and the reference-library audit accepts the links and anchors.
    test: `tests/skills/test_reference_library.py::test_reference_contract_3_2_1`.'
  labels:
  - covers:native-config-schema-27164:1.2:1.2.1
  - covers:native-config-schema-27164:1.2:1.2.2
  - covers:native-config-schema-27164:1.2:1.2.3
  - covers:native-config-schema-27164:1.2:1.2.4
  tdd: true
  source_section: '1.2'
  implementation_domain: backend
- title: Plan lint names the native registry as a derived carrier
  category: code
  task_type: feature
  depends_on:
  - '1.2'
  validation_criteria: '1.3.1: A Target on a `src/gobby/config/` Python file without
    the registry file as a carrier is refused by the native lint. test: `crates/gplans/tests/semantic_lint_ordering.rs::carriers_config_triggers`.

    1.3.2: A Target on the registry file without all three generated outputs (contract,
    carrier and key reference page) is refused by the native lint. test: `crates/gplans/tests/semantic_lint_ordering.rs::carriers_registry_triggers`.

    1.3.3: The derived-carriers table lists both rows. behavior: "derived-carriers"
    table in `docs/contracts/plan-coverage.md`.'
  labels:
  - covers:native-config-schema-27164:1.3:1.3.1
  - covers:native-config-schema-27164:1.3:1.3.2
  - covers:native-config-schema-27164:1.3:1.3.3
  tdd: true
  source_section: '1.3'
  implementation_domain: backend
- title: Admit the plan-file byte limit as a registry key
  category: code
  task_type: feature
  depends_on:
  - '1.3'
  validation_criteria: '1.4.1: `gobby-tasks.plan_file_max_bytes` is a registered public,
    live key with default 8,388,608, minimum 1 and no maximum. test: `crates/gcore/src/config/tests/runtime_contract.rs::plan_file_limit_is_a_registered_key`.

    1.4.2: `effective` returns the contract default for a missing value, returns the
    value for an integer of at least 1, returns `u64::MAX` for an integer above `u64::MAX`,
    and carries no numeric constant. test: `crates/gcore/src/config/tests/runtime_contract.rs::plan_file_limit_effective_reads_default_and_saturates`.

    1.4.3: A value below the minimum (0 or negative) is refused on write, and a value
    above 64 MiB is accepted. test: `crates/gruntime/tests/config_write.rs::plan_limit_below_minimum_is_refused_and_large_values_accepted`.

    1.4.4: A mixed patch that sets the limit is accepted atomically, as for any other
    key. test: `crates/gruntime/tests/config_write.rs::plan_limit_patch_applies_atomically`.

    1.4.5: The Python model accepts the key with default 8,388,608 and refuses 0,
    so the live Python worker reads a stored row and its publisher never activates
    an invalid one. test: `tests/config/test_tasks.py::TestGobbyTasksConfigDefaults::test_plan_file_max_bytes_default_and_minimum`.

    1.4.6: The re-recorded a1 corpora carry the key and replay. test: `tests/contracts/test_pilot_replay_a1.py::test_replay_case`.

    1.4.7: The re-recorded http config corpora replay equal. test: `tests/contracts/test_http_corpus.py::test_case_replays_equal`.

    1.4.8: The v2 corpus bytes match the re-taken digests in `v2_digests.json`. test:
    `tests/contracts/test_corpus_v3.py::test_v2_corpus_bytes_match_the_digests_taken_at_head`.'
  labels:
  - covers:native-config-schema-27164:1.4:1.4.1
  - covers:native-config-schema-27164:1.4:1.4.2
  - covers:native-config-schema-27164:1.4:1.4.3
  - covers:native-config-schema-27164:1.4:1.4.4
  - covers:native-config-schema-27164:1.4:1.4.5
  - covers:native-config-schema-27164:1.4:1.4.6
  - covers:native-config-schema-27164:1.4:1.4.7
  - covers:native-config-schema-27164:1.4:1.4.8
  tdd: true
  source_section: '1.4'
  implementation_domain: backend
- title: Rust owns every generated artifact; delete the Python generator and recorders
  category: code
  task_type: feature
  depends_on:
  - '1.4'
  validation_criteria: '2.1.1: The native generator writes the web codec vectors,
    and the checked-in file matches it byte for byte. test: `crates/gcore/tests/runtime_config_registry.rs::generated_web_codec_vectors_match_checked_in_bytes`.

    2.1.2: Every key in the frozen policy vectors resolves in the registry with identical
    activation, export, public, identity-field and removed answers. test: `crates/gcore/src/config/tests/runtime_contract.rs::frozen_policy_vectors_cover_every_frozen_key`.

    2.1.3: Every function-free key present at the freeze has at least one row in the
    frozen validation corpus, and every validator ID reachable from the carrier has
    a port. test: `crates/gruntime/tests/validation.rs::corpus_covers_every_function_free_key`.

    2.1.4: The per-key cases from the retired Python contract test hold through native
    validation. test: `crates/gruntime/tests/validation.rs::retired_python_contract_cases_hold`.

    2.1.5: The configuration audit page makes no registration claim that contradicts
    the registry. test: `crates/gcore/tests/runtime_config_registry.rs::audit_registration_claims_match_registry`.

    2.1.6: The Python generator and the three Python config drift and recorder tests
    are absent, and none of the repointed files names them. test: `crates/gcore/tests/runtime_config_registry.rs::python_generator_and_drift_tests_are_retired`.

    2.1.7: After the deletion, the native contract projection still equals the checked-in
    contract byte for byte. test: `crates/gcore/tests/runtime_config_registry.rs::generated_contract_matches_checked_in_bytes`.

    2.1.8: After the deletion, the native carrier projection still equals the checked-in
    carrier byte for byte. test: `crates/gcore/tests/runtime_config_registry.rs::generated_validation_carrier_matches_checked_in_bytes`.'
  labels:
  - covers:native-config-schema-27164:2.1:2.1.1
  - covers:native-config-schema-27164:2.1:2.1.2
  - covers:native-config-schema-27164:2.1:2.1.3
  - covers:native-config-schema-27164:2.1:2.1.4
  - covers:native-config-schema-27164:2.1:2.1.5
  - covers:native-config-schema-27164:2.1:2.1.6
  - covers:native-config-schema-27164:2.1:2.1.7
  - covers:native-config-schema-27164:2.1:2.1.8
  tdd: true
  source_section: '2.1'
  implementation_domain: fullstack
- title: Native plan lint drops the Python-config trigger
  category: code
  task_type: feature
  depends_on:
  - '2.1'
  validation_criteria: '2.2.1: A `src/gobby/config/` Python Target no longer requires
    any carrier, and the registry row still does. test: `crates/gplans/tests/semantic_lint_ordering.rs::carriers_registry_triggers`.

    2.2.2: The derived-carriers table lists only the registry row for configuration.
    behavior: "derived-carriers" table in `docs/contracts/plan-coverage.md`.'
  labels:
  - covers:native-config-schema-27164:2.2:2.2.1
  - covers:native-config-schema-27164:2.2:2.2.2
  tdd: true
  source_section: '2.2'
  implementation_domain: backend
```
