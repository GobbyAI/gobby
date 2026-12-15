"""Acceptance boundary for the isolated Python voice launch recorder."""

import base64
import hashlib
import json
from pathlib import Path
from typing import Any

import pytest

pytestmark = pytest.mark.unit

ROOT = Path(__file__).parent
WS_TYPES = {
    "voice_audio",
    "voice_mode_toggle",
    "voice_prepare",
    "voice_status_request",
    "tts_stop",
}
IDLE = "tts_status:idle"  # Actual frame emitted by the cancellation path.
EXPECTED_PHASES = {
    "audio_missing_audio_with_id": [IDLE, "voice_status:error"],
    "audio_missing_audio_null_id": [IDLE, "voice_status:error"],
    "audio_malformed": [IDLE, "voice_status:transcribing", "voice_status:error"],
    "audio_tiny": [IDLE, "voice_status:transcribing", "stt", "voice_status:error"],
    "audio_no_stt": [IDLE, "voice_status:error"],
    "audio_timeout": [IDLE, "voice_status:transcribing", "stt", "voice_status:error"],
    "audio_generic_failure": [IDLE, "voice_status:transcribing", "stt", "voice_status:error"],
    "audio_empty": [IDLE, "voice_status:transcribing", "stt", "voice_status:empty"],
    "audio_chat": [
        IDLE,
        "voice_status:transcribing",
        "stt",
        "voice_transcription",
        "chat_message",
    ],
    "audio_attached": [
        IDLE,
        "voice_status:transcribing",
        "stt",
        "voice_transcription",
        "send_to_cli_session",
    ],
    "toggle_on": ["warmup", "voice_status:voice_mode_on"],
    "toggle_off": [IDLE, "voice_status:voice_mode_off"],
    "stop": [IDLE],
    "status_ready": ["voice_status:snapshot"],
    "status_loading": ["voice_status:snapshot"],
    "status_error": ["voice_status:snapshot"],
    "prepare": ["warmup", "voice_status:preparing"],
    "tts_order": ["tts_audio", "binary", "tts_audio", "binary"],
    "tts_error": ["tts_status:error"],
    "http_status": ["http:200"],
    "http_missing_file": ["http:422"],
    "http_limit": ["http:413"],
    "http_selection_error": ["http:400"],
    "http_no_config": ["http:503"],
    "http_provider_unavailable": ["http:503"],
    "http_timeout": ["http:504"],
    "http_upstream_failure": ["http:500"],
    "http_success": ["http:200"],
}

EXPECTED_ERRORS = {
    "audio_missing_audio_with_id": "No audio data provided",
    "audio_missing_audio_null_id": "No audio data provided",
    "audio_malformed": (
        "Invalid base64-encoded string: number of data characters (1) cannot be 1 more "
        "than a multiple of 4"
    ),
    "audio_tiny": "Recording too short — try speaking a bit longer.",
    "audio_no_stt": (
        "Speech-to-text requires the faster-whisper package. Run uv sync in the daemon checkout."
    ),
    "audio_timeout": "Speech-to-text timed out",
    "audio_generic_failure": "Speech-to-text failed",
    "tts_error": "reference conditioning invalid",
    "http_selection_error": (
        "audio_translate is disabled for this OpenAI-compatible binding. (provider=remote-stt)"
    ),
    "http_no_config": "Voice not enabled",
    "http_provider_unavailable": "remote-stt is unavailable",
    "http_timeout": "Transcription timed out",
    "http_upstream_failure": "Transcription failed",
}


def _read_json(name: str) -> Any:
    return json.loads((ROOT / name).read_text(encoding="utf-8"))


def _assert_synthetic_binary(event: dict[str, Any]) -> None:
    data = base64.b64decode(event["base64"], validate=True)
    assert data in {b"x", b"12345", b"synthetic audio", b"\x01\x00", b"\x02\x00"}
    assert event["size"] == len(data)
    assert event["sha256"] == hashlib.sha256(data).hexdigest()


def test_manifest_covers_voice_launch_contract() -> None:
    manifest = _read_json("manifest.json")
    assert manifest["schema_version"] == 1
    selection = manifest["selection"]
    assert len(selection) == len(EXPECTED_PHASES), "Voice launch coverage is incomplete"
    assert {entry["id"] for entry in selection} == set(EXPECTED_PHASES)
    assert {entry["operation"] for entry in selection if entry["kind"] == "ws"} == WS_TYPES

    cases = _read_json("cases.json")
    assert cases["schema_version"] == 1
    assert cases["isolation"] == "class-boundary"
    records = cases["cases"]
    assert [record["id"] for record in records] == [entry["id"] for entry in selection]
    for entry, record in zip(selection, records, strict=True):
        assert record["kind"] == entry["kind"]
        assert record["operation"] == entry["operation"]
        assert [event["phase"] for event in record["trace"]] == EXPECTED_PHASES[entry["id"]]
        for event in record["trace"]:
            if event["phase"] in {"binary", "stt"}:
                _assert_synthetic_binary(event)
            if event["phase"] == IDLE:
                assert event["payload"] == {
                    "type": "tts_status",
                    "conversation_id": record["request"]["conversation_id"],
                    "status": "idle",
                }

    traces = {record["id"]: record["trace"] for record in records}
    assert (
        traces["audio_missing_audio_with_id"][-1]["payload"]["request_id"]
        == "voice-fixture-request"
    )
    assert "request_id" not in traces["audio_missing_audio_null_id"][-1]["payload"]
    assert traces["status_ready"][-1]["payload"]["request_id"] is None
    for name, state in (
        ("status_ready", "ready"),
        ("status_loading", "loading"),
        ("status_error", "error"),
    ):
        payload = traces[name][-1]["payload"]
        assert payload["stt_warmup_status"] == state
        assert payload["voice_ready"] is (state == "ready")
        assert payload["voice_loading"] is (state == "loading")
    for name in ("audio_chat", "audio_attached"):
        duration = traces[name][-2]["payload"]["duration_ms"]
        assert isinstance(duration, int) and duration >= 0
    assert [
        event["payload"]["chunk_index"]
        for event in traces["tts_order"]
        if event["phase"] == "tts_audio"
    ] == [0, 1]
    for name, expected in EXPECTED_ERRORS.items():
        assert traces[name][-1]["payload"]["error"] == expected
    assert traces["http_selection_error"][-1]["payload"]["reason"] == (
        "audio_translate is disabled for this OpenAI-compatible binding."
    )
    assert (
        traces["http_provider_unavailable"][-1]["payload"]["reason"] == "remote-stt is unavailable"
    )
    assert traces["http_limit"][-1]["payload"]["detail"] == "Audio exceeds 4 byte limit"
    assert traces["http_missing_file"][-1]["payload"]["detail"] == [
        {"type": "missing", "loc": ["body", "file"], "msg": "Field required", "input": None}
    ]
    assert (
        traces["status_error"][-1]["payload"]["stt_warmup_error"] == "Synthetic STT warmup failure"
    )
    serialized = json.dumps(cases)
    for forbidden in ("http://", "https://", "ws://", "wss://", "127.0.0.1", "localhost"):
        assert forbidden not in serialized
