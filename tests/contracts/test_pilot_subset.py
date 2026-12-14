"""Subset recording, the shared-family skip, pin modules, the head-insensitive comparison and
the discovery name scan.

No daemon starts here. The subset tests read a synthetic corpus and drive the family recorder
through a fake run database and daemon that count what was started; the recorder CLI tests
replace the family recorder, the provider edge and the per-case run with fakes.
"""

from __future__ import annotations

import json
import tempfile
from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from pathlib import Path
from typing import Any

import pytest
import yaml

from tests.contracts import (
    corpus_v3,
    pilot_compare,
    pilot_family,
    pilot_replay,
    pilot_writer,
    recorder_v3,
    recorder_v3_isolation,
    recorder_v3_pins,
    rules_corpus,
)
from tests.fixtures.bundled_references import bundled_references

pytestmark = pytest.mark.unit

FAMILY = "pilot_subset"
OTHER = "pilot_other"
EMPTY = "pilot_empty"
UNSHARED = "pilot_single"
FIRST, SECOND, THIRD, FOURTH = (f"pilot_subset_{part}" for part in ("a", "b", "c", "d"))
FOREIGN = "pilot_other_e"
HEAD_ONE, HEAD_TWO = "1" * 40, "2" * 40


def _template(name: str, family: str = FAMILY, **extra: Any) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": name,
        "kind": "http",
        "family": family,
        "credential": "none",
        "request": {"method": "GET", "path": "/api/auth/status", "query": {}, "headers": {}},
        **extra,
    }


TEMPLATES = (
    _template(FIRST),
    _template(SECOND, group="second"),
    _template(THIRD),
    _template(FOURTH),
    _template(FOREIGN, family=OTHER),
)
FAMILIES = {name: {"parity": "proxy", "origin": "python"} for name in (FAMILY, OTHER, EMPTY)}
MANIFEST = {
    "schema_version": 3,
    "cases": [f"{template['name']}.json" for template in TEMPLATES],
    "families": FAMILIES,
    "shared_families": [FAMILY, OTHER],
}


def _plan(**selection: Any) -> dict[str, list[str]]:
    return pilot_replay.select_plan(TEMPLATES, MANIFEST, family=FAMILY, **selection).groups


def test_subset_plan_keeps_only_the_named_cases_in_manifest_order() -> None:
    assert _plan(cases=[FOURTH, FIRST]) == {FAMILY: [FIRST, FOURTH]}, (
        "the subset is not the named cases in manifest order"
    )


def test_subset_plan_leaves_out_a_group_with_no_named_case() -> None:
    assert _plan() == {FAMILY: [FIRST, THIRD, FOURTH], f"{FAMILY}/second": [SECOND]}
    assert _plan(cases=[SECOND]) == {f"{FAMILY}/second": [SECOND]}, (
        "a group none of whose cases is named is still planned"
    )


@pytest.mark.parametrize("name", ["pilot_subset_missing", FOREIGN], ids=["unknown", "foreign"])
def test_subset_plan_refuses_an_unknown_or_foreign_name(name: str) -> None:
    with pytest.raises(pilot_replay.SubsetError, match=name):
        _plan(cases=[FIRST, name])


def test_subset_plan_reverse_reverses_the_subset() -> None:
    assert _plan(cases=[FIRST, THIRD, FOURTH], reverse=True) == {FAMILY: [FOURTH, THIRD, FIRST]}, (
        "the reverse schedule does not reverse the named cases"
    )


def _write_corpus(root: Path, templates: tuple[dict[str, Any], ...] = TEMPLATES) -> Path:
    (root / "templates").mkdir(parents=True)
    for template in templates:
        text = json.dumps(template)
        (root / "templates" / f"{template['name']}.json").write_text(text)
        (root / f"{template['name']}.json").write_text(text)
    manifest = {**MANIFEST, "cases": [f"{template['name']}.json" for template in templates]}
    (root / "manifest.json").write_text(json.dumps(manifest))
    return root


class _FakeDaemon:
    pid = 4242

    def operator_headers(self) -> dict[str, str]:
        return {}


