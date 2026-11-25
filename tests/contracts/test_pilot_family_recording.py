"""The pilot family recorder: shared-family daemons, order independence, flags, writes and groups.

The shared-family tests record one synthetic probe corpus in both orders through module-scoped
fixtures, each order on a daemon of its own started through the recorder's family mode.
"""

from __future__ import annotations

import json
import secrets
from collections.abc import Sequence
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import pilot_replay, pilot_writer, recorder_v3
from tests.contracts.pilot_format_cases import FAMILY, _case, _loads, _refused
from tests.contracts.pilot_replay import RecordedCase, RecordHooks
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
def forward_recording(
    shared_corpus: Path, tmp_path_factory: pytest.TempPathFactory
) -> pilot_replay.FamilyRecording:
    """The shared family recorded in manifest order, on a daemon of its own."""
    scratch = tmp_path_factory.mktemp("forward")
    return pilot_replay.record_family(FAMILY, corpus_dir=shared_corpus, scratch=scratch)


@pytest.fixture(scope="module")
def reverse_recording(
    shared_corpus: Path, tmp_path_factory: pytest.TempPathFactory
) -> pilot_replay.FamilyRecording:
    """The shared family recorded in reverse order, on a daemon of its own."""
    scratch = tmp_path_factory.mktemp("reverse")
    return pilot_replay.record_family(
        FAMILY, corpus_dir=shared_corpus, scratch=scratch, reverse=True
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

    def fake(
        family: str,
        *,
        out: Path,
        corpus_dir: Path,
        scratch: Path,
        reverse: bool,
        cases: Sequence[str] | None,
        edge: object = None,
    ) -> Any:
        assert cases is None, "a run without --cases named cases"
        calls.append((family, out, corpus_dir, reverse))
        return pilot_replay.FamilyRecording()

    monkeypatch.setattr(pilot_replay, "record_family_to", fake)
    assert recorder_v3.main(["--family", FAMILY, "--out", str(tmp_path / "a")]) == 0
    assert recorder_v3.main(["--family", FAMILY, "--reverse", "--out", str(tmp_path / "b")]) == 0
    assert calls == [
        (FAMILY, tmp_path / "a", recorder_v3.V3_DIR, False),
        (FAMILY, tmp_path / "b", recorder_v3.V3_DIR, True),
    ], "the family flags do not reach the shared-family recorder"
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
        pilot_replay.record_family_to(FAMILY, out=out, corpus_dir=tmp_path, scratch=tmp_path)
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

    pilot_replay.record_family(
        FAMILY, corpus_dir=corpus, scratch=tmp_path / "s", hooks=RecordHooks(on_case=remember)
    )
    assert pids["pilot_probe_g1"] == pids["pilot_probe_g2"], "a group's cases use two daemons"
    assert pids["pilot_probe_main"] != pids["pilot_probe_g1"], "the group shares the main daemon"
