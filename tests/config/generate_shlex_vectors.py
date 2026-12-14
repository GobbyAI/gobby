"""CPython ``shlex`` vectors for the native ``gruntime::classifier::shlex`` port.

Every expectation comes from calling the standard library's ``shlex.split``, ``shlex.join``
and ``shlex.quote`` under the repository's Python; nothing is written by hand. ``split`` runs
with its defaults (POSIX mode, ``comments=False``), and an input it refuses records the
``ValueError`` message instead of tokens. The output is deterministic: sorted keys, ASCII
escapes and a trailing newline, with no interpreter version in it.

Run: ``uv run --no-sync python -m tests.config.generate_shlex_vectors``.
"""

from __future__ import annotations

import json
import shlex
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
OUTPUT = REPO_ROOT / "crates" / "gruntime" / "tests" / "fixtures" / "shlex_vectors.json"

SPLIT_INPUTS: tuple[str, ...] = (
    "",
    " ",
    " \t\r\n ",
    "a",
    "a b  c",
    "a\tb\rc\nd",
    "  leading and trailing  ",
    "a\x0bb\x0cc",
    "a b",
    "'single quoted' word",
    '"double quoted" word',
    "''",
    '""',
    "a '' b",
    'a "" b',
    "''''",
    "'a'\"b\"c",
    "pre'mid'post",
    "it's",
    "'it'\\''s'",
    '"it\'s"',
    "'a\"b'",
    '"a\'b"',
    "\\a\\b",
    "a\\ b",
    "\\'quoted\\'",
    '\\"quoted\\"',
    "\\\\",
    "a\\\nb",
    '"a\\"b"',
    '"a\\\\b"',
    '"a\\$b"',
    '"a\\nb"',
    '"a\\\nb"',
    "'a\\b'",
    "'a\\'",
    "#not a comment",
    "a # b",
    "a#b",
    "echo $HOME ${PATH} `date` $(pwd)",
    "a;b|c&d>e<f",
    "a && b || c",
    "cmd > out.txt 2>&1",
    "cmd >file\nnext",
    "*.py ?x [ab]",
    "~/path ~user",
    "a=b c='d e'",
    "café über naïve",
    "日本 語",
    "emoji \U0001f600 'quoted \U0001f600'",
    "nul\x00byte",
    "unterminated 'single",
    'unterminated "double',
    "'",
    '"',
    "trailing backslash\\",
    "\\",
    '"escape at end\\',
    "'ok' \"open",
)

QUOTE_INPUTS: tuple[str, ...] = (
    "",
    "a",
    "simple-word_1.2/x:y,z@h%+=",
    "with space",
    "tab\there",
    "new\nline",
    "it's",
    "'",
    '"',
    'a"b',
    "$HOME",
    "`date`",
    "a;b",
    "a&b",
    "a|b",
    "*",
    "?",
    "[x]",
    "~",
    "#",
    "!",
    "\\",
    "café",
    "\U0001f600",
    "été 'x'",
    "-",
    "--flag=value",
    "a\x00b",
)

JOIN_INPUTS: tuple[tuple[str, ...], ...] = (
    (),
    ("",),
    ("", ""),
    ("echo", "hello"),
    ("echo", "hello world"),
    ("printf", "%s\\n", "it's"),
    ("sh", "-c", "echo $HOME && ls *.py"),
    ('a"b', "c'd", "e\\f"),
    ("tab\there", "new\nline"),
    ("café", "\U0001f600", "plain"),
    ("--flag=value", "-x", "--"),
    ("#comment", "~home", "!bang"),
)


def _split_case(text: str) -> dict[str, object]:
    try:
        tokens = shlex.split(text)
    except ValueError as error:
        return {"input": text, "error": str(error)}
    return {"input": text, "tokens": tokens}


def _quote_case(text: str) -> dict[str, object]:
    quoted = shlex.quote(text)
    if shlex.split(quoted) != [text]:
        raise AssertionError(f"quote does not round-trip through split: {text!r}")
    return {"input": text, "quoted": quoted}


def _join_case(args: tuple[str, ...]) -> dict[str, object]:
    joined = shlex.join(args)
    if shlex.split(joined) != list(args):
        raise AssertionError(f"join does not round-trip through split: {args!r}")
    return {"args": list(args), "joined": joined}


def build_document() -> dict[str, object]:
    """Return the vector document from the standard library's shlex functions."""
    return {
        "join": [_join_case(args) for args in JOIN_INPUTS],
        "quote": [_quote_case(text) for text in QUOTE_INPUTS],
        "split": [_split_case(text) for text in SPLIT_INPUTS],
    }


def render(document: dict[str, object]) -> str:
    """Serialize the document deterministically."""
    return json.dumps(document, ensure_ascii=True, indent=2, sort_keys=True) + "\n"


def main() -> None:
    OUTPUT.write_text(render(build_document()), encoding="utf-8")


if __name__ == "__main__":
    main()
