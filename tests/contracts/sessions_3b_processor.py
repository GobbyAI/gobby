"""Capture the processor's ordered observations using the transcript replay fixtures."""

from __future__ import annotations

import asyncio
import json
from collections.abc import Mapping
from dataclasses import asdict
from datetime import UTC, datetime, tzinfo
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import patch

from gobby.communications import transcript_order
from gobby.sessions import processor_quota, transcript_index_sidecar
from tests.contracts import sessions_transcripts_corpus as corpus
from tests.contracts import sessions_transcripts_recorder as recorder
from tests.contracts.sessions_transcripts_replay_processor import (
    _Harness,
    _hold_double,
    _state,
)
from tests.contracts.sessions_transcripts_support import SESSION_ID, to_json, write_files
from tests.contracts.vector_support import CallLog


def _entry(
    request: Mapping[str, Any],
    body: Mapping[str, Any],
    effects: list[dict[str, Any]],
    *,
    provenance: str = "synthetic",
) -> dict[str, Any]:
    return {
        "request": request,
        "response": {"status": 200, "body": body},
        "effects": effects,
        "provenance": provenance,
    }


def _replay(case: Mapping[str, Any]) -> dict[str, Any]:
    answer = recorder.replay_case(case)
    steps = [
        {"index": index, **step} for index, step in enumerate(answer["steps"]) if "state" in step
    ]
    return _entry(
        {"fixture": case["id"], "steps": case["steps"]},
        answer,
        steps,
        provenance=str(case["provenance"]),
    )


async def _lifecycle(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    write_files(home, case["files"])
    path = str(home / case["files"][0]["path"])
    calls = CallLog()
    processor = _Harness(case, home, calls).processor
    effects: list[dict[str, Any]] = []
    await processor.start()
    try:
        effects.append({"operation": "start", "running": processor._running})
        processor.register_session(SESSION_ID, path, source="codex")
        effects.append({"operation": "register", "registered": True})
        effects.append(
            {"operation": "flush", "result": asdict(await processor.flush_session(SESSION_ID))}
        )
        effects.append(
            {"operation": "complete", "result": asdict(await processor.complete_turn(SESSION_ID))}
        )
        effects.append(
            {
                "operation": "reconcile",
                "result": asdict(await processor.reconcile_codex_transcript(SESSION_ID)),
            }
        )
        processor.unregister_session(SESSION_ID)
        effects.append(
            {"operation": "unregister", "registered": SESSION_ID in processor._active_sessions}
        )
    finally:
        await processor.stop()
    return _entry(
        {"source": "codex", "transcript": case["files"][0]["text"]},
        {"calls": calls.entries()},
        effects,
    )


async def _restart_sidecar(case: Mapping[str, Any], home: Path, condition: str) -> dict[str, Any]:
    write_files(home, case["files"])
    calls = CallLog()
    harness = _Harness(case, home, calls)
    path = str(home / case["files"][0]["path"])
    processor = harness.processor
    processor.register_session(SESSION_ID, path, source="claude")
    await processor.flush_session(SESSION_ID)
    sidecar = Path(transcript_index_sidecar._sidecar_path(path))
    if not sidecar.is_file():
        raise RuntimeError("processor flush did not persist its synthetic sidecar")
    if condition == "corrupt":
        sidecar.write_text("{incomplete")
    else:
        sidecar.unlink()
    restarted = harness.new_processor(True)
    restarted.register_session(SESSION_ID, path, source="claude")
    after_register = _state(restarted, SESSION_ID)
    await restarted.flush_session(SESSION_ID)
    after_flush = _state(restarted, SESSION_ID)
    for state in (after_register, after_flush):
        if state["registered_path"] is not None:
            state["registered_path"] = str(Path(state["registered_path"]).relative_to(home))
    return _entry(
        {"sidecar": condition, "fixture": case["id"]},
        {"after_register": after_register, "after_flush": after_flush},
        calls.entries(),
    )


async def _delivery(case: Mapping[str, Any], home: Path, *, fails: bool) -> dict[str, Any]:
    broadcast = case["steps"][1]["broadcast"]
    rendered = broadcast["rendered"]
    first_key = f"{rendered['id']}#0"
    request = {"broadcast": broadcast, "mirror_failure": first_key if fails else None}
    calls = CallLog()
    harness = _Harness(
        {"communications": {"refused_keys": [first_key] if fails else []}}, home, calls
    )

    async def speech(session_id: str, message: Mapping[str, Any], *, complete: bool) -> None:
        calls.record("speech", "feed", (session_id, message, complete))

    with (
        patch.object(harness.websocket, "feed_attached_session_tts", speech, create=True),
        patch.object(transcript_order, "hold_transcript_message", _hold_double(calls, frozenset())),
    ):
        await harness.processor._broadcast_rendered_session_message(
            SESSION_ID, rendered, complete=True
        )
    return _entry(request, {"completed": True}, calls.entries())


class _QuotaClock(datetime):
    @classmethod
    def now(cls, tz: tzinfo | None = None) -> _QuotaClock:
        fixed = cls(2026, 8, 27, 12, 0, 4, tzinfo=UTC)
        return fixed.replace(tzinfo=None) if tz is None else fixed.astimezone(tz)


def _codex_quota_line(second: int, used: float, input_tokens: int) -> str:
    return (
        json.dumps(
            {
                "timestamp": f"2026-08-27T12:00:0{second}Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": {"input_tokens": input_tokens, "output_tokens": 2},
                        "last_token_usage": {"input_tokens": 10, "output_tokens": 2},
                        "model_context_window": 100000,
                    },
                    "rate_limits": {
                        "limit_id": "codex",
                        "primary": {
                            "used_percent": used,
                            "window_minutes": 10080,
                            "resets_at": 1790000000,
                        },
                        "secondary": None,
                        "plan_type": "pro",
                    },
                },
            }
        )
        + "\n"
    )


