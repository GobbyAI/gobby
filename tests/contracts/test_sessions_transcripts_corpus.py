"""Sessions transcripts corpus contracts: the committed manifest, the loader and the recorder.

The committed manifest is read through ``sessions_transcripts_corpus.load_corpus``. The
expectation kinds, CLI formats and synthesized edge cases it must declare are constants in this
file, so editing the committed JSON cannot relax them. Loader refusals and the recorder run
against small synthetic corpora written to ``tmp_path`` from the dictionaries below, never
against a copy of the committed corpus.
"""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
from typing import Any

import pytest

from gobby.sessions.transcripts import PARSER_REGISTRY
from tests.contracts import sessions_transcripts_corpus

LAYER = "sessions_transcripts"
SCHEMA_VERSION = 1
# One expectation kind per transcript answer the corpus records.
EXPECTATION_KINDS = (
    "parsed",
    "normalized",
    "statistics",
    "token_event",
    "window",
    "search",
    "index",
    "status",
    "path",
    "archive",
    "observation",
    "cursor",
)
# Case kinds beyond the expectation kinds: Codex compact boundaries and the live processor.
EXTRA_CASE_KINDS = ("compact_boundary", "processor")
CLI_FORMATS = ("claude", "codex", "droid", "grok", "agy")
EDGE_CASES = (
    "unicode_line_separators",
    "truncated_final_line",
    "unknown_record_types",
    "interrupted_turns",
    "gzip_archive_seek_index",
    "above_rendered_size_limit",
)
PROVENANCES = ("provider_fixture", "synthetic")
RECORD_ENV = "GOBBY_CORPUS_RECORD"
FIXTURE_NAME = "claude-minimal"
FIXTURE_TEXT = (
    json.dumps({"type": "user", "message": {"role": "user", "content": "Say hello."}})
    + "\n"
    + json.dumps(
        {
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "Hello."}]},
        }
    )
    + "\n"
)


def _manifest(fixture_sha: str) -> dict[str, Any]:
    return {
        "schema_version": SCHEMA_VERSION,
        "layer": LAYER,
        "case_kinds": [*EXPECTATION_KINDS, *EXTRA_CASE_KINDS],
        "cli_formats": list(CLI_FORMATS),
        "edge_cases": list(EDGE_CASES),
        "fixtures": {
            FIXTURE_NAME: {
                "cli_format": "claude",
                "path": f"fixtures/{FIXTURE_NAME}.jsonl",
                "sha256": fixture_sha,
            }
        },
    }


def _case(case_id: str, **overrides: Any) -> dict[str, Any]:
    case: dict[str, Any] = {
        "id": case_id,
        "kind": "parsed",
        "provenance": "provider_fixture",
        "fixture": FIXTURE_NAME,
    }
    case.update(overrides)
    return case


