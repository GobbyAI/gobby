"""The recorder's unknown-API-key credential is a key of the real format that no daemon holds."""

from __future__ import annotations

from pathlib import Path

import httpx
import pytest

from gobby.utils import api_key_format
from tests.contracts.recorder_v3_credentials import RecipeContext, credential_headers
from tests.contracts.recorder_v3_redact import SecretRegistry

pytestmark = pytest.mark.unit


def _unknown_key(run_home: Path) -> str:
    with httpx.Client() as client:
        context = RecipeContext(
            run_home=run_home, client=client, operator="unused", registry=SecretRegistry()
        )
        headers = credential_headers("invalid:api_key_unknown", context=context)
    scheme, _, value = headers["Authorization"].partition(" ")
    assert scheme == "Bearer", f"the unknown key is sent under {scheme!r}, not as a bearer"
    return value


def test_the_unknown_api_key_parses_as_an_api_key(tmp_path: Path) -> None:
    key = _unknown_key(tmp_path)
    assert api_key_format.parse(key) == key, (
        "the unknown key is malformed, so a door answers it as an unparsable bearer"
    )


def test_each_run_makes_its_own_unknown_api_key(tmp_path: Path) -> None:
    assert _unknown_key(tmp_path) != _unknown_key(tmp_path), "two runs share one unknown key"