async def _quota(home: Path) -> dict[str, Any]:
    calls = CallLog()
    processor = _Harness({}, home, calls).processor
    path = home / "quota-rollout.jsonl"
    history = _codex_quota_line(0, 40.0, 100)
    live = _codex_quota_line(3, 65.0, 110)
    path.write_text(history, encoding="utf-8")
    processor.register_session(SESSION_ID, str(path), source="codex")
    effects: list[dict[str, Any]] = []

    async def usage(_session_id: str, messages: list[Any], **_options: Any) -> None:
        values = [to_json(message.usage) for message in messages if message.usage is not None]
        if values:
            effects.append({"effect": "usage", "batch": values})

    async def observe(observation: Any) -> None:
        effects.append(
            {
                "effect": "quota",
                "provider": observation.provider,
                "used": [
                    part.window.used for part in observation.components if part.window is not None
                ],
            }
        )

    service = SimpleNamespace(observe=observe)
    with (
        patch.object(processor_quota, "datetime", _QuotaClock),
        patch.object(processor_quota, "_turn_generation", return_value=1),
        patch.object(processor, "provider_capacity_service", service),
        patch.object(processor, "_persist_usage_events", usage),
    ):
        await processor.flush_session(SESSION_ID)
        effects.append(
            {"effect": "history_pass", "caught_up": SESSION_ID in processor._quota_caught_up}
        )
        with path.open("a", encoding="utf-8") as transcript:
            transcript.write(live)
        await processor.flush_session(SESSION_ID)
        await processor.flush_session(SESSION_ID)
    return _entry(
        {"history": history, "append_after_catch_up": live},
        {"caught_up": SESSION_ID in processor._quota_caught_up},
        effects,
    )


def record_processor() -> dict[str, Any]:
    _, fixture_cases = corpus.load_corpus(corpus.CORPUS_DIR)
    cases = {case["id"]: case for case in fixture_cases}
    hydrated = cases["processor_register_hydrates_from_sidecar"]
    mirror = cases["processor_mirror_text_blocks"]
    output = {
        "processor.sidecar_valid": _replay(hydrated),
        "processor.sidecar_partial_tail": _replay(cases["processor_truncated_final_line"]),
        "processor.sidecar_source_replacement": _replay(cases["processor_reset_on_rewrite"]),
        "processor.mirror_order_and_hold": _replay({**mirror, "steps": mirror["steps"][1:3]}),
        "processor.hold_write_failure": _replay({**mirror, "steps": mirror["steps"][3:4]}),
    }
    interrupt = cases["cursor_lifecycle_interrupt_from_lines"]
    for source in ("claude", "codex", "grok"):
        queries = [query for query in interrupt["queries"] if query["source"] == source]
        answer = recorder.replay_case({**interrupt, "queries": queries})
        output[f"processor.interrupt_{source}"] = _entry(
            {"fixture": interrupt["id"], "queries": queries}, answer, answer["answers"]
        )
    for condition in ("corrupt", "missing"):
        with recorder.case_home() as home, recorder.frozen_parser_clock():
            output[f"processor.sidecar_{condition}"] = asyncio.run(
                _restart_sidecar(hydrated, home, condition)
            )
    for identifier, fails in (
        ("mirror_failure_keeps_speech_and_broadcast", True),
        ("mirror_speech_broadcast_order", False),
    ):
        with recorder.case_home() as home, recorder.frozen_parser_clock():
            output[f"processor.{identifier}"] = asyncio.run(
                _delivery(cases["processor_mirror_floor_gating"], home, fails=fails)
            )
    codex = {
        "files": [
            {
                "path": "rollout.jsonl",
                "text": '{"timestamp":"2026-01-01T00:00:00Z","type":"event_msg",'
                '"payload":{"type":"user_message","message":"Synthetic prompt"}}\n',
            }
        ]
    }
    with recorder.case_home() as home, recorder.frozen_parser_clock():
        output["processor.lifecycle_order"] = asyncio.run(_lifecycle(codex, home))
    with recorder.case_home() as home, recorder.frozen_parser_clock():
        output["processor.usage_and_quota_once_caught_up"] = asyncio.run(_quota(home))
    return cast("dict[str, Any]", output)
