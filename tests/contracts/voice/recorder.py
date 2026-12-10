"""Record the launch-base Python voice contract in-process, with synthetic audio."""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import os
import socket
from collections.abc import AsyncIterator
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any
from unittest.mock import AsyncMock, MagicMock, patch

if TYPE_CHECKING:
    from gobby.ai.audio import AudioCapabilityOutput, AudioCapabilityRequest
    from gobby.ai.registry import AICapabilityRegistry

ROOT = Path(__file__).parent
CONVERSATION = "voice-fixture-conversation"
SESSION = "voice-fixture-session"
REQUEST = "voice-fixture-request"
TEXT = "Synthetic transcription."
AUDIO = b"synthetic audio"
MIME = "audio/webm"
Trace = list[dict[str, Any]]


def binary_fields(data: bytes) -> dict[str, Any]:
    return {
        "base64": base64.b64encode(data).decode("ascii"),
        "size": len(data),
        "sha256": hashlib.sha256(data).hexdigest(),
    }


def record_event(trace: Trace, phase: str, payload: dict[str, Any]) -> None:
    trace.append({"phase": phase, "payload": payload})


class CaptureSocket:
    def __init__(self, trace: Trace) -> None:
        self.trace = trace

    async def send(self, frame: str | bytes) -> None:
        if isinstance(frame, bytes):
            self.trace.append({"phase": "binary", **binary_fields(frame)})
            return
        payload = json.loads(frame)
        phase = payload["type"]
        if phase in {"voice_status", "tts_status"}:
            phase += ":" + payload["status"]
        record_event(self.trace, phase, payload)


def new_voice_host(trace: Trace, scenario: str) -> Any:
    from gobby.communications.voice import VoiceTranscriber
    from gobby.config.voice import VoiceConfig
    from gobby.servers.websocket.voice import VoiceMixin
    from gobby.voice.tts import TTSProvider, TTSProviderCapabilities, TTSProviderStatus

    class VoiceHost(VoiceMixin):
        """Real handler and readiness state with provider, routing and work boundary fakes."""

        def __init__(self, trace: Trace, scenario: str) -> None:
            self.trace = trace
            self.scenario = scenario
            self.clients = {}
            self.daemon_config = SimpleNamespace(
                voice=VoiceConfig(enabled=True, stt_enabled=True, tts_enabled=True),
            )
            self._init_voice()
            self.session_manager = MagicMock()
            self._send_error = AsyncMock(side_effect=AssertionError("unexpected ingress error"))
            transcriber = MagicMock(spec=VoiceTranscriber)
            transcriber.transcribe.side_effect = self._transcribe
            self.transcriber: VoiceTranscriber = transcriber
            provider = MagicMock(spec=TTSProvider)
            provider.get_status.return_value = TTSProviderStatus(
                provider=self.daemon_config.voice.tts_provider,
                available=True,
                backend_kind="external",
                capabilities=TTSProviderCapabilities(
                    supports_reference_audio=True,
                    supports_reference_text=True,
                    supports_streaming=True,
                    supports_voice_cloning=True,
                ),
            )
            self._tts_provider = provider

        def _get_stt(self) -> VoiceTranscriber | None:
            return None if self.scenario == "audio_no_stt" else self.transcriber

        def _get_stt_availability(self) -> tuple[bool, str]:
            return True, ""

        async def _transcribe(self, audio: bytes, mime_type: str) -> str:
            self.trace.append({"phase": "stt", "mime_type": mime_type, **binary_fields(audio)})
            if self.scenario == "audio_tiny":
                # Exercise the real minimum-size guard without loading a model.
                from gobby.voice.stt import WhisperSTT

                with patch.object(
                    WhisperSTT,
                    "_ensure_model",
                    side_effect=AssertionError("tiny audio reached model"),
                ):
                    return await WhisperSTT(self.daemon_config.voice).transcribe(audio, mime_type)
            if self.scenario == "audio_timeout":
                raise TimeoutError
            if self.scenario == "audio_generic_failure":
                raise RuntimeError("Synthetic upstream crash")
            if self.scenario == "audio_empty":
                return " "
            return TEXT

        async def _handle_chat_message(self, websocket: Any, data: dict[str, Any]) -> None:
            record_event(self.trace, "chat_message", data)

        async def route_attached(self, host: Any, websocket: Any, data: dict[str, Any]) -> None:
            record_event(self.trace, "send_to_cli_session", data)

        def start_voice_warmup(
            self, *, want_stt: bool | None = None, want_tts: bool | None = None
        ) -> bool:
            started = super().start_voice_warmup(want_stt=want_stt, want_tts=want_tts)
            record_event(
                self.trace,
                "warmup",
                {"want_stt": want_stt, "want_tts": want_tts, "started": started},
            )
            return started

        async def _warm_voice_models(self) -> None:
            # Keep the actual loading state observable without a model or install.
            await asyncio.Event().wait()

    return VoiceHost(trace, scenario)


