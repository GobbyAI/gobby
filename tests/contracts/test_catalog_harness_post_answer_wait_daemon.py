"""End to end: a v3 case records and replays the settled row its declared post-answer wait names.

A synthetic family's cases each create a task whose description is ``pending`` in the answer.
Work the case's request starts is still going on when it answers: here the test plays that work,
since the replaced poll gap of ``post_answer_wait`` flips the settled case's row to ``settled``
through the isolated hub (the run database of the leg). The replaced clock moves only when a gap
passes, so the never-holding case reaches its deadline without waiting on the wall clock.

The settled case is recorded through the recorder against an isolated daemon, written through the
one writer, loaded and replayed through ``pilot_replay`` on a fresh daemon whose row the same gap
flips. A case whose condition never holds fails its recording at the deadline with the named
error, and a replay variant whose condition never holds fails its replay the same way, so the
replay runs the wait too.
"""

from __future__ import annotations

import json
from collections.abc import Iterator, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import psycopg
import pytest

from tests.contracts import (
    corpus_v3,
    pilot_policy,
    pilot_replay,
    pilot_writer,
    recorder_v3,
    recorder_v3_isolation,
)
from tests.contracts.catalog import post_answer_wait
from tests.contracts.catalog.post_answer_wait import WAIT_KEY
from tests.contracts.http_corpus import CorpusError
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.contracts.recorder_v3_seeds import case_project_id

pytestmark = pytest.mark.integration

FAMILY = "catalog_harness_settle"
SETTLED_CASE = f"{FAMILY}_task_settled"
NEVER_CASE = f"{FAMILY}_task_never_settles"
REPLAY_NEVER = f"{FAMILY}_task_replay_never"
CASES = (SETTLED_CASE, NEVER_CASE)
TITLES = {
    SETTLED_CASE: "Synthetic settling task",
    NEVER_CASE: "Synthetic unsettled task",
    REPLAY_NEVER: "Synthetic replayed unsettled task",
}
HEAD_TAG = "head:" + "0" * 40
CREATE_PATH = "/api/tasks"
PENDING = "pending"
SETTLED = "settled"
NEVER = "synthetic-never"
TABLE = "tasks"
COLUMN = "description"


def _row_wait(name: str, values: Sequence[str], deadline: float) -> dict[str, Any]:
    return {
        "row": {"table": TABLE, "where": {"title": TITLES[name]}, "column": COLUMN, "in": values},
        "deadline_seconds": deadline,
    }


WAITS = {
    SETTLED_CASE: _row_wait(SETTLED_CASE, [SETTLED], 5),
    NEVER_CASE: _row_wait(NEVER_CASE, [NEVER], 2),
}


def _template(name: str, wait: Mapping[str, Any]) -> dict[str, Any]:
    project = case_project_id(name)
    return {
        "schema_version": 3,
        "name": name,
        "kind": "http",
        "family": FAMILY,
        "backend": "up",
        "credential": "operator",
        "tags": [HEAD_TAG],
        "ledger_key": f"HTTP POST {CREATE_PATH}",
        "request": {
            "method": "POST",
            "path": CREATE_PATH,
            "query": {},
            "headers": {"X-Gobby-Project-Id": project},
            "body": {"title": TITLES[name], "description": PENDING, "project_id": project},
        },
        "seed": [{"project": {}}],
        "db_delta": [
            {"table": TABLE, "key": ["title"], "columns": ["title", COLUMN], "order": "set"}
        ],
        WAIT_KEY: dict(wait),
        "normalizers": {
            "/response/body/id": "uuid_ordinal",
            "/response/body/created_at": "ts_rank",
            "/response/body/updated_at": "ts_rank",
        },
        "mask": [],
    }


def _manifest(names: Sequence[str]) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "cases": [f"{name}.json" for name in names],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
        "shared_families": [FAMILY],
    }


@dataclass
class Background:
    """The replaced poll gap and clock. Each gap moves the clock by its length and, in the run
    database the current leg points it at, settles the settled case's row as the work it stands
    for would."""

    run_url: str | None = None
    now: float = 0.0
    gaps: list[float] = field(default_factory=list)

    def pause(self, seconds: float) -> None:
        self.gaps.append(seconds)
        self.now += seconds
        if self.run_url is None:
            return
        with psycopg.connect(self.run_url) as connection:
            connection.execute(
                "UPDATE tasks SET description = %s WHERE title = %s",
                (SETTLED, TITLES[SETTLED_CASE]),
            )

    def clock(self) -> float:
        return self.now


