"""The in-process catalog corpus layer: call log, fixed instant, vector cases, record check."""

from __future__ import annotations

import asyncio
import itertools
import json
from collections.abc import Callable
from datetime import UTC, datetime
from functools import partial
from pathlib import Path
from types import ModuleType
from typing import Any, Literal
from zoneinfo import ZoneInfo

import pytest

from gobby.scheduler import scheduler
from gobby.storage import cron_schedule
from gobby.storage.cron_models import CronJob
from tests.contracts import pilot_writer
from tests.contracts.catalog import clock, corpus, recorder
from tests.contracts.recorder_v3_redact import SecretRegistry

pytestmark = pytest.mark.unit

INSTANT = datetime(2026, 1, 1, 0, 7, 30, tzinfo=UTC)
INSTANT_TEXT = "2026-01-01T00:07:30+00:00"
CLOCK_TARGETS = (
    "gobby.storage.cron_schedule:datetime",
    "gobby.scheduler.scheduler:utc_now",
    "gobby.scheduler.scheduler:datetime",
)
SINK = f"{__name__}:_synthetic_sink"
ASYNC_SINK = f"{__name__}:_synthetic_async_sink"
SECRET = "synthetic-run-secret-0123456789abcdef0123"
_TICKETS = itertools.count()


def _synthetic_sink(channel: str, *, payload: dict[str, Any]) -> str:
    return f"sent:{channel}"


async def _synthetic_async_sink(channel: str, *, payload: dict[str, Any]) -> str:
    return f"queued:{channel}"


def _synthetic_dispatch(job: str) -> list[str]:
    return [
        _synthetic_sink("a", payload={"job": job}),
        _synthetic_sink("b", payload={"job": job, "attempt": 2}),
    ]


async def _synthetic_async_dispatch(job: str) -> str:
    return await _synthetic_async_sink("q", payload={"job": job})


def _synthetic_join(*parts: str, separator: str = "-") -> str:
    if not parts:
        raise ValueError("synthetic join needs a part")
    return separator.join(parts)


def _synthetic_ticket() -> int:
    return next(_TICKETS)


def _synthetic_secret() -> str:
    return SECRET


_TRACE: list[str] = []


def _synthetic_trace(label: str) -> str:
    _TRACE.append(label)
    return label


TARGETS: dict[str, Callable[..., Any]] = {
    "dispatch": _synthetic_dispatch,
    "join": _synthetic_join,
    "ticket": _synthetic_ticket,
    "secret": _synthetic_secret,
    "trace": _synthetic_trace,
}


def _refusal(call: Callable[[], object], error: type[Exception]) -> str | None:
    """The text ``call`` raises as ``error``, or None when it returns."""
    try:
        call()
    except error as raised:
        return str(raised)
    return None


def _bound(module: ModuleType, name: str) -> Any:
    """The object ``module`` binds to ``name`` now: the name its own code reads."""
    return vars(module)[name]


def _write_family(root: Path, family: str, name: str, cases: list[dict[str, Any]]) -> Path:
    path = root / family / name
    path.parent.mkdir(parents=True, exist_ok=True)
    document = {"schema_version": corpus.SCHEMA_VERSION, "family": family, "cases": cases}
    path.write_text(json.dumps(document, indent=2) + "\n")
    return path


def _job(schedule_type: Literal["cron", "interval", "once"], **fields: Any) -> CronJob:
    return CronJob(
        id="synthetic-job",
        project_id="synthetic-project",
        name="synthetic-job",
        schedule_type=schedule_type,
        action_type="shell",
        action_config={},
        created_at=INSTANT,
        updated_at=INSTANT,
        **fields,
    )


def test_call_log_records_each_call_in_order_and_restores_the_target() -> None:
    original = globals()["_synthetic_sink"]
    with corpus.capture_calls([{"target": SINK}]) as log:
        wrapped = globals()["_synthetic_sink"] is not original
        answers = _synthetic_dispatch("j1")
    assert wrapped, "the captured target was not wrapped"
    assert globals()["_synthetic_sink"] is original, "the target was not restored"
    assert answers == ["sent:a", "sent:b"], f"a pass-through call changed its answer: {answers}"
    assert log.calls == [
        {"target": SINK, "args": ["a"], "kwargs": {"payload": {"job": "j1"}}, "outcome": "ok"},
        {
            "target": SINK,
            "args": ["b"],
            "kwargs": {"payload": {"job": "j1", "attempt": 2}},
            "outcome": "ok",
        },
    ], f"the call log differs: {log.calls}"


