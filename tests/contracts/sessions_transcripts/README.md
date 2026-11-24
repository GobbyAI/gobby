# Sessions transcripts corpus

This directory holds the committed contract for the Python transcript stack, replayed in
process: parsers, normalization, statistics, token events, windows, search, the index and its
sidecars, status, path discovery, archives, observations, cursors, Codex compact boundaries and
the live message processor. Nothing here reaches a daemon, a terminal or a provider CLI.

- `manifest.json` names the schema version, the layer, the case kinds, the CLI formats (one per
  registered transcript parser), the synthesized edge cases and the provider fixtures. Each
  fixture entry names its `cli_format`, its `path` relative to this directory and the `sha256`
  of its bytes.
- `fixtures/` holds the provider transcripts the fixture entries point at.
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
temporary `HOME` and `GOBBY_HOME`, with process globals reset and the parser modules' wall clock
frozen at the vector clock's fixed instant, so a fixture without timestamps records the same
answer every run. Paths under a case's fixture directory or its temporary home are written as
`<fixtures>` and `<home>`. A kind without a replay yet raises, naming the kind.

`expect` is written by the recorder, never by hand: `GOBBY_CORPUS_RECORD=1` fills every case's
`expect` block from a fresh replay; a default run leaves the case files unchanged.

Kinds the recorder replays:

- `parsed`: the fixture or synthetic text read as UTF-8, split on line feeds only (as the
  full-file processing path does), through the CLI format's parser `parse_lines`. `expect`
  holds each record in source order: `record` (`message` or `tool_event`) and the record's
  fields, with timestamps as ISO 8601 strings.
