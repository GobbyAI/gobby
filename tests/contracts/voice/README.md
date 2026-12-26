# Python voice launch contract

`manifest.json` selects 28 cases. `cases.json` is the recorded Python answer at the
launch base, not a hand-authored expected answer. The acceptance test independently
pins the five WebSocket operations, ordered positive and negative phases, error
strings, request-ID handling, status and timing, and synthetic binary hashes.

- WebSocket: no/malformed/tiny audio, unavailable STT, timeout and generic failures,
  empty and successful transcription, web-chat and attached-session routing,
  mode toggle, TTS stop, status snapshots and preparation. Capture the actual
  JSON frames, including `tts_status:idle` from the real cancellation path.
- TTS: drive the real sentence pipeline and capture each metadata/binary pair in
  arrival order, plus a single failure status without binary output.
- HTTP: in-process ASGI status and transcribe routes, including missing file,
  configured upload cap, capability refusal, both 503 paths, timeout, upstream
  failure and success. Preserve request and response bodies and adapter calls.

## Boundaries and isolation

The mixin, readiness transitions, cancellation broadcast, TTS pipeline, HTTP
routes, and audio capability service/selection are Python production code.
The recorder supplies synthetic identity/audio/text and fakes at the provider,
registry construction, chat ingress, engine warmup and transport boundaries.
`_get_stt_availability` is the package-probe boundary: the fixture supplies its
answer instead of depending on the host's optional STT package. For the no-STT
case `_get_stt` returns `None` while voice and STT remain enabled. The tiny-audio
case exercises Whisper's real size guard with model entry refused. Readiness
uses the actual state machine with a blocked synthetic warmup task; elapsed
transcription time uses a controlled handler clock. The TTS status uses the
current `VoiceConfig` provider default (`crane`). The HTTP registry has only
synthetic bindings, and actual selection and error mapping run over those bindings.

The recorder establishes a temporary Gobby home before any Gobby imports,
refuses socket connections, uses no live daemon, DB, provider, model or downloads,
and refuses emitted endpoint and private home paths. Audio bytes are synthetic,
with base64, length and SHA-256 in the applicable trace entries. Output uses the
shared v3 recorder's canonical JSON writer.

## Native replay

The Rust replay reads the same `cases.json` directly. The native WebSocket handler
receives all 17 recorded requests. The fixtures observe ordered sends, owner
dispatch, warmup requests, STT input bytes and final listener state. The two TTS
rows exercise the sentence pipeline with a fake worker. The daemon's listener
stream test also checks the ordered WebSocket metadata and PCM pairs from
`tts_order`. The daemon HTTP replay sends all nine recorded requests through
the native front door using a grant, temporary state and loopback or injected
audio engines.

These rows document specific checks at the exercised native boundaries.

| Case | Native behavior checked |
| --- | --- |
| `audio_malformed` | The WebSocket returns `The recording is invalid or too large.` before dispatching to STT. |
| `audio_tiny` | The injected STT engine classifies the one-byte recording as too short. The WebSocket returns the recorded guidance `Recording too short — try speaking a bit longer.` |
| `audio_no_stt` | The unbound service reproduces the recorded package-probe error. A bound native engine reporting unavailable is covered separately by the native WebSocket family tests. |
| `audio_chat`, `audio_attached` | The duration is a nonnegative integer from the native clock. Python records a scripted 125 ms. |
| `tts_order` | Each metadata frame also carries the native session, reply and subscription generation. |
| `tts_error` | The first sentence fails and suppresses subsequent audio. The native speech sink receives a typed failure. Python emits a conditioning-error string. |
| `http_status` | The isolated native route reports both runtimes unavailable. The Python recording supplies positive readiness probes. Other status fields are compared. |
| `http_provider_unavailable` | The recorder injects a typed adapter exception and records a structured 503. Both production OpenAI-compatible adapters treat an upstream HTTP 503 as a generic transcription failure. The replay asserts HTTP 500 and checks the request bytes and model. A separate native test checks the structured 503 for unavailable local Whisper, whose message is `Whisper is unavailable`. |

## Whisper accuracy

The accuracy run stopped at the missing local Whisper model. The pinned
`ggml-base.bin` is 147,951,465 bytes with SHA-256
`60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe`.
The [pinned repository tree metadata](https://huggingface.co/api/models/ggerganov/whisper.cpp/tree/fb5ed9369c26eaf08392504d8446da431e0fffb9)
records the size and digest. No WER was measured.

## Recording

From the repository root with the checkout environment installed, run only under
an authorized recorder-run order:

```sh
GOBBY_TEST_PROTECT=1 UV_OFFLINE=1 uv run --no-sync python -m tests.contracts.voice.recorder
```

This writes `tests/contracts/voice/cases.json`. Keep the recorded bytes unchanged;
run `test_manifest_covers_voice_launch_contract` against the result. The launch
record was produced by order 490 on input tree
`b24ac617b55337de8c1a52d2b20f3263f0e9a5ee` with SHA-256
`7d1695668c2f97fb85323cd3348caaba41e8aad9d2af0f11227098087d1a8dee`.