def test_call_log_answers_a_scripted_result_and_injects_a_failure() -> None:
    with corpus.capture_calls([{"target": SINK, "result": "held"}]) as log:
        answers = _synthetic_dispatch("j2")
    assert answers == ["held", "held"], f"the scripted result did not answer: {answers}"
    assert [call["outcome"] for call in log.calls] == ["scripted", "scripted"], log.calls
    with corpus.capture_calls([{"target": SINK, "error": "synthetic outage"}]) as failing:
        refusal = _refusal(lambda: _synthetic_dispatch("j3"), corpus.CapturedFailure)
    assert refusal is not None, "the injected failure did not fail the call"
    assert "synthetic outage" in refusal, f"the failure lost its text: {refusal}"
    assert [call["outcome"] for call in failing.calls] == ["failed"], failing.calls


def test_call_log_captures_an_async_collaborator() -> None:
    with corpus.capture_calls([{"target": ASYNC_SINK}]) as log:
        answer = asyncio.run(_synthetic_async_dispatch("j4"))
    assert answer == "queued:q", f"the async pass-through changed its answer: {answer}"
    assert log.calls == [
        {"target": ASYNC_SINK, "args": ["q"], "kwargs": {"payload": {"job": "j4"}}, "outcome": "ok"}
    ], f"the async call log differs: {log.calls}"


def test_fixed_instant_reaches_the_cron_and_scheduler_clock_reads() -> None:
    original = _bound(scheduler, "utc_now")
    chicago = ZoneInfo("America/Chicago")
    with clock.fixed_instant(INSTANT, CLOCK_TARGETS):
        assert _bound(scheduler, "utc_now")() == INSTANT, "the scheduler's utc_now is not fixed"
        scheduler_now = _bound(scheduler, "datetime").now(UTC)
        assert scheduler_now == INSTANT, "the scheduler's datetime is not fixed"
        local = _bound(cron_schedule, "datetime").now(chicago)
        assert local == INSTANT, "the cron schedule's datetime is not fixed"
        assert local.tzinfo == chicago, f"now(tz) ignored its zone: {local.tzinfo}"
        patched = _bound(cron_schedule, "datetime")
        assert issubclass(patched, datetime), "the patch is not a datetime"
        every_quarter = cron_schedule.compute_next_run(
            _job("cron", cron_expr="*/15 * * * *", timezone="America/Chicago")
        )
        every_five = cron_schedule.compute_next_run(_job("interval", interval_seconds=300))
        once = cron_schedule.compute_next_run(_job("once", run_at=datetime(2026, 6, 1, tzinfo=UTC)))
    assert every_quarter == datetime(2026, 1, 1, 0, 15, tzinfo=UTC), every_quarter
    assert every_five == datetime(2026, 1, 1, 0, 12, 30, tzinfo=UTC), every_five
    assert once == datetime(2026, 6, 1, tzinfo=UTC), f"a future one-shot expired: {once}"
    assert _bound(scheduler, "utc_now") is original, "the clock was not restored"
    restored = _bound(cron_schedule, "datetime")
    assert restored is datetime, "the cron schedule's datetime was not restored"


@pytest.mark.parametrize(
    ("instant", "target", "named"),
    [
        (datetime(2026, 1, 1), "gobby.storage.cron_schedule:datetime", "naive"),
        (INSTANT, "gobby.storage.cron_schedule:no_such_clock", "no_such_clock"),
        (INSTANT, "gobby.no_such_module:datetime", "gobby.no_such_module"),
        (INSTANT, "gobby.storage.cron_schedule:logger", "logger"),
    ],
)
def test_fixed_instant_refuses_a_naive_instant_and_a_target_it_cannot_fix(
    instant: datetime, target: str, named: str
) -> None:
    def enter() -> None:
        with clock.fixed_instant(instant, (target,)):
            pass

    refusal = _refusal(enter, clock.ClockError)
    assert refusal is not None, f"the clock accepted {named}"
    assert named in refusal, f"the refusal does not name {named}: {refusal}"
    assert _bound(cron_schedule, "datetime") is datetime, "a refused clock patched a target"


def test_parse_instant_answers_an_aware_instant_and_refuses_a_naive_text() -> None:
    assert clock.parse_instant(INSTANT_TEXT) == INSTANT, "the aware text parsed to another instant"
    naive = "2026-01-01T00:07:30"
    refusal = _refusal(lambda: clock.parse_instant(naive), clock.ClockError)
    assert refusal is not None, f"parse_instant accepted the naive text {naive}"
    assert "naive" in refusal, f"the refusal does not say naive: {refusal}"


