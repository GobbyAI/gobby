"""Tests for the phase gate, the driver over the real GobbyRunner.create, and the
dormancy, import-scope and rule-16 checks.
"""

from __future__ import annotations

import ast
import asyncio
import functools
import json
import os
import re
import subprocess
import sys
from collections.abc import Callable, Iterator
from dataclasses import dataclass, field
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest
import yaml

from gobby.app_context import clear_app_context
from gobby.config.app import DaemonConfig
from gobby.config.bootstrap import BootstrapConfig
from gobby.runner import GobbyRunner
from gobby.runner_init import StartRefusal
from gobby.worker.gate import phase_scope
from gobby.worker.phase_ids import InitPhase, PhaseStatus
from gobby.worker.phases import UNUSABLE, PhaseDriver, PhaseOutcome

ROOT = Path(__file__).resolve().parents[2]
INVENTORY = ROOT / "tests/contracts/runner_lifecycle.json"
CENSUS = ROOT / "tests/contracts/runner_census.json"
BUNDLED_WORKFLOWS = ROOT / "src/gobby/install/shared/workflows"
BUNDLED_KINDS = ("agents", "pipelines", "rules")
# Bundled names that are also product vocabulary, each mapped to its product reason. The rule-16
# scan does not match a listed word. The list lives in this data file, never in a test body.
PRODUCT_WORDS_FILE = ROOT / "tests/worker/bundled_name_product_words.json"
# The branch the port lands on. The rule-16 scan measures from its merge base with HEAD.
INTEGRATION_BRANCH = "0.9.0"
# Every .py and .rs file the port owns or adds to. The rule-16 scan reads only the lines the
# port adds under these paths.
SCAN_PATHS = (
    "src/gobby/runner.py",
    "src/gobby/worker",
    "tests/worker",
    "tests/contracts",
    "tests/e2e/task_census_recorder.py",
    "tests/e2e/task_census_bootstrap.py",
    "tests/e2e/test_runner_task_census.py",
    "crates/gdaemon/src/lifecycle",
)


@pytest.fixture(autouse=True)
def _clear_app_context() -> Iterator[None]:
    clear_app_context()
    yield
    clear_app_context()


class _FakeRuntime:
    """Stands in for ConfigRuntime and records the probe value at close."""

    def __init__(self, seams: _Seams) -> None:
        self._seams = seams

    async def start(self) -> SimpleNamespace:
        self._seams.events.append("runtime.start")
        return SimpleNamespace(active=DaemonConfig(ui={"enabled": False}))

    async def close(self) -> None:
        self._seams.events.append("runtime.close")
        self._seams.unusable_at_close.append(self._seams.unusable())


@dataclass
class _Seams:
    """What the patched phase seams record during one real GobbyRunner.create."""

    refusal_message: str | None = None
    events: list[str] = field(default_factory=list)
    storage_args: list[tuple[object, bool]] = field(default_factory=list)
    unusable_at_close: list[bool] = field(default_factory=list)
    unusable_at_rollback: list[bool] = field(default_factory=list)
    probe: Callable[[], bool] | None = None

    def unusable(self) -> bool:
        assert self.probe is not None, "the test must set probe before running create"
        return self.probe()


def _patch_phase_seams(monkeypatch: pytest.MonkeyPatch, seams: _Seams) -> None:
    """Replace only the phase seams and the rollback; GobbyRunner.create runs for real."""

    def storage(
        runner: Any,
        config_path: object,
        verbose: bool,
        *,
        broadcast_loop: object = None,
    ) -> None:
        seams.events.append("storage")
        seams.storage_args.append((config_path, verbose))
        runner.bootstrap_config = BootstrapConfig()
        runner.config_runtime = _FakeRuntime(seams)

    def refusal(_runner: Any) -> str | None:
        seams.events.append("refusal")
        return seams.refusal_message

    def content(_runner: Any) -> None:
        seams.events.append("content")

    def build_root(_value: object) -> None:
        seams.events.append("build_root")

    async def services(_runner: Any) -> None:
        seams.events.append("services")

    async def rollback(_runner: Any) -> None:
        seams.events.append("rollback")
        seams.unusable_at_rollback.append(seams.unusable())

    monkeypatch.setattr("gobby.runner_init.open_storage_and_config", storage)
    monkeypatch.setattr("gobby.runner_init.bundled_content_refusal", refusal)
    monkeypatch.setattr("gobby.runner_init.init_startup_content", content)
    monkeypatch.setattr("gobby.agents.build_root.configure_build_root", build_root)
    monkeypatch.setattr(GobbyRunner, "_initialize_runtime_services", services)
    monkeypatch.setattr("gobby.runner_rollback.rollback_runner_resources_async", rollback)


