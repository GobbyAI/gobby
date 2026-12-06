"""Record the Python embedding catalog contract for the native family."""

import json
from pathlib import Path

import pytest

from gobby.ai import embedding_catalog

_ARTIFACT = Path(__file__).resolve().parents[2] / "crates/gai/contracts/embedding_catalog.v1.json"


def _record_catalog() -> str:
    providers = ("ollama", "lmstudio", "vllm", "openai")
    provider_models = {
        key: {
            provider: embedding_catalog.catalog_model_for_provider(
                embedding_catalog.get_spec_or_raise(key), provider
            )
            for provider in providers
        }
        for key in embedding_catalog.all_keys()
    }
    contract = {
        "default": embedding_catalog.DEFAULT_CATALOG_ID,
        "picker": embedding_catalog.picker_keys(),
        "provider_models": provider_models,
        "summary": embedding_catalog.catalog_summary(),
    }
    return json.dumps(contract, ensure_ascii=False, indent=2, sort_keys=True) + "\n"


@pytest.mark.unit
def test_generated_catalog_is_current() -> None:
    assert _ARTIFACT.is_file(), "record the Python catalog in embedding_catalog.v1.json"
    assert _ARTIFACT.read_text(encoding="utf-8") == _record_catalog()


if __name__ == "__main__":
    _ARTIFACT.parent.mkdir(parents=True, exist_ok=True)
    _ARTIFACT.write_text(_record_catalog(), encoding="utf-8")
