"""Run-local stub executables for the recorder daemon's isolated PATH.

A stub is a POSIX shell script written into the run's own ``path-bin``. It answers each argv it
is scripted for with fixed stdout, stderr and exit status, and appends every call it receives
to the run's stub call log, so a case can assert which commands the daemon ran. A stub never
shadows a tool the run links into ``path-bin`` or a binary the system PATH directories hold:
the stub must be the only match for its name.

The call log is a sequence of NUL-terminated fields, one record per call: the stub's name, the
argument count, then each argument. NUL is the one byte an argument cannot hold, so the log
needs no escaping. A call no reply matches exits ``UNSCRIPTED_EXIT`` with a one-line stderr.

A case captures the calls its listed stubs receive as a ``stub_calls`` side effect:
``{"channel": "stub_calls", "match": {"stubs": [<name>, ...], "order"?: "argv"}}``. The capture
starts at the case boundary, after the seeds, and keeps the calls in log order, or sorted by stub
name then argv under ``order: "argv"`` for stubs the daemon may probe concurrently.

A reply may hold a stdio dialogue for a CLI the daemon drives over JSON lines: after its stdout
and stderr, the stub reads one stdin line per step, in order. A step names the string values the
line must hold (``match``), optionally the top-level key whose value it echoes (``id``), and the
JSON lines it then writes (``write``), where the string ``"@stdio_id@"`` stands for the echoed
value, string or number. An unscripted line, a line without the step's id, or stdin closing
before a step ends the stub with ``UNSCRIPTED_EXIT`` and a one-line stderr. After the last step
the stub reads stdin to its end and exits with the reply's status. The dialogue uses POSIX shell
builtins only, since the run's PATH holds no interpreter it could rely on.
"""

from __future__ import annotations

import json
import os
import shlex
import shutil
from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

STUB_LOG_NAME = "stub-calls.log"
UNSCRIPTED_EXIT = 127
STUB_CALLS_CHANNEL = "stub_calls"
# The one order a stub_calls capture may name: by stub name, then argv.
STUB_CALLS_ORDER = "argv"
_STUB_CALLS_KEYS = frozenset({"stubs", "order"})
# The written string a stdio step replaces with the value it echoes.
STDIO_ID = "@stdio_id@"
_STDIO_STEP_KEYS = frozenset({"match", "id", "write"})


class StubShadowError(ValueError):
    """A stub's name is already a run tool or a system binary, so the stub would not be alone."""


@dataclass(frozen=True)
class StdioStep:
    """One stdin line a stdio reply expects: the ``(key, value)`` strings it must hold, the key
    whose value it echoes, and the compact JSON lines written in answer."""

    match: tuple[tuple[str, str], ...]
    id_key: str | None
    writes: tuple[str, ...]


@dataclass(frozen=True)
class StubReply:
    """One scripted answer: ``argv`` (``None`` matches any argv), the output, the stdio dialogue
    held after it, and the exit status."""

    argv: tuple[str, ...] | None
    stdout: str = ""
    stderr: str = ""
    exit_code: int = 0
    stdio: tuple[StdioStep, ...] = ()


@dataclass(frozen=True)
class StubTrigger:
    """Two run-local markers for an exact stub call and the listener it starts."""

    name: str
    argv: tuple[str, ...]
    requested: Path
    listening: Path


@dataclass(frozen=True)
class StubExecutable:
    """A stub's name on PATH and its replies, tried in order; the first matching reply answers."""

    name: str
    replies: tuple[StubReply, ...]
    triggers: tuple[StubTrigger, ...] = ()


def _argv_test(argv: tuple[str, ...]) -> str:
    """The shell condition that holds exactly when the call's arguments equal ``argv``."""
    tests = [f'[ "$#" -eq {len(argv)} ]']
    tests += [f'[ "${{{index}}}" = {shlex.quote(arg)} ]' for index, arg in enumerate(argv, 1)]
    return " && ".join(tests)


def _trigger_lines(trigger: StubTrigger) -> list[str]:
    requested = shlex.quote(str(trigger.requested))
    listening = shlex.quote(str(trigger.listening))
    return [
        f"if {_argv_test(trigger.argv)}; then",
        f"  : > {requested} || exit 125",
        "  tries=250",
        f"  while [ ! -f {listening} ]; do",
        '    [ "$tries" -gt 0 ] || exit 125',
        "    tries=$((tries - 1))",
        "    /bin/sleep 0.02",
        "  done",
        "fi",
    ]


def _escaped(text: str) -> str:
    """``text`` as an unquoted shell pattern that matches it literally."""
    return "".join(char if char.isalnum() or char == "_" else f"\\{char}" for char in text)


def _ended(name: str, why: str) -> list[str]:
    return [f"    printf '%s: {why}\\n' {name} >&2", f"    exit {UNSCRIPTED_EXIT}"]


