"""No Rust source names a bundled item or reads the bundled workflows tree.

Bundled agents, pipelines, rules, skills and server templates are user-editable data. Rust
code reaches them only through the generic engine, so a `.rs` file under `crates/` that
references one, or that points at the bundled workflows tree itself, fails this gate. What
counts as a reference is derived from the bundled files (`tests/fixtures/bundled_references.py`):
a multi-word definition name in any spelling, a definition's or server template's file name, or
a skill's directory path. The scan also reads the JSON, TOML and YAML fixture data under
`crates/`, while SQL stays out because schema baselines and migrations carry Python's seeded
rows and must stay byte-equal. The policy (the system definitions code may name and the files
allowed to read the tree) lives in the sibling JSON data file, never in this module.
"""

from __future__ import annotations

import json
import os
import re
from collections.abc import Callable, Iterator
from dataclasses import dataclass
from pathlib import Path

import pytest

from tests.fixtures.bundled_references import (
    SHARED_ROOT,
    TOKEN_CHARACTERS,
    BundledReferences,
    bundled_references,
    mention_pattern,
)

pytestmark = pytest.mark.unit

REPOSITORY_ROOT = Path(__file__).resolve().parents[2]
CRATES_ROOT = REPOSITORY_ROOT / "crates"
GATE_DATA_PATH = Path(__file__).with_name("rust_bundled_definition_gate.json")
TREE_FRAGMENT = "install/shared/workflows"
TOKEN_PATTERN = re.compile(f"[{TOKEN_CHARACTERS}]+")
SKIPPED_DIRECTORY = "target"
RUST_SUFFIXES = frozenset({".rs"})
NAME_SCAN_SUFFIXES = RUST_SUFFIXES | {".json", ".toml", ".yaml", ".yml"}


@dataclass(frozen=True)
class GateData:
    system_definitions: frozenset[str]
    bundled_tree_readers: frozenset[str]


@dataclass(frozen=True, order=True)
class SourceHit:
    path: str
    line: int
    text: str

    def render(self) -> str:
        return f"{self.path}:{self.line}: {self.text}"


def load_gate_data(path: Path) -> GateData:
    raw = json.loads(path.read_text(encoding="utf-8"))
    return GateData(
        system_definitions=frozenset(raw["system_definitions"]),
        bundled_tree_readers=frozenset(raw["bundled_tree_readers"]),
    )


def crate_files(crates_root: Path, suffixes: frozenset[str]) -> Iterator[Path]:
    for directory, subdirectories, files in os.walk(crates_root):
        subdirectories[:] = sorted(d for d in subdirectories if d != SKIPPED_DIRECTORY)
        for file_name in sorted(files):
            path = Path(directory) / file_name
            if path.suffix in suffixes:
                yield path


def spelling(token: str) -> str:
    """Fold a token so kebab, snake and CamelCase spellings of one name compare equal."""
    return token.replace("-", "").replace("_", "").lower()


def _hits(
    crates_root: Path,
    pattern: re.Pattern[str],
    wanted: Callable[[str], bool],
    suffixes: frozenset[str],
) -> list[SourceHit]:
    hits: list[SourceHit] = []
    scanned = 0
    for path in crate_files(crates_root, suffixes):
        if path.suffix in RUST_SUFFIXES:
            scanned += 1
        text = path.read_text(encoding="utf-8", errors="replace")
        relative = path.relative_to(crates_root).as_posix()
        line, offset = 1, 0
        for match in pattern.finditer(text):
            if not wanted(match.group(0)):
                continue
            line += text.count("\n", offset, match.start())
            offset = match.start()
            hits.append(SourceHit(relative, line, match.group(0)))
    if not scanned:
        # A missing or empty root would let every scan pass without reading anything.
        raise ValueError(f"no .rs files under {crates_root}")
    return sorted(hits)


def _token_hits(crates_root: Path, names: frozenset[str]) -> list[SourceHit]:
    # A whole-token use of a name is a maximal run of token characters equal to that name, so
    # one token regex plus a set lookup finds every name in a single pass. An alternation of
    # several hundred names is an order of magnitude slower over crates/. Both sides are
    # compared by spelling, so a snake_case, CamelCase or capitalized identifier is caught.
    malformed = sorted(name for name in names if not TOKEN_PATTERN.fullmatch(name))
    if malformed:
        raise ValueError(f"definition names outside [{TOKEN_CHARACTERS}]: {malformed}")
    gated = frozenset(spelling(name) for name in names)
    return _hits(
        crates_root, TOKEN_PATTERN, lambda token: spelling(token) in gated, NAME_SCAN_SUFFIXES
    )


