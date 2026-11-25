"""The in-process feedback recordings: both successes are committed, fresh and well formed.

Every test first requires the committed recording it reads, so none passes while the
recordings are absent, and none reaches the recorder before that check.
"""

from __future__ import annotations

import re
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from gobby.storage.hub.protocol import HubDatabase
from tests.contracts import feedback_inprocess, pilot_family, pilot_scan, rules_corpus

# The product's own route, prompt and config words, which name no bundled definition.
PRODUCT_WORDS = re.compile(
    r"/api/feedback/review|feedback/review|feedback review|session_feedback\.review\.", re.I
)


def _recorded(name: str) -> dict[str, Any]:
    case = feedback_inprocess.recorded_cases().get(name)
    assert case is not None, f"the in-process case {name} is not recorded"
    return case


def _pointer(document: Any, pointer: str) -> Any:
    node = document
    for part in pointer.strip("/").split("/"):
        if isinstance(node, Mapping) and part in node:
            node = node[part]
        elif isinstance(node, list) and part.isdigit() and int(part) < len(node):
            node = node[int(part)]
        else:
            return None
    return node


def test_every_inprocess_case_is_recorded() -> None:
    recorded = feedback_inprocess.recorded_cases()
    assert recorded, "no in-process feedback case is recorded"
    assert sorted(recorded) == sorted(feedback_inprocess.CASE_NAMES), (
        f"the in-process recordings are {sorted(recorded)}"
    )
    wrong = [
        f"{name}: {case.get('ledger_key')}"
        for name, case in recorded.items()
        if case.get("ledger_key") != feedback_inprocess.LEDGER_KEYS.get(name)
    ]
    assert not wrong, f"in-process cases off their ledger row: {wrong}"
    ledger = set(pilot_family.ledger_keys())
    absent = sorted(set(feedback_inprocess.LEDGER_KEYS.values()) - ledger)
    assert not absent, f"in-process ledger rows absent from the ledger: {absent}"


def test_review_completed_rerecords_identically(temp_db: HubDatabase, tmp_path: Path) -> None:
    committed = _recorded(feedback_inprocess.REVIEW_COMPLETED)
    fresh = feedback_inprocess.record_review_completed(temp_db, tmp_path)
    assert fresh == committed, "a fresh in-process review recording differs from the committed one"


def test_submit_accepted_rerecords_identically(temp_db: HubDatabase, tmp_path: Path) -> None:
    committed = _recorded(feedback_inprocess.SUBMIT_ACCEPTED)
    fresh = feedback_inprocess.record_submit_accepted(temp_db, tmp_path)
    assert fresh == committed, "a fresh in-process submit recording differs from the committed one"


def test_review_completed_files_consumes_and_reports() -> None:
    case = _recorded(feedback_inprocess.REVIEW_COMPLETED)
    found = {
        "status": _pointer(case, "/response/status"),
        "outcome": _pointer(case, "/response/body/status"),
        "run": _pointer(case, "/db/run/status"),
        "unreviewed": [
            row.get("id") for row in _pointer(case, "/db/feedback") or [] if not row.get("reviewed")
        ],
        "filed": bool(_pointer(case, "/side_effects/tasks_filed")),
        "report": _pointer(case, "/side_effects/report_written"),
    }
    expected = {
        "status": 200,
        "outcome": "completed",
        "run": "completed",
        "unreviewed": [],
        "filed": True,
        "report": True,
    }
    assert found == expected, f"the in-process completed review records {found}"


def test_submit_accepted_saves_findings_and_reports() -> None:
    case = _recorded(feedback_inprocess.SUBMIT_ACCEPTED)
    found = {
        "success": _pointer(case, "/response/success"),
        "run": _pointer(case, "/db/run/status"),
        "findings": _pointer(case, "/db/run/findings") is not None,
        "report": _pointer(case, "/side_effects/report_written"),
    }
    expected = {"success": True, "run": "running", "findings": True, "report": True}
    assert found == expected, f"the in-process accepted submission records {found}"


def test_inprocess_cases_hold_no_refused_shape_or_bundled_name() -> None:
    recorded = feedback_inprocess.recorded_cases()
    assert recorded, "no in-process feedback case is recorded"
    files = sorted(feedback_inprocess.INPROCESS_DIR.glob("*.json"))
    hits = pilot_scan.scan_dirs(files)
    assert not hits, f"in-process recordings hold refused shapes: {hits}"
    texts = [(path.name, PRODUCT_WORDS.sub(" ", path.read_text())) for path in files]
    findings = rules_corpus.find_bundled_name_mentions_in_texts(
        texts, sorted(pilot_family.bundled_definition_names())
    )
    assert not findings, f"in-process recordings name bundled definitions: {findings}"