def _match_lines(name: str, index: int, key: str, value: str) -> list[str]:
    """End the stub unless the line holds ``"key":"value"``, with or without a space after the
    colon."""
    pair, found = json.dumps(key), json.dumps(value)
    patterns = [f"*{shlex.quote(f'{pair}:{gap}{found}')}*" for gap in ("", " ")]
    return [
        '  case "$line" in',
        f"  {'|'.join(patterns)}) ;;",
        "  *)",
        *_ended(name, f"unscripted stdin at stdio step {index}"),
        "  esac",
    ]


def _id_lines(name: str, index: int, key: str) -> list[str]:
    """Set ``value`` to the raw JSON value, string or number, of the line's first ``key``."""
    pair = _escaped(f"{json.dumps(key)}:")
    return [
        '  case "$line" in',
        f"  *{pair}*) ;;",
        "  *)",
        *_ended(name, f"no id at stdio step {index}"),
        "  esac",
        f"  rest=${{line#*{pair}}}",
        "  rest=${rest# }",
        '  case "$rest" in',
        '  \\"*)',
        '    value=${rest#\\"}',
        '    value=\\"${value%%\\"*}\\"',
        "    ;;",
        "  *)",
        "    value=${rest%%,*}",
        "    value=${value%%\\}*}",
        "    ;;",
        "  esac",
    ]


def _write_line(text: str) -> str:
    """Print one written line, with the echoed value in place of each ``STDIO_ID`` string."""
    pieces: list[str] = []
    for position, part in enumerate(text.split(json.dumps(STDIO_ID))):
        if position:
            pieces.append('"$value"')
        pieces.append(shlex.quote(part))
    return f"  printf '{'%s' * len(pieces)}\\n' {' '.join(pieces)}"


def _stdio_lines(name: str, steps: tuple[StdioStep, ...]) -> list[str]:
    lines: list[str] = []
    for index, step in enumerate(steps, 1):
        lines += [
            "  if ! IFS= read -r line; then",
            *_ended(name, f"stdin closed before stdio step {index}"),
            "  fi",
        ]
        for key, value in step.match:
            lines += _match_lines(name, index, key, value)
        if step.id_key is not None:
            lines += _id_lines(name, index, step.id_key)
        lines += [_write_line(text) for text in step.writes]
    lines.append("  while IFS= read -r line; do :; done")
    return lines


def _answer(reply: StubReply, name: str) -> list[str]:
    lines = []
    if reply.stdout:
        lines.append(f"  printf '%s' {shlex.quote(reply.stdout)}")
    if reply.stderr:
        lines.append(f"  printf '%s' {shlex.quote(reply.stderr)} >&2")
    if reply.stdio:
        lines += _stdio_lines(name, reply.stdio)
    lines.append(f"  exit {reply.exit_code}")
    return lines


def stub_script(stub: StubExecutable, log: Path) -> str:
    """The POSIX shell text of ``stub``: log the call, then answer the first matching reply."""
    name = shlex.quote(stub.name)
    lines = ["#!/bin/sh", f'printf \'%s\\0\' {name} "$#" "$@" >> {shlex.quote(str(log))}']
    for trigger in stub.triggers:
        lines += _trigger_lines(trigger)
    for reply in stub.replies:
        if reply.argv is None:
            lines += _answer(reply, name)
            return "\n".join(lines) + "\n"
        lines.append(f"if {_argv_test(reply.argv)}; then")
        lines += _answer(reply, name)
        lines.append("fi")
    lines.append(f"printf '%s: unscripted argv\\n' {name} >&2")
    lines.append(f"exit {UNSCRIPTED_EXIT}")
    return "\n".join(lines) + "\n"


def _is_bare_name(name: object) -> bool:
    return isinstance(name, str) and bool(name) and "/" not in name and name not in {".", ".."}


def _refusal(stub: StubExecutable, reserved: frozenset[str], seen: set[str]) -> str | None:
    from tests.contracts.recorder_v3_isolation import SYSTEM_PATH_DIRS

    name = stub.name
    if not _is_bare_name(name):
        return f"stub name {name!r} is not a bare executable name"
    if name in reserved:
        return f"stub {name} would shadow a tool the run links into path-bin"
    if name in seen:
        return f"stub {name} is listed twice"
    found = shutil.which(name, path=os.pathsep.join(SYSTEM_PATH_DIRS))
    if found is not None:
        return f"stub {name} would shadow the system binary {found}"
    return None


def write_stubs(
    directory: Path,
    stubs: Sequence[StubExecutable],
    *,
    log: Path,
    reserved: Iterable[str] = (),
) -> tuple[Path, ...]:
    """Write each stub into ``directory`` and return the written paths.

    A name in ``reserved`` or found in the system PATH directories is refused with
    ``StubShadowError`` before any stub is written.
    """
    names = frozenset(reserved)
    seen: set[str] = set()
    for stub in stubs:
        refusal = _refusal(stub, names, seen)
        if refusal is not None:
            raise StubShadowError(refusal)
        seen.add(stub.name)
    directory.mkdir(parents=True, exist_ok=True)
    written = []
    for stub in stubs:
        path = directory / stub.name
        path.write_text(stub_script(stub, log), encoding="utf-8")
        path.chmod(0o755)
        written.append(path)
    return tuple(written)


