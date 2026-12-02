"""The pilot family recorder: shared-family daemons, order independence, flags, writes, groups,
and the after-pass block and response secret fields each recorded case is observed with.

The shared-family tests record one synthetic probe corpus in both orders through module-scoped
fixtures, each order on a daemon of its own started through the recorder's family mode.
"""

from __future__ import annotations

import json
import secrets
from collections.abc import Iterator, Mapping, Sequence
from contextlib import contextmanager
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import corpus_v3, pilot_policy, pilot_replay, pilot_writer, recorder_v3
from tests.contracts.http_corpus import CorpusError
from tests.contracts.pilot_format_cases import FAMILY, _case, _loads, _refused
from tests.contracts.pilot_replay import RecordedCase, RecordHooks
from tests.contracts.platform_secret_fields import platform_response_secret_fields
from tests.contracts.recorder_daemon_v3 import RecorderDaemon
from tests.contracts.recorder_v3_redact import SecretRegistry


def _probe_corpus(root: Path, names: tuple[str, ...], **manifest: Any) -> Path:
    templates = root / "templates"
    templates.mkdir(parents=True)
    for name in names:
        template = _case(name)
        template.pop("response")
        (templates / f"{name}.json").write_text(json.dumps(template))
    document = {
        "schema_version": 3,
        "cases": [f"{name}.json" for name in names],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
        "shared_families": [FAMILY],
        **manifest,
    }
    (root / "manifest.json").write_text(json.dumps(document))
    return root


SHARED = ("pilot_probe_a", "pilot_probe_b", "pilot_probe_c")


@pytest.fixture(scope="module")
def shared_corpus(tmp_path_factory: pytest.TempPathFactory) -> Path:
    """The probe corpus of the shared family, written once for both recording orders."""
    return _probe_corpus(tmp_path_factory.mktemp("shared") / "corpus", SHARED)


@pytest.fixture(scope="module")
def shared_edge(tmp_path_factory: pytest.TempPathFactory) -> Iterator[pilot_replay.FakeEdge]:
    """One started provider edge for both recording orders, stopped after the module."""
    with pilot_replay.provider_edge(tmp_path_factory.mktemp("edge")) as edge:
        yield edge


@pytest.fixture(scope="module")
def forward_recording(
    shared_corpus: Path,
    shared_edge: pilot_replay.FakeEdge,
    tmp_path_factory: pytest.TempPathFactory,
) -> pilot_replay.FamilyRecording:
    """The shared family recorded in manifest order, on a daemon of its own."""
    scratch = tmp_path_factory.mktemp("forward")
    return pilot_replay.record_family(
        FAMILY, corpus_dir=shared_corpus, scratch=scratch, edge=shared_edge
    )


@pytest.fixture(scope="module")
def reverse_recording(
    shared_corpus: Path,
    shared_edge: pilot_replay.FakeEdge,
    tmp_path_factory: pytest.TempPathFactory,
) -> pilot_replay.FamilyRecording:
    """The shared family recorded in reverse order, on a daemon of its own."""
    scratch = tmp_path_factory.mktemp("reverse")
    return pilot_replay.record_family(
        FAMILY, corpus_dir=shared_corpus, scratch=scratch, reverse=True, edge=shared_edge
    )


@pytest.mark.integration
def test_shared_family_records_every_case_on_one_daemon(
    forward_recording: pilot_replay.FamilyRecording,
) -> None:
    names = [case.name for case in forward_recording.cases]
    pids = {case.daemon_pid for case in forward_recording.cases}

    assert names == list(SHARED), f"no shared-mode recording: {names}"
    assert len(pids) == 1, f"the family is not shared: daemons {sorted(pids)}"


@pytest.mark.integration
def test_shared_family_order_independence(
    forward_recording: pilot_replay.FamilyRecording,
    reverse_recording: pilot_replay.FamilyRecording,
) -> None:
    forward = {case.name: case.case for case in forward_recording.cases}
    reverse = {case.name: case.case for case in reverse_recording.cases}
    reverse_pids = {case.daemon_pid for case in reverse_recording.cases}

    assert sorted(reverse) == sorted(SHARED), f"the reverse order recorded {sorted(reverse)}"
    assert len(reverse_pids) == 1, f"the reverse order is not shared: {sorted(reverse_pids)}"
    assert forward == reverse, "order changes a case"


