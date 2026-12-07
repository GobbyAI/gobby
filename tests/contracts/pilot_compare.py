"""Compare a re-recording with the committed cases, ignoring only the recording head.

Run ``python -m tests.contracts.pilot_compare <committed_dir> <scratch_dir> [--cases NAME,...]
[--family F]``. For each named case (by default every case of the family in the committed
manifest) both JSON files are loaded and their ``head:<sha>`` tag is removed, with the ``tags``
key itself when it held nothing else; one line is printed per differing or missing case, with
the JSON pointer of the first difference.
The exit status is 1 on any difference or missing file. Recordings made at one head therefore
compare exactly.
"""

from __future__ import annotations

import argparse
import json
import re
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

HEAD_TAG = re.compile(r"head:[0-9a-f]{40}")


@dataclass(frozen=True)
class Difference:
    """One case that differs: the first differing JSON pointer, or why it could not be read."""

    case: str
    detail: str


@dataclass(frozen=True)
class CompareReport:
    """The cases compared, in order, and those that differ."""

    compared: tuple[str, ...] = ()
    differences: tuple[Difference, ...] = ()


def _without_head(case: Any) -> Any:
    """``case`` without its head tag, and without its ``tags`` key when that was the only tag.

    A case committed before head tags existed has no ``tags`` key, while the recorder now writes
    one ahead of ``ledger_key``, so a key holding only the head tag is dropped rather than
    compared by its position. A case with no head tag, an explicit ``tags: []`` included, is
    returned unchanged.
    """
    if not isinstance(case, dict) or not isinstance(case.get("tags"), list):
        return case
    tags = [tag for tag in case["tags"] if not (isinstance(tag, str) and HEAD_TAG.fullmatch(tag))]
    if len(tags) == len(case["tags"]):
        return case
    return {
        key: tags if key == "tags" else value
        for key, value in case.items()
        if key != "tags" or tags
    }


def _token(key: str | int) -> str:
    return str(key).replace("~", "~0").replace("/", "~1")


def first_difference(left: Any, right: Any, pointer: str = "") -> str | None:
    """The JSON pointer of the first place two documents differ, key order included."""
    if type(left) is not type(right):
        return pointer or "/"
    if isinstance(left, dict):
        for (left_key, left_value), (right_key, right_value) in zip(
            left.items(), right.items(), strict=False
        ):
            if left_key != right_key:
                return f"{pointer}/{_token(left_key)}"
            found = first_difference(left_value, right_value, f"{pointer}/{_token(left_key)}")
            if found is not None:
                return found
        if len(left) != len(right):
            extra = list(left)[len(right) :] or list(right)[len(left) :]
            return f"{pointer}/{_token(extra[0])}"
        return None
    if isinstance(left, list):
        for index, (left_item, right_item) in enumerate(zip(left, right, strict=False)):
            found = first_difference(left_item, right_item, f"{pointer}/{index}")
            if found is not None:
                return found
        if len(left) != len(right):
            return f"{pointer}/{min(len(left), len(right))}"
        return None
    return None if left == right else (pointer or "/")


def _family_cases(committed_dir: Path, family: str | None) -> list[str]:
    """The manifest's cases of ``family`` (every case when None).

    A case's family is read from its committed file, else from its template; a case with
    neither is kept, so the comparison reports it missing rather than skipping it.
    """
    manifest = json.loads((committed_dir / "manifest.json").read_text())
    names: list[str] = []
    for file_name in manifest.get("cases", []):
        committed = committed_dir / str(file_name)
        source = committed if committed.is_file() else committed_dir / "templates" / str(file_name)
        if (
            family is None
            or not source.is_file()
            or json.loads(source.read_text()).get("family") == family
        ):
            names.append(str(file_name).removesuffix(".json"))
    return names


def _load(path: Path) -> Any:
    return _without_head(json.loads(path.read_text()))


def compare(
    committed_dir: Path,
    scratch_dir: Path,
    *,
    cases: Sequence[str] | None = None,
    family: str | None = None,
) -> CompareReport:
    """Compare each named case of ``committed_dir`` with its re-recording in ``scratch_dir``."""
    names = list(cases) if cases is not None else _family_cases(committed_dir, family)
    differences: list[Difference] = []
    for name in names:
        paths = (committed_dir / f"{name}.json", scratch_dir / f"{name}.json")
        missing = [str(path.parent) for path in paths if not path.is_file()]
        if missing:
            differences.append(Difference(name, f"missing in {', '.join(missing)}"))
            continue
        try:
            committed, scratch = (_load(path) for path in paths)
        except ValueError:
            differences.append(Difference(name, "not a JSON document"))
            continue
        pointer = first_difference(committed, scratch)
        if pointer is not None:
            differences.append(Difference(name, f"first difference at {pointer}"))
    return CompareReport(compared=tuple(names), differences=tuple(differences))


def main(argv: Sequence[str] | None = None) -> int:
    """Print one line per differing case and answer 1 when any case differs or is missing."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("committed_dir", type=Path)
    parser.add_argument("scratch_dir", type=Path)
    parser.add_argument("--cases")
    parser.add_argument("--family")
    args = parser.parse_args(argv)
    cases = None if args.cases is None else [name for name in args.cases.split(",") if name]
    if cases == []:
        parser.error("--cases names no case")
    if cases is None and args.family is None:
        parser.error("name the cases with --cases or the family with --family")
    report = compare(args.committed_dir, args.scratch_dir, cases=cases, family=args.family)
    for difference in report.differences:
        print(f"{difference.case}: {difference.detail}")
    return 1 if report.differences else 0


if __name__ == "__main__":
    raise SystemExit(main())