@dataclass(frozen=True)
class Outcome:
    """One case's result on one leg: the recorded case, or the error that stopped it."""

    case: dict[str, Any] | None = None
    error: str | None = None


def _described(error: BaseException) -> str:
    return f"{type(error).__name__}: {error}"


def _record(out: Path, root: Path, background: Background) -> dict[str, Outcome]:
    """Record each case in one isolated daemon and write each through the one writer."""
    out.mkdir(parents=True)
    outcomes: dict[str, Outcome] = {}
    try:
        with (
            pilot_replay.provider_edge(root / "record-edge") as edge,
            recorder_v3.open_run_database() as run,
        ):
            background.run_url = run.url
            with recorder_v3_isolation.isolated_recorder_daemon(
                run, run_root=root / "run", startup=None, edge=edge
            ) as daemon:
                assert daemon is not None
                registry = SecretRegistry()
                for name in CASES:
                    try:
                        case = recorder_v3.record_template(
                            run,
                            daemon,
                            _template(name, WAITS[name]),
                            operator=daemon.operator_headers(),
                            scratch=root / "scratch",
                            edge=edge,
                            registry=registry,
                            seed_registry=True,
                        )
                        pilot_writer.write_committed(
                            out / f"{name}.json", case, registry=registry, scratch_root=out
                        )
                        outcomes[name] = Outcome(case=case)
                    except Exception as error:  # one case's failure is that case's outcome
                        outcomes[name] = Outcome(error=_described(error))
    except Exception as error:  # the recording daemon never served a case
        for name in CASES:
            outcomes.setdefault(name, Outcome(error=f"record daemon: {_described(error)}"))
    finally:
        background.run_url = None
    recorded = [name for name in CASES if outcomes[name].case is not None]
    (out / "manifest.json").write_text(json.dumps(_manifest(recorded)))
    return outcomes


def _never_variant(case: Mapping[str, Any]) -> dict[str, Any]:
    """The settled case under its own name, title and project, waiting on a value never set."""
    project = case_project_id(REPLAY_NEVER)
    request = dict(case["request"])
    request["headers"] = {**request["headers"], "X-Gobby-Project-Id": project}
    request["body"] = {**request["body"], "title": TITLES[REPLAY_NEVER], "project_id": project}
    return {
        **case,
        "name": REPLAY_NEVER,
        "request": request,
        WAIT_KEY: _row_wait(REPLAY_NEVER, [NEVER], 2),
    }


def _replay(out: Path, root: Path, background: Background) -> dict[str, Outcome]:
    """Load the committed cases and replay them, then the never-holding variant, on a fresh daemon."""
    names = [SETTLED_CASE, REPLAY_NEVER]
    try:
        manifest = corpus_v3.load_manifest(out)
        loaded = {str(case["name"]): case for case in corpus_v3.load_cases(out)}
    except CorpusError as error:
        return {name: Outcome(error=f"loader: {_described(error)}") for name in names}
    if SETTLED_CASE not in loaded:
        return {name: Outcome(error=f"{SETTLED_CASE} not recorded") for name in names}
    settled = loaded[SETTLED_CASE]
    runs = [
        (SETTLED_CASE, settled),
        (REPLAY_NEVER, _never_variant(json.loads(json.dumps(settled)))),
    ]
    outcomes: dict[str, Outcome] = {}
    # The group daemon does not own its edge: the edge opens before it and stops after it.
    with pilot_replay.provider_edge(root / "replay-edge") as edge:
        try:
            daemon = pilot_replay.GroupDaemon(FAMILY, FAMILY, manifest, root / "replay", edge=edge)
        except Exception as error:  # the replay daemon never served a case
            return {name: Outcome(error=f"replay daemon: {_described(error)}") for name in names}
        background.run_url = daemon.run.url
        try:
            for name, case in runs:
                try:
                    pilot_replay.replay_case(case, daemon=daemon)
                    outcomes[name] = Outcome(case=case)
                except Exception as error:  # a mismatch or a harness failure fails this case alone
                    outcomes[name] = Outcome(error=_described(error))
        finally:
            background.run_url = None
            daemon.close()
    return outcomes


