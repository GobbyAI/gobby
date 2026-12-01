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
"""

from __future__ import annotations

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


class StubShadowError(ValueError):
    """A stub's name is already a run tool or a system binary, so the stub would not be alone."""


@dataclass(frozen=True)
class StubReply:
    """One scripted answer: ``argv`` (``None`` matches any argv), the output and the exit status."""

    argv: tuple[str, ...] | None
    stdout: str = ""
    stderr: str = ""
    exit_code: int = 0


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


def _answer(reply: StubReply) -> list[str]:
    lines = []
    if reply.stdout:
        lines.append(f"  printf '%s' {shlex.quote(reply.stdout)}")
    if reply.stderr:
        lines.append(f"  printf '%s' {shlex.quote(reply.stderr)} >&2")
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
            lines += _answer(reply)
            return "\n".join(lines) + "\n"
        lines.append(f"if {_argv_test(reply.argv)}; then")
        lines += _answer(reply)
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
