"""Record the Codex adapter's authority, refusal and boundary cases from live Python.

Run from the repository root with the repository's interpreter:

    GOBBY_CORPUS_RECORD=1 PYTHONPATH=. python \
        crates/gingress/tests/fixtures/codex_authority/record_cases.py no_transcript.json

It records each case file named, in this directory. Each case names its delivery scope (``local``: the hub's own delivery; ``node``: a delivery from
the paired node) and, optionally, the provider rollout records its ``transcript_path`` names.
The recorder writes those records to a fresh temporary rollout, runs ``CodexHooksAdapter``
inbound and stores the exact rollout text it wrote (``transcript_text``) and the scrubbed event
(``expect``), so a replay feeds the same bytes. A case without records names a rollout that does
not exist.
"""

from __future__ import annotations

import asyncio
import copy
import json
import os
import sys
import tempfile
from pathlib import Path
from typing import Any

from gobby.adapters.codex_impl.hooks_adapter import CodexHooksAdapter
from gobby.hooks import checkout_reads
from tests.contracts.adapters_recorder import NODE_MACHINE_ID, _hub_machine
from tests.contracts.rules_recorder import RECORD_ENV, _jsonable

HERE = Path(__file__).parent
TRANSCRIPT = "<transcript>"


def _rollout_text(case: dict[str, Any]) -> str | None:
    records = case.get("transcript")
    if records is None:
        return None
    text = "".join(json.dumps(record, separators=(",", ":")) + "\n" for record in records)
    return text if case.get("complete", True) else text.rstrip("\n")


def _payload(case: dict[str, Any], rollout: Path) -> dict[str, Any]:
    payload = copy.deepcopy(case["payload"])
    if payload.get("transcript_path") == TRANSCRIPT:
        payload["transcript_path"] = str(rollout)
    return payload


def _translate(case: dict[str, Any], payload: dict[str, Any]) -> Any:
    envelope = {"hook_type": case["hook_type"], "input_data": payload, "source": "codex"}
    if case["scope"] == "local":
        return CodexHooksAdapter().translate_to_hook_event(envelope)
    loop = asyncio.new_event_loop()
    try:
        with checkout_reads.delivery_scope(NODE_MACHINE_ID, loop, str(payload.get("cwd") or "/")):
            return CodexHooksAdapter().translate_to_hook_event(envelope)
    finally:
        loop.close()


def record_case(case: dict[str, Any]) -> None:
    with tempfile.TemporaryDirectory() as directory:
        rollout = Path(directory) / "rollout.jsonl"
        text = _rollout_text(case)
        if text is not None:
            rollout.write_text(text)
        case["transcript_text"] = text
        with _hub_machine():
            event = _translate(case, _payload(case, rollout))
    case["expect"] = {"event": _jsonable(event)}


def main() -> int:
    if os.environ.get(RECORD_ENV) != "1":
        print(f"set {RECORD_ENV}=1 to record", file=sys.stderr)
        return 2
    for name in sys.argv[1:]:
        path = HERE / name
        document = json.loads(path.read_text())
        for case in document["cases"]:
            record_case(case)
        path.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
