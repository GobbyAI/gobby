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
    native_verbose: bool = False,
    compiled_engine: str | None = None,
) -> None:
    # A difference row records the raw engine's own reading and, apart from it, the engine
    # compile() chooses to give the pattern Python's reading.
    if (difference is None) != (compiled_engine is None):
        raise SystemExit(f"{row_id}: a difference row and only one names its compiled engine")
    try:
        compiled = re.compile(pattern)
    except re.PatternError:
        python_compile = "PatternError"
        python_matches = None
        # A refused pattern has no flags to read; the native refusal reports its (?x) scan.
        verbose = native_verbose
    else:
        python_compile = "accepted"
        python_matches = [compiled.search(subject) is not None for subject in subjects]
        verbose = bool(compiled.flags & re.VERBOSE)

    if engine == "incompatible":
        native_matches = None
    elif native_matches is None:
        assert python_matches is not None
        native_matches = tuple(python_matches)
    row: dict[str, object] = {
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
    if compiled_engine is not None:
        row["compiled_engine"] = compiled_engine
    ROWS.append(row)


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
        compiled_engine="linear",
        native_matches=(False, True, False),
    )
    record("unicode-decimal", r"\d", "linear", ("٣", "3", "Ⅲ", "x"))
    record(
        "python-ascii-decimal-scope",
        r"(?a:\d)",
        "incompatible",
        ("٣", "3"),
        difference="unicode-decimal-ascii-scope",
        compiled_engine="linear",
    )
    record(
        "information-separators",
        r"\s",
        "linear",
        ("\x1c", "\x1d", "\x1e", "\x1f", " ", "x"),
        difference="unicode-whitespace-information-separators",
        compiled_engine="linear",
        native_matches=(False, False, False, False, True, False),
    )
    record("verbose-comment", "(?x) f o o # a comment\n b a r", "linear", ("foobar", "foo bar"))
    record(
        "verbose-literal-class-space",
        r"(?x)[ a]",
        "linear",
        (" ", "a", "x"),
        difference="verbose-character-class-space",
        compiled_engine="linear",
        native_matches=(False, True, False),
    )
    record(
        "verbose-python-ascii-decimal-scope",
        r"(?x) [ ] (?a:\d)",
        "incompatible",
        (" 3", " ٣", "x3"),
        difference="verbose-with-python-ascii-scope",
        compiled_engine="linear",
    )
    # Invalid source around a trailing or inner `$` or `\Z` stays refused after the end-anchor
    # rewrite.
    for row_id, pattern, native_verbose in (
        ("anchor-unclosed-group", "(a$", False),
        ("anchor-unopened-group", "a)$", False),
        ("anchor-inside-unopened-group", "a$)", False),
        ("anchor-unclosed-class", "[a$", False),
        ("anchor-verbose-unclosed-group", "(?x)(a $", True),
        ("inner-anchor-unclosed-group", "a$b(", False),
        ("anchor-alternation-unbalanced", "a)|(b$", False),
        ("strict-end-unclosed-group", r"(a\Z", False),
        ("strict-end-unopened-group", r"a)\Z", False),
        ("strict-end-inside-unopened-group", r"a\Z)", False),
        ("strict-end-unclosed-class", r"[a\Z", False),
        ("strict-end-verbose-unclosed-group", r"(?x)(a \Z", True),
        ("inner-strict-end-unclosed-group", r"a\Zb(", False),
        ("strict-end-alternation-unbalanced", r"a)|(b\Z", False),
    ):
        record(row_id, pattern, "incompatible", native_verbose=native_verbose)
        if ROWS[-1]["python_compile"] != "PatternError":
            raise SystemExit(f"{row_id}: CPython accepts {pattern!r}")
    # Alternations keep the fallback engine unless every top-level branch ends in its own
    # top-level `$` and no other `$` appears. These rows come before the linear ones below.
    for row_id, pattern, subjects in (
        ("anchor-branches-first-only", "a$|b", ("a\n", "a", "b", "c")),
        ("anchor-branches-last-only", "a|b$", ("b\n", "b", "c")),
        ("anchor-branches-inner-anchor", "a$|b$c$", ("a\n", "a", "b", "c")),
        ("anchor-branches-grouped-anchor", "(a$)|b$", ("a\n", "b\n", "b", "c")),
        ("anchor-branches-verbose-space", "(?x)a$ |b$", ("a\n", "b", "c")),
        ("anchor-branches-strict-end", r"a\Z|b$", ("a\n", "a", "b\n", "c")),
    ):
        record(row_id, pattern, "fancy", subjects)
    for row_id, pattern, subjects in (
        ("anchor-branches-line", "^a$|^b$", ("a\n", "b", "ab")),
        ("anchor-branches-three", "a$|b$|c$", ("c\n", "a", "d")),
        ("anchor-branches-groups", "(a)$|(b)$", ("b\n", "a", "c")),
        ("anchor-branches-named-groups", "(?P<x>a)$|(?P<y>b)$", ("b\n", "a", "c")),
        ("anchor-branches-empty-line", "^$|a$", ("\n", "a\n", "b")),
    ):
        record(row_id, pattern, "linear", subjects)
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
