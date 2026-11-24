"""Sessions transcripts corpus contracts: the committed manifest, the loader and the recorder.

The committed manifest is read through ``sessions_transcripts_corpus.load_corpus``. The
expectation kinds, CLI formats and synthesized edge cases it must declare are constants in this
file, so editing the committed JSON cannot relax them. Loader refusals and the recorder run
against small synthetic corpora written to ``tmp_path`` from the dictionaries below, never
against a copy of the committed corpus.

The committed cases are checked against ``REQUIRED_CASES``: each required id must be present
with its declared kind, provenance, fixture or CLI format, edge case and operation, must replay
to its recorded ``expect``, and must change outcome when the production path it exercises is
broken. That path is derived here from the case's kind and CLI format or operation, never read
from the case, so a case cannot name a path it does not reach. A broken path is replaced in
every loaded module that binds it (a class method on its class), so the recorder may import it
by name or through its module. Each of those tests asserts the required-case floor before it
replays anything, so an empty corpus fails rather than passing vacuously.
"""

from __future__ import annotations

import contextlib
import hashlib
import importlib
import json
import sys
from collections.abc import Iterator
from pathlib import Path
from typing import Any, NoReturn
from unittest import mock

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


# One provider fixture per CLI format, by manifest fixture name.
REQUIRED_FIXTURES = {
    "claude-golden-path": "claude",
    "codex-golden-path": "codex",
    "droid-golden-path": "droid",
    "grok-golden-path": "grok",
    "agy-print-tool-calls": "agy",
}
# Kinds recorded once per provider fixture.
PER_FIXTURE_KINDS = ("parsed", "normalized", "statistics", "token_event")


def _fixture_case_id(kind: str, fixture: str) -> str:
    return f"{kind}_{fixture.replace('-', '_')}"


def _required(kind: str, provenance: str, **fields: str) -> dict[str, str]:
    return {"kind": kind, "provenance": provenance, **fields}


# Each required case id with the attributes its committed case must carry.
REQUIRED_CASES: dict[str, dict[str, str]] = {
    **{
        _fixture_case_id(kind, fixture): _required(kind, "provider_fixture", fixture=fixture)
        for kind in PER_FIXTURE_KINDS
        for fixture in REQUIRED_FIXTURES
    },
    "observation_claude_unknown_block": _required("observation", "synthetic", cli_format="claude"),
    **{
        f"edge_{edge}": _required("parsed", "synthetic", cli_format="claude", edge_case=edge)
        for edge in (
            "unicode_line_separators",
            "truncated_final_line",
            "unknown_record_types",
            "interrupted_turns",
        )
    },
    "edge_gzip_archive_seek_index": _required(
        "index",
        "synthetic",
        cli_format="claude",
        edge_case="gzip_archive_seek_index",
        operation="gzip_seek",
    ),
    "path_detect_source_per_provider": _required("path", "synthetic", operation="detect"),
    "path_find_on_disk_per_provider": _required("path", "synthetic", operation="find"),
    "path_find_on_disk_refusals": _required("path", "synthetic", operation="find"),
    "path_claude_subagent_transcripts": _required(
        "path", "synthetic", cli_format="claude", operation="supplemental"
    ),
    "path_droid_parent_epochs": _required(
        "path", "synthetic", cli_format="droid", operation="supplemental"
    ),
    "path_effective_source_precedence": _required(
        "path", "synthetic", operation="effective_source"
    ),
    "archive_backup_writes_blocked_gzip": _required("archive", "synthetic", operation="backup"),
    "archive_restore_outcomes": _required("archive", "synthetic", operation="restore"),
    "archive_dir_resolution": _required("archive", "synthetic", operation="archive_dir"),
    "index_build_claude_golden_path": _required(
        "index", "provider_fixture", fixture="claude-golden-path", operation="build"
    ),
    "index_sidecar_layout": _required(
        "index", "provider_fixture", fixture="claude-golden-path", operation="sidecar"
    ),
    "index_resume_equals_rebuild": _required(
        "index", "synthetic", cli_format="claude", operation="resume"
    ),
    "index_gzip_stale_rebuild": _required(
        "index", "synthetic", cli_format="claude", operation="gzip_stale"
    ),
}
# Raw separators the Unicode edge case must carry inside a JSON string.
UNICODE_SEPARATORS = ("\u0085", " ", " ")
# Production paths broken per kind, or per (kind, operation), as (module, attribute) pairs.
# A dotted attribute names a method on a class; ``parsed`` breaks the CLI format's parser.
KIND_SEAMS: dict[str, tuple[str, str]] = {
    "normalized": ("gobby.sessions.transcript_normalization", "normalize_transcript_records"),
    "statistics": ("gobby.sessions.message_stats", "compute_message_stats"),
    "token_event": (
        "gobby.sessions.transcript_processing",
        "TranscriptProcessingMixin._persist_session_token_usage",
    ),
    "observation": ("gobby.sessions.observation_tracker", "ObservationTracker._observe"),
}
OPERATION_SEAMS: dict[tuple[str, str], tuple[str, str]] = {
    ("path", "detect"): ("gobby.sessions.transcript_paths", "detect_source_from_path"),
    ("path", "find"): ("gobby.sessions.transcript_paths", "find_transcript_on_disk"),
    ("path", "supplemental"): (
        "gobby.sessions.transcript_paths",
        "find_supplemental_transcripts_on_disk",
    ),
    ("path", "effective_source"): ("gobby.sessions.transcript_source", "_resolve_effective_source"),
    ("archive", "backup"): ("gobby.sessions.transcript_archive", "backup_transcript"),
    ("archive", "restore"): ("gobby.sessions.transcript_archive", "restore_transcript"),
    ("archive", "archive_dir"): ("gobby.sessions.transcript_archive", "get_archive_dir"),
    ("index", "build"): ("gobby.sessions.transcript_index", "build_index_from_file"),
    ("index", "sidecar"): ("gobby.sessions.transcript_index", "rebuild_and_persist_index"),
    ("index", "resume"): ("gobby.sessions.transcript_index_resume", "extend_index_from_file"),
    ("index", "gzip_seek"): ("gobby.sessions.gzip_seek_index", "iter_gzip_block_raw_lines"),
    ("index", "gzip_stale"): ("gobby.sessions.gzip_seek_index", "load_gzip_block_index"),
}
# Text no recorded transcript answer contains, so a broken path cannot pass as recorded output.
BROKEN_PATH = "corpus reach check: production path broken"


