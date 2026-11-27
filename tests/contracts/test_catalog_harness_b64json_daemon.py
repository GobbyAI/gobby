"""End to end: a v3 case sends a base64url-JSON value built from clear fields and records it clear.

A synthetic family's case holds only the clear fields of a cursor-shaped value, behind a literal
prefix. The recorder encodes them just before the request leaves, against an isolated daemon
whose create route stores the text it is sent and echoes it in its answer; the case declares that
answer under ``b64json_answers``, so the recording holds the clear form again. The committed copy
is loaded and replayed through ``pilot_replay`` on a fresh daemon, and the written files pass the
scan, which refuses the encoded form.
"""

from __future__ import annotations

import hashlib
import json
from collections.abc import Iterator, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import (
    corpus_v3,
    pilot_policy,
    pilot_replay,
    pilot_scan,
    pilot_writer,
    recorder_v3,
    recorder_v3_isolation,
)
from tests.contracts.b64json_placeholder import ANSWERS_KEY, CLEAR_KEY, PREFIX_KEY
from tests.contracts.http_corpus import CorpusError
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.contracts.recorder_v3_seeds import case_project_id

pytestmark = pytest.mark.integration

FAMILY = "catalog_harness_cursor"
CASE = f"{FAMILY}_echo_task"
HEAD_TAG = "head:" + "0" * 40
CLEAR = {
    "kind": "synthetic",
    "content_hash": hashlib.sha256(b"synthetic echo page").hexdigest(),
    "offset": 3,
    "version": 1,
}
PLACEHOLDER = {CLEAR_KEY: CLEAR, PREFIX_KEY: "b."}
TITLE_POINTER = "/response/body/title"


def _template() -> dict[str, Any]:
    project = case_project_id(CASE)
    return {
        "schema_version": 3,
        "name": CASE,
        "kind": "http",
        "family": FAMILY,
        "backend": "up",
        "credential": "operator",
        "tags": [HEAD_TAG],
        "ledger_key": "HTTP POST /api/tasks",
        "request": {
            "method": "POST",
            "path": "/api/tasks",
            "query": {},
            "headers": {"X-Gobby-Project-Id": project},
            "body": {"title": PLACEHOLDER, "project_id": project},
        },
        "seed": [{"project": {}}],
        "normalizers": {
            "/response/body/id": "uuid_ordinal",
            "/response/body/created_at": "ts_rank",
            "/response/body/updated_at": "ts_rank",
        },
        ANSWERS_KEY: [TITLE_POINTER],
        "mask": [],
    }


def _manifest(names: list[str]) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "cases": [f"{name}.json" for name in names],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
        "shared_families": [FAMILY],
    }


@dataclass(frozen=True)
class Outcome:
    """One leg's result: the recorded case, or the error that stopped it."""

    case: dict[str, Any] | None = None
    error: str | None = None


def _described(error: BaseException) -> str:
    return f"{type(error).__name__}: {error}"


def _record(out: Path, root: Path) -> Outcome:
    """Record the case in one isolated daemon and write it through the one writer."""
    out.mkdir(parents=True)
    outcome = Outcome(error="not recorded")
    try:
        with recorder_v3.open_run_database() as run:
            with recorder_v3_isolation.isolated_recorder_daemon(
                run, run_root=root / "run", startup=None
            ) as daemon:
                assert daemon is not None
                registry = SecretRegistry()
                case = recorder_v3.record_template(
                    run,
                    daemon,
                    _template(),
                    operator=daemon.operator_headers(),
                    scratch=root / "scratch",
                    registry=registry,
                    seed_registry=True,
                )
                pilot_writer.write_committed(
                    out / f"{CASE}.json", case, registry=registry, scratch_root=out
                )
                outcome = Outcome(case=case)
    except Exception as error:  # the recording's failure is this leg's outcome
        outcome = Outcome(error=_described(error))
    recorded = [CASE] if outcome.case is not None else []
    (out / "manifest.json").write_text(json.dumps(_manifest(recorded)))
    return outcome


def _replay(out: Path, root: Path) -> Outcome:
    """Load the committed case through the loader and replay it on a fresh daemon."""
    try:
        manifest = corpus_v3.load_manifest(out)
        loaded = {str(case["name"]): case for case in corpus_v3.load_cases(out)}
    except CorpusError as error:
        return Outcome(error=f"loader: {_described(error)}")
    if CASE not in loaded:
        return Outcome(error="not recorded")
    try:
        daemon = pilot_replay.GroupDaemon(FAMILY, FAMILY, manifest, root / "replay")
    except Exception as error:  # the replay daemon never served the case
        return Outcome(error=f"group daemon: {_described(error)}")
    try:
        pilot_replay.replay_case(loaded[CASE], daemon=daemon)
        return Outcome(case=loaded[CASE])
    except Exception as error:  # a mismatch or a harness failure fails the replay
        return Outcome(error=_described(error))
    finally:
        daemon.close()


@pytest.fixture(scope="module")
def cursor_policy(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Path]:
    """The send policy sees this family's own empty policy file, and no committed family's."""
    directory = tmp_path_factory.mktemp("family_policy")
    document = {"family": FAMILY, "cannot_record": [], "admits": []}
    (directory / f"{FAMILY}.json").write_text(json.dumps(document))
    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(pilot_policy, "FAMILY_POLICY_DIR", directory)
        yield directory


@dataclass(frozen=True)
class Legs:
    """Where the committed case is written, and each leg's outcome."""

    out: Path
    recorded: Outcome
    replayed: Outcome


# One fixture runs both daemons, one after the other, so no test pays for another start.
@pytest.fixture(scope="module")
def legs(tmp_path_factory: pytest.TempPathFactory, cursor_policy: Path) -> Legs:
    root = tmp_path_factory.mktemp("cursor")
    out = root / "committed"
    recorded = _record(out, root)
    replayed = _replay(out, root) if recorded.case is not None else Outcome(error="not recorded")
    return Legs(out=out, recorded=recorded, replayed=replayed)


def _title(case: Mapping[str, Any] | None) -> Any:
    return ((case or {}).get("response") or {}).get("body", {}).get("title")


def test_recorded_answer_holds_the_clear_fields(legs: Legs) -> None:
    title = _title(legs.recorded.case)

    assert legs.recorded.error is None, f"the recording failed: {legs.recorded.error}"
    assert title == PLACEHOLDER, f"the recorded title is {str(title)[:60]!r}"
    assert (legs.recorded.case or {}).get(ANSWERS_KEY) == [TITLE_POINTER], "declaration dropped"


def test_committed_case_replays_on_a_fresh_daemon(legs: Legs) -> None:
    assert legs.replayed.error is None, f"the replay failed: {legs.replayed.error}"
    assert _title(legs.replayed.case) == PLACEHOLDER, "the committed case lost its clear fields"


def test_written_files_pass_the_scan(legs: Legs) -> None:
    written = sorted(path.name for path in legs.out.glob("*.json"))
    hits = pilot_scan.scan_dirs([legs.out])

    assert written == [f"{CASE}.json", "manifest.json"], f"the leg wrote {written}"
    assert hits == [], f"the written files are refused: {hits}"
