"""No Rust source names a bundled definition or reads the bundled workflows tree.

Bundled agent, pipeline and rule definitions are user-editable data. Rust code reaches them
only through the generic engine, so a `.rs` file under `crates/` that spells one of their
names, or that points at the bundled workflows tree itself, fails this gate. The name scan
also reads the JSON, TOML and YAML fixture data under `crates/`, while SQL stays out because
schema baselines and migrations carry Python's seeded rows and must stay byte-equal. The
policy (the system definitions code may name, the names that are ordinary words, and the
files allowed to read the tree) lives in the sibling JSON data file, never in this module.
"""

from __future__ import annotations

import json
import os
import re
from collections.abc import Callable, Iterable, Iterator
from dataclasses import dataclass
from pathlib import Path

import pytest
import yaml

pytestmark = pytest.mark.unit

REPOSITORY_ROOT = Path(__file__).resolve().parents[2]
CRATES_ROOT = REPOSITORY_ROOT / "crates"
WORKFLOWS_ROOT = REPOSITORY_ROOT / "src" / "gobby" / "install" / "shared" / "workflows"
DEFINITION_KINDS = ("agents", "pipelines", "rules")
GATE_DATA_PATH = Path(__file__).with_name("rust_bundled_definition_gate.json")
TREE_FRAGMENT = "install/shared/workflows"
TOKEN_CHARACTERS = "A-Za-z0-9_-"
TOKEN_PATTERN = re.compile(f"[{TOKEN_CHARACTERS}]+")
SKIPPED_DIRECTORY = "target"
RUST_SUFFIXES = frozenset({".rs"})
NAME_SCAN_SUFFIXES = RUST_SUFFIXES | {".json", ".toml", ".yaml", ".yml"}


@dataclass(frozen=True)
class GateData:
    system_definitions: frozenset[str]
    ungated_plain_words: frozenset[str]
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
        ungated_plain_words=frozenset(raw["ungated_plain_words"]),
        bundled_tree_readers=frozenset(raw["bundled_tree_readers"]),
    )


def _definition_names_in(document: object) -> Iterator[str]:
    if not isinstance(document, dict):
        return
    name = document.get("name")
    if isinstance(name, str) and name:
        yield name
    rules = document.get("rules")
    if isinstance(rules, dict):
        yield from (key for key in rules if isinstance(key, str) and key)


def bundled_definition_names(workflows_root: Path) -> frozenset[str]:
    names: set[str] = set()
    for kind in DEFINITION_KINDS:
        for path in sorted((workflows_root / kind).rglob("*.y*ml")):
            for document in yaml.safe_load_all(path.read_text(encoding="utf-8")):
                names.update(_definition_names_in(document))
    return frozenset(names)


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


def _token_hits(crates_root: Path, names: Iterable[str]) -> list[SourceHit]:
    # A whole-token use of a name is a maximal run of token characters equal to that name, so
    # one token regex plus a set lookup finds every name in a single pass. An alternation of
    # several hundred names is an order of magnitude slower over crates/. Both sides are
    # compared by spelling, so a snake_case, CamelCase or capitalized identifier is caught.
    requested = frozenset(names)
    malformed = sorted(name for name in requested if not TOKEN_PATTERN.fullmatch(name))
    if malformed:
        raise ValueError(f"definition names outside [{TOKEN_CHARACTERS}]: {malformed}")
    gated = frozenset(spelling(name) for name in requested)
    return _hits(
        crates_root, TOKEN_PATTERN, lambda token: spelling(token) in gated, NAME_SCAN_SUFFIXES
    )


def scan_definition_names(
    crates_root: Path, names: Iterable[str], data: GateData
) -> list[SourceHit]:
    """Report every whole-token use of a bundled name that the data file does not except."""
    excepted = {spelling(name) for name in data.system_definitions | data.ungated_plain_words}
    return _token_hits(crates_root, (name for name in names if spelling(name) not in excepted))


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
    stale.extend(
        f"ungated_plain_words: {entry} is not a bundled definition"
        for entry in sorted(data.ungated_plain_words - names)
    )
    plain_words = data.ungated_plain_words & names
    still_used = {spelling(hit.text) for hit in _token_hits(crates_root, plain_words)}
    stale.extend(
        f"ungated_plain_words: {entry} no longer appears under crates/"
        for entry in sorted(plain_words)
        if spelling(entry) not in still_used
    )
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


