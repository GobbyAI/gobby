"""How a test scan recognizes a bundled item: by its file name or path, never by a plain word.

Everything under ``src/gobby/install/shared`` is example content of the kind a user writes, so
code and tests never name an item of it. A scan derives what counts as naming one from the
files themselves:

- a rule, agent or pipeline whose name has more than one word is matched by that name as a
  whole token; a single-word name is an ordinary word, so it is matched only as its file name;
- a skill is matched only as ``skills/<directory>`` and a server template only as its file
  name, because their names are product terms and common words.

Nothing here is kept by hand. A server that is not a bundled template has no file to derive
it from; review covers that.
"""

from __future__ import annotations

import re
from collections.abc import Iterable, Iterator
from dataclasses import dataclass
from pathlib import Path

import yaml

SHARED_ROOT = Path(__file__).resolve().parents[2] / "src" / "gobby" / "install" / "shared"
DEFINITION_KINDS = ("agents", "pipelines", "rules")
TOKEN_CHARACTERS = "A-Za-z0-9_-"
_WORD_JOINERS = ("-", "_")
_DEFINITION_SUFFIX = ".yaml"


@dataclass(frozen=True)
class BundledReferences:
    """``names``: every definition name. ``tokens``: the multi-word ones. ``paths``: files."""

    names: frozenset[str]
    tokens: frozenset[str]
    paths: frozenset[str]

    def excluding(self, names: Iterable[str]) -> BundledReferences:
        """Drop the given definitions, by name and by file name."""
        dropped = frozenset(names)
        files = frozenset(f"{name}{_DEFINITION_SUFFIX}" for name in dropped)
        return BundledReferences(self.names - dropped, self.tokens - dropped, self.paths - files)

    def exact(self) -> frozenset[str]:
        """Every string a scan matches as written."""
        return self.tokens | self.paths


def _definition_names_in(document: object) -> Iterator[str]:
    if not isinstance(document, dict):
        return
    name = document.get("name")
    if isinstance(name, str) and name:
        yield name
    rules = document.get("rules")
    if isinstance(rules, dict):
        yield from (key for key in rules if isinstance(key, str) and key)


def bundled_references(shared_root: Path = SHARED_ROOT) -> BundledReferences:
    names: set[str] = set()
    paths: set[str] = set()
    for kind in DEFINITION_KINDS:
        for path in sorted((shared_root / "workflows" / kind).rglob("*.y*ml")):
            paths.add(path.name)
            for document in yaml.safe_load_all(path.read_text(encoding="utf-8")):
                names.update(_definition_names_in(document))
    skills = shared_root / "skills"
    if skills.is_dir():
        paths.update(f"skills/{path.name}" for path in skills.iterdir() if path.is_dir())
    paths.update(path.name for path in (shared_root / "mcp" / "templates").glob("*.y*ml"))
    tokens = {name for name in names if any(joiner in name for joiner in _WORD_JOINERS)}
    return BundledReferences(frozenset(names), frozenset(tokens), frozenset(paths))


def mention_pattern(references: Iterable[str]) -> re.Pattern[str]:
    """Match any reference as written, not touching another token character on either side."""
    ordered = sorted(set(references), key=lambda reference: (-len(reference), reference))
    if not ordered:
        raise ValueError("no bundled reference to match")
    alternatives = "|".join(re.escape(reference) for reference in ordered)
    return re.compile(rf"(?<![{TOKEN_CHARACTERS}])(?:{alternatives})(?![{TOKEN_CHARACTERS}])")