def read_stub_calls(log: Path) -> list[dict[str, Any]]:
    """Every call the stubs logged, in call order: ``{"name": <stub>, "argv": [<arg>, ...]}``."""
    if not log.exists():
        return []
    fields = log.read_bytes().decode("utf-8", errors="surrogateescape").split("\0")
    if fields[-1] != "":
        raise ValueError(f"the stub call log {log} ends inside a field")
    fields.pop()
    calls: list[dict[str, Any]] = []
    index = 0
    while index < len(fields):
        name, count = fields[index], int(fields[index + 1])
        argv = fields[index + 2 : index + 2 + count]
        if len(argv) != count:
            raise ValueError(f"the stub call log {log} ends inside a call of {name}")
        calls.append({"name": name, "argv": argv})
        index += 2 + count
    return calls


def _stdio_step_problem(step: Any) -> str | None:
    if not isinstance(step, dict):
        return "is not an object"
    if unknown := sorted(set(step) - _STDIO_STEP_KEYS):
        return f"has unknown keys {unknown}"
    match = step.get("match")
    if not isinstance(match, dict) or not match:
        return "names a non-empty match"
    if not all(isinstance(key, str) and isinstance(value, str) for key, value in match.items()):
        return "matches string keys to string values"
    if "id" in step and (not isinstance(step["id"], str) or not step["id"]):
        return "id is a non-empty string"
    writes = step.get("write")
    if not isinstance(writes, list) or not all(isinstance(item, dict) for item in writes):
        return "writes a list of JSON objects"
    if "id" not in step and any(json.dumps(STDIO_ID) in json.dumps(item) for item in writes):
        return "writes the id but names none"
    return None


def stdio_problem(stdio: Any) -> str | None:
    """Why a stub reply's ``stdio`` dialogue is malformed, or None: a non-empty list of steps,
    each with a non-empty ``match`` of string keys to string values, an optional non-empty
    string ``id``, and a ``write`` list of JSON objects that holds ``"@stdio_id@"`` only when the
    step names its ``id``."""
    if not isinstance(stdio, list) or not stdio:
        return "stdio is a non-empty list of steps"
    for index, step in enumerate(stdio, 1):
        if (problem := _stdio_step_problem(step)) is not None:
            return f"stdio step {index} {problem}"
    return None


def stdio_steps(stdio: Sequence[Mapping[str, Any]]) -> tuple[StdioStep, ...]:
    """The steps of a well-formed ``stdio`` dialogue (see ``stdio_problem``), each written line
    in compact JSON."""
    return tuple(
        StdioStep(
            match=tuple((str(key), str(value)) for key, value in step["match"].items()),
            id_key=None if step.get("id") is None else str(step["id"]),
            writes=tuple(json.dumps(item, separators=(",", ":")) for item in step["write"]),
        )
        for step in stdio
    )


def stub_calls_problem(match: Mapping[str, Any]) -> str | None:
    """Why a ``stub_calls`` capture's match is malformed, or None: a non-empty list of distinct
    bare stub names and an optional ``order`` of ``"argv"``."""
    if unknown := sorted(set(match) - _STUB_CALLS_KEYS):
        return f"has unknown match keys {unknown}"
    stubs = match.get("stubs")
    if not isinstance(stubs, list) or not stubs:
        return "needs a stubs list"
    for name in stubs:
        if not _is_bare_name(name):
            return f"stub {name!r} is not a bare executable name"
    if len(set(stubs)) != len(stubs):
        return "lists a stub twice"
    if "order" in match and match["order"] != STUB_CALLS_ORDER:
        return f'order is absent or "{STUB_CALLS_ORDER}", not {match["order"]!r}'
    return None


class StubCallsCapture:
    """The calls the listed stubs receive from its construction (the case boundary) to ``drain``.

    The log is never truncated: the capture keeps the call count at the boundary and drains the
    calls after it, with the run's own paths written as placeholders by ``placeholders``.
    """

    def __init__(
        self, log: Path, match: Mapping[str, Any], *, placeholders: Callable[[Any], Any]
    ) -> None:
        self._log = log
        self._names = frozenset(match["stubs"])
        self._sorted = match.get("order") == STUB_CALLS_ORDER
        self._placeholders = placeholders
        self._offset = len(read_stub_calls(log))

    def drain(self) -> list[dict[str, Any]]:
        calls = read_stub_calls(self._log)[self._offset :]
        listed = [call for call in calls if call["name"] in self._names]
        captured: list[dict[str, Any]] = self._placeholders(listed)
        if self._sorted:
            captured.sort(key=lambda call: (call["name"], call["argv"]))
        return captured