async def test_gate_is_noop_without_facade() -> None:
    entered: list[InitPhase] = []
    for phase in InitPhase:
        async with phase_scope(phase, object()):
            entered.append(phase)
    assert entered == list(InitPhase)

    failure = ValueError("phase body failed")
    with pytest.raises(ValueError) as caught:
        async with phase_scope(InitPhase.STORAGE_AND_CONFIG, object()):
            raise failure
    assert caught.value is failure


async def test_driver_runs_real_create_in_five_steps(monkeypatch: pytest.MonkeyPatch) -> None:
    seams = _Seams()
    _patch_phase_seams(monkeypatch, seams)
    driver = PhaseDriver(functools.partial(GobbyRunner.create, None, False))
    phases = list(InitPhase)

    # Each initialize runs exactly one phase body, then parks create at the next scope.
    expected_events = [
        ["storage"],
        ["storage", "refusal"],
        ["storage", "refusal", "content"],
        ["storage", "refusal", "content", "runtime.start", "build_root"],
        ["storage", "refusal", "content", "runtime.start", "build_root", "services"],
    ]
    statuses: list[object] = []
    next_phases: list[object] = []
    seen_events: list[list[str]] = []
    for phase in phases:
        outcome = await driver.initialize(phase)
        assert isinstance(outcome, PhaseOutcome)
        statuses.append(outcome.status)
        next_phases.append(outcome.next_phase)
        seen_events.append(list(seams.events))

    assert statuses == ["ready"] * 5
    assert next_phases == [*phases[1:], None]
    assert seen_events == expected_events
    assert driver.ready
    assert not driver.unusable
    assert isinstance(driver.owner, GobbyRunner)


async def test_real_refusal_marks_unusable_before_rollback(monkeypatch: pytest.MonkeyPatch) -> None:
    seams = _Seams(refusal_message="startup refused by test")
    _patch_phase_seams(monkeypatch, seams)
    driver = PhaseDriver(functools.partial(GobbyRunner.create, None, False))
    seams.probe = lambda: driver.unusable

    first = await driver.initialize(InitPhase.STORAGE_AND_CONFIG)
    assert isinstance(first, PhaseOutcome)
    assert first.status == "ready"
    refused = await driver.initialize(InitPhase.CONTENT_REFUSAL)
    assert isinstance(refused, PhaseOutcome)

    assert refused.status == "refused"
    assert refused.message == "startup refused by test"
    assert refused.next_phase is None
    assert seams.events == ["storage", "refusal", "runtime.close", "rollback"]
    # The gate marks the driver unusable inside the failing scope, before create's
    # except block runs runtime.close() and the rollback.
    assert seams.unusable_at_close == [True]
    assert seams.unusable_at_rollback == [True]
    assert driver.unusable
    assert await driver.initialize(InitPhase.STARTUP_CONTENT) is UNUSABLE


async def test_create_passes_config_path_and_verbose(monkeypatch: pytest.MonkeyPatch) -> None:
    seams = _Seams()
    _patch_phase_seams(monkeypatch, seams)
    config_path = Path("phase-test-config.yaml")
    # The facade builds the driver from this factory; create itself is unchanged.
    driver = PhaseDriver(functools.partial(GobbyRunner.create, config_path, True))

    for phase in InitPhase:
        outcome = await driver.initialize(phase)
        assert isinstance(outcome, PhaseOutcome)
        assert outcome.status == "ready"
    assert seams.storage_args == [(config_path, True)]


async def test_worker_storage_refusal_is_reported_refused() -> None:
    async def refusing_create() -> object:
        owner = object()
        async with phase_scope(InitPhase.STORAGE_AND_CONFIG, owner):
            raise StartRefusal("schema refused")
        return owner

    driver = PhaseDriver(refusing_create)
    outcome = await asyncio.wait_for(driver.initialize(InitPhase.STORAGE_AND_CONFIG), timeout=5)

    assert outcome == PhaseOutcome(PhaseStatus.REFUSED, None, "schema refused", None)
    assert driver.unusable