def _fake_group_run(
    monkeypatch: pytest.MonkeyPatch, started: list[str], recorded: list[str]
) -> None:
    """Replace the run database, group daemon, audit and per-case recording with counters."""

    @contextmanager
    def fake_daemon(
        run: object, *, run_root: Path, startup: object = None, edge: object
    ) -> Iterator[Any]:
        started.append(run_root.name)
        yield _FakeDaemon()

    @contextmanager
    def fake_database() -> Iterator[object]:
        yield object()

    @contextmanager
    def no_audit(home: Path, log: Path) -> Iterator[None]:
        yield None

    def fake_record(run: object, daemon: object, template: Mapping[str, Any], **_: Any) -> Any:
        recorded.append(str(template["name"]))
        return dict(template)

    def no_seed(registry: object, daemon: object, run: object) -> None:
        return None

    monkeypatch.setattr(recorder_v3_isolation, "isolated_recorder_daemon", fake_daemon)
    monkeypatch.setattr(recorder_v3_isolation, "observed_writes", no_audit)
    monkeypatch.setattr(recorder_v3, "open_run_database", fake_database)
    monkeypatch.setattr(recorder_v3, "record_template", fake_record)
    monkeypatch.setattr(pilot_replay, "_seed_registry", no_seed)
    monkeypatch.setattr(pilot_replay, "_recording_head", lambda: HEAD_ONE)


