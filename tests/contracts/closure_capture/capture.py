"""Replay the closure families through isolated daemons and keep each case's evaluations.

Run as ``python -m tests.contracts.closure_capture.capture --raw <dir>`` with the isolated
test hub in ``DATABASE_URL``. Every case of the closure families is replayed exactly as the
replay target does, against a daemon whose backend is ``backend_bootstrap``, and must match
its recording. The evaluations a case adds to its group daemon's capture file are written
to ``<dir>/<case>.json`` with the call that supplied the recorded outcome selected.

A recorded pre-policy refusal must add no evaluation; every other case must add one or
more. For a case with several evaluations (a close previews, then finalizes on a fresh
snapshot), the last one supplies the route outcome. Its decision must rebuild the recorded
response exactly in that response's own shape (ordered blockers, exact detail and message),
and the post-policy state-changed refusal must follow an allowed decision. Each entry keeps
an audit of every evaluation's input digest and verdict. ``<dir>/producer.json`` pins the
commit and ``src/gobby`` tree that ran; a dirty producer is refused.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import subprocess
import sys
import tempfile
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any
from unittest.mock import patch

from tests.contracts import pilot_family, pilot_policy, pilot_replay, recorder_v3_isolation
from tests.contracts.closure_capture.backend_bootstrap import CAPTURE_NAME
from tests.contracts.test_corpus_closure import CLOSE_REFUSALS, FAMILIES

BOOTSTRAP = Path(__file__).resolve().with_name("backend_bootstrap.py")
REPO_ROOT = BOOTSTRAP.parents[3]
PRODUCER_NAME = "producer.json"
BLOCKED_DETAIL = "Task closure blocked: "
# Landing blockers appended after the policy's own, in land_commit.py order.
LAND_AFTER_POLICY = (
    "candidate_not_linked",
    "schema_carriers_missing",
    "landing_frozen",
    "base_update_required",
)
# Refused after the policy ran: the outcome is the refusal, not the decision.
POST_POLICY = frozenset({"closure_close_state_changed_blocked"})
CLOSE_STATE_CHANGED = {
    "success": False,
    "can_close": False,
    "blocking_reasons": [],
    "error": "close_state_changed",
    "message": "Task, evidence or policy changed since preview; retry close_task.",
}
PRE_POLICY = frozenset(
    f"closure_{code}_blocked"
    for code in CLOSE_REFUSALS
    if f"closure_{code}_blocked" not in POST_POLICY
)


class CaptureError(AssertionError):
    """A case whose evaluations do not fit its recorded outcome."""


def backend_command(config_path: Path) -> list[str]:
    """The launcher's backend command with the capturing bootstrap in its place."""
    return [sys.executable, str(BOOTSTRAP), "gobby.runner", "--config", str(config_path)]


def admission(name: str) -> str:
    if name in PRE_POLICY:
        return "excluded"
    return "post_policy" if name in POST_POLICY else "admitted"


def _subsequence(items: Sequence[str], of: Sequence[str]) -> bool:
    remaining = iter(of)
    return all(item in remaining for item in items)


def outcome_matches(decision: Mapping[str, Any], response: Mapping[str, Any]) -> bool:
    """Whether ``response`` is exactly the route outcome Python builds from ``decision``.

    Each recorded shape is checked against its producer: the MCP close result and refusal
    (_lifecycle_close_preview.py CloseEvaluation.response), the land result and refusal
    (land_commit.py, policy blockers then the landing's own in order), and the HTTP 400
    detail (closure_snapshot.py TaskClosurePolicyError) or 2xx close.
    """
    allowed = bool(decision["allowed"])
    blockers = list(decision["blockers"])
    if "status" in response:
        status, body = response["status"], response.get("body")
        if isinstance(status, int) and 200 <= status < 300:
            return allowed
        return (
            not allowed
            and status == 400
            and isinstance(body, Mapping)
            and body.get("detail") == BLOCKED_DETAIL + "; ".join(blockers)
        )
    result = response.get("result")
    if response.get("success") is True and isinstance(result, Mapping):
        if "blocking_reasons" in result:
            closed = result["can_close"] is True and result["blocking_reasons"] == blockers
            return allowed and closed
        landed = result.get("landed") is True or result.get("already_landed") is True
        return allowed and landed
    if response.get("success") is not False or allowed:
        return False
    if "blocking_reasons" in response:
        return (
            response["can_close"] is False
            and response["blocking_reasons"] == blockers
            and response.get("error") == "closure_policy"
            and response.get("message") == "; ".join(blockers)
        )
    landing = response.get("blockers")
    return (
        response.get("landed") is False
        and isinstance(landing, list)
        and bool(landing)
        and landing[: len(blockers)] == blockers
        and _subsequence(landing[len(blockers) :], LAND_AFTER_POLICY)
        and response.get("error") == landing[0]
    )


