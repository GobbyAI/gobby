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
