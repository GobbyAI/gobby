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
- `argv`: the argv the fake received, with `argv[0]` replaced by the binary name and every
  credential masked (see below).
- `env`: the keys the client added to or changed over the recorder's baseline environment, each
  value replaced by `@MASKED@`. Keys the client removed are not recorded.
- `lines`: the ordered wire lines, each `{"dir": "stdin" | "stdout", "json": {...}}`.
- `exit`: the fake's exit status.

Every credential on the wire and in argv is masked before a capture is written:

- an `apiKey` member of a wire line (the Codex login API key) becomes `@CODEX_API_KEY@`;
- in every other string, an argv element and an unparsed line included, `loader.mask_text`
  turns a credential shape (the shapes of `tests/contracts/comms/credential_scan.py` and an
  `sk-` key) and a named credential value (`"apiKey": "..."`, `api_key=...`, `--api-key=...`)
  into `@CREDENTIAL@`. A quoted assignment value (`api_key="..."` or `api_key='...'`, as a
  TOML `-c` override carries it, or `api_key=\"...\"` inside JSON text) keeps its quotes and
  only the value between them is masked, as in `api_key="@CREDENTIAL@"`; an unterminated
  opening quote is masked with the rest of its token;
- an argv element after a credential flag (`--api-key <value>`) becomes `@CREDENTIAL@`.

A stdin line that is not a JSON object is recorded as `{"@unparsed@": "<the line, masked>"}`.
`fixture_problems` refuses a fixture whose argv or lines still carry an unmasked credential,
and names the index, never the value.

No fixture holds a run-volatile value. `loader.WirePins` pins them both ways:

- the random part of a Claude SDK control request id (`req_<n>_<8 hex>`) becomes `@HEX@`;
- an ACP terminal id (`term_<uuid hex>`) becomes `term_@<n>@`, numbered by first sight;
- the run root becomes `@ROOT@` and the interpreter that terminal commands run becomes
  `@PYTHON@`, from `placeholders.json` beside the launcher (`AGENT_WIRE_PLACEHOLDERS`
  overrides it). Both the resolved and the unresolved run root are replaced, longest first.

The fake writes a scripted line with each pin mapped back to the live value: a pinned request or
terminal id to the one it read on stdin, a placeholder to its path. So a recorded reply still
answers the live request when the fixture is replayed.

## Sessions

`manifest.json` lists 24 sessions, and `sessions.py` holds the driver of each: the real client,
the calls it makes and the files its run starts with.

- ACP (`grok`, `GrokACPClient`): the handshake (`initialize` at protocol version 1,
  `authenticate` with `cached_token`, `session/new`, `session/prompt`); a reply to each of the
  eight agent-to-client methods; `-32601` for an unknown method; the `.git` and out-of-root
  filesystem refusals of `tests/adapters/test_acp_filesystem.py`; and the terminal cases of
  `tests/adapters/test_acp_client_requests.py` (the secret absent from the child, the output cut
  on a character boundary, a relative cwd refused, nothing run after a pre-tool block).
- Claude SDK (`claude`, `ClaudeSDKClient`): `initialize` and a prompt turn; the CLI's
  `can_use_tool`, `hook_callback` and `mcp_message` control requests and the SDK's answers; the
  SDK's `interrupt`, `set_permission_mode` and `set_model`. The options follow
  `src/gobby/servers/chat_session.py` without its run-volatile parts: the system prompt is fixed
  text, and there is no settings file and no `gobby` MCP entry (absolute paths under the
  operator's home). The CLI's model-reply message frame is not scripted, because its `type`
  literal is also the name of a bundled agent definition, which no test data may carry; the
  prompt turn is `system` then `result`.
- Codex app-server (`codex`, `CodexAppServerClient`): `initialize` and `initialized`, a thread
  and a turn (`start_turn`), the API key login and `account/status`, and a server request with
  a registered handler and one with none (`-32601`).

### The handshake-time pre-tool bypass (known bad, recorded as observed)

`grok_handshake_pre_tool_bypass` records a Python defect, not a contract. While the client waits
for `session/new`, it serves agent requests with no pre-tool callback
(`src/gobby/adapters/acp_client.py`, `_send_request_locked`), so an `fs/write_text_file` sent
then is written although the callback would deny it. The same request during `session/prompt`
is denied with `-32000`. `vectors/acp_handshake_pre_tool_bypass.json` holds Python's calls and
results for both phases: how often the callback ran, the client's reply, and whether the file
exists afterwards. A port must not reproduce it: the Rust client gates the handshake-time
request too, and its replay of this session is expected to differ on the first write.

### Environment

`sessions.run_environment` replaces `os.environ` for each run with PATH (the fakes first), a run
HOME, `LC_ALL=C` and the terminal secret, and restores it afterwards. The fake diffs against that
environment, so `env` names what the client added. macOS adds `__CF_USER_TEXT_ENCODING` to every
process that loads CoreFoundation, so it is never recorded, and the terminal env command leaves
it out of its listing. The ACP fixtures carry `PWD`, `OLDPWD` and `SHLVL`, in the agent's env
and in the terminal child's listing: `gobby.utils.spawn` starts a process with a cwd through
`/bin/sh -c 'cd ...; exec ...'`, and the shell sets them. `SHLVL` depends on the platform's
`/bin/sh`.

## Recording

`GOBBY_RECORD_AGENT_WIRE=1` and
`tests/contracts/agent_wire/test_agent_wire.py::test_record_agent_wire` record every session
twice, in manifest order and reversed, require the two recordings to be identical, and write
the fixtures and the bypass vector. A session's fixture is its script: its `stdout` lines are
authored, and a recording fills its `stdin` lines with what the client sent. The recorder
refuses a capture the fake left incomplete. `test_replay_reproduces_the_recorded_wire` replays
each fixture and requires the same lines in both directions.

## Fake agents

`install_fakes(bin_dir)` writes a launcher per binary into a temporary directory that the
recording puts first on `PATH`, which is where each client already looks for its agent. The
launcher runs the fake with the checkout importable. A fake reads `<binary>.script.json`,
`baseline.json` and writes `<binary>.capture.json` beside its launcher; `AGENT_WIRE_SCRIPT`,
`AGENT_WIRE_BASELINE` and `AGENT_WIRE_CAPTURE` override those paths, and they are never
recorded as client-added keys. `baseline.json` holds each key name with the SHA-256 digest of
its value (`loader.write_baseline`), never the value, so no inherited value lands on disk;
`loader.load_baseline` refuses any other shape, and the fake compares digests to find the keys
the client added or changed.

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
beside it; only the POSIX launcher has been run, and the fixtures were recorded on macOS. Linux
and Windows replay is unproven.
