"""The startup rules the Python corpus loader shares with the Rust loader.

A startup config value is a scalar, or a list on a key the config registry types as a list,
checked against that type with no string coercion. startup_config_vectors.json gives each config
block with the refusal detail both loaders print after the manifest label, or null when the
block loads. Its manifest vectors do the same for the shape around each entry: the groups map,
the startup block and the keys an entry may carry. The Rust loader replays the same file
(http_replay/corpus_startup_tests.rs).
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from tests.contracts import corpus_v3
from tests.contracts.http_corpus import MANIFEST_NAME, CorpusError

VECTORS_PATH = Path(__file__).with_name("startup_config_vectors.json")


def _document() -> dict[str, Any]:
    document: dict[str, Any] = json.loads(VECTORS_PATH.read_text())
    return document


def _vectors() -> tuple[str, list[dict[str, Any]]]:
    document = _document()
    return str(document["family"]), list(document["vectors"])


def _manifest_vectors() -> dict[str, dict[str, Any]]:
    return {str(vector["name"]): vector for vector in _document()["manifest_vectors"]}


def _load_detail(root: Path, family: str, fields: dict[str, Any]) -> str | None:
    """The loader's refusal detail for a one-family manifest with fields laid over it."""
    root.mkdir(parents=True)
    manifest = {
        "schema_version": 3,
        "cases": [],
        "families": {family: {"parity": "proxy", "origin": "python"}},
        **fields,
    }
    (root / MANIFEST_NAME).write_text(json.dumps(manifest))
    try:
        corpus_v3.load_manifest(root)
    except CorpusError as error:
        return str(error).removeprefix(f"{root.name}/{MANIFEST_NAME}: ")
    return None


def _observed(tmp_path: Path, *, refused: bool) -> tuple[dict[str, str | None], dict[str, Any]]:
    family, vectors = _vectors()
    chosen = [vector for vector in vectors if (vector["error"] is not None) is refused]
    observed = {
        vector["name"]: _load_detail(
            tmp_path / vector["name"], family, {"startup": {family: {"config": vector["config"]}}}
        )
        for vector in chosen
    }
    return observed, {vector["name"]: vector["error"] for vector in chosen}


def test_the_python_loader_admits_each_admitted_startup_config_vector(tmp_path: Path) -> None:
    observed, expected = _observed(tmp_path, refused=False)
    assert observed == expected, "the Python loader refused a startup config the vectors admit"


def test_the_python_loader_refuses_each_malformed_startup_config_with_the_shared_detail(
    tmp_path: Path,
) -> None:
    observed, expected = _observed(tmp_path, refused=True)
    assert observed == expected, (
        "the Python loader's startup config refusals differ from the vectors"
    )


def test_the_python_loader_gives_each_manifest_vector_its_shared_outcome(tmp_path: Path) -> None:
    family, _ = _vectors()
    vectors = _manifest_vectors()
    observed = {
        name: _load_detail(tmp_path / name, family, vector["manifest"])
        for name, vector in vectors.items()
    }
    expected = {name: vector["error"] for name, vector in vectors.items()}

    assert any(error is None for error in expected.values()), "no manifest vector is admitted"
    assert observed == expected, "the Python loader's manifest outcomes differ from the vectors"


def test_the_every_key_vector_carries_exactly_the_loader_startup_keys() -> None:
    family, _ = _vectors()
    entry = _manifest_vectors()["every_startup_key"]["manifest"]["startup"][family]

    assert set(entry) == corpus_v3.STARTUP_KEYS, (
        "the shared every-key vector and the Python loader's startup keys differ"
    )
