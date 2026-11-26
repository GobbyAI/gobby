"""No recorded catalog case pins a bundled skill reference pointer.

The operator ruling forbids pinning a bundled skill's references, including a reference path
quoted inside Python error or help text. Bundled skill names are read from the shipped skills
directory at test time, so this file names none of them.
"""

from __future__ import annotations

import re
from pathlib import Path

from tests.contracts import pilot_family

SKILLS_DIR = pilot_family.REPO_ROOT / "src" / "gobby" / "install" / "shared" / "skills"
BUNDLED_SKILLS = tuple(sorted(path.name for path in SKILLS_DIR.iterdir() if path.is_dir()))
CASE_FILES = tuple(sorted(pilot_family.V3_DIR.glob("catalog_*.json")))


def _pointer_pattern(skills: tuple[str, ...]) -> re.Pattern[str]:
    names = "|".join(re.escape(name) for name in sorted(skills, key=len, reverse=True))
    return re.compile(rf"(?<![\w.-])(?:{names}):references/")


def _pointer_hits(files: tuple[Path, ...], skills: tuple[str, ...]) -> dict[str, list[str]]:
    pattern = _pointer_pattern(skills)
    hits: dict[str, list[str]] = {}
    for path in files:
        found = sorted({match.group(0) for match in pattern.finditer(path.read_text())})
        if found:
            hits[path.stem] = found
    return hits


def test_bundled_skills_and_catalog_cases_are_found() -> None:
    assert BUNDLED_SKILLS, f"no bundled skill directory under {SKILLS_DIR}"
    assert CASE_FILES, f"no recorded catalog case under {pilot_family.V3_DIR}"


def test_pointer_pattern_matches_a_skill_reference_and_not_plain_words(tmp_path: Path) -> None:
    skill = "synthetic-skill"
    pointer = tmp_path / "catalog_pointer.json"
    pointer.write_text(f'{{"error": "See {skill}:references/plan/topic.md."}}')
    plain = tmp_path / "catalog_plain.json"
    plain.write_text(f'{{"error": "the {skill} has references/ and pre{skill}:references/"}}')
    hits = _pointer_hits((pointer, plain), (skill,))
    assert hits == {"catalog_pointer": [f"{skill}:references/"]}


def test_no_recorded_catalog_case_carries_a_skill_reference_pointer() -> None:
    hits = _pointer_hits(CASE_FILES, BUNDLED_SKILLS)
    assert not hits, f"recorded catalog cases pin a bundled skill reference pointer: {hits}"