EMPTY_DATA = GateData(frozenset(), frozenset(), frozenset())


def test_a_bundled_name_in_a_rust_file_is_reported_with_path_and_line(tmp_path: Path) -> None:
    _write(tmp_path, "alpha/src/lib.rs", 'fn main() {}\nlet seat = "synthetic-seat";\n')

    hits = scan_definition_names(tmp_path, ["synthetic-seat"], EMPTY_DATA)

    assert hits == [SourceHit("alpha/src/lib.rs", 2, "synthetic-seat")]


def test_a_bundled_name_inside_a_longer_token_is_not_reported(tmp_path: Path) -> None:
    _write(
        tmp_path,
        "alpha/src/lib.rs",
        "synthetic-seat-extra\nprefix_synthetic-seat\nsynthetic-seat2\nxsynthetic-seat\n",
    )

    assert scan_definition_names(tmp_path, ["synthetic-seat"], EMPTY_DATA) == []


def test_a_bundled_name_under_a_target_directory_is_not_reported(tmp_path: Path) -> None:
    _write(tmp_path, "target/debug/build/out.rs", "synthetic-seat\n")
    _write(tmp_path, "alpha/target/gen.rs", "synthetic-seat\n")
    _write(tmp_path, "alpha/src/lib.rs", "// nothing here\n")

    assert scan_definition_names(tmp_path, ["synthetic-seat"], EMPTY_DATA) == []


@pytest.mark.parametrize("relative", ["alpha/README.md", "alpha/migrations/001_seed.sql"])
def test_a_bundled_name_outside_rust_and_fixture_data_files_is_not_reported(
    tmp_path: Path, relative: str
) -> None:
    _write(tmp_path, relative, "synthetic-seat\n")
    _write(tmp_path, "alpha/src/lib.rs", "// nothing here\n")

    assert scan_definition_names(tmp_path, ["synthetic-seat"], EMPTY_DATA) == []


@pytest.mark.parametrize("suffix", [".json", ".toml", ".yaml", ".yml"])
def test_a_bundled_name_in_fixture_data_is_reported_outside_target(
    tmp_path: Path, suffix: str
) -> None:
    _write(tmp_path, "alpha/src/lib.rs", "// nothing here\n")
    _write(tmp_path, f"alpha/tests/fixtures/corpus{suffix}", 'a = 1\nseat = "synthetic-seat"\n')
    _write(tmp_path, f"alpha/target/out{suffix}", "synthetic-seat\n")

    hits = scan_definition_names(tmp_path, ["synthetic-seat"], EMPTY_DATA)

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

    hits = scan_definition_names(tmp_path, ["synthetic-seat"], EMPTY_DATA)

    assert hits == [SourceHit("alpha/src/lib.rs", 2, token)]


def test_an_excepted_name_is_not_reported_in_another_spelling(tmp_path: Path) -> None:
    _write(tmp_path, "alpha/src/lib.rs", "synthetic_seat\n")
    data = GateData(frozenset(), frozenset({"synthetic-seat"}), frozenset())

    assert scan_definition_names(tmp_path, ["synthetic-seat"], data) == []


@pytest.mark.parametrize("root", ["empty", "missing"])
def test_a_scan_that_reads_no_rust_file_is_refused(tmp_path: Path, root: str) -> None:
    crates_root = tmp_path / root
    if root == "empty":
        _write(crates_root, "alpha/README.md", "synthetic-seat\n")
        _write(crates_root, "target/debug/out.rs", "synthetic-seat\n")

    with pytest.raises(ValueError, match="no .rs files under"):
        scan_definition_names(crates_root, ["synthetic-seat"], EMPTY_DATA)
    with pytest.raises(ValueError, match="no .rs files under"):
        scan_tree_references(crates_root, EMPTY_DATA)


def test_a_name_the_token_scan_cannot_see_is_refused(tmp_path: Path) -> None:
    _write(tmp_path, "alpha/src/lib.rs", "synthetic.seat\n")

    with pytest.raises(ValueError, match="synthetic.seat"):
        scan_definition_names(tmp_path, ["synthetic.seat"], EMPTY_DATA)


