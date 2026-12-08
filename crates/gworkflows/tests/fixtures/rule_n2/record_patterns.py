"""Record CPython's re.compile and re.search results for the D33 pattern corpus."""

import json
import platform
import re
import sys
import unicodedata
from pathlib import Path

ROWS: list[dict[str, object]] = []


def record(
    row_id: str,
    pattern: str,
    engine: str,
    subjects: tuple[str, ...] = (),
    *,
    difference: str | None = None,
    native_matches: tuple[bool, ...] | None = None,
) -> None:
    try:
        compiled = re.compile(pattern)
    except re.PatternError:
        python_compile = "PatternError"
        python_matches = None
        verbose = False
    else:
        python_compile = "accepted"
        python_matches = [compiled.search(subject) is not None for subject in subjects]
        verbose = bool(compiled.flags & re.VERBOSE)

    if engine == "incompatible":
        native_matches = None
    elif native_matches is None:
        assert python_matches is not None
        native_matches = tuple(python_matches)
    ROWS.append(
        {
            "id": row_id,
            "pattern": pattern,
            "difference": difference,
            "verbose": verbose,
            "subjects": subjects,
            "python_compile": python_compile,
            "python_matches": python_matches,
            "native_engine": engine,
            "native_matches": native_matches,
        }
    )


def main() -> None:
    if platform.python_implementation() != "CPython" or sys.version_info[:3] != (3, 14, 3):
        raise SystemExit("record_patterns.py requires the CPython 3.14.3 oracle")

    record("linear", r"[a-z]+[0-9]", "linear", ("prefix tag4 suffix", "tag", "4TAG"))
    record("lookahead", r"foo(?=bar)", "fancy", ("prefix foobar", "foobaz", "barfoo"))
    record("backreference", r"(a)\1", "fancy", ("baab", "aba", "bb"))
    record("unclosed-group", "(", "incompatible")
    record("reversed-repeat-range", "a{2,1}", "incompatible")
    record(
        "dollar-before-final-newline",
        r"foo$",
        "linear",
        ("foo\n", "foo", "fooz"),
        difference="final-newline-anchor",
        native_matches=(False, True, False),
    )
    record("unicode-decimal", r"\d", "linear", ("٣", "3", "Ⅲ", "x"))
    record(
        "python-ascii-decimal-scope",
        r"(?a:\d)",
        "incompatible",
        ("٣", "3"),
        difference="unicode-decimal-ascii-scope",
    )
    record(
        "information-separators",
        r"\s",
        "linear",
        ("\x1c", "\x1d", "\x1e", "\x1f", " ", "x"),
        difference="unicode-whitespace-information-separators",
        native_matches=(False, False, False, False, True, False),
    )
    record("verbose-comment", "(?x) f o o # a comment\n b a r", "linear", ("foobar", "foo bar"))
    record(
        "verbose-literal-class-space",
        r"(?x)[ a]",
        "linear",
        (" ", "a", "x"),
        difference="verbose-character-class-space",
        native_matches=(False, True, False),
    )
    record(
        "verbose-python-ascii-decimal-scope",
        r"(?x) [ ] (?a:\d)",
        "incompatible",
        (" 3", " ٣", "x3"),
        difference="verbose-with-python-ascii-scope",
    )
    result = {
        "cpython_version": platform.python_version(),
        "unicode_version": unicodedata.unidata_version,
        "rows": ROWS,
    }
    Path(__file__).with_name("patterns.json").write_text(
        json.dumps(result, ensure_ascii=True, indent=2) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
