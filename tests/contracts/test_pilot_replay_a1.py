"""Replay target for the A1 runtime, config and publisher families, group by group."""

from __future__ import annotations

import copy
import json
import os
from collections.abc import Iterator, Mapping
from pathlib import Path
from typing import Any

import psycopg
import pytest
from psycopg.conninfo import conninfo_to_dict

from gobby.storage.schema_contract import expected_schema_identity
from tests.contracts import pilot_family, pilot_policy, pilot_replay
from tests.contracts.recorder_v3_redact import SecretRegistry

FAMILIES = ("a1_runtime", "a1_config", "a1_publisher")
CASES = {str(case["name"]): case for case in pilot_family.family_cases(*FAMILIES)}
POLICY = pilot_policy.load_policy()
CONFIG_REPLAY_WAIVERS = json.loads(
    Path(__file__).with_name("a1_config_replay_waivers.json").read_text(encoding="utf-8")
)
# The one parameter while no case is recorded, so the replay test fails rather than skipping.
NO_CASE = "no_recorded_case"
# The schema identity members that every new migration moves; the others compare as recorded.
MIGRATED_MEMBERS = ("latest_version", "latest_checksum", "assets_root_hash")
# The port of the recording's hub, as the recorded grant DSNs hold it.
RECORDED_PORT = " port=60892"
PORT_REFUSAL = "DATABASE_URL must name exactly one hub port"


def _recorded_grant(case: Mapping[str, Any]) -> dict[str, Any]:
    """The grant that ``case`` records; empty when it records none."""
    body = (case.get("response") or {}).get("body")
    grant = body.get("grant") if isinstance(body, dict) else None
    return grant if isinstance(grant, dict) else {}


def _recorded_identity(case: Mapping[str, Any]) -> dict[str, Any] | None:
    """The schema identity of the grant that ``case`` records, if it records one."""
    return _recorded_grant(case).get("schema_identity")


def _recorded_dsn(case: Mapping[str, Any]) -> str | None:
    """The hub DSN of the grant that ``case`` records, if it records one."""
    postgres = (_recorded_grant(case).get("capabilities") or {}).get("postgres") or {}
    return postgres.get("dsn")


IDENTITY_CASES = [name for name, case in CASES.items() if _recorded_identity(case) is not None]
DSN_CASES = [name for name, case in CASES.items() if _recorded_dsn(case) is not None]


def _with_checkout_identity(case: dict[str, Any]) -> dict[str, Any]:
    """``case``, expecting the migrated identity members of the checkout under test."""
    if _recorded_identity(case) is None:
        return case
    case = copy.deepcopy(case)
    checkout = expected_schema_identity()
    case["response"]["body"]["grant"]["schema_identity"].update(
        {member: checkout[member] for member in MIGRATED_MEMBERS}
    )
    return case


def _run_hub_port() -> str:
    """The port of the run's hub. No failure may quote ``DATABASE_URL`` or the parser's message."""
    try:
        port = str(conninfo_to_dict(os.environ["DATABASE_URL"]).get("port"))
    except psycopg.ProgrammingError:
        port = ""
    if not port.isdecimal():
        raise ValueError(PORT_REFUSAL)
    return port


def _with_run_hub_port(case: dict[str, Any]) -> dict[str, Any]:
    """``case``, expecting the port of the run's hub in the DSN of the grant it records.

    The twin of ``compare`` in crates/gdaemon/tests/a1_native_replay.rs.
    """
    before, token, after = (_recorded_dsn(case) or "").partition(RECORDED_PORT)
    if not os.environ.get("DATABASE_URL") or not token or after[:1] not in ("", " "):
        return case
    case = copy.deepcopy(case)
    postgres = case["response"]["body"]["grant"]["capabilities"]["postgres"]
    postgres["dsn"] = f"{before} port={_run_hub_port()}{after}"
    return case


