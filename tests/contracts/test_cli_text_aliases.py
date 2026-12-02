"""Order-preserving text aliases inside CLI stdout and stderr.

The vectors in cli_text_alias_vectors.json are shared with the Rust port
(``crates/gdaemon/tests/http_replay/text_alias_tests.rs``), so both normalizers alias the same
text the same way. The token vectors and the generation store's own hold tokens pin the alias of
the token `gobby rollback hold set` prints. The token boundary vectors pin that a run beside a span
an earlier pass aliased is bounded by the printed text, not by the literal fragment left over.
The run database vectors pin the whole-word aliases of the run database's name and its hub user,
read from the run's database URL, and the response time vectors pin the printed duration mask.
The external argv vectors pin the aliases of the argv a case's stubbed tools recorded: the same
passes and roots as the response, as a unit of its own, plus the account uid in launchctl's
per-user domain.
"""

from __future__ import annotations

import json
import re
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

import pytest

from gobby.install.bin_generations import set_hold
from tests.contracts import cli_text_aliases
from tests.contracts.cli_text_aliases import TextAliasError

pytestmark = pytest.mark.unit

VECTOR_FILE = Path(__file__).resolve().parent / "cli_text_alias_vectors.json"
# Each sample is a hold set in its own temporary generation store, so every token is fresh.
HOLD_TOKEN_SAMPLES = 12
U1 = "11111111-1111-4111-8111-111111111111"
U2 = "22222222-2222-4222-8222-222222222222"


def _vectors(expect: str, key: str = "vectors") -> list[Any]:
    vectors = json.loads(VECTOR_FILE.read_text())[key]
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


@pytest.mark.parametrize("vector", _vectors("pass", "token_vectors"))
def test_a_token_vector_aliases_each_printed_token_by_first_appearance(
    vector: dict[str, Any],
) -> None:
    run = cli_text_aliases.run_text(vector["roots"], vector["ports"])
    assert cli_text_aliases.alias_texts(vector["texts"], run) == vector["aliased"]


@pytest.mark.parametrize("vector", _vectors("pass", "token_boundary_vectors"))
def test_a_token_run_beside_an_earlier_alias_is_bounded_by_the_printed_text(
    vector: dict[str, Any],
) -> None:
    run = cli_text_aliases.run_text(vector["roots"], vector["ports"])
    assert cli_text_aliases.alias_texts(vector["texts"], run) == vector["aliased"]


@pytest.mark.parametrize("vector", _vectors("pass", "run_database_vectors"))
def test_a_run_database_vector_aliases_the_run_database_and_hub_user_as_whole_words(
    vector: dict[str, Any],
) -> None:
    run = cli_text_aliases.with_run_database(
        cli_text_aliases.run_text(vector["roots"], vector["ports"]), vector["database_url"]
    )
    assert cli_text_aliases.alias_texts(vector["texts"], run) == vector["aliased"]


@pytest.mark.parametrize("vector", _vectors("fail", "run_database_vectors"))
def test_a_run_database_vector_refuses_its_url_without_echoing_it(vector: dict[str, Any]) -> None:
    run = cli_text_aliases.run_text(vector["roots"], vector["ports"])
    with pytest.raises(TextAliasError, match=re.escape(vector["error"])) as refused:
        cli_text_aliases.with_run_database(run, vector["database_url"])
    assert vector["database_url"] not in str(refused.value)


def test_the_response_time_vectors_mask_each_printed_duration_and_nothing_else() -> None:
    vectors = json.loads(VECTOR_FILE.read_text())["response_time_vectors"]
    aliased = {
        vector["id"]: cli_text_aliases.alias_texts(
            vector["texts"], cli_text_aliases.run_text(vector["roots"], vector["ports"])
        )
        for vector in vectors
    }
    assert aliased == {vector["id"]: vector["aliased"] for vector in vectors}


def test_pack_size_vectors_alias_only_the_run_specific_file_and_its_total() -> None:
    vectors = json.loads(VECTOR_FILE.with_name("cli_pack_size_vectors.json").read_text())
    assert vectors, "the vector file has no pack size vectors"
    actual = []
    for vector in vectors:
        run = cli_text_aliases.run_text(vector["roots"], vector["ports"])
        response = cli_text_aliases.alias_cli_response({"stdout": vector["stdout"]}, run)
        actual.append(response["stdout"])
    assert actual == [vector["aliased"] for vector in vectors]


def test_the_external_argv_vectors_alias_roots_ports_ids_and_the_account_uid_domain() -> None:
    vectors = [
        vector
        for vector in json.loads(VECTOR_FILE.read_text())["external_argv_vectors"]
        if vector["expect"] == "pass"
    ]
    assert vectors, "the vector file has no external argv pass vectors"
    aliased = {
        vector["id"]: cli_text_aliases.alias_external_argv(
            vector["calls"],
            cli_text_aliases.run_text(vector["roots"], vector["ports"]),
            account_uid=vector["account_uid"],
        )
        for vector in vectors
    }
    assert aliased == {vector["id"]: vector["aliased"] for vector in vectors}


@pytest.mark.parametrize("vector", _vectors("fail", "external_argv_vectors"))
def test_an_external_argv_vector_refuses_an_account_uid_that_is_not_a_uid(
    vector: dict[str, Any],
) -> None:
    run = cli_text_aliases.run_text(vector["roots"], vector["ports"])
    with pytest.raises(TextAliasError, match=re.escape(vector["error"])):
        cli_text_aliases.alias_external_argv(
            vector["calls"], run, account_uid=vector["account_uid"]
        )


def test_every_hold_token_the_generation_store_mints_becomes_an_order_preserving_alias(
    tmp_path: Path,
) -> None:
    expires = datetime.now(UTC) + timedelta(hours=1)
    tokens = [
        set_hold(tmp_path / f"bin-{index}", task_id="#1", session_id="probe", expires_at=expires)
        for index in range(HOLD_TOKEN_SAMPLES)
    ]
    printed = "".join(f"hold token: {token}\n" for token in [*tokens, tokens[0]])
    expected = "".join(
        f"hold token: @token:{number}@\n" for number in [*range(1, HOLD_TOKEN_SAMPLES + 1), 1]
    )
    assert cli_text_aliases.alias_texts([printed], cli_text_aliases.RunText()) == [expected]