def ws_input(scenario: str, operation: str) -> dict[str, Any]:
    data: dict[str, Any] = {"type": operation, "conversation_id": CONVERSATION}
    if operation == "voice_audio":
        audio = AUDIO if scenario != "audio_tiny" else b"x"
        data.update(
            audio_data=base64.b64encode(audio).decode("ascii"), mime_type=MIME, request_id=REQUEST
        )
        if scenario.startswith("audio_missing_audio_"):
            data["audio_data"] = ""
            if scenario == "audio_missing_audio_null_id":
                data["request_id"] = None
        elif scenario == "audio_malformed":
            data["audio_data"] = "A"
        elif scenario == "audio_attached":
            data["conversation_id"] = SESSION
        elif scenario == "audio_chat":
            data["project_id"] = "voice-fixture-project"
    elif operation == "voice_mode_toggle":
        data["enabled"] = scenario == "toggle_on"
    elif operation == "voice_status_request":
        data.update(want_stt=True, want_tts=False, request_id=None)
    elif operation == "voice_prepare":
        data.update(stt_enabled=True, tts_enabled=True)
    elif operation != "tts_stop":
        raise ValueError(f"Unknown WS operation: {operation}")
    return data


async def record_ws(scenario: str, operation: str) -> dict[str, Any]:
    import gobby.servers.websocket.voice.mixin as voice_mixin

    trace: Trace = []
    host = new_voice_host(trace, scenario)
    ws = CaptureSocket(trace)
    request = ws_input(scenario, operation)
    if scenario == "audio_attached":
        host.clients[ws] = {"attached_session_id": SESSION}
    else:
        host.clients[ws] = {"conversation_id": CONVERSATION}
    if scenario.startswith("status_"):
        host._stt_warmup_status = scenario.removeprefix("status_")
        if scenario == "status_error":
            host._stt_warmup_error = "Synthetic STT warmup failure"
    if scenario in {"toggle_off", "stop"}:
        host._voice_enabled[CONVERSATION] = True
    handlers = {
        "voice_audio": host._handle_voice_audio,
        "voice_mode_toggle": host._handle_voice_mode_toggle,
        "voice_prepare": host._handle_voice_prepare,
        "voice_status_request": host._handle_voice_status_request,
        "tts_stop": host._handle_tts_stop,
    }
    # Only the handler's clock is controlled; asyncio retains real loop time.
    clock = SimpleNamespace(monotonic=MagicMock(side_effect=[100.0, 100.125]))
    try:
        with (
            patch.object(voice_mixin, "time", clock),
            patch(
                "gobby.servers.websocket.handlers.session_observe.handle_send_to_cli_session",
                new=host.route_attached,
            ),
        ):
            await handlers[operation](ws, request)
        return {
            "request": request,
            "trace": trace,
            "voice_mode_after": host._is_voice_mode(request["conversation_id"]),
        }
    finally:
        await host.stop_voice_warmup()