def test_family_recorder_starts_only_the_named_cases_groups(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    started: list[str] = []
    recorded: list[str] = []
    _fake_group_run(monkeypatch, started, recorded)
    result = pilot_replay.record_family(
        FAMILY,
        corpus_dir=_write_corpus(tmp_path / "corpus"),
        scratch=tmp_path / "scratch",
        real_home=tmp_path / "home",
        cases=[THIRD, FIRST],
        edge=pilot_replay.FakeEdge(tmp_path / "edge"),
    )
    assert len(started) == 1, f"{len(started)} group daemons started for one named group"
    assert recorded == [FIRST, THIRD], "the recorder ran cases that were not named"
    assert [case.name for case in result.cases] == [FIRST, THIRD]


def test_family_recorder_records_a_reversed_subset_in_reverse(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    started: list[str] = []
    recorded: list[str] = []
    _fake_group_run(monkeypatch, started, recorded)
    result = pilot_replay.record_family(
        FAMILY,
        corpus_dir=_write_corpus(tmp_path / "corpus"),
        scratch=tmp_path / "scratch",
        real_home=tmp_path / "home",
        cases=[FIRST, FOURTH, THIRD],
        reverse=True,
        edge=pilot_replay.FakeEdge(tmp_path / "edge"),
    )
    assert recorded == [FOURTH, THIRD, FIRST], "the reverse subset was not recorded in reverse"
    assert [case.name for case in result.cases] == [FIRST, THIRD, FOURTH], (
        "the recording is not returned in manifest order"
    )


def test_family_writer_forwards_the_named_cases(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls: list[dict[str, Any]] = []

    def fake(family: str, **kwargs: Any) -> pilot_replay.FamilyRecording:
        calls.append({"family": family, **kwargs})
        return pilot_replay.FamilyRecording()

    monkeypatch.setattr(pilot_replay, "record_family", fake)
    pilot_replay.record_family_to(
        FAMILY,
        out=tmp_path / "out",
        corpus_dir=tmp_path / "corpus",
        scratch=tmp_path / "scratch",
        reverse=True,
        cases=[SECOND],
        edge=pilot_replay.FakeEdge(tmp_path / "edge"),
    )
    assert [(call["family"], call["cases"], call["reverse"]) for call in calls] == [
        (FAMILY, [SECOND], True)
    ], "the family writer does not pass the named cases to the family recorder"


def _family_calls(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> list[dict[str, Any]]:
    calls: list[dict[str, Any]] = []

    def fake(family: str, **kwargs: Any) -> pilot_replay.FamilyRecording:
        calls.append({"family": family, **kwargs})
        return pilot_replay.FamilyRecording()

    monkeypatch.setattr(pilot_replay, "record_family_to", fake)
    monkeypatch.setattr(tempfile, "mkdtemp", lambda prefix: str(tmp_path / "scratch"))
    return calls


class _FakeEdge:
    def __init__(self, root: Path) -> None:
        self.root = root

    def start(self) -> None:
        return None

    def stop(self) -> None:
        return None


def _own_run_calls(monkeypatch: pytest.MonkeyPatch) -> list[str]:
    recorded: list[str] = []

    def fake(template: Mapping[str, Any], **_: Any) -> dict[str, Any]:
        recorded.append(str(template["name"]))
        return dict(template)

    monkeypatch.setattr(recorder_v3, "FakeEdge", _FakeEdge)
    monkeypatch.setattr(recorder_v3, "record_in_own_run", fake)
    return recorded


def test_cases_flag_reaches_the_family_recorder(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls = _family_calls(monkeypatch, tmp_path)
    argv = ["--family", FAMILY, "--cases", f"{THIRD},{FIRST}", "--out", str(tmp_path / "out")]
    assert recorder_v3.main(argv) == 0
    assert [list(call.get("cases") or ()) for call in calls] == [[THIRD, FIRST]], (
        "the named cases do not reach the family recorder"
    )


@pytest.mark.parametrize("flag", [["--cases", FIRST], ["--pins"]], ids=["cases", "pins"])
def test_cases_and_pins_flags_need_a_family(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, flag: list[str]
) -> None:
    calls = _family_calls(monkeypatch, tmp_path)
    recorded = _own_run_calls(monkeypatch)
    (tmp_path / "templates").mkdir()
    argv = [*flag, "--templates", str(tmp_path / "templates"), "--out", str(tmp_path / "out")]
    with pytest.raises(SystemExit):
        recorder_v3.main(argv)
    assert calls == [] and recorded == [], "a flag that needs a family recorded something"


def test_pins_flag_writes_the_pin_module_and_records_nothing(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls = _family_calls(monkeypatch, tmp_path)
    pinned: list[str] = []

    def fake_pins(family: str, **_: Any) -> Path:
        pinned.append(family)
        return tmp_path / f"{family}.py"

    monkeypatch.setattr(recorder_v3_pins, "write_pins", fake_pins)
    assert recorder_v3.main(["--family", FAMILY, "--pins"]) == 0
    assert pinned == [FAMILY], "--pins did not write the family's pin module"
    assert calls == [], "--pins recorded the family"


def test_run_without_a_family_skips_shared_family_templates(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    recorded = _own_run_calls(monkeypatch)
    single = _template("pilot_single_x", family=UNSHARED)
    corpus = _write_corpus(tmp_path / "corpus", (*TEMPLATES, single))
    manifest = json.loads((corpus / "manifest.json").read_text())
    monkeypatch.setattr(corpus_v3, "load_manifest", lambda directory: manifest)
    argv = ["--templates", str(corpus / "templates"), "--out", str(tmp_path / "out")]
    assert recorder_v3.main(argv) == 0
    assert recorded == ["pilot_single_x"], "a shared-family template was recorded on its own"


def test_run_without_a_family_gives_an_own_case_the_startup_named_after_it(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    startups: dict[str, Any] = {}

    def fake(template: Mapping[str, Any], **kwargs: Any) -> dict[str, Any]:
        startups[str(template["name"])] = kwargs.get("startup")
        return dict(template)

    monkeypatch.setattr(recorder_v3, "FakeEdge", _FakeEdge)
    monkeypatch.setattr(recorder_v3, "record_in_own_run", fake)
    single = _template("pilot_single_x", family=UNSHARED)
    corpus = _write_corpus(tmp_path / "corpus", (*TEMPLATES, single))
    added = {"sql": ["pilot_single_x.sql"]}
    manifest = {
        **json.loads((corpus / "manifest.json").read_text()),
        "groups": {UNSHARED: {"pilot_single_x": added}},
    }
    monkeypatch.setattr(corpus_v3, "load_manifest", lambda directory: manifest)
    argv = ["--templates", str(corpus / "templates"), "--out", str(tmp_path / "out")]
    assert recorder_v3.main(argv) == 0
    assert startups == {"pilot_single_x": added}, (
        f"the own run does not apply the startup named after its case: {startups}"
    )


EXPECTED_PIN = '''"""Case files of the pilot_subset family in manifest order, written by the recorder's --pins."""

PILOT_SUBSET: tuple[str, ...] = (
    "pilot_subset_a.json",
    "pilot_subset_b.json",
    "pilot_subset_c.json",
    "pilot_subset_d.json",
)
'''
EXPECTED_EMPTY_PIN = '''"""Case files of the pilot_empty family in manifest order, written by the recorder's --pins."""

PILOT_EMPTY: tuple[str, ...] = ()
'''


def test_pin_module_lists_the_family_case_files_in_manifest_order(tmp_path: Path) -> None:
    corpus = _write_corpus(tmp_path / "corpus")
    out = tmp_path / "pins"
    written = recorder_v3_pins.write_pins(FAMILY, corpus_dir=corpus, out_dir=out)
    assert written == out / f"{FAMILY}.py" and written.is_file(), "no pin module was written"
    assert written.read_text() == EXPECTED_PIN, "the pin module text differs"
    empty = recorder_v3_pins.write_pins(EMPTY, corpus_dir=corpus, out_dir=out)
    assert empty.is_file(), "no pin module was written for a family with no case"
    assert empty.read_text() == EXPECTED_EMPTY_PIN, "the empty pin module text differs"


def test_pin_module_refuses_a_family_absent_from_the_manifest(tmp_path: Path) -> None:
    corpus = _write_corpus(tmp_path / "corpus")
    out = tmp_path / "pins"
    with pytest.raises(recorder_v3_pins.PinError, match="pilot_absent"):
        recorder_v3_pins.write_pins("pilot_absent", corpus_dir=corpus, out_dir=out)
    assert not out.exists() or list(out.iterdir()) == [], "a refused family left a pin module"


def _recorded(name: str, head: str, status: int = 200) -> dict[str, Any]:
    return {
        **_template(name),
        "tags": [f"head:{head}", "scope:case"],
        "response": {"status": status, "headers": {}, "body": {"ok": True}},
    }


def _recording_dirs(
    root: Path, committed: list[dict[str, Any]], scratch: list[dict[str, Any]]
) -> tuple[Path, Path]:
    dirs = (root / "committed", root / "scratch")
    for directory, cases in zip(dirs, (committed, scratch), strict=True):
        directory.mkdir(parents=True)
        for case in cases:
            (directory / f"{case['name']}.json").write_text(json.dumps(case, indent=2) + "\n")
    return dirs


def test_compare_ignores_only_the_head_tag(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    committed, scratch = _recording_dirs(
        tmp_path, [_recorded(FIRST, HEAD_ONE)], [_recorded(FIRST, HEAD_TWO)]
    )
    report = pilot_compare.compare(committed, scratch, cases=[FIRST])
    assert report.compared == (FIRST,), "the named case was not compared"
    assert report.differences == (), "a head tag alone counts as a difference"
    assert pilot_compare.main([str(committed), str(scratch), "--cases", FIRST]) == 0
    assert capsys.readouterr().out == "", "an equal recording printed a difference"


def _tagged_after_name(case: dict[str, Any], head: str) -> dict[str, Any]:
    """``case`` as the recorder writes it now: a head tag between its name and the rest."""
    name, *rest = case.items()
    return dict([name, ("tags", [f"head:{head}"]), *rest])


@pytest.mark.parametrize(
    ("status", "pointer"), [(200, None), (201, "/response/status")], ids=["equal", "differs"]
)
def test_compare_drops_a_head_only_tags_key_wherever_it_sits(
    tmp_path: Path, status: int, pointer: str | None
) -> None:
    """A committed case with no tags key equals its re-recording that only adds a head tag.

    Where the re-recording differs elsewhere, the true first difference is named, never the
    position of the added key.
    """
    committed_case = {
        key: value for key, value in _recorded(FIRST, HEAD_ONE).items() if key != "tags"
    }
    scratch_case = _tagged_after_name(
        {**committed_case, "response": {**committed_case["response"], "status": status}},
        HEAD_TWO,
    )
    committed, scratch = _recording_dirs(tmp_path, [committed_case], [scratch_case])
    report = pilot_compare.compare(committed, scratch, cases=[FIRST])
    expected = (
        ()
        if pointer is None
        else (pilot_compare.Difference(FIRST, f"first difference at {pointer}"),)
    )
    assert report.differences == expected


@pytest.mark.parametrize(("empty_side", "pointer"), [("committed", "/tags"), ("scratch", "/name")])
def test_compare_keeps_an_explicit_empty_tags_key_that_held_no_head_tag(
    tmp_path: Path, empty_side: str, pointer: str
) -> None:
    """Only a removed head tag drops the ``tags`` key; an explicit ``tags: []`` still differs.

    The pointer names the committed case's key where the two key orders part.
    """
    untagged = {key: value for key, value in _recorded(FIRST, HEAD_ONE).items() if key != "tags"}
    first, *rest = untagged.items()
    empty_tags = dict([first, ("tags", []), *rest])
    committed_case, scratch_case = (
        (empty_tags, untagged) if empty_side == "committed" else (untagged, empty_tags)
    )
    committed, scratch = _recording_dirs(tmp_path, [committed_case], [scratch_case])
    report = pilot_compare.compare(committed, scratch, cases=[FIRST])
    assert report.differences == (
        pilot_compare.Difference(FIRST, f"first difference at {pointer}"),
    )


def test_compare_names_the_first_differing_pointer(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    committed, scratch = _recording_dirs(
        tmp_path,
        [_recorded(FIRST, HEAD_ONE), _recorded(THIRD, HEAD_ONE)],
        [_recorded(FIRST, HEAD_TWO, status=201), _recorded(THIRD, HEAD_TWO)],
    )
    argv = [str(committed), str(scratch), "--cases", f"{FIRST},{THIRD}"]
    assert pilot_compare.main(argv) == 1, "a changed field compares equal"
    lines = capsys.readouterr().out.splitlines()
    assert len(lines) == 1, f"{len(lines)} lines printed for one differing case"
    assert FIRST in lines[0] and "/response/status" in lines[0], "the pointer is not named"


def test_compare_fails_on_a_missing_file(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    committed, scratch = _recording_dirs(tmp_path, [_recorded(FIRST, HEAD_ONE)], [])
    assert pilot_compare.main([str(committed), str(scratch), "--cases", FIRST]) == 1, (
        "a missing re-recording compares equal"
    )
    assert FIRST in capsys.readouterr().out, "the missing case is not named"


SYNTHETIC_NAME = "pilot-synthetic-seat"


def _discovery_case(arguments: Mapping[str, Any], description: str) -> dict[str, Any]:
    tool = {"name": "pilot_tool", "description": description}
    return {
        "schema_version": 3,
        "name": "pilot_discovery",
        "kind": "mcp",
        "invocation": {
            "transport": "http",
            "server": "gobby",
            "tool": "list_tools",
            "arguments": dict(arguments),
        },
        "response": {
            "result": {
                "content": [{"type": "text", "text": json.dumps({"tools": [tool]})}],
                "structuredContent": {"tools": [tool]},
            }
        },
    }


def _scan(case: Mapping[str, Any]) -> list[str]:
    text = pilot_family.name_scan_text(case)
    return rules_corpus.find_bundled_name_mentions_in_texts([("case", text)], [SYNTHETIC_NAME])


def test_discovery_scan_finds_a_name_after_a_non_ascii_character() -> None:
    case = _discovery_case({"server_name": f"x…{SYNTHETIC_NAME}"}, "plain")
    assert _scan(case) == [f"case names {SYNTHETIC_NAME!r}"], (
        "a name after a non-ASCII character in a kept field was missed"
    )


def test_discovery_scan_finds_a_name_after_a_non_ascii_character_in_the_text_content() -> None:
    case = _discovery_case({"server_name": "plain"}, "plain")
    kept = {"name": f"x…{SYNTHETIC_NAME}", "description": "plain"}
    text = json.dumps({"tools": [kept]}, ensure_ascii=False)
    case["response"]["result"]["content"] = [{"type": "text", "text": text}]
    assert _scan(case) == [f"case names {SYNTHETIC_NAME!r}"], (
        "a name after a non-ASCII character in a kept text-content field was missed"
    )


def test_discovery_scan_blanks_only_the_product_tool_text() -> None:
    case = _discovery_case({"server_name": "plain"}, f"see {SYNTHETIC_NAME}")
    assert _scan(case) == [], "the product's own tool description was scanned"


KEPT_NAME = "pilot-synthetic-kept-seat"
REST_DISCOVERY_ROUTES = {
    ("GET", "/api/mcp/tools"),
    ("GET", "/api/mcp/pilot-server/tools"),
    ("POST", "/api/mcp/tools/schema"),
}
REST_OTHER_ROUTES = {
    ("POST", "/api/mcp/tools/call"),
    ("POST", "/api/mcp/pilot-server/tools/pilot_tool"),
    ("POST", "/api/mcp/pilot-server/tools/schema"),
    ("GET", "/api/mcp/servers"),
    ("POST", "/api/mcp/tools"),
    ("GET", "/api/mcp/tools/schema"),
}


def _rest_case(method: str, path: str, request_body: Any, response_body: Any) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": "pilot_rest_discovery",
        "kind": "http",
        "request": {
            "method": method,
            "path": path,
            "query": {},
            "headers": {},
            "body": request_body,
        },
        "response": {"status": 200, "headers": {}, "body": response_body},
    }


def _scan_names(case: Mapping[str, Any]) -> list[str]:
    text = pilot_family.name_scan_text(case)
    return rules_corpus.find_bundled_name_mentions_in_texts(
        [("case", text)], [SYNTHETIC_NAME, KEPT_NAME]
    )


def _listing_body() -> dict[str, Any]:
    tool = {
        "name": f"x {KEPT_NAME}",
        "brief": f"see {SYNTHETIC_NAME}",
        "description": f"see {SYNTHETIC_NAME}",
        "inputSchema": {"properties": {SYNTHETIC_NAME: {"type": "string"}}},
    }
    return {"success": True, "tools": [tool]}


def test_discovery_routes_are_the_rest_listing_and_schema_routes() -> None:
    covered = {
        (method, path)
        for method, path in REST_DISCOVERY_ROUTES | REST_OTHER_ROUTES
        if pilot_family.is_discovery_case(_rest_case(method, path, None, {}))
    }
    assert covered == REST_DISCOVERY_ROUTES, (
        f"discovery routes {sorted(covered)} differ from {sorted(REST_DISCOVERY_ROUTES)}"
    )


def test_rest_listing_scan_blanks_only_the_product_tool_text() -> None:
    case = _rest_case("GET", "/api/mcp/pilot-server/tools", None, _listing_body())
    assert _scan_names(case) == [f"case names {KEPT_NAME!r}"], (
        "a REST listing scan did not blank exactly the tool brief, description and inputSchema"
    )


def test_rest_schema_scan_keeps_the_request_and_blanks_the_tool_text() -> None:
    request = {"server_name": "pilot-server", "tool_name": KEPT_NAME}
    answer = {
        "success": True,
        "name": "pilot_tool",
        "description": f"see {SYNTHETIC_NAME}",
        "inputSchema": {"properties": {"note": {"description": f"see {SYNTHETIC_NAME}"}}},
    }
    case = _rest_case("POST", "/api/mcp/tools/schema", request, answer)
    assert _scan_names(case) == [f"case names {KEPT_NAME!r}"], (
        "a REST schema scan did not keep the request and blank the tool text"
    )


def test_rest_tool_text_is_blanked_on_the_listing_route_only() -> None:
    listing = _rest_case("GET", "/api/mcp/tools", None, {"success": True, "note": "plain"})
    listing["response"]["body"]["tools"] = {"pilot-server": _listing_body()["tools"]}
    called = _rest_case("POST", "/api/mcp/tools/call", {"server_name": "pilot-server"}, {})
    called["response"]["body"] = listing["response"]["body"]
    found = {"listing": _scan_names(listing), "call": _scan_names(called)}
    assert found == {
        "listing": [f"case names {KEPT_NAME!r}"],
        "call": [f"case names {SYNTHETIC_NAME!r}", f"case names {KEPT_NAME!r}"],
    }, f"the tool text exemption reached past the discovery routes: {found}"


def test_rest_listing_case_file_passes_the_corpus_scan(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    body = _listing_body()
    body["tools"][0]["name"] = "pilot_tool"
    case = _rest_case(
        "GET", "/api/mcp/tools", None, {"success": True, "tools": {"s": body["tools"]}}
    )
    case["name"] = "pilot_rest_listing"
    assert _corpus_scan(tmp_path, monkeypatch, case) == [], (
        "a REST listing case file was refused for the product's own tool text"
    )


def _plain_tool(**extra: Any) -> dict[str, Any]:
    return {
        "name": "pilot_tool",
        "brief": "plain",
        "description": "plain",
        "inputSchema": {"properties": {"note": {"type": "string"}}},
        **extra,
    }


def _name_in_answer_field(case: dict[str, Any]) -> None:
    case["response"]["body"]["tools"] = [_plain_tool(title=f"see {SYNTHETIC_NAME}")]


def _name_in_tool_name(case: dict[str, Any]) -> None:
    case["response"]["body"]["tools"] = [_plain_tool(name=f"x {SYNTHETIC_NAME}")]


def _name_in_request(case: dict[str, Any]) -> None:
    case["response"]["body"]["tools"] = [_plain_tool()]
    if case["request"]["method"] == "GET":
        case["request"]["query"] = {"server_filter": SYNTHETIC_NAME}
    else:
        case["request"]["body"] = {"server_name": "pilot-server", "tool_name": SYNTHETIC_NAME}


@pytest.mark.parametrize(
    "place",
    [_name_in_answer_field, _name_in_tool_name, _name_in_request],
    ids=["answer_field", "tool_name", "request"],
)
@pytest.mark.parametrize(
    ("method", "path"), sorted(REST_DISCOVERY_ROUTES), ids=lambda part: str(part)
)
def test_rest_discovery_case_file_still_finds_a_name_outside_the_tool_text(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    place: Callable[[dict[str, Any]], None],
    method: str,
    path: str,
) -> None:
    case = _rest_case(method, path, None, {"success": True})
    case["name"] = "pilot_rest_discovery_kept"
    place(case)
    assert _corpus_scan(tmp_path, monkeypatch, case) == [
        f"pilot_rest_discovery_kept.json names {SYNTHETIC_NAME!r}"
    ], f"a name outside the tool text of a {method} {path} case was blanked"


CONTROL_CHARACTERS = pytest.mark.parametrize(
    "control", ["\n", "\t", "\r"], ids=["newline", "tab", "carriage_return"]
)


def _corpus_scan(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    case: Mapping[str, Any],
    yaml_files: Mapping[str, str] | None = None,
) -> list[str]:
    corpus = tmp_path / "v3"
    corpus.mkdir()
    manifest_path = corpus / "manifest.json"
    manifest_path.write_text(pilot_writer.serialize({"cases": [f"{case['name']}.json"]}))
    (corpus / f"{case['name']}.json").write_text(pilot_writer.serialize(case))
    for file_name, text in (yaml_files or {}).items():
        (corpus / file_name).write_text(text)
    monkeypatch.setattr(pilot_family, "V3_DIR", corpus)
    monkeypatch.setattr(pilot_family, "MANIFEST_PATH", manifest_path)
    monkeypatch.setattr(pilot_family, "bundled_definition_names", lambda: {SYNTHETIC_NAME})
    return pilot_family.bundled_name_findings([case], ["pilot-synthetic-family"])


def test_the_family_scan_matches_what_the_shared_source_derives_from_the_bundled_files() -> None:
    references = bundled_references()
    scanned = pilot_family.bundled_definition_names()
    assert scanned == set(references.excluding({"default"}).exact())
    single_words = references.names - references.tokens
    assert single_words, "the bundled files declare no single-word name to check"
    assert scanned.isdisjoint(single_words)


@CONTROL_CHARACTERS
def test_discovery_scan_finds_a_name_after_a_control_character_in_a_kept_field(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, control: str
) -> None:
    case = _discovery_case({"server_name": f"x{control}{SYNTHETIC_NAME}"}, "plain")
    found = _corpus_scan(tmp_path, monkeypatch, case)
    assert found == [f"pilot_discovery.json names {SYNTHETIC_NAME!r}"], (
        "a name after a control character in a kept discovery field was missed"
    )


@CONTROL_CHARACTERS
def test_discovery_scan_finds_a_name_after_a_control_character_in_the_text_content(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, control: str
) -> None:
    case = _discovery_case({"server_name": "plain"}, "plain")
    kept = {"name": f"x{control}{SYNTHETIC_NAME}", "description": "plain"}
    text = json.dumps({"tools": [kept]}, ensure_ascii=False)
    case["response"]["result"]["content"] = [{"type": "text", "text": text}]
    found = _corpus_scan(tmp_path, monkeypatch, case)
    assert found == [f"pilot_discovery.json names {SYNTHETIC_NAME!r}"], (
        "a name after a control character in a kept text-content field was missed"
    )


@CONTROL_CHARACTERS
def test_corpus_scan_finds_a_name_after_a_control_character_in_a_plain_case(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, control: str
) -> None:
    case = {
        "schema_version": 3,
        "name": "pilot_plain",
        "kind": "http",
        "request": {"method": "POST", "body": {"note": f"x{control}{SYNTHETIC_NAME}"}},
        "response": {"status": 200, "body": {"ok": True}},
    }
    found = _corpus_scan(tmp_path, monkeypatch, case)
    assert found == [f"pilot_plain.json names {SYNTHETIC_NAME!r}"], (
        "a name after a control character in a non-discovery corpus file was missed"
    )


YAML_FIXTURE = "pilot_fixture.yaml"
YAML_ESCAPES = pytest.mark.parametrize(
    ("escape", "control"),
    [("\\n", "\n"), ("\\t", "\t"), ("\\r", "\r")],
    ids=["newline", "tab", "carriage_return"],
)


def _yaml_case() -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": "pilot_yaml_reference",
        "kind": "http",
        "request": {"method": "POST", "body": {"definition_file": YAML_FIXTURE}},
        "response": {"status": 200, "body": {"ok": True}},
    }


def _yaml_scan(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, text: str) -> list[str]:
    return _corpus_scan(tmp_path, monkeypatch, _yaml_case(), {YAML_FIXTURE: text})


@YAML_ESCAPES
def test_corpus_scan_finds_a_name_after_an_escape_in_a_quoted_yaml_value(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, escape: str, control: str
) -> None:
    text = f'note: "x{escape}{SYNTHETIC_NAME}"\n'
    assert yaml.safe_load(text) == {"note": f"x{control}{SYNTHETIC_NAME}"}
    found = _yaml_scan(tmp_path, monkeypatch, text)
    assert found == [f"{YAML_FIXTURE} names {SYNTHETIC_NAME!r}"], (
        "a name after an escape in a double-quoted YAML value was missed"
    )


@YAML_ESCAPES
def test_corpus_scan_finds_a_name_after_an_escape_in_a_quoted_yaml_key(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, escape: str, control: str
) -> None:
    text = f'"x{escape}{SYNTHETIC_NAME}": 1\n'
    assert yaml.safe_load(text) == {f"x{control}{SYNTHETIC_NAME}": 1}
    found = _yaml_scan(tmp_path, monkeypatch, text)
    assert found == [f"{YAML_FIXTURE} names {SYNTHETIC_NAME!r}"], (
        "a name after an escape in a double-quoted YAML key was missed"
    )


def test_corpus_scan_finds_a_name_in_a_plain_yaml_scalar(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    found = _yaml_scan(tmp_path, monkeypatch, f"note: {SYNTHETIC_NAME}\n")
    assert found == [f"{YAML_FIXTURE} names {SYNTHETIC_NAME!r}"], (
        "a name in a plain YAML scalar was missed"
    )


def test_corpus_scan_refuses_a_yaml_file_that_does_not_parse(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    text = f"note: [unclosed {SYNTHETIC_NAME}\n"
    with pytest.raises(yaml.YAMLError):
        yaml.safe_load(text)
    with pytest.raises(ValueError, match=YAML_FIXTURE):
        _yaml_scan(tmp_path, monkeypatch, text)


def test_corpus_scan_finds_a_name_in_a_yaml_comment(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    text = f"# see {SYNTHETIC_NAME}\nnote: plain\n"
    assert yaml.safe_load(text) == {"note": "plain"}
    found = _yaml_scan(tmp_path, monkeypatch, text)
    assert found == [f"{YAML_FIXTURE} names {SYNTHETIC_NAME!r}"], (
        "a name in a YAML comment was missed"
    )


def test_corpus_scan_finds_a_name_in_a_yaml_anchor_label(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    text = f"base: &{SYNTHETIC_NAME} {{key: plain}}\nref: *{SYNTHETIC_NAME}\n"
    assert yaml.safe_load(text) == {"base": {"key": "plain"}, "ref": {"key": "plain"}}
    found = _yaml_scan(tmp_path, monkeypatch, text)
    assert found == [f"{YAML_FIXTURE} names {SYNTHETIC_NAME!r}"], (
        "a name in a YAML anchor and alias label was missed"
    )


def test_corpus_scan_finds_a_name_as_a_yaml_ordered_map_key(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    text = f"!!omap [{{{SYNTHETIC_NAME}: 1}}]\n"
    assert yaml.safe_load(text) == [(SYNTHETIC_NAME, 1)]
    found = _yaml_scan(tmp_path, monkeypatch, text)
    assert found == [f"{YAML_FIXTURE} names {SYNTHETIC_NAME!r}"], (
        "a name as a key of a YAML ordered map was missed"
    )


def test_corpus_scan_finds_a_name_as_a_yaml_set_member(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    text = f"!!set {{{SYNTHETIC_NAME}: null}}\n"
    assert yaml.safe_load(text) == {SYNTHETIC_NAME}
    found = _yaml_scan(tmp_path, monkeypatch, text)
    assert found == [f"{YAML_FIXTURE} names {SYNTHETIC_NAME!r}"], (
        "a name as a member of a YAML set was missed"
    )


def _scan_outcome(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, text: str) -> list[str] | str:
    try:
        return _yaml_scan(tmp_path, monkeypatch, text)
    except RecursionError:
        return "the scan recursed without bound"


def test_corpus_scan_survives_a_self_referencing_yaml_alias(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    text = f"&loop [*loop, {SYNTHETIC_NAME}]\n"
    loaded = yaml.safe_load(text)
    assert loaded[0] is loaded, "the fixture does not load as a self-referencing list"
    outcome = _scan_outcome(tmp_path, monkeypatch, text)
    assert outcome == [f"{YAML_FIXTURE} names {SYNTHETIC_NAME!r}"], (
        "the scan of a self-referencing YAML alias did not end with its finding"
    )


def test_corpus_scan_names_a_yaml_file_whose_scalar_fails_to_construct(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    text = f"note: {SYNTHETIC_NAME}\nwhen: 2026-02-30\n"
    with pytest.raises(ValueError) as raised:
        yaml.safe_load(text)
    is_yaml_error = isinstance(raised.value, yaml.YAMLError)
    assert not is_yaml_error, "the fixture fails as a YAML syntax error, not on construction"
    with pytest.raises(ValueError, match=YAML_FIXTURE):
        _yaml_scan(tmp_path, monkeypatch, text)