def scan_definition_names(
    crates_root: Path, references: BundledReferences, data: GateData
) -> list[SourceHit]:
    """Report every reference to a bundled item that the data file does not except.

    A multi-word definition name is matched as a whole token in any spelling; a file name or
    a skill path is matched as written.
    """
    gated = references.excluding(data.system_definitions)
    hits = _token_hits(crates_root, gated.tokens)
    if gated.paths:
        hits.extend(
            _hits(crates_root, mention_pattern(gated.paths), lambda _text: True, NAME_SCAN_SUFFIXES)
        )
    return sorted(hits)


def scan_tree_references(crates_root: Path, data: GateData) -> list[SourceHit]:
    """Report every reference to the bundled workflows tree outside the allowlisted readers."""
    pattern = re.compile(re.escape(TREE_FRAGMENT))
    hits = _hits(crates_root, pattern, lambda _text: True, RUST_SUFFIXES)
    return [hit for hit in hits if hit.path not in data.bundled_tree_readers]


def stale_gate_entries(crates_root: Path, names: frozenset[str], data: GateData) -> list[str]:
    """Name every data-file entry that no longer excuses anything in the current tree."""
    stale = [
        f"system_definitions: {entry} is not a bundled definition"
        for entry in sorted(data.system_definitions - names)
    ]
    for reader in sorted(data.bundled_tree_readers):
        source = crates_root / reader
        if not source.is_file():
            stale.append(f"bundled_tree_readers: {reader} does not exist")
        elif TREE_FRAGMENT not in source.read_text(encoding="utf-8", errors="replace"):
            stale.append(f"bundled_tree_readers: {reader} no longer references the tree")
    return stale


def summarize(hits: list[SourceHit], limit: int = 3) -> str:
    by_text: dict[str, list[SourceHit]] = {}
    for hit in hits:
        by_text.setdefault(hit.text, []).append(hit)
    lines = []
    for text, grouped in sorted(by_text.items()):
        examples = "; ".join(hit.render() for hit in grouped[:limit])
        lines.append(f"{text} ({len(grouped)} hits): {examples}")
    return "\n".join(lines)


def _write(root: Path, relative: str, text: str) -> None:
    path = root / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


EMPTY_DATA = GateData(frozenset(), frozenset())
SEAT = BundledReferences(
    names=frozenset({"synthetic-seat"}), tokens=frozenset({"synthetic-seat"}), paths=frozenset()
)


def _references(*tokens: str, paths: tuple[str, ...] = ()) -> BundledReferences:
    return BundledReferences(
        names=frozenset(tokens), tokens=frozenset(tokens), paths=frozenset(paths)
    )


def test_a_bundled_name_in_a_rust_file_is_reported_with_path_and_line(tmp_path: Path) -> None:
    _write(tmp_path, "alpha/src/lib.rs", 'fn main() {}\nlet seat = "synthetic-seat";\n')

    hits = scan_definition_names(tmp_path, SEAT, EMPTY_DATA)

    assert hits == [SourceHit("alpha/src/lib.rs", 2, "synthetic-seat")]


def test_a_bundled_name_inside_a_longer_token_is_not_reported(tmp_path: Path) -> None:
    _write(
        tmp_path,
        "alpha/src/lib.rs",
        "synthetic-seat-extra\nprefix_synthetic-seat\nsynthetic-seat2\nxsynthetic-seat\n",
    )

    assert scan_definition_names(tmp_path, SEAT, EMPTY_DATA) == []


def test_a_bundled_name_under_a_target_directory_is_not_reported(tmp_path: Path) -> None:
    _write(tmp_path, "target/debug/build/out.rs", "synthetic-seat\n")
    _write(tmp_path, "alpha/target/gen.rs", "synthetic-seat\n")
    _write(tmp_path, "alpha/src/lib.rs", "// nothing here\n")

    assert scan_definition_names(tmp_path, SEAT, EMPTY_DATA) == []


@pytest.mark.parametrize("relative", ["alpha/README.md", "alpha/migrations/001_seed.sql"])
def test_a_bundled_name_outside_rust_and_fixture_data_files_is_not_reported(
    tmp_path: Path, relative: str
) -> None:
    _write(tmp_path, relative, "synthetic-seat\n")
    _write(tmp_path, "alpha/src/lib.rs", "// nothing here\n")

    assert scan_definition_names(tmp_path, SEAT, EMPTY_DATA) == []