async def record_tts(scenario: str) -> dict[str, Any]:
    from gobby.servers.websocket.voice import TTSPipeline
    from gobby.voice.tts import TTSProvider

    trace: Trace = []
    ws = CaptureSocket(trace)
    sentences: list[str] = []

    async def synthesize(text: str) -> AsyncIterator[tuple[bytes, int]]:
        sentences.append(text)
        if scenario == "tts_error":
            raise RuntimeError("reference conditioning invalid")
        yield {"First sentence.": b"\x01\x00", "Second sentence.": b"\x02\x00"}[text], 24000

    provider = MagicMock(spec=TTSProvider)
    provider.synthesize_stream.side_effect = synthesize
    pipeline = TTSPipeline(provider, CONVERSATION, {ws: {"conversation_id": CONVERSATION}})
    text = "First sentence. Second sentence. "
    try:
        pipeline.feed_text(text)
        await pipeline.flush()
        return {"request": {"text": text}, "synthesized": sentences, "trace": trace}
    finally:
        await pipeline.cancel()


def audio_registry() -> AICapabilityRegistry:
    from gobby.ai.registry import (
        AIAdapterStyle,
        AICapability,
        AICapabilityRegistry,
        CapabilityBinding,
    )

    return AICapabilityRegistry(
        (
            CapabilityBinding(
                capability=AICapability.AUDIO_TRANSCRIBE,
                provider="whisper",
                adapter_style=AIAdapterStyle.LOCAL,
                available=True,
                models=("base",),
            ),
            CapabilityBinding(
                capability=AICapability.AUDIO_TRANSCRIBE,
                provider="remote-stt",
                adapter_style=AIAdapterStyle.OPENAI_COMPATIBLE,
                available=True,
                models=("whisper-large-v3",),
            ),
            CapabilityBinding(
                capability=AICapability.AUDIO_TRANSLATE,
                provider="remote-stt",
                adapter_style=AIAdapterStyle.OPENAI_COMPATIBLE,
                available=False,
                reason="audio_translate is disabled for this OpenAI-compatible binding.",
                models=("whisper-large-v3",),
            ),
        )
    )


class AudioAdapter:
    def __init__(self, scenario: str, calls: Trace) -> None:
        self.scenario = scenario
        self.calls = calls

    async def transcribe(self, request: AudioCapabilityRequest) -> AudioCapabilityOutput:
        from gobby.ai.audio import (
            AudioCapabilityOutput,
            AudioProviderUnavailableError,
            AudioSegment,
        )

        self.calls.append(
            {
                "capability": request.capability,
                "provider": request.provider,
                "model": request.model,
                "filename": request.filename,
                "mime_type": request.mime_type,
                **binary_fields(request.audio_bytes),
            }
        )
        if self.scenario == "http_timeout":
            raise TimeoutError
        if self.scenario == "http_upstream_failure":
            raise RuntimeError("Synthetic upstream crash")
        if self.scenario == "http_provider_unavailable":
            raise AudioProviderUnavailableError("remote-stt is unavailable")
        return AudioCapabilityOutput(
            text=TEXT,
            segments=(AudioSegment(text=TEXT, start=0.0, end=1.25),),
            language="en",
            task="transcribe",
        )

    async def translate(self, request: AudioCapabilityRequest) -> AudioCapabilityOutput:
        raise AssertionError("disabled translation reached an adapter")