def test_family_flags_drive_the_shared_family_recorder(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls: list[tuple[str, Path, Path, bool]] = []
    fields_seen: list[Sequence[Mapping[str, Any]] | None] = []

    def fake(
        family: str,
        *,
        out: Path,
        corpus_dir: Path,
        scratch: Path,
        reverse: bool,
        cases: Sequence[str] | None,
        response_secret_fields: Sequence[Mapping[str, Any]] | None,
        edge: object,
    ) -> Any:
        assert cases is None, "a run without --cases named cases"
        calls.append((family, out, corpus_dir, reverse))
        fields_seen.append(response_secret_fields)
        return pilot_replay.FamilyRecording()

    monkeypatch.setattr(pilot_replay, "record_family_to", fake)
    assert recorder_v3.main(["--family", FAMILY, "--out", str(tmp_path / "a")]) == 0
    assert recorder_v3.main(["--family", FAMILY, "--reverse", "--out", str(tmp_path / "b")]) == 0
    assert calls == [
        (FAMILY, tmp_path / "a", recorder_v3.V3_DIR, False),
        (FAMILY, tmp_path / "b", recorder_v3.V3_DIR, True),
    ], "the family flags do not reach the shared-family recorder"
    expected_fields = platform_response_secret_fields(pilot_policy.load_policy())
    assert fields_seen == [expected_fields, expected_fields], (
        "the recorder does not pass the platform response secret fields to the family recorder"
    )
    with pytest.raises(SystemExit):
        recorder_v3.main(["--reverse", "--out", str(tmp_path / "c")])
    assert len(calls) == 2, "a reverse pass without a family was recorded"


def test_family_writes_go_through_the_writer_with_the_group_registry(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    secret = secrets.token_hex(16)
    leaky = {"status": 200, "headers": {}, "body": {"value": secret}}
    cases = [_case("pilot_probe_clean"), _case("pilot_probe_leaky", response=leaky)]

    def fake(family: str, *, hooks: RecordHooks, **_: Any) -> Any:
        registry = SecretRegistry()
        registry.register(secret, "probe_token")
        daemon: Any = object()
        assert hooks.on_started is not None and hooks.on_case is not None
        hooks.on_started(daemon, registry)
        for case in cases:
            hooks.on_case(RecordedCase(str(case["name"]), family, 1, case), daemon)
        return pilot_replay.FamilyRecording()

    monkeypatch.setattr(pilot_replay, "record_family", fake)
    out = tmp_path / "out"
    with pytest.raises(pilot_writer.WriteRefusedError, match="registered probe_token"):
        pilot_replay.record_family_to(
            FAMILY,
            out=out,
            corpus_dir=tmp_path,
            scratch=tmp_path,
            edge=pilot_replay.FakeEdge(tmp_path / "edge"),
        )
    written = json.loads((out / "pilot_probe_clean.json").read_text())
    assert written == cases[0], "a clean case is not written as recorded"
    assert not (out / "pilot_probe_leaky.json").exists(), (
        "a case holding a group secret was written"
    )


GROUPS: dict[str, dict[str, dict[str, Any]]] = {FAMILY: {"isolated": {"config": {}}}}


@pytest.mark.integration
def test_group_key_and_group_daemons(tmp_path: Path) -> None:
    grouped = [_case("pilot_probe_g1", group="isolated"), _case("pilot_probe_g2", group="isolated")]
    _loads(tmp_path / "ok", grouped, "a declared group", shared_families=[FAMILY], groups=GROUPS)
    undeclared = [_case("pilot_probe_g3", group="elsewhere")]
    _refused(tmp_path / "undeclared", undeclared, "an undeclared group", groups=GROUPS)
    both = [_case("pilot_probe_g4", daemon="own", group="isolated")]
    _refused(tmp_path / "both", both, "a case with both keys", groups=GROUPS)
    manifest = {"shared_families": [FAMILY], "groups": GROUPS}
    plan = pilot_replay.plan_groups([*grouped, _case("pilot_probe_main")], manifest)
    assert len(plan.groups) == 2, "the group and the main group are not two daemons"
    names = ("pilot_probe_g1", "pilot_probe_g2", "pilot_probe_main")
    corpus = _probe_corpus(tmp_path / "corpus", names, groups=GROUPS)
    for name in ("pilot_probe_g1", "pilot_probe_g2"):
        path = corpus / "templates" / f"{name}.json"
        template = json.loads(path.read_text())
        path.write_text(json.dumps({**template, "group": "isolated"}))
    pids: dict[str, int] = {}

    def remember(case: RecordedCase, daemon: RecorderDaemon) -> None:
        pids[case.name] = case.daemon_pid

    with pilot_replay.provider_edge(tmp_path / "edge") as edge:
        pilot_replay.record_family(
            FAMILY,
            corpus_dir=corpus,
            scratch=tmp_path / "s",
            hooks=RecordHooks(on_case=remember),
            edge=edge,
        )
    assert pids["pilot_probe_g1"] == pids["pilot_probe_g2"], "a group's cases use two daemons"
    assert pids["pilot_probe_main"] != pids["pilot_probe_g1"], "the group shares the main daemon"


SYNTHETIC_AFTER_PASS: dict[str, Any] = {
    "cases": ["pilot_probe_a"],
    "server": "pilot-probe-server",
    "tool": "pilot_probe_after",
    "exception_class": "SecurityError",
}
SYNTHETIC_SECRET_FIELDS: list[dict[str, Any]] = [
    {"route": "POST /api/pilot-probe", "pointer": "/body/token", "kind": "probe_token"}
]
OBSERVED_TAG = f"{pilot_replay.OBSERVED_TAG_PREFIX}SecurityError"


class _NoDaemon:
    pid = 4343

    def operator_headers(self) -> dict[str, str]:
        return {}


def _fake_family_run(monkeypatch: pytest.MonkeyPatch) -> list[dict[str, Any]]:
    """Run the family recorder over fakes; return the keywords each per-case recording got.

    The policy the recorder loads carries a synthetic after-pass block and secret field list.
    """
    from tests.contracts import pilot_policy, recorder_v3_isolation

    real = pilot_policy.load_policy()
    calls: list[dict[str, Any]] = []

    @contextmanager
    def fake_daemon(
        run: object, *, run_root: Path, startup: object = None, edge: object
    ) -> Iterator[Any]:
        yield _NoDaemon()

    @contextmanager
    def fake_database() -> Iterator[object]:
        yield object()

    @contextmanager
    def no_audit(home: Path, log: Path) -> Iterator[None]:
        yield None

    def fake_record(run: object, daemon: object, template: Any, **keywords: Any) -> Any:
        calls.append(keywords)
        return dict(template)

    def synthetic_policy(*_: Any, **__: Any) -> dict[str, Any]:
        return {
            **real,
            "after_pass_observation": SYNTHETIC_AFTER_PASS,
            "RESPONSE_SECRET_FIELDS": SYNTHETIC_SECRET_FIELDS,
        }

    monkeypatch.setattr(recorder_v3_isolation, "isolated_recorder_daemon", fake_daemon)
    monkeypatch.setattr(recorder_v3_isolation, "observed_writes", no_audit)
    monkeypatch.setattr(recorder_v3, "open_run_database", fake_database)
    monkeypatch.setattr(recorder_v3, "record_template", fake_record)
    monkeypatch.setattr(pilot_replay, "_seed_registry", lambda registry, daemon, run: None)
    monkeypatch.setattr(pilot_replay, "_recording_head", lambda: "3" * 40)
    monkeypatch.setattr(pilot_policy, "load_policy", synthetic_policy)
    return calls


def test_family_recorder_passes_the_after_pass_block_and_secret_fields(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls = _fake_family_run(monkeypatch)
    pilot_replay.record_family(
        FAMILY,
        corpus_dir=_probe_corpus(tmp_path / "corpus", SHARED),
        scratch=tmp_path / "scratch",
        real_home=tmp_path / "home",
        edge=pilot_replay.FakeEdge(tmp_path / "edge"),
    )
    assert len(calls) == len(SHARED), f"{len(calls)} cases recorded of {len(SHARED)}"
    observations = [call.get("after_pass_observation") for call in calls]
    assert observations == [SYNTHETIC_AFTER_PASS] * len(SHARED), (
        f"the family recorder does not pass the loaded after-pass block: {observations}"
    )
    fields = [call.get("response_secret_fields") for call in calls]
    assert fields == [SYNTHETIC_SECRET_FIELDS] * len(SHARED), (
        f"the family recorder does not pass the loaded response secret fields: {fields}"
    )


def _observed(monkeypatch: pytest.MonkeyPatch, tags: tuple[str, ...]) -> list[dict[str, Any]]:
    """Replace the per-case observation with one that derives ``tags``; return its keywords."""
    calls: list[dict[str, Any]] = []

    def fake_observe(
        run: object, daemon: object, template: Any, **keywords: Any
    ) -> tuple[dict[str, Any], tuple[str, ...]]:
        calls.append(keywords)
        recorded = {**template, "response": {"status": 200, "headers": {}, "body": {}}}
        ordered = {key: recorded[key] for key in corpus_v3.V3_KEY_ORDER if key in recorded}
        return ordered, tags

    monkeypatch.setattr(recorder_v3, "observe_template", fake_observe)
    return calls


def _template(name: str, tags: list[str] | None = None) -> dict[str, Any]:
    template = _case(name)
    template.pop("response")
    template.pop("tags", None)
    if tags is not None:
        template["tags"] = list(tags)
    return template


def _record(template: dict[str, Any], tmp_path: Path, **keywords: Any) -> dict[str, Any]:
    run: Any = object()
    return recorder_v3.record_template(
        run, _NoDaemon(), template, operator={}, scratch=tmp_path, **keywords
    )


def test_template_recording_forwards_the_after_pass_block_and_secret_fields(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls = _observed(monkeypatch, ())
    _record(
        _template("pilot_probe_b"),
        tmp_path,
        after_pass_observation=SYNTHETIC_AFTER_PASS,
        response_secret_fields=SYNTHETIC_SECRET_FIELDS,
    )
    forwarded = [
        (call.get("after_pass_observation"), call.get("response_secret_fields")) for call in calls
    ]
    assert forwarded == [(SYNTHETIC_AFTER_PASS, SYNTHETIC_SECRET_FIELDS)], (
        f"the template recorder does not forward both blocks to the observation: {forwarded}"
    )


@pytest.mark.parametrize(
    "tags", [None, ["scope:case"]], ids=["template_without_tags", "template_with_tags"]
)
def test_template_recording_writes_the_derived_tags_into_the_case(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, tags: list[str] | None
) -> None:
    _observed(monkeypatch, (OBSERVED_TAG,))
    template = _template("pilot_probe_a", tags)
    case = _record(template, tmp_path, after_pass_observation=SYNTHETIC_AFTER_PASS)
    assert case.get("tags") == [*(tags or []), OBSERVED_TAG], (
        f"the recorded case does not carry the derived tag after its own: {case.get('tags')}"
    )
    order = [key for key in corpus_v3.V3_KEY_ORDER if key in case]
    assert list(case) == order, f"the recorded case keys are out of the frozen order: {list(case)}"


@pytest.mark.parametrize(
    "derived",
    [(), (f"{pilot_replay.OBSERVED_TAG_PREFIX}TypeError",)],
    ids=["no_marker", "marker_of_another_class"],
)
def test_after_pass_case_without_its_marker_is_not_written(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, derived: tuple[str, ...]
) -> None:
    _observed(monkeypatch, derived)
    refusal: str | None = None
    try:
        _record(_template("pilot_probe_a"), tmp_path, after_pass_observation=SYNTHETIC_AFTER_PASS)
    except recorder_v3.RecorderError as error:
        refusal = str(error)
    assert refusal is not None and "marker" in refusal, (
        f"an after-pass case whose derived marker is {list(derived)} was recorded: {refusal}"
    )


def test_the_family_recorder_reads_its_manifest_through_the_corpus_loader(tmp_path: Path) -> None:
    corpus = _probe_corpus(
        tmp_path / "corpus", (), groups={FAMILY: {"nulls": {"config": {"synthetic.key": None}}}}
    )
    loader_refusal: str | None = None
    try:
        corpus_v3.load_manifest(corpus)
    except CorpusError as error:
        loader_refusal = str(error)
    assert loader_refusal is not None, "the corpus loader accepts a null startup config value"
    refusal: str | None = None
    try:
        pilot_replay.record_family(
            FAMILY,
            corpus_dir=corpus,
            scratch=tmp_path / "scratch",
            edge=pilot_replay.FakeEdge(tmp_path / "edge"),
        )
    except CorpusError as error:
        refusal = str(error)
    assert refusal == loader_refusal, (
        f"the recorder's manifest refusal differs from the loader's: {refusal!r}"
    )
