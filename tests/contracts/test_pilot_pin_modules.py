"""Pin modules that hold more than one family: the closure module holds both closure families.

The closure corpus is two families, ``closure`` and ``closure_nodefault``, because the second runs
in a daemon with no installed default. Both are pinned in one module, ``closure.py``, whose
``CLOSURE`` lists the case files of both families in manifest order. Every other family keeps a
module of its own. No daemon starts here: each test writes a synthetic corpus and pins it.
"""

from __future__ import annotations

import ast
import json
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import recorder_v3_pins

pytestmark = pytest.mark.unit

CLOSURE_FILES = (
    "closure_synthetic_a_blocked.json",
    "closure_synthetic_a_allowed.json",
    "closure_nodefault_synthetic_close.json",
    "closure_synthetic_b_blocked.json",
)
TASKS_HTTP_FILES = ("tasks_http_synthetic_get.json",)
FAMILY_OF = {
    "tasks_http_synthetic_get.json": "tasks_http",
    "closure_synthetic_a_blocked.json": "closure",
    "closure_synthetic_a_allowed.json": "closure",
    "closure_nodefault_synthetic_close.json": "closure_nodefault",
    "closure_synthetic_b_blocked.json": "closure",
}
MANIFEST_ORDER = (
    "closure_synthetic_a_blocked.json",
    "tasks_http_synthetic_get.json",
    "closure_synthetic_a_allowed.json",
    "closure_nodefault_synthetic_close.json",
    "closure_synthetic_b_blocked.json",
)


def _template(file_name: str) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": file_name.removesuffix(".json"),
        "kind": "http",
        "family": FAMILY_OF[file_name],
        "credential": "none",
        "request": {"method": "GET", "path": "/api/auth/status", "query": {}, "headers": {}},
    }


def _write_corpus(root: Path) -> Path:
    """A corpus whose manifest interleaves the two closure families with a third family."""
    (root / "templates").mkdir(parents=True)
    for file_name in MANIFEST_ORDER:
        (root / "templates" / file_name).write_text(json.dumps(_template(file_name)))
    families = {
        family: {"parity": "proxy", "origin": "python"}
        for family in ("tasks_http", "closure", "closure_nodefault")
    }
    manifest = {"families": families, "cases": list(MANIFEST_ORDER)}
    (root / "manifest.json").write_text(json.dumps(manifest))
    return root


def _pinned(module: Path) -> tuple[str, tuple[str, ...]]:
    """The constant a pin module assigns and the file names it holds."""
    for node in ast.parse(module.read_text()).body:
        if isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name):
            assert isinstance(node.value, ast.Tuple), f"{module.name} assigns no tuple"
            names = tuple(
                element.value
                for element in node.value.elts
                if isinstance(element, ast.Constant) and isinstance(element.value, str)
            )
            return node.target.id, names
    raise AssertionError(f"{module.name} assigns no pin constant")


def test_closure_pins_hold_both_closure_families_in_manifest_order(tmp_path: Path) -> None:
    corpus = _write_corpus(tmp_path / "corpus")
    out = tmp_path / "pins"
    control = recorder_v3_pins.write_pins("tasks_http", corpus_dir=corpus, out_dir=out)
    assert control == out / "tasks_http.py", "the tasks_http family lost its own pin module"
    assert _pinned(control) == ("TASKS_HTTP", TASKS_HTTP_FILES), (
        "the tasks_http pin module holds another family's case files"
    )
    written = recorder_v3_pins.write_pins("closure", corpus_dir=corpus, out_dir=out)
    assert written == out / "closure.py", "the closure family was not pinned in closure.py"
    assert _pinned(written) == ("CLOSURE", CLOSURE_FILES), (
        "CLOSURE does not hold the case files of both closure families in manifest order"
    )


def test_nodefault_pins_write_the_shared_closure_module(tmp_path: Path) -> None:
    corpus = _write_corpus(tmp_path / "corpus")
    out = tmp_path / "pins"
    written = recorder_v3_pins.write_pins("closure_nodefault", corpus_dir=corpus, out_dir=out)
    assert sorted(path.name for path in out.iterdir()) == ["closure.py"], (
        "pinning closure_nodefault did not write exactly the shared closure.py"
    )
    assert written == out / "closure.py", "write_pins did not return the shared closure.py"
    assert _pinned(written) == ("CLOSURE", CLOSURE_FILES), (
        "the shared closure module differs when written from the closure_nodefault family"
    )


def test_pin_text_wraps_long_case_names_without_changing_the_tuple(tmp_path: Path) -> None:
    boundary = "a" * 88 + ".json"
    long_name = "synthetic_" + "b" * 190 + ".json"
    text = recorder_v3_pins.pin_text("synthetic", [boundary, long_name])
    module = tmp_path / "synthetic.py"
    module.write_text(text)

    assert _pinned(module) == ("SYNTHETIC", (boundary, long_name))
    assert f'    "{boundary}",' in text.splitlines()
    assert all(len(line) <= 100 for line in text.splitlines())
