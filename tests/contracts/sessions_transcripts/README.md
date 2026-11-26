# Sessions transcripts corpus

This directory holds the committed contract for the Python transcript stack, replayed in
process: parsers, normalization, statistics, token events, windows, search, the index and its
sidecars, status, path discovery, archives, observations, cursors, Codex compact boundaries and
the live message processor. Nothing here reaches a daemon, a terminal or a provider CLI.

- `manifest.json` names the schema version, the layer, the case kinds, the CLI formats (one per
  registered transcript parser), the synthesized edge cases and the provider fixtures. Each
  fixture entry names its `cli_format`, its `path` relative to this directory and the `sha256`
  of its bytes.
- `fixtures/` holds the provider transcripts the fixture entries point at, one per CLI format:
  `claude-golden-path`, `codex-golden-path`, `droid-golden-path`, `grok-golden-path` (copies
  of `tests/sessions/transcripts/fixtures/golden_path/`) and `agy-print-tool-calls` (a copy of
  `tests/sessions/fixtures/agy/print_tool_calls_terminal.jsonl`). The Droid parser reads the
  `<stem>.settings.json` beside its transcript, so `droid-golden-path.settings.json` sits next
  to the Droid fixture; it is not a manifest fixture and carries no pinned hash.
- `synthetic/claude-minimal.jsonl` is the two-line Claude transcript the corpus contract tests
  pin as the one fixture of the small corpora they write; it is not a manifest fixture.
- `cases/*.json` each hold `{"cases": [...]}`. A case carries `id`, `kind` (one of the manifest's
  case kinds), `provenance` and the inputs its kind reads, plus the recorded `expect` block.

Provenance is `provider_fixture` (the case names a manifest `fixture`) or `synthetic` (the case
carries its own input, `cli_format` and `text`, and may name the manifest `edge_case` it
synthesizes).

The loader (`tests/contracts/sessions_transcripts_corpus.py`) refuses a stale `schema_version`,
another layer, a CLI format no parser registers, an unknown case kind, edge case, fixture or
provenance, a provider-fixture case without a fixture, a duplicate case id, and a fixture whose
path escapes this directory, names a CLI format the manifest does not list or does not match
its pinned hash. Cases come back sorted by file name, then in list order, each with the loader's
`fixture_path` (absolute) and `cli_format` resolved from its fixture; a case file may not carry
`fixture_path` itself.

The recorder (`tests/contracts/sessions_transcripts_recorder.py`) runs each case under a
temporary `HOME`, `GOBBY_HOME` and `GOBBY_LOGGING_DIR`, with process globals reset and the
parser modules' wall clock frozen at the vector clock's fixed instant, so a fixture without
timestamps records the same answer every run and no parser diagnostic reaches the real logs.
Paths under a case's fixture directory or its temporary home are written as `<fixtures>` and
`<home>`. A kind without a replay raises, naming the kind. The replays live in
`sessions_transcripts_replay_records.py`, `sessions_transcripts_replay_files.py`,
`sessions_transcripts_replay_windows.py`, `sessions_transcripts_replay_cursors.py` and
`sessions_transcripts_replay_processor.py`, with shared helpers in
`sessions_transcripts_support.py` and call-log doubles in `sessions_transcripts_doubles.py`.

`expect` is written by the recorder, never by hand: `GOBBY_CORPUS_RECORD=1` fills every case's
`expect` block from a fresh replay; a default run leaves the case files unchanged. To
re-record:

```bash
GOBBY_CORPUS_RECORD=1 GOBBY_TEST_PROTECT=1 uv run python -c \
  "from tests.contracts import sessions_transcripts_corpus as c; c.record_corpus(c.CORPUS_DIR)"
```

Review the diff before committing; a re-record that changes an `expect` block is a behavior
change and needs its own rationale.

Kinds the recorder replays:

- `parsed`: the fixture or synthetic text read as UTF-8, split on line feeds only (as the
  full-file processing path does), through the CLI format's parser `parse_lines`. `expect`
  holds each record in source order: `record` (`message` or `tool_event`) and the record's
  fields, with timestamps as ISO 8601 strings. The synthesized edge cases for Unicode line
  separators inside JSON strings, a truncated final line, unknown record types and interrupted
  turns are `parsed` cases over Claude text.
- `normalized`: `normalize_transcript_records` over the parsed records for the CLI format.
- `statistics`: `compute_message_stats` over the records the full-file processing path counts
  (every normalized record for AGY, the normalized messages otherwise); `expect` holds the
  counted-record total and the stats.
- `token_event`: `TranscriptProcessingMixin._persist_session_token_usage` over the normalized
  messages, for a session with no model, context window, project or prior usage. The
  token-event store and the session manager are call-log doubles (every batched event
  inserts), the host has no hub database and no application context, so context windows
  resolve from the bundled provider catalog and the default model aliases, and the snapshot
  clock is the vector clock. `expect` holds the broadcast payloads and the collaborator calls;
  the store's retention cutoff, a wall-clock value, is written as `<retention_cutoff>`. Each
  provider fixture has one case; Claude, Codex and Grok also have a synthetic usage-bearing
  case (`token_event_<cli>_usage`) that records a token event, its batch write and the usage
  and context snapshots. The AGY parser reports no usage, so its fixture case is its only one.