@pytest.mark.parametrize("suffix", [".json", ".toml", ".yaml", ".yml"])
def test_a_bundled_name_in_fixture_data_is_reported_outside_target(
    tmp_path: Path, suffix: str
) -> None:
    _write(tmp_path, "alpha/src/lib.rs", "// nothing here\n")
    _write(tmp_path, f"alpha/tests/fixtures/corpus{suffix}", 'a = 1\nseat = "synthetic-seat"\n')
    _write(tmp_path, f"alpha/target/out{suffix}", "synthetic-seat\n")

    hits = scan_definition_names(tmp_path, SEAT, EMPTY_DATA)

    assert hits == [SourceHit(f"alpha/tests/fixtures/corpus{suffix}", 2, "synthetic-seat")]


def test_a_tree_reference_in_fixture_data_is_not_a_tree_hit(tmp_path: Path) -> None:
    _write(tmp_path, "alpha/src/lib.rs", "// nothing here\n")
    _write(tmp_path, "alpha/tests/fixtures/paths.json", f'["{TREE_FRAGMENT}"]\n')

    assert scan_tree_references(tmp_path, EMPTY_DATA) == []


@pytest.mark.parametrize(
    "token", ["synthetic_seat", "SYNTHETIC_SEAT", "Synthetic-Seat", "SyntheticSeat"]
)
def test_a_snake_case_camel_case_or_capitalized_spelling_of_a_name_is_reported(
    tmp_path: Path, token: str
) -> None:
    _write(tmp_path, "alpha/src/lib.rs", f"// none\nconst {token}: u8 = 0;\n")

    hits = scan_definition_names(tmp_path, SEAT, EMPTY_DATA)

    assert hits == [SourceHit("alpha/src/lib.rs", 2, token)]


def test_an_excepted_name_is_not_reported_in_another_spelling(tmp_path: Path) -> None:
    _write(tmp_path, "alpha/src/lib.rs", "synthetic_seat\n")
    data = GateData(frozenset({"synthetic-seat"}), frozenset())

    assert scan_definition_names(tmp_path, SEAT, data) == []


@pytest.mark.parametrize("root", ["empty", "missing"])
def test_a_scan_that_reads_no_rust_file_is_refused(tmp_path: Path, root: str) -> None:
    crates_root = tmp_path / root
    if root == "empty":
        _write(crates_root, "alpha/README.md", "synthetic-seat\n")
        _write(crates_root, "target/debug/out.rs", "synthetic-seat\n")

    with pytest.raises(ValueError, match="no .rs files under"):
        scan_definition_names(crates_root, SEAT, EMPTY_DATA)
    with pytest.raises(ValueError, match="no .rs files under"):
        scan_tree_references(crates_root, EMPTY_DATA)


def test_a_name_the_token_scan_cannot_see_is_refused(tmp_path: Path) -> None:
    _write(tmp_path, "alpha/src/lib.rs", "synthetic.seat\n")

    with pytest.raises(ValueError, match="synthetic.seat"):
        scan_definition_names(tmp_path, _references("synthetic.seat"), EMPTY_DATA)


def test_a_system_definition_is_not_reported_by_name_or_file_name(tmp_path: Path) -> None:
    _write(
        tmp_path,
        "alpha/src/lib.rs",
        "synthetic-seat\nsynthetic-flow\nsynthetic-seat.yaml\nsynthetic-flow.yaml\n",
    )
    data = GateData(frozenset({"synthetic-seat"}), frozenset())
    references = _references(
        "synthetic-seat", "synthetic-flow", paths=("synthetic-seat.yaml", "synthetic-flow.yaml")
    )

    hits = scan_definition_names(tmp_path, references, data)

    # Line 4 is reported twice: the file name contains the multi-word name as a token.
    assert hits == [
        SourceHit("alpha/src/lib.rs", 2, "synthetic-flow"),
        SourceHit("alpha/src/lib.rs", 4, "synthetic-flow"),
        SourceHit("alpha/src/lib.rs", 4, "synthetic-flow.yaml"),
    ]


def test_a_single_word_name_is_reported_only_as_its_file_name(tmp_path: Path) -> None:
    _write(tmp_path, "workflows/agents/steward.yaml", "name: steward\n")
    _write(tmp_path, "crates/alpha/src/lib.rs", "// a steward of the steward_id\n")
    _write(tmp_path, "crates/alpha/tests/fixtures/seat.json", '["agents/steward.yaml"]\n')

    references = bundled_references(tmp_path)
    hits = scan_definition_names(tmp_path / "crates", references, EMPTY_DATA)

    assert references.tokens == frozenset()
    assert hits == [SourceHit("alpha/tests/fixtures/seat.json", 1, "steward.yaml")]


