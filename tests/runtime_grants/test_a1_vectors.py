"""The committed A1 writer vectors are what Python's writers produce today.

Each document is regenerated from Python (``generate_a1_vectors.build_documents``) and must equal
the committed file byte for byte. The pinned facts the native writers are held to are asserted on
the committed documents as well, so a regenerated file cannot drift past them silently.
"""

from __future__ import annotations

import json
import uuid
from typing import Any

import pytest

from tests.runtime_grants import generate_a1_vectors as vectors

pytestmark = pytest.mark.integration


def _committed(name: str) -> dict[str, Any]:
    document: dict[str, Any] = json.loads((vectors.VECTORS_DIR / name).read_text(encoding="utf-8"))
    return document


def test_regenerated_vectors_equal_the_committed_files(postgres_database_url: str) -> None:
    documents = vectors.build_documents(postgres_database_url)
    assert sorted(documents) == sorted(
        [vectors.BOOTSTRAP_FILE, vectors.GRANT_REWRITE_FILE, vectors.NOTICE_FILE]
    )
    for name, document in documents.items():
        committed = (vectors.VECTORS_DIR / name).read_text(encoding="utf-8")
        assert vectors.render(document) == committed, f"{name} drifted from Python's writers"


def test_bootstrap_is_private_compact_sorted_json_naming_the_scoped_dsn() -> None:
    document = _committed(vectors.BOOTSTRAP_FILE)
    assert len(document["cases"]) == 2
    for case in document["cases"]:
        assert case["file_mode"] == "0o600"
        assert case["execution_dir_mode"] == "0o700"
        assert case["runtime_root_mode"] == "0o700"
        assert case["directory_entries"] == ["bootstrap.json"]
        assert case["path"] == f"{case['managed_execution_id']}/bootstrap.json"
        payload = json.loads(case["bytes"])
        assert case["bytes"] == json.dumps(payload, separators=(",", ":"), sort_keys=True)
        assert payload["database_url"] == case["scoped_dsn"]
        assert f"user={case['role_name']}" in case["scoped_dsn"]
        assert f"application_name=gobby-agent-{case['managed_execution_id']}" in case["scoped_dsn"]


def test_grant_rewrite_keeps_the_launch_grant_and_moves_the_successor_fields() -> None:
    document = _committed(vectors.GRANT_REWRITE_FILE)
    inputs = document["rewrite_inputs"]
    tokens = []
    for case in document["cases"]:
        assert case["launch_file_mode"] == case["rewritten_file_mode"] == "0o600"
        assert case["launch_dir_mode"] == "0o700"
        assert case["directory_entries"] == ["grant.json"]
        for text in (case["launch_bytes"], case["rewritten_bytes"]):
            assert text.endswith("\n")
        launch = json.loads(case["launch_bytes"])
        rewritten = json.loads(case["rewritten_bytes"])
        postgres = rewritten["capabilities"]["postgres"]
        assert postgres["dsn"] == inputs["scoped_dsn"]
        assert postgres["role_name"] == inputs["role_name"]
        assert postgres["credential_generation"] == inputs["credential_generation"]
        assert postgres["valid_until"] == rewritten["expires_at"] == inputs["expires_at"]
        assert rewritten["issued_at"] == inputs["issued_at"]
        assert rewritten["deployment"] == {
            "token": inputs["deployment_token"],
            "fencing_epoch": inputs["fencing_epoch"],
        }
        assert rewritten["principal"] == launch["principal"]
        assert rewritten["signature"] != launch["signature"]
        tokens.append(("managed_api_token" in launch, "managed_api_token" in rewritten))
    # A rewrite re-mints the transport token only when the launch grant carried one.
    assert tokens == [(True, True), (False, False)]


def test_grant_rewrite_refusals_leave_the_launch_file_unchanged() -> None:
    refusals = _committed(vectors.GRANT_REWRITE_FILE)["refusals"]
    assert [refusal["name"] for refusal in refusals] == [
        "group_readable",
        "other_readable",
        "other_execution",
    ]
    for refusal in refusals:
        assert refusal["error"] == "ValueError"
        assert refusal["file_unchanged"] is True


def test_notice_row_is_written_once_under_its_dedupe_id() -> None:
    document = _committed(vectors.NOTICE_FILE)
    calls = {call["name"]: call["rows"] for call in document["calls"]}
    assert calls["no_agent_run_claim"] == []
    assert calls["run_not_found"] == []
    assert len(calls["first_report"]) == 1
    assert calls["repeat_same_exp"] == calls["first_report"]
    row = calls["first_report"][0]
    assert row["id"] == str(uuid.uuid5(uuid.NAMESPACE_URL, document["id_name"]))
    assert row["from_session"] == document["child_session_id"]
    assert row["to_session"] == document["parent_session_id"]
    assert row["message_type"] == "agent_recovery"
    assert row["priority"] == "normal"
    assert row["delivered_at_is_null"] is True
    assert json.loads(row["metadata_json"]) == json.loads(document["dedupe_payload"])
    assert str(document["claims_exp"]) in row["content"]


def test_every_vector_password_is_a_synthetic_generator_value() -> None:
    for name in (vectors.BOOTSTRAP_FILE, vectors.GRANT_REWRITE_FILE):
        text = (vectors.VECTORS_DIR / name).read_text(encoding="utf-8")
        values = text.split("password=")[1:]
        assert values, f"{name} carries a scoped DSN"
        for value in values:
            assert value.startswith("a1-vector-"), f"{name} carries a non-synthetic password"