@pytest.mark.parametrize(
    "data",
    [
        GateData(frozenset({"synthetic-seat"}), frozenset(), frozenset()),
        GateData(frozenset(), frozenset({"synthetic-seat"}), frozenset()),
    ],
    ids=["system-definition", "plain-word"],
)
def test_an_excepted_name_is_not_reported(tmp_path: Path, data: GateData) -> None:
    _write(tmp_path, "alpha/src/lib.rs", "synthetic-seat\nsynthetic-flow\n")

    hits = scan_definition_names(tmp_path, ["synthetic-seat", "synthetic-flow"], data)

    assert hits == [SourceHit("alpha/src/lib.rs", 2, "synthetic-flow")]


def test_a_tree_reference_outside_the_allowlist_is_reported(tmp_path: Path) -> None:
    _write(tmp_path, "alpha/src/lib.rs", f'// none\nconst P: &str = "src/{TREE_FRAGMENT}";\n')

    hits = scan_tree_references(tmp_path, EMPTY_DATA)

    assert hits == [SourceHit("alpha/src/lib.rs", 2, TREE_FRAGMENT)]


def test_an_allowlisted_tree_reference_is_not_reported(tmp_path: Path) -> None:
    _write(tmp_path, "alpha/src/lib.rs", f'const P: &str = "{TREE_FRAGMENT}";\n')
    data = GateData(frozenset(), frozenset(), frozenset({"alpha/src/lib.rs"}))

    assert scan_tree_references(tmp_path, data) == []


def test_definition_names_come_from_top_level_names_and_rule_keys(tmp_path: Path) -> None:
    _write(tmp_path, "agents/seat.yaml", "name: synthetic-seat\nversion: '1.0.0'\n")
    _write(tmp_path, "pipelines/flow.yaml", "name: synthetic-flow\nsteps: []\n")
    _write(tmp_path, "rules/group/gate.yaml", "rules:\n  synthetic-gate:\n    event: stop\n")
    _write(tmp_path, "variables/ignored.yaml", "name: synthetic-variable\n")

    names = bundled_definition_names(tmp_path)

    assert names == {"synthetic-seat", "synthetic-flow", "synthetic-gate"}


def test_a_stale_data_entry_is_reported(tmp_path: Path) -> None:
    _write(tmp_path, "alpha/src/lib.rs", "synthetic-word\n")
    _write(tmp_path, "alpha/src/old.rs", "// nothing here\n")
    names = frozenset({"synthetic-seat", "synthetic-word", "synthetic-quiet"})
    data = GateData(
        system_definitions=frozenset({"synthetic-seat", "synthetic-gone"}),
        ungated_plain_words=frozenset({"synthetic-word", "synthetic-quiet", "synthetic-lost"}),
        bundled_tree_readers=frozenset({"alpha/src/old.rs", "alpha/src/missing.rs"}),
    )

    stale = stale_gate_entries(tmp_path, names, data)

    assert stale == [
        "system_definitions: synthetic-gone is not a bundled definition",
        "ungated_plain_words: synthetic-lost is not a bundled definition",
        "ungated_plain_words: synthetic-quiet no longer appears under crates/",
        "bundled_tree_readers: alpha/src/missing.rs does not exist",
        "bundled_tree_readers: alpha/src/old.rs no longer references the tree",
    ]


def test_no_rust_file_names_a_bundled_definition() -> None:
    names = bundled_definition_names(WORKFLOWS_ROOT)
    data = load_gate_data(GATE_DATA_PATH)
    assert names, "no bundled definitions were enumerated"

    hits = scan_definition_names(CRATES_ROOT, names, data)

    assert hits == [], "Rust files name bundled definitions:\n" + summarize(hits)


def test_no_rust_file_reads_the_bundled_workflows_tree() -> None:
    data = load_gate_data(GATE_DATA_PATH)

    hits = scan_tree_references(CRATES_ROOT, data)

    assert hits == [], "Rust files reference the bundled workflows tree:\n" + summarize(hits)


def test_every_gate_data_entry_is_still_needed() -> None:
    names = bundled_definition_names(WORKFLOWS_ROOT)
    data = load_gate_data(GATE_DATA_PATH)

    assert names, "no bundled definitions were enumerated"
    assert stale_gate_entries(CRATES_ROOT, names, data) == []