async def test_config_epoch_precedes_service_construction(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    seams = _Seams()
    _patch_phase_seams(monkeypatch, seams)
    driver = PhaseDriver(functools.partial(GobbyRunner.create, None, False))

    for phase in InitPhase:
        outcome = await driver.initialize(phase)
        assert isinstance(outcome, PhaseOutcome)
        assert outcome.status == "ready"

    # The initial config epoch is read before any runtime service is constructed.
    assert [event for event in seams.events if event in ("runtime.start", "services")] == [
        "runtime.start",
        "services",
    ]


async def test_invalid_build_root_refuses_in_config_runtime(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    seams = _Seams()
    _patch_phase_seams(monkeypatch, seams)

    def refused_build_root(_value: object) -> None:
        seams.events.append("build_root")
        raise ValueError("build root refused by test")

    monkeypatch.setattr("gobby.agents.build_root.configure_build_root", refused_build_root)
    driver = PhaseDriver(functools.partial(GobbyRunner.create, None, False))
    seams.probe = lambda: driver.unusable

    first_three = [await driver.initialize(phase) for phase in list(InitPhase)[:3]]
    refused = await driver.initialize(InitPhase.CONFIG_RUNTIME)

    assert [outcome.next_phase for outcome in first_three if isinstance(outcome, PhaseOutcome)] == [
        InitPhase.CONTENT_REFUSAL,
        InitPhase.STARTUP_CONTENT,
        InitPhase.CONFIG_RUNTIME,
    ]
    assert {outcome.status for outcome in first_three if isinstance(outcome, PhaseOutcome)} == {
        PhaseStatus.READY
    }
    assert refused == PhaseOutcome(PhaseStatus.REFUSED, None, "build root refused by test", None)
    assert seams.events == [
        "storage",
        "refusal",
        "content",
        "runtime.start",
        "build_root",
        "runtime.close",
        "rollback",
    ]


async def test_create_that_skips_a_phase_scope_fails_without_waiting_forever() -> None:
    # A create that parks at a phase scope that is neither the requested phase nor the
    # following one answers failed at once. The timeouts turn a regression into a failure.
    async def skipping_create() -> object:
        owner = object()
        async with phase_scope(InitPhase.STORAGE_AND_CONFIG, owner):
            pass
        async with phase_scope(InitPhase.RUNTIME_SERVICES, owner):
            pass
        return owner

    driver = PhaseDriver(skipping_create)
    outcome = await asyncio.wait_for(driver.initialize(InitPhase.STORAGE_AND_CONFIG), timeout=5)
    assert isinstance(outcome, PhaseOutcome)
    assert outcome.status == "failed"
    assert outcome.next_phase is None
    assert outcome.message == "create entered a phase out of order"
    assert outcome.error_type == "PhaseOrderViolation"
    assert driver.unusable
    later = await asyncio.wait_for(driver.initialize(InitPhase.CONTENT_REFUSAL), timeout=5)
    assert later is UNUSABLE


def _load_json(path: Path) -> dict[str, Any]:
    loaded = json.loads(path.read_text(encoding="utf-8"))
    assert isinstance(loaded, dict), path
    return loaded


def _qualname_of_owner(owner: str) -> str:
    """The qualname of an owner written as path::qualname or module:qualname."""
    return re.split(r"::|:", owner)[-1]


def _qualname_of_creator(creator: str) -> str:
    """The qualname of a census creator written as module:qualname."""
    return creator.split(":", 1)[1]


def test_construct_tasks_match_census() -> None:
    inventory = _load_json(INVENTORY)
    census = _load_json(CENSUS)

    construct_phases = [phase for phase in inventory["phases"] if phase["stage"] == "construct"]
    assert [phase["id"] for phase in construct_phases] == [phase.value for phase in InitPhase]

    # A construct phase lists its owner and the seams it calls. A construct-stage creator
    # belongs to the phase that lists it.
    listed_by: dict[str, set[str]] = {}
    for phase in construct_phases:
        for name in (_qualname_of_owner(phase["owner"]), *phase["seams"]):
            listed_by.setdefault(name, set()).add(phase["id"])

    records = [task for task in census["tasks"] if task["stage"] == "construct"]
    assert records, "the census records no construct-stage task"
    unattributed = [
        (task["creator"], task["target"])
        for task in records
        if _qualname_of_creator(task["creator"]) not in listed_by
    ]
    assert unattributed == []


def _is_worker(module: str) -> bool:
    return module == "gobby.worker" or module.startswith("gobby.worker.")


def _resolve_from(node: ast.ImportFrom, package: str) -> str:
    if node.level == 0:
        return node.module or ""
    parts = package.split(".")
    base = parts[: len(parts) - (node.level - 1)]
    return ".".join([*base, node.module] if node.module else base)


def _is_dynamic_import(func: ast.expr) -> bool:
    if isinstance(func, ast.Name):
        return func.id == "__import__"
    return isinstance(func, ast.Attribute) and func.attr == "import_module"


def _worker_modules_of(node: ast.AST, package: str) -> list[str]:
    if isinstance(node, ast.ImportFrom):
        module = _resolve_from(node, package)
        found = [module] if _is_worker(module) else []
        if module == "gobby" and any(alias.name == "worker" for alias in node.names):
            found.append("gobby.worker")
        return found
    if isinstance(node, ast.Import):
        return [alias.name for alias in node.names if _is_worker(alias.name)]
    if isinstance(node, ast.Call) and _is_dynamic_import(node.func) and node.args:
        first = node.args[0]
        if isinstance(first, ast.Constant) and isinstance(first.value, str):
            if _is_worker(first.value):
                return [first.value]
    return []


def _worker_imports(tree: ast.Module, package: str) -> Iterator[tuple[str, str]]:
    """Yield (gobby.worker module, enclosing qualname) for every such import in a module."""

    def visit(node: ast.AST, scope: str) -> Iterator[tuple[str, str]]:
        for child in ast.iter_child_nodes(node):
            if isinstance(child, (ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef)):
                inner = child.name if scope == "<module>" else f"{scope}.{child.name}"
                yield from visit(child, inner)
                continue
            for module in _worker_modules_of(child, package):
                yield module, scope
            yield from visit(child, scope)

    yield from visit(tree, "<module>")


STORAGE_MODULE = "src/gobby/runner_init/storage.py"


def _may_import_worker(rel: str) -> bool:
    return rel in ("src/gobby/runner.py", STORAGE_MODULE) or rel.startswith("src/gobby/worker/")


def test_only_runner_imports_worker() -> None:
    src = ROOT / "src"
    hits: list[tuple[str, str, str]] = []
    for path in sorted((src / "gobby").rglob("*.py")):
        rel = path.relative_to(ROOT).as_posix()
        package = ".".join(path.relative_to(src).parts[:-1])
        tree = ast.parse(path.read_text(encoding="utf-8"), filename=rel)
        hits.extend((rel, module, scope) for module, scope in _worker_imports(tree, package))

    # Positive control: the scan must see the lazy imports that create makes.
    assert hits, "the scan found no gobby.worker import, so the scan is broken"
    outside = [hit for hit in hits if not _may_import_worker(hit[0])]
    assert outside == []
    runner_hits = {(module, scope) for rel, module, scope in hits if rel == "src/gobby/runner.py"}
    assert runner_hits == {
        ("gobby.worker.phase_ids", "GobbyRunner.create"),
        ("gobby.worker.gate", "GobbyRunner.create"),
        # Type-only import for the run_gobby worker parameter; nothing loads at run time.
        ("gobby.worker.channel", "<module>"),
        # Call-time imports in the function bodies. The one-owner driver patches the module
        # attributes these names are read from, so they stay out of module scope.
        ("gobby.worker.channel", "main"),
        ("gobby.worker.channel", "run_gobby"),
    }
    # The storage phase reads the stdlib-only gate at call time: the content steps of the
    # initialize request, and whether a worker gate is active for the schema verify.
    storage_hits = {(module, scope) for rel, module, scope in hits if rel == STORAGE_MODULE}
    assert storage_hits == {
        ("gobby.worker.gate", "run_startup_content_sync"),
        ("gobby.worker.gate", "_verify_worker_schema"),
    }


_PROBE = """
import asyncio
import json
import sys
from types import SimpleNamespace

from gobby.runner import GobbyRunner


def worker_modules():
    return sorted(m for m in sys.modules if m == "gobby.worker" or m.startswith("gobby.worker."))


after_import = worker_modules()

import gobby.agents.build_root
import gobby.runner_init
from gobby.config.app import DaemonConfig
from gobby.config.bootstrap import BootstrapConfig


class Runtime:
    async def start(self):
        return SimpleNamespace(active=DaemonConfig(ui={"enabled": False}))

    async def close(self):
        return None


def storage(runner, config_path, verbose, *, broadcast_loop=None):
    runner.bootstrap_config = BootstrapConfig()
    runner.config_runtime = Runtime()


async def services(runner):
    return None


gobby.runner_init.open_storage_and_config = storage
gobby.runner_init.bundled_content_refusal = lambda runner: None
gobby.runner_init.init_startup_content = lambda runner: None
gobby.agents.build_root.configure_build_root = lambda value: None
GobbyRunner._initialize_runtime_services = services

asyncio.run(GobbyRunner.create(None, False))
print(json.dumps({"after_import": after_import, "after_create": worker_modules()}))
"""


def test_worker_modules_not_imported_by_runner() -> None:
    # PYTHONPATH pins the probe to this checkout's src, not an installed copy.
    env = {**os.environ, "PYTHONPATH": str(ROOT / "src")}
    result = subprocess.run(
        [sys.executable, "-c", _PROBE],
        cwd=ROOT,
        env=env,
        capture_output=True,
        text=True,
        timeout=300,
        check=False,
    )
    assert result.returncode == 0, result.stderr[-4000:]
    report = json.loads(result.stdout.strip().splitlines()[-1])
    # The parent package appears with each submodule import, so it is part of the allowed set.
    assert report["after_import"] == []
    assert report["after_create"] == ["gobby.worker", "gobby.worker.gate", "gobby.worker.phase_ids"]


def _bundled_definition_names() -> set[str]:
    """Names of bundled agent, pipeline and rule definitions.

    A name is the file's top-level name when declared, else its file stem. Only YAML files
    under the three definition directories count. The name default is never collected.
    """
    names: set[str] = set()
    for kind in BUNDLED_KINDS:
        for path in sorted((BUNDLED_WORKFLOWS / kind).rglob("*.yaml")):
            document = yaml.safe_load(path.read_text(encoding="utf-8"))
            declared = document.get("name") if isinstance(document, dict) else None
            name = declared if isinstance(declared, str) else path.stem
            if name != "default":
                names.add(name)
    return names


def _product_words(path: Path = PRODUCT_WORDS_FILE) -> dict[str, object]:
    """The `product_words` mapping in `path`: each exempt word and its product reason."""
    document = json.loads(path.read_text(encoding="utf-8"))
    assert isinstance(document, dict), f"{path.name}: the document is not an object"
    words = document.get("product_words")
    assert isinstance(words, dict), f"{path.name}: product_words is not an object"
    return dict(words)


def _product_word_problems(words: dict[str, object], names: set[str]) -> list[str]:
    """Why listed product words are not valid exemptions, one line per problem, sorted by word.

    A word that is not a collected bundled name is stale. A reason that is not a non-empty string
    is missing. An empty list means every entry is valid.
    """
    problems: list[str] = []
    for word in sorted(words):
        if word not in names:
            problems.append(f"{word}: not a collected bundled name")
        reason = words[word]
        if not isinstance(reason, str) or not reason.strip():
            problems.append(f"{word}: no reason")
    return problems


def _bundled_name_matcher(names: set[str], exempt: set[str]) -> re.Pattern[str]:
    """A matcher for every collected name except the exempt product words.

    Whole tokens, case-sensitive: a name must not touch another identifier character. Bundled
    names are kebab-case, so a hyphen joins a token: a name inside a longer hyphenated word (a
    URL slug such as webhooks-<name>) is another token, not a mention of the definition.
    """
    matched = names - exempt
    alternatives = "|".join(re.escape(name) for name in sorted(matched, key=len, reverse=True))
    return re.compile(rf"(?<![A-Za-z0-9_-])(?:{alternatives})(?![A-Za-z0-9_-])")


def _matching_names(matcher: re.Pattern[str], names: set[str]) -> set[str]:
    """The names the matcher flags, each standing alone in a synthetic added line."""
    return {name for name in names if matcher.search(f"x = {name!r}  # {name} y") is not None}


def test_product_words_load_from_the_data_file(tmp_path: Path) -> None:
    word = sorted(_bundled_definition_names())[0]
    path = tmp_path / "product_words.json"
    document = {"product_words": {word: "a product module names it"}}
    path.write_text(json.dumps(document), encoding="utf-8")

    assert _product_words(path) == {word: "a product module names it"}


def test_the_product_word_file_lists_valid_exemptions() -> None:
    names = _bundled_definition_names()
    words = _product_words()

    assert words, f"{PRODUCT_WORDS_FILE.name} lists no product word"
    assert _product_word_problems(words, names) == []


def test_a_stale_product_word_is_a_problem() -> None:
    names = _bundled_definition_names()
    listed = sorted(names)[0]
    stale = "synthetic-product-word"
    assert stale not in names

    problems = _product_word_problems({listed: "a product reason", stale: "a reason"}, names)

    assert problems == [f"{stale}: not a collected bundled name"]


@pytest.mark.parametrize("reason", ["", "   ", 7, None], ids=["empty", "blank", "number", "null"])
def test_a_product_word_without_a_reason_is_a_problem(reason: object) -> None:
    names = _bundled_definition_names()
    word = sorted(names)[0]

    assert _product_word_problems({word: reason}, names) == [f"{word}: no reason"]


def test_listed_product_words_do_not_match_and_every_other_name_does() -> None:
    names = _bundled_definition_names()
    words = set(_product_words())
    assert words, f"{PRODUCT_WORDS_FILE.name} lists no product word"

    matcher = _bundled_name_matcher(names, words)

    assert _matching_names(matcher, names) == names - words


def test_the_matcher_subtracts_exactly_the_exempt_words() -> None:
    names = _bundled_definition_names()
    exempt = {sorted(names)[0], sorted(names)[-1]}

    matcher = _bundled_name_matcher(names, exempt)

    assert _matching_names(matcher, names) == names - exempt


def _git(*args: str, root: Path = ROOT) -> str:
    """Run git in `root` with path quoting off, so a non-ASCII path prints as itself."""
    return subprocess.run(
        ["git", "-c", "core.quotepath=off", "-C", str(root), *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=True,
    ).stdout


def _lines(text: str) -> list[str]:
    """Split `text` on newlines only, so a form feed or other separator stays inside its line."""
    lines = text.split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    return lines


def _scan_base() -> str:
    """The commit the rule-16 scan measures from, computed on every run.

    Every integration ref that resolves (the local branch and origin's remote-tracking ref) goes
    into one `git merge-base HEAD <refs...>`, so the base is the newest commit HEAD shares with
    either ref, and a local branch that lags origin cannot pull the base back over lines other
    work landed. When that merge base is HEAD itself (HEAD is on, or behind, the integration
    branch), the scan measures from HEAD's first parent instead, so the commit at HEAD is still
    scanned: for a merge commit that is the whole merged branch, otherwise only that one commit.
    """
    tips: list[str] = []
    for ref in (INTEGRATION_BRANCH, f"refs/remotes/origin/{INTEGRATION_BRANCH}"):
        probe = subprocess.run(
            ["git", "-C", str(ROOT), "rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}"],
            capture_output=True,
            text=True,
            check=False,
        )
        if probe.returncode == 0:
            tips.append(probe.stdout.strip())
    if not tips:
        raise AssertionError(
            f"neither {INTEGRATION_BRANCH} nor origin/{INTEGRATION_BRANCH} resolves"
        )
    base = _git("merge-base", "HEAD", *tips).strip()
    if base == _git("rev-parse", "HEAD").strip():
        return _git("rev-parse", "HEAD^1").strip()
    return base


def _tracked_added_counts(base: str, root: Path = ROOT) -> dict[str, int]:
    """Added-line count per tracked .py or .rs file under SCAN_PATHS, from `git diff --numstat`."""
    counts: dict[str, int] = {}
    numstat = _git("diff", "--numstat", "--no-renames", base, "--", *SCAN_PATHS, root=root)
    for row in _lines(numstat):
        added, _deleted, rel = row.split("\t", 2)
        if rel.endswith((".py", ".rs")) and int(added) > 0:
            counts[rel] = int(added)
    return counts


def _untracked_scan_files(root: Path = ROOT) -> set[str]:
    """Untracked .py and .rs files under SCAN_PATHS."""
    listed = _git("ls-files", "--others", "--exclude-standard", "--", *SCAN_PATHS, root=root)
    return {rel for rel in _lines(listed) if rel.endswith((".py", ".rs"))}


def _added_lines(base: str, root: Path = ROOT) -> Iterator[tuple[str, str]]:
    """Yield (path, text) for each line the port adds to a .py or .rs file under SCAN_PATHS.

    Tracked changes come from `git diff --unified=0 --no-renames <base>`. Untracked new files
    count in full. Both are split on newlines only, so no added text escapes the scan.
    """
    diff = _git("diff", "--unified=0", "--no-renames", base, "--", *SCAN_PATHS, root=root)
    current: str | None = None
    in_hunk = False
    for line in _lines(diff):
        if line.startswith("diff --git "):
            current = None
            in_hunk = False
        elif line.startswith("@@"):
            in_hunk = True
        elif not in_hunk and line.startswith("+++ "):
            target = line[4:]
            current = target[2:] if target.startswith("b/") else None
        elif in_hunk and line.startswith("+") and current is not None:
            if current.endswith((".py", ".rs")):
                yield current, line[1:]
    for rel in sorted(_untracked_scan_files(root)):
        for text in _lines((root / rel).read_text(encoding="utf-8")):
            yield rel, text


def test_no_bundled_definition_names_in_added_lines() -> None:
    names = _bundled_definition_names()
    assert names, "no bundled definition names were collected"
    assert "default" not in names
    words = _product_words()
    assert _product_word_problems(words, names) == []
    matched = names - set(words)
    matcher = _bundled_name_matcher(names, set(words))
    # Self-check: the matcher flags a matched name standing alone, and a hyphenated name in
    # full, and does not flag a name embedded in a longer hyphenated token.
    sample = sorted(matched)[0]
    assert matcher.search(f"x {sample} y") is not None
    assert matcher.search(f"rules/{sample}.yaml") is not None
    hyphenated = sorted(name for name in matched if "-" in name)[0]
    found = matcher.search(f'"{hyphenated}"')
    assert found is not None and found.group(0) == hyphenated
    assert matcher.search(f"x pre-{sample}-post y") is None

    base = _scan_base()
    added = list(_added_lines(base))
    # Not vacuous: the parser read every added line git counts for the tracked scan files, so an
    # empty scan means the change adds no .py or .rs line under SCAN_PATHS, not a parse miss.
    assert _tracked_parse_counts(added, _untracked_scan_files()) == _tracked_added_counts(base)
    violations = [f"{rel}: {text.strip()}" for rel, text in added if matcher.search(text)]
    assert violations == []


def _tracked_parse_counts(added: list[tuple[str, str]], untracked: set[str]) -> dict[str, int]:
    """Added lines the parser yielded per tracked file, to compare with `git diff --numstat`."""
    parsed: dict[str, int] = {}
    for rel, _text in added:
        if rel not in untracked:
            parsed[rel] = parsed.get(rel, 0) + 1
    return parsed


@pytest.mark.parametrize(
    ("rel", "content"),
    [
        ("tests/worker/form_feed.py", "x = 1\x0cz = sentinel_after_form_feed\n"),
        ("tests/worker/café.py", "sentinel_in_non_ascii_name = 1\n"),
    ],
    ids=["form-feed-inside-an-added-line", "non-ascii-file-name"],
)
def test_added_line_parser_reads_every_added_line_whole(
    tmp_path: Path, rel: str, content: str
) -> None:
    """A synthetic repository: the parser yields the added file's path and line as written, and
    its per-file count matches `git diff --numstat`."""
    identity = (
        *("-c", "user.name=fixture", "-c", "user.email=fixture@example.test"),
        *("-c", "commit.gpgsign=false", "-c", f"core.hooksPath={tmp_path / 'no-hooks'}"),
    )
    _git("init", "-q", root=tmp_path)
    _git(*identity, "commit", "-q", "--allow-empty", "-m", "base", root=tmp_path)
    base = _git("rev-parse", "HEAD", root=tmp_path).strip()
    target = tmp_path / rel
    target.parent.mkdir(parents=True)
    target.write_bytes(content.encode("utf-8"))
    _git("add", "--", rel, root=tmp_path)
    _git(*identity, "commit", "-q", "-m", "add", root=tmp_path)

    added = list(_added_lines(base, root=tmp_path))
    counts = _tracked_added_counts(base, root=tmp_path)

    assert (added, counts) == ([(rel, content.removesuffix("\n"))], {rel: 1})