@pytest.fixture(scope="module")
def settle_policy(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Path]:
    """The send policy sees this family's own empty policy file, and no committed family's."""
    directory = tmp_path_factory.mktemp("family_policy")
    document = {"family": FAMILY, "cannot_record": [], "admits": []}
    (directory / f"{FAMILY}.json").write_text(json.dumps(document))
    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(pilot_policy, "FAMILY_POLICY_DIR", directory)
        yield directory


@dataclass(frozen=True)
class Legs:
    """Where the committed cases are written, and each case's outcome on each leg."""

    out: Path
    recorded: Mapping[str, Outcome]
    replayed: Mapping[str, Outcome]


# One fixture runs both daemons, one after the other, so no test pays for another start.
@pytest.fixture(scope="module")
def legs(tmp_path_factory: pytest.TempPathFactory, settle_policy: Path) -> Legs:
    root = tmp_path_factory.mktemp("settle")
    out = root / "committed"
    background = Background()
    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(post_answer_wait, "pause", background.pause)
        patch.setattr(post_answer_wait, "clock", background.clock)
        recorded = _record(out, root, background)
        replayed = _replay(out, root, background)
    return Legs(out=out, recorded=recorded, replayed=replayed)


def _rows(case: Mapping[str, Any] | None) -> Any:
    entries = (case or {}).get("db_delta") or [{}]
    return (entries[0].get("recorded") or {}).get("added")


def _answered(case: Mapping[str, Any] | None) -> Any:
    return (((case or {}).get("response") or {}).get("body") or {}).get(COLUMN)


def test_the_settled_case_records_the_row_its_wait_names(legs: Legs) -> None:
    outcome = legs.recorded[SETTLED_CASE]
    assert outcome.error is None, f"{SETTLED_CASE} was not recorded: {outcome.error}"
    # The answer came before the work settled; the recorded row is the settled one.
    assert _answered(outcome.case) == PENDING, f"the answer: {_answered(outcome.case)!r}"
    rows = _rows(outcome.case)
    expected = [{"title": TITLES[SETTLED_CASE], COLUMN: SETTLED}]
    assert rows == expected, f"the recorded rows are {rows}, not the settled row"


def test_the_recorded_case_keeps_its_wait(legs: Legs) -> None:
    outcome = legs.recorded[SETTLED_CASE]
    assert outcome.error is None, f"{SETTLED_CASE} was not recorded: {outcome.error}"
    kept = (outcome.case or {}).get(WAIT_KEY)
    assert kept == WAITS[SETTLED_CASE], f"the recorded case carries the wait {kept}"


def test_a_case_whose_condition_never_holds_fails_at_its_deadline(legs: Legs) -> None:
    outcome = legs.recorded[NEVER_CASE]
    refusal = outcome.error or ""
    assert outcome.case is None, f"{NEVER_CASE} was recorded with rows {_rows(outcome.case)}"
    assert "PostAnswerWaitTimeout" in refusal, f"the recording failed with {refusal!r}"
    named = [TABLE, COLUMN, NEVER, repr(PENDING)]
    assert all(part in refusal for part in named), f"{refusal!r} does not name all of {named}"


def test_the_settled_case_replays_on_a_fresh_daemon(legs: Legs) -> None:
    outcome = legs.replayed[SETTLED_CASE]
    assert outcome.error is None, f"{SETTLED_CASE} does not replay: {outcome.error}"
    rows = _rows(outcome.case)
    expected = [{"title": TITLES[SETTLED_CASE], COLUMN: SETTLED}]
    assert rows == expected, f"the replayed recording holds {rows}, not the settled row"


def test_a_replay_whose_condition_never_holds_fails_at_its_deadline(legs: Legs) -> None:
    refusal = legs.replayed[REPLAY_NEVER].error or ""
    assert "PostAnswerWaitTimeout" in refusal, f"the replay failed with {refusal!r}"
    assert TITLES[REPLAY_NEVER] in refusal, f"{refusal!r} does not name the variant's row"
