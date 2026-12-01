"""The committed landing freeze vector is what the product writes and reads back today."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from tests.contracts import corpus_v3, pilot_freeze_vector, pilot_writer


def _committed() -> dict[str, object]:
    path = corpus_v3.V3_DIR / pilot_freeze_vector.VECTOR_NAME
    loaded: dict[str, object] = json.loads(path.read_text(encoding="utf-8"))
    return loaded


def test_the_freeze_vector_is_a_declared_non_case_file() -> None:
    assert pilot_freeze_vector.VECTOR_NAME in corpus_v3.V3_NON_CASE_FILES
    assert (corpus_v3.V3_DIR / pilot_freeze_vector.VECTOR_NAME).is_file()


def test_the_committed_freeze_vector_equals_a_fresh_build() -> None:
    assert _committed() == pilot_freeze_vector.build_vector()


def test_each_write_row_ranks_its_time_and_numbers_its_session() -> None:
    rows = pilot_freeze_vector.build_vector()["writes"]
    assert len(rows) == len(pilot_freeze_vector.WRITES)
    for row in rows:
        for part in ("file", "read"):
            assert row[part]["set_at"] == "@ts:1@", f"{part} keeps a raw set_at"
            assert row[part]["set_by_session_id"] == "@uuid:1@", f"{part} keeps a raw session"
        assert list(row["file"]) == ["on", "reason", "set_by_session_id", "set_at", "task_id"]
    text = json.dumps(_committed())
    assert pilot_freeze_vector.SESSION_ID not in text


def test_every_malformed_read_row_is_the_unreadable_freeze() -> None:
    rows = {row["label"]: row["read"] for row in pilot_freeze_vector.build_vector()["reads"]}
    assert rows.pop("missing")["on"] is False
    assert rows.pop("minimal")["reason"] == "synthetic"
    assert rows, "no malformed read row"
    for label, read in rows.items():
        assert read["on"] is True, f"{label} is not read as frozen"
        assert read["reason"] == "unreadable landing freeze file", f"{label} reason differs"


def test_writing_the_vector_goes_through_the_writer(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls: list[Path] = []
    monkeypatch.setattr(
        pilot_writer,
        "write_committed",
        lambda path, payload, *, registry: calls.append(path),
    )
    assert pilot_freeze_vector.write_vector(tmp_path) == tmp_path / "landing_freeze_vector.json"
    assert calls == [tmp_path / "landing_freeze_vector.json"]
