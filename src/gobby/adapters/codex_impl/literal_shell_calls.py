"""Static shell argument provenance, independent of execution receipt correlation."""

from __future__ import annotations

import json
import re
from pathlib import Path
from typing import Any

from gobby.adapters.codex_impl.cell_shell_reach import may_reach_shell, static_code

_CALL = re.compile(r"\btools\.exec_command\s*\(")
_REPEATED = re.compile(r"\b(?:do|for|while|function)\b|=>|\.(?:forEach|map|reduce)\s*\(")
_KEY = re.compile(r'("(?:\\.|[^"\\])*"|[$A-Za-z_][$\w]*)\s*:')
_ELSE_RE = re.compile(r"else(?![\w$])")


def literal_shell_calls(arguments: Any) -> list[dict[str, Any]] | None:
    """Prove every literal shell in a cell; a batch member needs an explicit absolute cwd."""
    calls = literal_exec_calls(arguments)
    if calls is not None and len(calls) > 1:
        for call in calls:
            workdir = call.get("workdir")
            if not isinstance(workdir, str) or not Path(workdir).is_absolute():
                return None
    return calls


def literal_exec_calls(arguments: Any) -> list[dict[str, Any]] | None:
    """Enumerate every statically invoked literal shell, without requiring any cwd.

    Attribution reads a batch's members from this list; only ``literal_shell_calls`` proves
    their cwd. Any shell that cannot be read (dynamic, looped, repeated, unparsed) is None.
    """
    if not isinstance(arguments, str):
        return None
    # Known direct shells are inspected below; reject every other dynamic shell path.
    if may_reach_shell(_CALL.sub("tools.literal_shell(", arguments)):
        return None
    code = static_code(arguments)
    if code is None:
        return None
    spans = repeated_spans(code)
    if spans is None:
        return None
    matches = list(_CALL.finditer(code))
    calls = []
    for match in matches:
        if any(start <= match.start() < end for start, end in spans):
            return None
        fields = _literal_arguments(arguments[match.end() :].lstrip())
        if fields is None:
            return None
        command = fields.get("cmd")
        if not isinstance(command, str) or not command:
            return None
        workdir = fields.get("workdir")
        if "workdir" in fields and (not isinstance(workdir, str) or not workdir):
            return None
        calls.append(fields)
    return calls or None


def _literal_arguments(source: str) -> dict[str, Any] | None:
    """Decode a JS object with JSON literal values and no overwritten or computed fields."""
    if not source.startswith("{"):
        return None
    decoder = json.JSONDecoder()
    fields: dict[str, Any] = {}
    source = source[1:].lstrip()
    while source and not source.startswith("}"):
        key_match = _KEY.match(source)
        if key_match is None:
            return None
        raw_key = key_match[1]
        try:
            key = json.loads(raw_key) if raw_key.startswith('"') else raw_key
        except ValueError:
            return None
        if key in fields:
            return None
        source = source[key_match.end() :].lstrip()
        try:
            value, end = decoder.raw_decode(source)
        except ValueError:
            return None
        fields[key] = value
        source = source[end:].lstrip()
        if source.startswith(","):
            source = source[1:].lstrip()
        elif not source.startswith("}"):
            return None
    return fields if source.startswith("}") and source[1:].lstrip().startswith(")") else None


_PAIRS = {"(": ")", "[": "]", "{": "}"}
_CLOSERS = frozenset(_PAIRS.values())


def repeated_spans(code: str) -> list[tuple[int, int]] | None:
    """Return spans that may run zero or many times: loop, callback and function bodies.

    A for-of iterable runs once, so it is left out. None means a span could not be bounded,
    so the caller fails closed.
    """
    spans = []
    for match in _REPEATED.finditer(code):
        scope = _scope_spans(code, match)
        if scope is None:
            return None
        spans.extend(scope)
    return spans


def _scope_spans(code: str, match: re.Match[str]) -> list[tuple[int, int]] | None:
    keyword = match.group(0)
    if keyword in ("=>", "do"):
        end = _body_end(code, match.end())
    elif keyword == "function":
        end = _function_end(code, match.end())
    elif keyword.startswith("."):
        end = _close(code, match.end() - 1)
    else:
        # for and while: an optional await, a parenthesized header, then the body.
        header = _skip_space(code, match.end())
        if code.startswith("await", header):
            header = _skip_space(code, header + len("await"))
        if code[header : header + 1] != "(":
            return None
        header_end = _close(code, header)
        end = None if header_end is None else _body_end(code, header_end)
        if end is not None and header_end is not None and keyword == "for":
            separator = _for_of_separator(code[header + 1 : header_end - 1])
            if separator is not None:
                return [(match.start(), header + 1 + separator), (header_end, end)]
    return None if end is None else [(match.start(), end)]


_HEADER_TOKEN = re.compile(r"[$\w]+|[^\s$\w]")


def _for_of_separator(header: str) -> int | None:
    """Return the offset of a for-of header's last top-level `of`, or None to keep it whole.

    A top-level `;` (a classic for) or `in` keeps the header whole. The real separator is
    at or before the last top-level `of`, so the run-once iterable after it can only shrink.
    """
    depth = 0
    separator = None
    for token in _HEADER_TOKEN.finditer(header):
        text = token.group()
        if text in _PAIRS:
            depth += 1
        elif text in _CLOSERS:
            depth -= 1
        elif depth == 0 and text in (";", "in"):
            return None
        elif depth == 0 and text == "of":
            separator = token.start()
    return separator


def _function_end(code: str, start: int) -> int | None:
    params = code.find("(", start)
    params_end = None if params < 0 else _close(code, params)
    if params_end is None:
        return None
    brace = _skip_space(code, params_end)
    if code[brace : brace + 1] != "{":
        return None
    return _close(code, brace)


def _body_end(code: str, start: int) -> int | None:
    """Return the end of a loop or arrow body: a braced block, or one statement."""
    index = _skip_space(code, start)
    if code[index : index + 1] == "{":
        return _close(code, index)
    return _statement_end(code, index)


def _skip_space(code: str, index: int) -> int:
    while index < len(code) and code[index].isspace():
        index += 1
    return index


def _close(code: str, start: int) -> int | None:
    """Return the index just past the bracket opened at ``start``, or None if unbalanced."""
    expected: list[str] = []
    for index in range(start, len(code)):
        char = code[index]
        if char in _PAIRS:
            expected.append(_PAIRS[char])
        elif char in _CLOSERS:
            if not expected or expected.pop() != char:
                return None
            if not expected:
                return index + 1
    return None


def _statement_end(code: str, start: int) -> int | None:
    """Return where an unbraced body ends: the `;` that no `else` follows, or the closer after it.

    A comma does not end the body: `a, b` is one statement, so a launch after the comma repeats.
    """
    expected: list[str] = []
    for index in range(start, len(code)):
        char = code[index]
        if char in _PAIRS:
            expected.append(_PAIRS[char])
        elif char in _CLOSERS:
            if not expected:
                return index
            if expected.pop() != char:
                return None
        elif char == ";" and not expected:
            if not _ELSE_RE.match(code, _skip_space(code, index + 1)):
                return index + 1
    return len(code)