def test_vector_cases_replay_with_their_clock(tmp_path: Path) -> None:
    root = tmp_path / "corpus"
    _write_family(
        root,
        "catalog_cron",
        "vectors.json",
        [
            {
                "id": "synthetic_clock_now",
                "kind": "vector",
                "target": "gobby.utils.datetime:utc_now",
                "clock": {"instant": INSTANT_TEXT, "targets": ["gobby.utils.datetime:datetime"]},
            },
            {
                "id": "synthetic_join",
                "kind": "vector",
                "target": "join",
                "args": ["a", "b"],
                "kwargs": {"separator": "+"},
            },
            {"id": "synthetic_join_empty", "kind": "vector", "target": "join"},
        ],
    )
    cases = corpus.load_family("catalog_cron", root)
    ids = [case["id"] for case in cases]
    assert ids == ["synthetic_clock_now", "synthetic_join", "synthetic_join_empty"], ids
    observed = [corpus.replay_case(case, targets=TARGETS) for case in cases]
    assert observed == [
        {"result": INSTANT_TEXT},
        {"result": "a+b"},
        {"raises": {"type": "ValueError", "message": "synthetic join needs a part"}},
    ], f"the vector answers differ: {observed}"


def test_a_call_log_case_replays_its_scripted_calls(tmp_path: Path) -> None:
    root = tmp_path / "corpus"
    capture = [{"target": SINK, "result": "held"}]
    case = {"id": "synthetic_dispatch", "kind": "call_log", "target": "dispatch"}
    _write_family(
        root, "catalog_plans", "calls.json", [{**case, "args": ["j5"], "capture": capture}]
    )
    cases = corpus.load_family("catalog_plans", root)
    assert len(cases) == 1, f"one call-log case was written, {len(cases)} loaded"
    observed = corpus.replay_case(cases[0], targets=TARGETS)
    assert observed == {
        "result": ["held", "held"],
        "calls": [
            {
                "target": SINK,
                "args": ["a"],
                "kwargs": {"payload": {"job": "j5"}},
                "outcome": "scripted",
            },
            {
                "target": SINK,
                "args": ["b"],
                "kwargs": {"payload": {"job": "j5", "attempt": 2}},
                "outcome": "scripted",
            },
        ],
    }, f"the call-log case differs: {observed}"


@pytest.mark.parametrize(
    ("family", "document", "named"),
    [
        ("catalog_unknown", {"schema_version": 1, "family": "catalog_unknown"}, "catalog_unknown"),
        ("catalog_cron", {"schema_version": 0, "family": "catalog_cron"}, "schema_version"),
        ("catalog_cron", {"schema_version": 1, "family": "catalog_ai"}, "catalog_ai"),
        ("catalog_cron", {"schema_version": 1, "family": "catalog_cron", "kind": "x"}, "'x'"),
        ("catalog_cron", {"schema_version": 1, "family": "catalog_cron", "dup": True}, "dup_id"),
    ],
)
def test_the_loader_refuses_a_malformed_family(
    tmp_path: Path, family: str, document: dict[str, Any], named: str
) -> None:
    case = {"id": "dup_id", "kind": document.pop("kind", "vector"), "target": "join"}
    cases = [case, dict(case)] if document.pop("dup", False) else [case]
    path = tmp_path / family / "cases.json"
    path.parent.mkdir(parents=True)
    path.write_text(json.dumps({**document, "cases": cases}))
    refusal = _refusal(lambda: corpus.load_family(family, tmp_path), corpus.CorpusError)
    assert refusal is not None, f"the loader accepted a family that names {named}"
    assert named in refusal, f"the refusal does not name {named}: {refusal}"


def test_forward_and_reverse_recordings_agree_for_order_free_cases(tmp_path: Path) -> None:
    root = tmp_path / "corpus"
    cases = [
        {"id": f"synthetic_join_{n}", "kind": "vector", "target": "join", "args": [str(n), "x"]}
        for n in range(3)
    ]
    _write_family(root, "catalog_cron", "vectors.json", cases)
    check = recorder.forward_reverse_check(
        "catalog_cron",
        registry=SecretRegistry(),
        scratch_root=tmp_path / "scratch",
        root=root,
        targets=TARGETS,
    )
    assert check.files == ("catalog_cron/vectors.json",), f"recorded files: {check.files}"
    assert check.differing == (), f"order-free cases differ: {check.differing}"
    recorded = json.loads((check.forward / "catalog_cron" / "vectors.json").read_text())
    expects = [case["expect"] for case in recorded["cases"]]
    assert expects == [{"result": f"{n}-x"} for n in range(3)], expects


def test_the_reverse_check_reports_an_order_dependent_case(tmp_path: Path) -> None:
    root = tmp_path / "corpus"
    cases = [
        {"id": f"synthetic_ticket_{n}", "kind": "vector", "target": "ticket"} for n in range(2)
    ]
    _write_family(root, "catalog_tpl", "tickets.json", cases)
    _write_family(
        root,
        "catalog_tpl",
        "joins.json",
        [{"id": "synthetic_join_a", "kind": "vector", "target": "join", "args": ["a"]}],
    )
    check = recorder.forward_reverse_check(
        "catalog_tpl",
        registry=SecretRegistry(),
        scratch_root=tmp_path / "scratch",
        root=root,
        targets=TARGETS,
    )
    files = ("catalog_tpl/joins.json", "catalog_tpl/tickets.json")
    assert check.files == files, f"recorded files: {check.files}"
    assert check.differing == ("catalog_tpl/tickets.json",), f"differing: {check.differing}"