def select_call(name: str, calls: Sequence[Mapping[str, Any]], response: Any) -> int | None:
    """The index of the evaluation that supplied the recorded outcome, checked against it."""
    kind = admission(name)
    if kind == "excluded":
        if calls:
            raise CaptureError(f"{name}: a pre-policy refusal ran {len(calls)} evaluation(s)")
        return None
    if not calls:
        raise CaptureError(f"{name}: the policy never ran")
    if not isinstance(response, Mapping):
        raise CaptureError(f"{name}: the recorded response is not an object")
    selected = len(calls) - 1
    decision = calls[selected]["decision"]
    if kind == "post_policy":
        refusal = {key: response.get(key) for key in CLOSE_STATE_CHANGED}
        if not decision["allowed"] or refusal != CLOSE_STATE_CHANGED:
            raise CaptureError(f"{name}: not an allowed decision refused as state changed")
    elif not outcome_matches(decision, response):
        raise CaptureError(f"{name}: the selected evaluation is not the recorded outcome")
    return selected


def _digest(value: object) -> str:
    text = json.dumps(value, sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def selection(calls: Sequence[Mapping[str, Any]], selected: int | None) -> dict[str, Any]:
    """An auditable account of a case's evaluations and which one supplied its outcome."""
    return {
        "count": len(calls),
        "index": selected,
        "basis": None if selected is None else "last evaluation of the replayed request",
        "evaluations": [
            {
                "inputs_sha256": _digest({k: call[k] for k in ("snapshot", "agent", "rules")}),
                "allowed": call["decision"]["allowed"],
                "blockers": call["decision"]["blockers"],
            }
            for call in calls
        ],
    }


def producer() -> dict[str, str]:
    """The Python source the capture ran: HEAD and its ``src/gobby`` tree, refused if dirty."""

    def git(*args: str) -> str:
        done = subprocess.run(
            ["git", *args], cwd=REPO_ROOT, check=True, capture_output=True, text=True
        )
        return done.stdout.strip()

    if git("status", "--porcelain", "--", "src/gobby"):
        raise CaptureError("the producer source under src/gobby has uncommitted changes")
    return {"commit": git("rev-parse", "HEAD"), "src_tree": git("rev-parse", "HEAD:src/gobby")}


def _new_lines(capture: Path, offset: int) -> tuple[list[dict[str, Any]], int]:
    if not capture.exists():
        return [], offset
    data = capture.read_bytes()
    lines = data[offset:].decode("utf-8").splitlines()
    return [json.loads(line) for line in lines if line], len(data)


def capture(raw: Path, scratch: Path) -> list[str]:
    """Replay every closure case into ``raw``; returns the case names in manifest order."""
    policy = pilot_policy.load_policy()
    cases = pilot_family.family_cases(*FAMILIES)
    if not cases:
        raise CaptureError("the closure families have no recorded case")
    raw.mkdir(parents=True, exist_ok=True)
    (raw / PRODUCER_NAME).write_text(json.dumps(producer(), sort_keys=True) + "\n", "utf-8")
    offsets: dict[Path, int] = {}
    names: list[str] = []
    with patch.object(recorder_v3_isolation, "launcher_backend_command", backend_command):
        groups = pilot_replay.ReplayGroups(FAMILIES, scratch=scratch)
        try:
            for case in cases:
                name = str(case["name"])
                daemon = groups.daemon_for(case)
                capture_file = Path(daemon.run_home) / CAPTURE_NAME
                _, offsets[capture_file] = _new_lines(capture_file, offsets.get(capture_file, 0))
                pilot_replay.replay_case(
                    case,
                    daemon=daemon,
                    after_pass_observation=policy["after_pass_observation"],
                    response_secret_fields=policy["RESPONSE_SECRET_FIELDS"],
                )
                calls, offsets[capture_file] = _new_lines(capture_file, offsets[capture_file])
                selected = select_call(name, calls, case.get("response"))
                entry = {
                    "case_id": name,
                    "family": case["family"],
                    "admission": admission(name),
                    "calls": calls,
                    "selected": selected,
                    "selection": selection(calls, selected),
                    "scratch": sorted({str(scratch), str(scratch.resolve())}),
                }
                (raw / f"{name}.json").write_text(
                    json.dumps(entry, indent=2, sort_keys=True, ensure_ascii=False) + "\n",
                    encoding="utf-8",
                )
                names.append(name)
        finally:
            groups.close()
    return names


def main(argv: Sequence[str] | None = None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--raw", type=Path, required=True, help="directory for raw captures")
    args = parser.parse_args(argv)
    with tempfile.TemporaryDirectory(prefix="closure-capture-") as scratch:
        names = capture(args.raw, Path(scratch))
    print(f"captured {len(names)} closure cases into {args.raw}")


if __name__ == "__main__":
    main()
