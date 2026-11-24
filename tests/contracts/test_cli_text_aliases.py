"""Order-preserving text aliases inside CLI stdout and stderr.

The vectors in cli_text_alias_vectors.json are shared with the Rust port
(``crates/gdaemon/tests/http_replay/text_alias_tests.rs``), so both normalizers alias the same
text the same way.
"""

from __future__ import annotations

import json
import re
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import cli_text_aliases
from tests.contracts.cli_text_aliases import TextAliasError

pytestmark = pytest.mark.unit

VECTOR_FILE = Path(__file__).resolve().parent / "cli_text_alias_vectors.json"
U1 = "11111111-1111-4111-8111-111111111111"
U2 = "22222222-2222-4222-8222-222222222222"


def _vectors(expect: str) -> list[Any]:
    vectors = json.loads(VECTOR_FILE.read_text())["vectors"]
    return [
        pytest.param(vector, id=vector["id"]) for vector in vectors if vector["expect"] == expect
    ]


@pytest.mark.parametrize("vector", _vectors("pass"))
def test_a_pass_vector_aliases_its_unit_exactly(vector: dict[str, Any]) -> None:
    run = cli_text_aliases.run_text(vector["roots"], vector["ports"])
    assert cli_text_aliases.alias_texts(vector["texts"], run) == vector["aliased"]


@pytest.mark.parametrize("vector", _vectors("fail"))
def test_a_fail_vector_refuses_the_runs_declarations(vector: dict[str, Any]) -> None:
    with pytest.raises(TextAliasError, match=re.escape(vector["error"])):
        cli_text_aliases.run_text(vector["roots"], vector["ports"])


def test_a_cli_response_aliases_stdout_then_stderr_as_one_unit_and_keeps_its_exit() -> None:
    run = cli_text_aliases.run_text({"home": "/tmp/gobby-cli-7f3a/home"}, {"daemon": 61234})
    response = {
        "exit": 2,
        "stdout": f"created {U1} in /tmp/gobby-cli-7f3a/home/files\n",
        "stderr": f"warning: {U2} and {U1} on 127.0.0.1:61234\n",
    }
    assert cli_text_aliases.alias_cli_response(response, run) == {
        "exit": 2,
        "stdout": "created @uuid:1@ in @root:home@/files\n",
        "stderr": "warning: @uuid:2@ and @uuid:1@ on 127.0.0.1:@port:daemon@\n",
    }