- `observation`: `render_transcript` over the parsed messages with an `ObservationTracker`
  whose store is a call-log double; `expect` holds the store writes and the rendered groups'
  ids and roles.
- `path` (by `operation`): `detect` (`detect_source_from_path` over `paths`), `find`
  (`find_transcript_on_disk` per query over the case `files`, the owner and local machine
  matching unless a query names `owner_machine_id`), `supplemental`
  (`find_supplemental_transcripts_on_disk`) and `effective_source` (`_resolve_effective_source`
  over a session source, a path and sampled lines). Recency reads the fixed instant, and each
  case file's mtime is `age_days` (default 0) before it.
- `archive` (by `operation`): `backup` (`backup_transcript`, its archive's decompressed bytes
  and block sidecar), `restore` (`restore_transcript` over present, missing, corrupt and
  truncated archives) and `archive_dir` (`get_archive_dir` per override); each lists the files
  left under the home. An `archive_dir` override is `null`, empty or `~/<relative path>`, and a
  backup or restore entry's `archive_dir` is a path relative to the home; either one that
  would leave the case home is refused before the production call runs.
- `index` (by `operation`): `build` (`build_index_from_file`), `sidecar`
  (`rebuild_and_persist_index`, its cache files, sidecar and checkpoint, and a reload),
  `resume` (`extend_index_from_file` after an append, against a rebuild), `gzip_seek` (a blocked
  gzip archive and `iter_gzip_block_raw_lines` from each block against a full scan) and
  `gzip_stale` (`load_gzip_block_index` refusals and `ensure_gzip_block_index` rewrites).
- `window` (by `operation`): `tail` and `head` page a provider fixture through `render_window`
  at the production window span by `limit`, advancing by `returned_count`, and compare the
  pages with `render_transcript`; `incremental` feeds `render_incremental` in each of
  `batch_sizes`; `reader_limit` reads `TranscriptReader.get_rendered_messages` per query (the
  limit clamp, offsets, an unknown and a remote-owned session); `gzip` windows a blocked gzip
  archive directly and through the reader's archive fallback; `budget` (the
  above-rendered-size-limit edge case) windows a transcript larger than the case's required
  `max_span`, recording the degraded windows and the shrinking head and tail pages, which page
  at the case's `max_span`; a `windows` query may carry its own `max_span`, which replaces the
  case's for that query only (the size-limit case widens one query past the text size).
  Groups are recorded by their wire form, `to_dict()`.
- `search`: `search_rendered_messages` per query over the full render.
- `status`: `TranscriptReader.get_transcript_status` per queried session id.
- `cursor` (by `operation`): `tail`, `fresh_records`, `queued_prompt`, `interrupt_observer`
  and `turn_settled_observer` run `scenarios`, each opening a tail cursor or building an
  observer and running file steps (`append`, `truncate`, `replace`, `remove`) and `call` steps
  in order; `lifecycle_interrupt` and `turn_interrupt_initiated` answer one query each.
- `compact_boundary` (by `operation`): `between` (`codex_compact_boundary_between` per query),
  `codex_fresh_compacted` and `droid_fresh_compacted` (cursor scenarios), `reconcile`
  (processor steps calling `reconcile_codex_transcript`) and `watch` (the out-of-band Codex
  compact watch on a clock that moves only when it sleeps, with the handoff continuation and
  release recorded as calls). A scenario with `entry: public` calls the public entry: its
  refusals return `false`, and when it schedules the watch it returns `true` and the replay
  waits for the scheduled watch before recording its polls and calls.
- `processor` (by `operation`): `steps` against one `SessionMessageProcessor` on call-log
  doubles (websocket server, session manager, communications manager, observation store, the
  turn lifecycle reducer and the transcript-order hold) with no hub database: register,
  process, flush, turn completion, unregister, stop and the transcript mirror. Each step
  records its answer, the collaborator calls it made and the processor's state for the session.
  The loop clock and the lifecycle module's sleep read one frozen clock, so a turn-completion
  wait records its sleep count instead of waiting.

Reader, status and processor sessions are the case's `sessions` rows, answered by a session
manager double; the machine-ownership guard reports `synthetic-machine` as local. A turn
evidence `event_time`, a wall-clock default, is written as `<event_time>`.

Values that change per run are written as `<key>`: index sidecar `generation`,
`source_device` and `source_inode`, and gzip `mtime_ns`. Compressed gzip offsets and sizes
depend on the zlib build, so gzip block indexes keep their uncompressed layout, with
`members_tile_archive` and `size_matches_archive` checks in place of the compressed numbers.
A sidecar cache file name, the sha256 of the transcript's absolute path, is written as
`<sha256 of source path>`.