def _write_corpus(
    root: Path,
    files: dict[str, list[dict[str, Any]]],
    *,
    manifest_overrides: dict[str, Any] | None = None,
    fixture_overrides: dict[str, Any] | None = None,
) -> Path:
    """Write a synthetic corpus: one claude fixture, a manifest and the given case files."""
    corpus = root / LAYER
    (corpus / "fixtures").mkdir(parents=True)
    (corpus / "cases").mkdir()
    fixture_path = corpus / "fixtures" / f"{FIXTURE_NAME}.jsonl"
    fixture_path.write_text(FIXTURE_TEXT)
    manifest = _manifest(hashlib.sha256(fixture_path.read_bytes()).hexdigest())
    manifest.update(manifest_overrides or {})
    manifest["fixtures"][FIXTURE_NAME].update(fixture_overrides or {})
    (corpus / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    for name, cases in files.items():
        (corpus / "cases" / name).write_text(json.dumps({"cases": cases}, indent=2) + "\n")
    return corpus


def _committed_manifest() -> dict[str, Any]:
    manifest, _cases = sessions_transcripts_corpus.load_corpus(
        sessions_transcripts_corpus.CORPUS_DIR
    )
    return manifest


def test_committed_manifest_names_its_layer_and_schema_version() -> None:
    manifest = _committed_manifest()
    assert (manifest.get("layer"), manifest.get("schema_version")) == (LAYER, SCHEMA_VERSION), (
        "the committed manifest must name its layer and the loader's schema version"
    )
    assert sessions_transcripts_corpus.SCHEMA_VERSION == SCHEMA_VERSION


def test_committed_manifest_declares_every_case_kind() -> None:
    kinds = _committed_manifest().get("case_kinds", [])
    assert sorted(kinds) == sorted([*EXPECTATION_KINDS, *EXTRA_CASE_KINDS]), (
        f"the committed manifest's case kinds {kinds} differ from the required expectation "
        "kinds plus the compact boundary and processor kinds"
    )


def test_committed_manifest_names_one_format_per_registered_parser() -> None:
    formats = _committed_manifest().get("cli_formats", [])
    assert sorted(formats) == sorted(CLI_FORMATS), (
        f"the committed manifest's CLI formats {formats} differ from {list(CLI_FORMATS)}"
    )
    assert sorted(PARSER_REGISTRY) == sorted(CLI_FORMATS), (
        f"the parser registry {sorted(PARSER_REGISTRY)} names a CLI format the corpus lacks"
    )


def test_committed_manifest_names_the_synthesized_edge_cases() -> None:
    edges = _committed_manifest().get("edge_cases", [])
    assert sorted(edges) == sorted(EDGE_CASES), (
        f"the committed manifest's edge cases {edges} differ from {list(EDGE_CASES)}"
    )


def test_loader_returns_cases_in_file_then_list_order(tmp_path: Path) -> None:
    corpus = _write_corpus(
        tmp_path,
        {
            "b_window.json": [_case("window_tail", kind="window")],
            "a_parse.json": [
                _case("parse_claude_minimal"),
                _case(
                    "edge_truncated",
                    provenance="synthetic",
                    fixture=None,
                    edge_case="truncated_final_line",
                ),
            ],
        },
    )
    manifest, cases = sessions_transcripts_corpus.load_corpus(corpus)
    assert [case.get("id") for case in cases] == [
        "parse_claude_minimal",
        "edge_truncated",
        "window_tail",
    ], "the loader must return cases sorted by file name, then in list order"
    assert manifest.get("layer") == LAYER, "the loader must return the manifest it read"


# Each refusal names the offender the loader's error message must carry.
REFUSALS: dict[str, tuple[dict[str, Any], dict[str, Any], dict[str, Any], str]] = {
    "stale_schema_version": ({}, {"schema_version": SCHEMA_VERSION + 1}, {}, "schema_version"),
    "unknown_case_kind": ({"kind": "rendered_html"}, {}, {}, "rendered_html"),
    "unknown_edge_case": ({"edge_case": "binary_garbage"}, {}, {}, "binary_garbage"),
    "unknown_fixture": ({"fixture": "codex-missing"}, {}, {}, "codex-missing"),
    "unknown_provenance": ({"provenance": "hand_written"}, {}, {}, "hand_written"),
    "provider_fixture_without_fixture": ({"fixture": None}, {}, {}, "parse_case"),
    "fixture_outside_family": ({}, {}, {"path": "../escaped.jsonl"}, "escaped.jsonl"),
    "fixture_hash_mismatch": ({}, {}, {"sha256": "0" * 64}, FIXTURE_NAME),
    "fixture_unknown_cli_format": ({}, {}, {"cli_format": "vim"}, "vim"),
}


@pytest.mark.parametrize("refusal", sorted(REFUSALS))
def test_loader_refuses_an_invalid_corpus(tmp_path: Path, refusal: str) -> None:
    case_overrides, manifest_overrides, fixture_overrides, offender = REFUSALS[refusal]
    if refusal == "fixture_outside_family":
        (tmp_path / "escaped.jsonl").write_text(FIXTURE_TEXT)
    corpus = _write_corpus(
        tmp_path,
        {"cases.json": [_case("parse_case", **case_overrides)]},
        manifest_overrides=manifest_overrides,
        fixture_overrides=fixture_overrides,
    )
    with pytest.raises(ValueError, match=offender):
        sessions_transcripts_corpus.load_corpus(corpus)


def test_loader_refuses_a_duplicate_case_id(tmp_path: Path) -> None:
    corpus = _write_corpus(
        tmp_path,
        {
            "a.json": [_case("parse_twice")],
            "b.json": [_case("parse_twice", kind="statistics")],
        },
    )
    with pytest.raises(ValueError, match="parse_twice"):
        sessions_transcripts_corpus.load_corpus(corpus)


def test_record_corpus_fills_expect_only_under_the_record_flag(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    corpus = _write_corpus(tmp_path, {"cases.json": [_case("parse_claude_minimal")]})
    case_file = corpus / "cases" / "cases.json"
    before = case_file.read_bytes()

    monkeypatch.delenv(RECORD_ENV, raising=False)
    sessions_transcripts_corpus.record_corpus(corpus)
    unchanged = case_file.read_bytes() == before

    monkeypatch.setenv(RECORD_ENV, "1")
    sessions_transcripts_corpus.record_corpus(corpus)
    recorded = json.loads(case_file.read_text())["cases"][0].get("expect")

    assert unchanged, "record_corpus must not write a case file without the record flag"
    assert recorded, "record_corpus must fill the case's expect block under the record flag"
    _manifest_read, cases = sessions_transcripts_corpus.load_corpus(corpus)
    assert recorded == sessions_transcripts_corpus.replay_case(cases[0]), (
        "the recorded expect block must equal a fresh replay of the case"
    )