def _with_native_config_answer(case: dict[str, Any]) -> dict[str, Any]:
    waiver = CONFIG_REPLAY_WAIVERS.get(case["name"])
    if waiver is None:
        return case

    case = copy.deepcopy(case)
    response = case["response"]
    if "recorded_yaml" in waiver:
        content = response["body"]["content"]
        recorded = waiver["recorded_yaml"]
        assert content.count(recorded) == 1, f"{case['name']} export recording changed"
        response["body"]["content"] = content.replace(recorded, waiver["native_yaml"], 1)
        return case

    if "detail" in waiver:
        response["body"]["detail"] = waiver["detail"]
        return case

    if "message" in waiver:
        response["body"]["error"]["message"] = waiver["message"]
        return case

    response["status"] = waiver["status"]
    response["body"] = {"error": waiver["error"]}
    # Keep observing the same DB rows and require no mutation from a refusal.
    for delta in case["db_delta"]:
        delta["recorded"] = {"added": [], "removed": [], "changed": []}
    return case


def _replay(case: dict[str, Any], daemon: pilot_replay.CaseDaemon) -> None:
    pilot_replay.replay_case(
        _with_run_hub_port(_with_checkout_identity(_with_native_config_answer(case))),
        daemon=daemon,
        after_pass_observation=POLICY["after_pass_observation"],
        response_secret_fields=POLICY["RESPONSE_SECRET_FIELDS"],
    )


class _IdentityDaemon:
    """Answers a case as recorded, with ``identity`` as its grant's schema identity."""

    def __init__(self, identity: Mapping[str, Any], run_home: Path) -> None:
        self.identity = dict(identity)
        self.run_home = run_home
        self.registry = SecretRegistry()

    def send(self, case: Mapping[str, Any]) -> Any:
        response = copy.deepcopy(case["response"])
        response["body"]["grant"]["schema_identity"] = self.identity
        return response

    def run_case(self, case: Mapping[str, Any], **_policy: Any) -> pilot_replay.Collected:
        return pilot_replay.Collected(
            response=self.send(case),
            db_delta=[entry.get("recorded") for entry in case.get("db_delta", []) or []],
            side_effects=[entry.get("recorded") for entry in case.get("side_effects", []) or []],
        )


@pytest.fixture(scope="module")
def groups(tmp_path_factory: pytest.TempPathFactory) -> Iterator[pilot_replay.ReplayGroups]:
    replay = pilot_replay.ReplayGroups(FAMILIES, scratch=tmp_path_factory.mktemp("replay"))
    try:
        yield replay
    finally:
        replay.close()


def test_replay_has_cases() -> None:
    present = {str(case["family"]) for case in CASES.values()}
    missing = [family for family in FAMILIES if family not in present]
    assert not missing, f"these families have no recorded case to replay: {missing}"
    config_cases = {name for name, case in CASES.items() if case["family"] == "a1_config"}
    assert CONFIG_REPLAY_WAIVERS.keys() <= config_cases


@pytest.mark.parametrize("name", list(CASES) or [NO_CASE])
def test_replay_case(name: str, groups: pilot_replay.ReplayGroups) -> None:
    assert name in CASES, "the A1 families have no recorded case to replay"
    case = CASES[name]
    heads = [tag for tag in case.get("tags", []) if str(tag).startswith("head:")]
    assert len(heads) == 1, f"{name} carries no single recording head to replay against"
    _replay(case, groups.daemon_for(case))


def test_some_case_records_a_schema_identity() -> None:
    assert IDENTITY_CASES, "no A1 case records a grant's schema identity"


def _refusal(name: str, identity: Mapping[str, Any], run_home: Path) -> str:
    """Why the replay of ``name`` refuses a daemon with ``identity``; empty when it passes."""
    try:
        _replay(CASES[name], _IdentityDaemon(identity, run_home))
    except pilot_replay.ReplayMismatchError as error:
        return str(error)
    return ""


@pytest.mark.parametrize("name", IDENTITY_CASES)
def test_replay_accepts_this_checkouts_identity(name: str, tmp_path: Path) -> None:
    assert _refusal(name, expected_schema_identity(), tmp_path) == ""