def test_a_reverse_recording_replays_last_to_first_and_keeps_the_written_order(
    tmp_path: Path,
) -> None:
    root = tmp_path / "corpus"
    out = tmp_path / "out"
    for name, labels in (("a.json", ("a1", "a2")), ("b.json", ("b1", "b2"))):
        _write_family(
            root,
            "catalog_plans",
            name,
            [
                {"id": label, "kind": "vector", "target": "trace", "args": [label]}
                for label in labels
            ],
        )
    _TRACE.clear()
    written = recorder.record_family(
        "catalog_plans",
        registry=SecretRegistry(),
        root=root,
        out=out,
        reverse=True,
        targets=TARGETS,
        scratch_root=tmp_path,
    )
    assert _TRACE == ["b2", "b1", "a2", "a1"], f"reverse replay order: {_TRACE}"
    assert written == (out / "catalog_plans" / "a.json", out / "catalog_plans" / "b.json"), (
        f"written: {written}"
    )
    recorded = json.loads((out / "catalog_plans" / "a.json").read_text())
    ids = [case["id"] for case in recorded["cases"]]
    assert ids == ["a1", "a2"], f"the reverse recording reordered the file's cases: {ids}"


def test_recording_goes_through_the_one_writer(tmp_path: Path) -> None:
    root = tmp_path / "corpus"
    out = tmp_path / "out"
    registry = SecretRegistry()
    registry.register(SECRET, "token")
    _write_family(
        root,
        "catalog_ai",
        "clean.json",
        [{"id": "c", "kind": "vector", "target": "join", "args": ["a"]}],
    )
    written = recorder.record_family(
        "catalog_ai", registry=registry, root=root, out=out, targets=TARGETS, scratch_root=tmp_path
    )
    assert written == (out / "catalog_ai" / "clean.json",), f"written: {written}"
    leaking = _write_family(
        root, "catalog_ai", "leak.json", [{"id": "s", "kind": "vector", "target": "secret"}]
    )
    before = leaking.read_text()

    def record() -> None:
        recorder.record_family(
            "catalog_ai",
            registry=registry,
            root=root,
            out=out,
            targets=TARGETS,
            scratch_root=tmp_path,
        )

    refusal = _refusal(record, pilot_writer.WriteRefusedError)
    assert refusal is not None, "a recorded secret was written"
    assert "token" in refusal, f"the refusal does not name the secret's kind: {refusal}"
    assert not (out / "catalog_ai" / "leak.json").exists(), "the refused file was written"
    assert leaking.read_text() == before, "the source case file changed"


def test_recording_is_requested_by_the_corpus_record_switch(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv(recorder.RECORD_ENV, "1")
    assert recorder.recording_requested(), "GOBBY_CORPUS_RECORD=1 does not request recording"
    monkeypatch.setenv(recorder.RECORD_ENV, "0")
    assert not recorder.recording_requested(), "GOBBY_CORPUS_RECORD=0 requests recording"


def test_the_catalog_directories_are_writer_targets() -> None:
    path = corpus.CATALOG_DIR / "catalog_cron" / "vectors.json"
    refusal = pilot_writer.target_refusal(path)
    assert refusal is None, f"the one writer refuses the catalog corpus: {refusal}"


def test_a_replay_inside_a_running_event_loop_fails_loud() -> None:
    case = {"id": "synthetic_async", "kind": "vector", "target": "async_dispatch", "args": ["j5"]}
    observed: list[dict[str, Any]] = []

    async def replay_inside_a_loop() -> None:
        observed.append(
            corpus.replay_case(case, targets={"async_dispatch": _synthetic_async_dispatch})
        )

    refusal = _refusal(lambda: asyncio.run(replay_inside_a_loop()), corpus.CorpusError)
    assert refusal is not None, f"a harness error was recorded as the case's answer: {observed}"
    assert "event loop" in refusal, f"the refusal does not name the running loop: {refusal}"


def _enter_captures(specs: list[dict[str, Any]]) -> None:
    with corpus.capture_calls(specs):
        _synthetic_dispatch("j6")


def test_two_capture_entries_for_one_target_are_refused() -> None:
    original = globals()["_synthetic_sink"]
    refusal = _refusal(
        partial(_enter_captures, [{"target": SINK}, {"target": SINK, "result": "held"}]),
        corpus.CorpusError,
    )
    assert globals()["_synthetic_sink"] is original, "a doubled capture left its target wrapped"
    assert refusal is not None, "two capture entries for one target were accepted"
    assert SINK in refusal, f"the refusal does not name the doubled target: {refusal}"
