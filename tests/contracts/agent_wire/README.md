# Agent wire family

This family records the stdin and stdout lines that pass between a real Python agent client and
a scripted fake agent at the client's process edge. The subprocess wire has no v3 kind, so the
family sits outside v3, the way the comms adapter wire recordings do
(`tests/contracts/comms/README.md`). It needs no daemon, no real agent CLI and no network.

| Client | Binary | Protocol | Python client |
| --- | --- | --- | --- |
| Claude SDK | `claude` | stream-json control protocol | `claude_agent_sdk`, driven by `src/gobby/servers/chat_session.py` |
| Codex app-server | `codex` | JSON-RPC 2.0, one object per line | `src/gobby/adapters/codex_impl/` |
| ACP | `grok` | ACP JSON-RPC 2.0 | `src/gobby/adapters/acp_client*.py`, `acp_filesystem.py`, `acp_terminal.py` |

`manifest.json` names the family, one fake agent per binary and the session fixtures.
`loader.py` validates the manifest and the fixtures, holds the normalizers and masks, and runs
the fake agents. `fakes/<binary>.py` is the entry point of each fake.

## Session fixtures

One JSON file per session, named by its `session` value:

- `client`: the binary, one of `claude`, `codex` and `grok`.
- `argv`: the argv the fake received, with `argv[0]` replaced by the binary name.
- `env`: the keys the client added to or changed over the recorder's baseline environment, each
  value replaced by `@MASKED@`. Keys the client removed are not recorded.
- `lines`: the ordered wire lines, each `{"dir": "stdin" | "stdout", "json": {...}}`.
- `exit`: the fake's exit status.

Every credential on the wire is masked before a line is written: an `apiKey` value (the Codex
login API key) becomes `@CODEX_API_KEY@`. The random part of a Claude SDK control request id
(`req_<n>_<8 hex>`) is pinned to `@HEX@`. A stdin line that is not a JSON object is recorded as
`{"@unparsed@": "<the line>"}`.

## Fake agents

`install_fakes(bin_dir)` writes a launcher per binary into a temporary directory that the
recording puts first on `PATH`, which is where each client already looks for its agent. The
launcher runs the fake with the checkout importable. A fake reads `<binary>.script.json`,
`baseline.json` and writes `<binary>.capture.json` beside its launcher; `AGENT_WIRE_SCRIPT`,
`AGENT_WIRE_BASELINE` and `AGENT_WIRE_CAPTURE` override those paths, and they are never
recorded as client-added keys.

A script is a session fixture. The fake walks its `lines` in order. For a `stdin` line it reads
one line and records it without judging it. For a `stdout` line it writes the scripted object,
with each `"@stdin[<k>].<dotted.path>@"` string replaced by that value of the k-th stdin line it
received, which is how a reply echoes a request id. The replay test, not the fake, compares what
was recorded with the fixture.

The fake writes its capture, the fixture shape plus `complete`, when the script ends (exit is the
script's `exit`), when stdin closes or stdout breaks early (exit 3, `complete: false`), and when
SIGTERM stops it mid-script (exit 143, `complete: false`), which is how the Codex client's close
ends its child. A SIGKILL, or a terminate on Windows, cannot be caught and leaves no capture. A
script or baseline it refuses, or a reply it cannot render, exits 2. The fake `claude` answers the SDK's
`-v` version probe with `2.1.0 (Claude Code)` and writes no capture for it.

The fakes are pure Python. A launcher is a Python file with a shebang, and on Windows a `.cmd`
beside it; only the POSIX launcher has been run.
