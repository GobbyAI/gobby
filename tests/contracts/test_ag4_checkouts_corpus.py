"""The AG-4 oracle covers every selected checkout surface in the port ledger."""

import hashlib
import json
import re
from pathlib import Path

import pytest

from tests.contracts.checkouts_remote_corpus import CORPUS_DIR, load_corpus

ROOT = Path(__file__).resolve().parents[2]
MANIFEST = ROOT / "tests/fixtures/port/ag4-checkouts/manifest.json"
SELECTED = re.compile(
    r"(?:MCP gobby-(?:worktrees|clones):\S+"
    r"|HTTP \S+ /api/source-control/(?:worktrees|clones)(?:/\S+)?)"
)
HTTP_CALLERS = {
    "api_key",
    "break_glass",
    "ordinary_cookie",
    "managed_cookie",
    "agent_token",
    "missing",
}


@pytest.mark.unit
def test_checkout_corpus_covers_every_selected_ledger_row() -> None:
    """Require a Python envelope and before/after observations for each identity."""
    ledger = (ROOT / "docs/port/ledger.md").read_text(encoding="utf-8")
    identities = re.findall(r"^\| `([^`]+)` \|", ledger, re.MULTILINE)
    selected = {identity for identity in identities if SELECTED.fullmatch(identity)}
    assert len(selected) == 40

    remote_manifest, remote_cases = load_corpus(CORPUS_DIR)
    remote_by_id = {case["id"]: case for case in remote_cases}
    assert set(remote_manifest["required"]["case"]) == set(remote_by_id)

    document = json.loads(MANIFEST.read_text(encoding="utf-8")) if MANIFEST.exists() else {}
    case_files = [
        json.loads(path.read_text(encoding="utf-8"))
        for path in sorted((MANIFEST.parent / "cases").glob("*.json"))
    ]
    document["cases"] = [case for case_file in case_files for case in case_file["cases"]]
    cases = document.get("cases", [])
    assert len(cases) == 123
    assert {
        (f"MCP gobby-{kind}s:merge_{kind}", variant)
        for kind in ("worktree", "clone")
        for variant in ("no-tracked-gobby", "untracked-gobby")
    } <= {(case["identity"], case["variant"]) for case in cases}
    recorded = {case["identity"] for case in cases}
    missing = sorted(selected - recorded)
    assert not missing, "Missing checkout oracle identities:\n" + "\n".join(missing)
    assert recorded == selected
    assert sorted(case_file["identity"] for case_file in case_files) == sorted(selected)
    for case_file in case_files:
        assert {case["identity"] for case in case_file["cases"]} == {case_file["identity"]}

    for identity in sorted(key for key in selected if key.startswith("HTTP ")):
        admission = [case for case in cases if case["identity"] == identity and "caller" in case]
        missing_callers = HTTP_CALLERS - {case["caller"] for case in admission}
        assert not missing_callers, f"{identity}: missing admission cases {sorted(missing_callers)}"
        for case in admission:
            envelope = case["envelope"]
            assert type(envelope.get("status")) is int and "body" in envelope, (
                identity,
                case["caller"],
            )

    schemas = document["schemas"]
    assert set(schemas) == {identity for identity in selected if identity.startswith("MCP ")}
    for identity, schema in schemas.items():
        schema_bytes = schema["json"].encode("utf-8")
        assert hashlib.sha256(schema_bytes).hexdigest() == schema["sha256"], identity
        assert isinstance(json.loads(schema_bytes), dict), identity

    for case in cases:
        identity = case["identity"]
        assert isinstance(case.get("envelope"), dict), identity
        assert {"before", "after"} <= case.get("git", {}).keys(), identity
        assert {"before", "after", "delta"} <= case.get("db", {}).keys(), identity
        for case_id in case.get("remote_case_ids", []):
            assert remote_by_id[case_id]["input"]["tool"] == identity.rsplit(":", 1)[-1]