@pytest.mark.parametrize("member", sorted(expected_schema_identity()))
@pytest.mark.parametrize("name", IDENTITY_CASES)
def test_replay_refuses_another_identity(name: str, member: str, tmp_path: Path) -> None:
    identity = expected_schema_identity()
    value = identity[member]
    identity[member] = value + 1 if isinstance(value, int) else "0" * len(value)
    pointer = f"/body/grant/schema_identity/{member}"
    assert _refusal(name, identity, tmp_path).endswith(f"the answer differs at {[pointer]}")


RUN_PORT = " port=61234"
DSN_POINTER = "/body/grant/capabilities/postgres/dsn"


class _DsnDaemon(_IdentityDaemon):
    """Answers a case as recorded, with this checkout's identity and ``dsn`` as its hub DSN."""

    def __init__(self, dsn: str, run_home: Path) -> None:
        super().__init__(expected_schema_identity(), run_home)
        self.dsn = dsn

    def send(self, case: Mapping[str, Any]) -> Any:
        response = super().send(case)
        response["body"]["grant"]["capabilities"]["postgres"]["dsn"] = self.dsn
        return response


def _dsn_refusal(name: str, old: str, new: str, run_home: Path) -> str:
    """Why the replay of ``name`` refuses its recorded DSN with ``old`` replaced by ``new``."""
    dsn = _recorded_dsn(CASES[name])
    assert dsn is not None and dsn.count(old) == 1, f"{name} records no single {old!r}"
    try:
        _replay(CASES[name], _DsnDaemon(dsn.replace(old, new), run_home))
    except pilot_replay.ReplayMismatchError as error:
        return str(error)
    return ""


@pytest.fixture
def run_hub(monkeypatch: pytest.MonkeyPatch) -> None:
    """A run whose hub listens on another port than the recording's."""
    monkeypatch.setenv("DATABASE_URL", "postgresql://run@127.0.0.1:61234/run")


def test_some_case_records_a_hub_dsn() -> None:
    assert DSN_CASES, "no A1 case records a grant's hub DSN"


@pytest.mark.usefixtures("run_hub")
@pytest.mark.parametrize("name", DSN_CASES)
def test_replay_accepts_the_run_hubs_port(name: str, tmp_path: Path) -> None:
    assert _dsn_refusal(name, RECORDED_PORT, RUN_PORT, tmp_path) == ""


@pytest.mark.usefixtures("run_hub")
@pytest.mark.parametrize(
    ("old", "new"),
    [
        pytest.param(RECORDED_PORT, RECORDED_PORT, id="recorded-port"),
        pytest.param(
            f"host=127.0.0.1{RECORDED_PORT}", f"host=127.0.0.2{RUN_PORT}", id="another-host"
        ),
    ],
)
@pytest.mark.parametrize("name", DSN_CASES)
def test_replay_refuses_another_hub(name: str, old: str, new: str, tmp_path: Path) -> None:
    refusal = _dsn_refusal(name, old, new, tmp_path)
    assert refusal.endswith(f"the answer differs at {[DSN_POINTER]}")


@pytest.mark.parametrize("name", DSN_CASES)
def test_replay_keeps_the_recorded_port_without_a_run_hub(
    name: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.delenv("DATABASE_URL", raising=False)
    assert _dsn_refusal(name, RECORDED_PORT, RECORDED_PORT, tmp_path) == ""


@pytest.mark.parametrize(
    "url",
    [
        pytest.param("postgresql://run@127.0.0.1/run", id="no-port"),
        pytest.param("postgresql://run@127.0.0.1:1,127.0.0.1:2/run", id="two-ports"),
        pytest.param("run hub", id="unparseable"),
    ],
)
def test_replay_refuses_a_run_url_without_one_port(
    url: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("DATABASE_URL", url)
    with pytest.raises(ValueError) as raised:
        _dsn_refusal(DSN_CASES[0], RECORDED_PORT, RECORDED_PORT, tmp_path)
    assert str(raised.value) == PORT_REFUSAL
    assert raised.value.__context__ is None, "the parser's message can quote the URL"