class _PathBrokenError(BaseException):
    """Raised by a production path the reach check has broken.

    It derives from ``BaseException`` so no ``except Exception`` handler in the transcript stack
    can swallow it and hide that the broken path ran.
    """


def _broken(*_args: object, **_kwargs: object) -> NoReturn:
    raise _PathBrokenError(BROKEN_PATH)


def _committed_cases_by_id() -> dict[str, dict[str, Any]]:
    _manifest_read, cases = sessions_transcripts_corpus.load_corpus(
        sessions_transcripts_corpus.CORPUS_DIR
    )
    return {str(case["id"]): case for case in cases}


def _required_cases() -> dict[str, dict[str, Any]]:
    """The committed required cases, after asserting every required id is present."""
    committed = _committed_cases_by_id()
    missing = sorted(set(REQUIRED_CASES) - set(committed))
    assert not missing, f"{len(missing)} required transcript cases are missing: {missing}"
    return {case_id: committed[case_id] for case_id in REQUIRED_CASES}


def _seam(case: dict[str, Any]) -> tuple[object, str]:
    """The ``(owner, attribute)`` a case's kind and CLI format or operation exercise."""
    kind = str(case.get("kind"))
    if kind == "parsed":
        return PARSER_REGISTRY[str(case.get("cli_format"))], "parse_lines"
    module_name, dotted = KIND_SEAMS.get(kind) or OPERATION_SEAMS[(kind, str(case["operation"]))]
    owner: object = importlib.import_module(module_name)
    *classes, attribute = dotted.split(".")
    for name in classes:
        owner = getattr(owner, name)
    return owner, attribute


@contextlib.contextmanager
def _path_broken(owner: object, attribute: str) -> Iterator[None]:
    """Break ``owner.attribute``; a module function is broken in every module that binds it."""
    with contextlib.ExitStack() as stack:
        if isinstance(owner, type):
            stack.enter_context(mock.patch.object(owner, attribute, _broken))
        else:
            original = getattr(owner, attribute)
            for module in list(sys.modules.values()):
                if getattr(module, "__dict__", {}).get(attribute) is original:
                    stack.enter_context(mock.patch.object(module, attribute, _broken))
        yield


def _outcome(case: dict[str, Any]) -> object:
    try:
        return sessions_transcripts_corpus.replay_case(case)
    except _PathBrokenError:
        return BROKEN_PATH


def test_committed_manifest_pins_a_provider_fixture_per_cli_format() -> None:
    fixtures = _committed_manifest().get("fixtures", {})
    pinned = {name: fixtures.get(name, {}).get("cli_format") for name in REQUIRED_FIXTURES}
    assert pinned == REQUIRED_FIXTURES, (
        f"the committed manifest pins {pinned}, not one provider fixture per CLI format"
    )


def test_committed_corpus_carries_the_required_cases() -> None:
    cases = _required_cases()
    wrong = [
        f"{case_id}: {field} {cases[case_id].get(field)!r} is not {value!r}"
        for case_id, fields in REQUIRED_CASES.items()
        for field, value in fields.items()
        if cases[case_id].get(field) != value
    ]
    assert not wrong, f"required transcript cases with the wrong attributes: {wrong}"


def test_edge_cases_carry_their_synthesized_input() -> None:
    cases = _required_cases()
    unicode_text = str(cases["edge_unicode_line_separators"].get("text", ""))
    truncated_text = str(cases["edge_truncated_final_line"].get("text", ""))
    absent = [sep for sep in UNICODE_SEPARATORS if sep not in unicode_text]
    assert not absent, f"the Unicode edge case lacks raw separators {[hex(ord(s)) for s in absent]}"
    assert truncated_text and not truncated_text.endswith("\n"), (
        "the truncated edge case must end on a fragment with no line feed"
    )


def test_required_cases_replay_to_their_recorded_expect() -> None:
    cases = _required_cases()
    mismatched = [
        case_id
        for case_id, case in cases.items()
        if "expect" not in case or sessions_transcripts_corpus.replay_case(case) != case["expect"]
    ]
    assert not mismatched, f"required transcript cases that do not replay: {mismatched}"


def test_required_cases_change_outcome_when_their_path_is_broken() -> None:
    cases = _required_cases()
    unreached: list[str] = []
    for case_id, case in cases.items():
        owner, attribute = _seam(case)
        with _path_broken(owner, attribute):
            if _outcome(case) != BROKEN_PATH:
                unreached.append(f"{case_id}: outcome unchanged with {attribute} broken")
    assert not unreached, f"required transcript cases that never reach their path: {unreached}"
