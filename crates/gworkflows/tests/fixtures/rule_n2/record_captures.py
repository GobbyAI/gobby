"""Record CPython captures and iteration spans in UTF-8 byte offsets."""

import json
import platform
import re
from pathlib import Path


def byte_span(subject: str, span: tuple[int, int]) -> list[int] | None:
    start, end = span
    if start == -1:
        return None
    return [len(subject[:start].encode()), len(subject[:end].encode())]


def capture_row(row_id: str, pattern: str, subject: str, start: int = 0) -> dict[str, object]:
    regex = re.compile(pattern)
    position = len(subject.encode()[:start].decode())
    match = regex.search(subject, position)
    return {
        "id": row_id,
        "pattern": pattern,
        "subject": subject,
        "start": start,
        "group_count": regex.groups,
        "group_index": dict(regex.groupindex),
        "group_spans": (
            None
            if match is None
            else [byte_span(subject, match.span(index)) for index in range(regex.groups + 1)]
        ),
    }


def invalid_offset_row() -> dict[str, object]:
    subject, start = "éa", 1
    try:
        subject.encode()[:start].decode()
    except UnicodeDecodeError as error:
        return {
            "pattern": "a",
            "subject": subject,
            "start": start,
            "python_error": type(error).__name__,
        }
    raise ValueError("expected an offset inside a UTF-8 code point")


def iteration_row(row_id: str, pattern: str, subject: str) -> dict[str, object]:
    return {
        "id": row_id,
        "pattern": pattern,
        "subject": subject,
        "python_spans": [
            byte_span(subject, match.span()) for match in re.finditer(pattern, subject)
        ],
    }


def main() -> None:
    version = platform.python_version()
    if platform.python_implementation() != "CPython" or version != "3.14.3":
        raise SystemExit("record_captures.py requires CPython 3.14.3")

    pattern, subject, replacement = "|a", "a", "-"
    zero_width = iteration_row("captures-zero-width-empty-alternative", pattern, subject)
    zero_width.update(
        {
            "replacement": replacement,
            "python_substitution": re.sub(pattern, replacement, subject),
            "rust_spans": [[0, 0], [1, 1]],
            "rust_substitution": "-a-",
        }
    )
    fixtures = {
        "cpython_version": version,
        "captures": [
            capture_row("indexed-named-optional", r"(?P<word>é+)(?P<suffix>!)?(\d)", "_éé7!"),
            capture_row("anchor-keeps-subject", r"^a", "aa", 1),
            capture_row("lookbehind-keeps-prefix", r"(?<=é)(a)", "éa", 2),
            capture_row("backreference", r"(a)\1", "_aa"),
            # Named and numbered groups read the same with the end-anchor rewrite present.
            capture_row(
                "anchor-named-final-newline", r"(?P<word>\w+)(?P<suffix>!)?(\d)$", "_ab7\n"
            ),
            capture_row("anchor-named-no-newline", r"(?P<word>\w+)(?P<suffix>!)?(\d)$", "_ab7"),
            capture_row("inner-anchor-named", r"(?P<word>a)$\n(?P<tail>b)?", "a\n"),
            capture_row("anchor-branches-second-final-newline", r"(a)$|(b)$", "b\n"),
            capture_row("anchor-branches-second-no-newline", r"(a)$|(b)$", "b"),
            capture_row("anchor-branches-first-final-newline", r"(a)$|(b)$", "a\n"),
            capture_row("anchor-branches-named-final-newline", r"(?P<x>a)$|(?P<y>b)$", "b\n"),
        ],
        "invalid_offset": invalid_offset_row(),
        "iterations": [
            iteration_row("captures-finditer", r"\w+", "é 12 x"),
            zero_width,
        ],
    }
    Path(__file__).with_name("captures.json").write_text(
        json.dumps(fixtures, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