def record_http(scenario: str, operation: str) -> dict[str, Any]:
    from fastapi import FastAPI
    from fastapi.testclient import TestClient

    import gobby.servers.routes.voice as voice_routes
    from gobby.ai.audio import AudioCapabilityService
    from gobby.config.app import DaemonConfig
    from gobby.config.voice import VoiceConfig

    server = MagicMock()
    voice_config = VoiceConfig(enabled=True, stt_enabled=True, tts_enabled=True)
    server.config = DaemonConfig(voice=voice_config)
    server.services.websocket_server = new_voice_host([], "http_status")
    server.websocket_server = None
    server.services.config_runtime = None
    server.services.config_store.read_snapshot.return_value.values = (
        {"chat.attachment_max_file_bytes": 4} if scenario == "http_limit" else {}
    )
    if scenario == "http_no_config":
        server.config = None
    registry = audio_registry()
    calls: Trace = []
    adapter = AudioAdapter(scenario, calls)
    service = AudioCapabilityService(registry, {"whisper": adapter, "remote-stt": adapter})
    app = FastAPI()
    app.include_router(voice_routes.create_voice_router(server))
    method, path = operation.split(" ", 1)
    request: dict[str, Any] = {"method": method, "path": path}
    with (
        patch.object(voice_routes, "_cached_audio_registry", return_value=registry),
        patch.object(voice_routes, "build_daemon_audio_service", return_value=service) as build,
        TestClient(app) as client,
    ):
        if method == "GET":
            response = client.get(path, params={"want_stt": True, "want_tts": False})
            request["query"] = {"want_stt": True, "want_tts": False}
        elif scenario == "http_missing_file":
            response = client.post(path)
        else:
            audio = b"12345" if scenario == "http_limit" else AUDIO
            form: dict[str, str] = {}
            if scenario == "http_selection_error":
                form = {"capability": "audio_translate", "provider": "remote-stt"}
            elif scenario == "http_provider_unavailable":
                form = {"provider": "remote-stt", "model": "whisper-large-v3"}
            request.update(
                form=form,
                file={"filename": "fixture.webm", "mime_type": MIME, **binary_fields(audio)},
            )
            response = client.post(path, data=form, files={"file": ("fixture.webm", audio, MIME)})
        if scenario in {"http_status", "http_missing_file", "http_limit", "http_no_config"}:
            build.assert_not_called()
        if scenario == "http_selection_error" and calls:
            raise AssertionError("selection refusal reached an audio adapter")
    return {
        "request": request,
        "adapter_calls": calls,
        "trace": [{"phase": f"http:{response.status_code}", "payload": response.json()}],
    }


async def record_cases() -> dict[str, Any]:
    manifest = json.loads((ROOT / "manifest.json").read_text(encoding="utf-8"))
    records = []
    for entry in manifest["selection"]:
        scenario, kind, operation = entry["id"], entry["kind"], entry["operation"]
        if kind == "ws":
            observation = await record_ws(scenario, operation)
        elif kind == "tts":
            observation = await record_tts(scenario)
        elif kind == "http":
            observation = await asyncio.to_thread(record_http, scenario, operation)
        else:
            raise ValueError(f"Unknown recorder selection kind: {kind}")
        records.append({**entry, **observation})
    return {"schema_version": 1, "isolation": "class-boundary", "cases": records}


def refuse_network(*args: Any, **kwargs: Any) -> None:
    raise AssertionError("Voice recorder attempted an external socket connection")


def main() -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("Voice recorder requires GOBBY_TEST_PROTECT=1")
    with (
        TemporaryDirectory(prefix="gobby-voice-record-") as home,
        patch.dict(os.environ, {"GOBBY_HOME": home}),
        patch.object(socket.socket, "connect", side_effect=refuse_network),
        patch.object(socket.socket, "connect_ex", side_effect=refuse_network),
    ):
        from tests.contracts.recorder_v3 import case_bytes

        cases = asyncio.run(record_cases())
        encoded = case_bytes(cases)
        for private_path in (home, str(Path.home())):
            if private_path.encode() in encoded:
                raise RuntimeError("Recorder output contains a temporary or home path")
    for forbidden in (b"http://", b"https://", b"ws://", b"wss://", b"127.0.0.1", b"localhost"):
        if forbidden in encoded:
            raise RuntimeError("Recorder output contains an endpoint")
    (ROOT / "cases.json").write_bytes(encoded)


if __name__ == "__main__":
    main()