def test_a_skill_or_server_template_is_reported_only_by_path(tmp_path: Path) -> None:
    _write(tmp_path, "skills/synthetic-craft/SKILL.md", "---\nname: synthetic-craft\n---\n")
    _write(tmp_path, "mcp/templates/synthetic-host.yaml", "name: synthetic-host\n")
    _write(
        tmp_path,
        "crates/alpha/src/lib.rs",
        "// synthetic-craft. and synthetic_host are product words here\n"
        'const A: &str = "shared/skills/synthetic-craft/SKILL.md";\n'
        'const B: &str = "synthetic-host.yaml";\n'
        'const C: &str = "other-skills/synthetic-craft-two";\n',
    )

    hits = scan_definition_names(tmp_path / "crates", bundled_references(tmp_path), EMPTY_DATA)

    assert hits == [
        SourceHit("alpha/src/lib.rs", 2, "skills/synthetic-craft"),
        SourceHit("alpha/src/lib.rs", 3, "synthetic-host.yaml"),
    ]


def test_a_tree_reference_outside_the_allowlist_is_reported(tmp_path: Path) -> None:
    _write(tmp_path, "alpha/src/lib.rs", f'// none\nconst P: &str = "src/{TREE_FRAGMENT}";\n')

    hits = scan_tree_references(tmp_path, EMPTY_DATA)

    assert hits == [SourceHit("alpha/src/lib.rs", 2, TREE_FRAGMENT)]


def test_an_allowlisted_tree_reference_is_not_reported(tmp_path: Path) -> None:
    _write(tmp_path, "alpha/src/lib.rs", f'const P: &str = "{TREE_FRAGMENT}";\n')
    data = GateData(frozenset(), frozenset({"alpha/src/lib.rs"}))

    assert scan_tree_references(tmp_path, data) == []


def test_references_come_from_names_rule_keys_and_file_names(tmp_path: Path) -> None:
    _write(tmp_path, "workflows/agents/seat.yaml", "name: synthetic-seat\nversion: '1.0.0'\n")
    _write(tmp_path, "workflows/pipelines/flow.yaml", "name: flow\nsteps: []\n")
    _write(
        tmp_path, "workflows/rules/group/gate.yaml", "rules:\n  synthetic-gate:\n    event: stop\n"
    )
    _write(tmp_path, "workflows/variables/ignored.yaml", "name: synthetic-variable\n")
    _write(tmp_path, "skills/craft/SKILL.md", "---\nname: craft\n---\n")
    _write(tmp_path, "mcp/templates/host.yaml", "name: host\n")

    references = bundled_references(tmp_path)

    assert references.names == {"synthetic-seat", "flow", "synthetic-gate"}
    assert references.tokens == {"synthetic-seat", "synthetic-gate"}
    assert references.paths == {"seat.yaml", "flow.yaml", "gate.yaml", "skills/craft", "host.yaml"}


def test_a_stale_data_entry_is_reported(tmp_path: Path) -> None:
    _write(tmp_path, "alpha/src/lib.rs", "synthetic-word\n")
    _write(tmp_path, "alpha/src/old.rs", "// nothing here\n")
    names = frozenset({"synthetic-seat", "synthetic-word", "synthetic-quiet"})
    data = GateData(
        system_definitions=frozenset({"synthetic-seat", "synthetic-gone"}),
        bundled_tree_readers=frozenset({"alpha/src/old.rs", "alpha/src/missing.rs"}),
    )

    stale = stale_gate_entries(tmp_path, names, data)

    assert stale == [
        "system_definitions: synthetic-gone is not a bundled definition",
        "bundled_tree_readers: alpha/src/missing.rs does not exist",
        "bundled_tree_readers: alpha/src/old.rs no longer references the tree",
    ]


def test_the_gate_data_keeps_no_plain_word_list() -> None:
    assert sorted(json.loads(GATE_DATA_PATH.read_text(encoding="utf-8"))) == [
        "bundled_tree_readers",
        "system_definitions",
    ]


def test_no_rust_file_names_a_bundled_definition() -> None:
    references = bundled_references(SHARED_ROOT)
    data = load_gate_data(GATE_DATA_PATH)
    assert references.tokens and references.paths, "no bundled definitions were enumerated"

    hits = scan_definition_names(CRATES_ROOT, references, data)

    assert hits == [], "Rust files name bundled definitions:\n" + summarize(hits)


def test_no_rust_file_reads_the_bundled_workflows_tree() -> None:
    data = load_gate_data(GATE_DATA_PATH)

    hits = scan_tree_references(CRATES_ROOT, data)

    assert hits == [], "Rust files reference the bundled workflows tree:\n" + summarize(hits)


def test_every_gate_data_entry_is_still_needed() -> None:
    names = bundled_references(SHARED_ROOT).names
    data = load_gate_data(GATE_DATA_PATH)

    assert names, "no bundled definitions were enumerated"
    assert stale_gate_entries(CRATES_ROOT, names, data) == []
