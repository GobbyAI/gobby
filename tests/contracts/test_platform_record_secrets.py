"""A family recording redacts the response secret fields it is given.

The platform families pass ``platform_response_secret_fields(POLICY)`` to the recording entry
points, so an API-key plaintext and a session cookie that a route answers are registered before
the answer is normalized and reach the written case only as placeholders. No daemon starts here:
the run database, the group daemon and the wire are fakes, and every other step of the
recording path is the real one. Every secret is generated at run time, and each check that
touches one is computed before its assert, so a failure prints no generated value.
"""

from __future__ import annotations

import json
import secrets
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import httpx
import pytest

from tests.contracts import (
    http_corpus,
    pilot_policy,
    pilot_replay,
    pilot_writer,
    recorder_v3,
    recorder_v3_isolation,
)
from tests.contracts.platform_secret_fields import platform_response_secret_fields
from tests.contracts.recorder_v3_redact import SecretRegistry, placeholder
from tests.contracts.recorder_v3_support import RecorderError

pytestmark = pytest.mark.unit

FAMILY = "platform_record_probe"
KEY_CASE = f"{FAMILY}_mint_key"
COOKIE_CASE = f"{FAMILY}_sign_in"
COOKIE_NAME = "gobby_session"
COOKIE_ATTRIBUTES = "HttpOnly; Path=/; SameSite=lax"
HEAD = "3" * 40
POLICY = pilot_policy.load_policy()
# No case here seeds or snapshots a table, so nothing connects to this address.
RUN = recorder_v3.RunDatabase(
    name="platform_record_probe",
    url="postgresql://127.0.0.1:1/platform_record_probe",
    base_url="postgresql://127.0.0.1:1/postgres",
)


@dataclass(frozen=True)
class _Minted:
    """The secrets the fake wire answers with, generated for one test."""

    key: str
    cookie: str


def _minted() -> _Minted:
    return _Minted(key="gobby_" + secrets.token_hex(24), cookie=secrets.token_hex(32))


def _template(name: str, path: str, **extra: Any) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": name,
        "kind": "http",
        "family": FAMILY,
        "credential": "operator",
        "request": {"method": "POST", "path": path, "query": {}, "headers": {}, "body": None},
        **extra,
        "mask": [],
    }


TEMPLATES = (
    _template(KEY_CASE, "/api/auth/keys"),
    _template(COOKIE_CASE, "/api/auth/login", credential="none", platform_http=True),
)


def _write_corpus(root: Path) -> Path:
    (root / "templates").mkdir(parents=True)
    for template in TEMPLATES:
        (root / "templates" / f"{template['name']}.json").write_text(json.dumps(template))
    manifest = {
        "schema_version": 3,
        "cases": [f"{template['name']}.json" for template in TEMPLATES],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
        "shared_families": [FAMILY],
    }
    (root / "manifest.json").write_text(json.dumps(manifest))
    return root


def _answer(case: Mapping[str, Any], minted: _Minted) -> Any:
    """The raw answer the wire gives one case: a minted key, or a sign-in that sets a cookie."""
    if case["name"] == KEY_CASE:
        response = httpx.Response(200, json={"id": "k-1", "name": "probe", "key": minted.key})
    else:
        response = httpx.Response(
            200,
            headers=[("set-cookie", f"{COOKIE_NAME}={minted.cookie}; {COOKIE_ATTRIBUTES}")],
            json={"ok": True},
        )
    return http_corpus.normalize_response({**case, "mask": []}, response)


@dataclass
class _FakeDaemon:
    """A group daemon stand-in: an address, a home and no operator credential."""

    home: Path
    http_url: str = "http://127.0.0.1:1"
    pid: int = 4243

    def operator_headers(self) -> dict[str, str]:
        return {}


def _fake_run(monkeypatch: pytest.MonkeyPatch, tmp_path: Path, minted: _Minted) -> None:
    """Replace the run database, the group daemon, the audits and the wire; keep the rest."""
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)

    @contextmanager
    def fake_daemon(
        run: object, *, run_root: Path, startup: object = None, edge: object
    ) -> Iterator[Any]:
        yield _FakeDaemon(home=home)

    @contextmanager
    def fake_database() -> Iterator[recorder_v3.RunDatabase]:
        yield RUN

    @contextmanager
    def no_audit(home: Path, log: Path) -> Iterator[None]:
        yield None

    @contextmanager
    def no_roles(run: object, case_name: str, issuers: object, *, case: object) -> Iterator[None]:
        yield None

    def no_seed(registry: object, daemon: object, run: object) -> None:
        return None

    def wire(kind: str, case: Mapping[str, Any], client: object, daemon: object, **_: Any) -> Any:
        return _answer(case, minted)

    monkeypatch.setattr(recorder_v3_isolation, "isolated_recorder_daemon", fake_daemon)
    monkeypatch.setattr(recorder_v3_isolation, "observed_writes", no_audit)
    monkeypatch.setattr(recorder_v3, "open_run_database", fake_database)
    monkeypatch.setattr(recorder_v3, "role_issuers_checked", no_roles)
    monkeypatch.setattr(recorder_v3, "_send", wire)
    monkeypatch.setattr(pilot_replay, "_seed_registry", no_seed)
    monkeypatch.setattr(pilot_replay, "_recording_head", lambda: HEAD)


def _fields() -> list[dict[str, Any]]:
    return platform_response_secret_fields(POLICY)


def _recorded(tmp_path: Path, name: str) -> tuple[dict[str, dict[str, Any]], str | None]:
    """Record one probe case with the platform fields; the cases by name, or the refusal."""
    try:
        recording = pilot_replay.record_family(
            FAMILY,
            corpus_dir=_write_corpus(tmp_path / "corpus"),
            scratch=tmp_path / "scratch",
            cases=[name],
            response_secret_fields=_fields(),
            edge=pilot_replay.FakeEdge(tmp_path / "edge"),
        )
    except (RecorderError, pilot_writer.WriteRefusedError) as error:
        return {}, f"{type(error).__name__}: {error}"
    return {entry.name: entry.case for entry in recording.cases}, None


def test_a_family_recording_redacts_the_key_plaintext_its_fields_name(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    minted = _minted()
    _fake_run(monkeypatch, tmp_path, minted)
    cases, refusal = _recorded(tmp_path, KEY_CASE)
    assert refusal is None, f"the family recording refused: {refusal}"
    case = cases[KEY_CASE]
    placed = case["response"]["body"]["key"] == placeholder("api_key")
    survives = minted.key in json.dumps(case)
    assert placed, "the minted key is not its placeholder in the recorded case"
    assert not survives, "the minted key plaintext survives in the recorded case"


def test_a_family_recording_redacts_the_session_cookie_its_fields_name(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    minted = _minted()
    _fake_run(monkeypatch, tmp_path, minted)
    cases, refusal = _recorded(tmp_path, COOKIE_CASE)
    assert refusal is None, f"the family recording refused: {refusal}"
    case = cases[COOKIE_CASE]
    expected = {
        "name": COOKIE_NAME,
        "value": placeholder("session_cookie"),
        "attributes": COOKIE_ATTRIBUTES.split("; "),
    }
    derived = case["response"].get("session_cookie") == expected
    survives = minted.cookie in json.dumps(case)
    assert derived, "the session cookie is not its redacted object in the recorded case"
    assert not survives, "the session cookie value survives in the recorded case"


def test_a_written_family_case_holds_no_key_or_cookie_plaintext(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    minted = _minted()
    _fake_run(monkeypatch, tmp_path, minted)
    out = tmp_path / "out"
    try:
        pilot_replay.record_family_to(
            FAMILY,
            out=out,
            corpus_dir=_write_corpus(tmp_path / "corpus"),
            scratch=tmp_path / "scratch",
            response_secret_fields=_fields(),
            edge=pilot_replay.FakeEdge(tmp_path / "edge"),
        )
        refusal = None
    except (RecorderError, pilot_writer.WriteRefusedError) as error:
        refusal = f"{type(error).__name__}: {error}"
    assert refusal is None, f"the family writer refused: {refusal}"
    written = {path.name: path.read_text() for path in sorted(out.glob("*.json"))}
    names = sorted(written)
    assert names == sorted(f"{template['name']}.json" for template in TEMPLATES), (
        f"the writer wrote {names}"
    )
    leaked = [name for name, text in written.items() if minted.key in text or minted.cookie in text]
    assert leaked == [], f"a written case holds a minted plaintext: {leaked}"
    placed = (
        placeholder("api_key") in written[f"{KEY_CASE}.json"]
        and placeholder("session_cookie") in written[f"{COOKIE_CASE}.json"]
    )
    assert placed, "a written case lacks the placeholder of its secret field"


def test_a_template_recording_redacts_the_fields_it_is_given(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    minted = _minted()
    _fake_run(monkeypatch, tmp_path, minted)
    registry = SecretRegistry()
    case = recorder_v3.record_template(
        RUN,
        _FakeDaemon(home=tmp_path / "run" / ".gobby-home"),
        TEMPLATES[0],
        operator={},
        scratch=tmp_path / "scratch",
        registry=registry,
        response_secret_fields=_fields(),
    )
    placed = case["response"]["body"]["key"] == placeholder("api_key")
    survives = minted.key in json.dumps(case)
    assert placed, "the minted key is not its placeholder in the recorded template"
    assert not survives, "the minted key plaintext survives in the recorded template"
    registered = {entry.kind for entry in registry.entries()}
    assert "api_key" in registered, "the minted key is not in the run registry"


def test_the_recorder_cli_family_run_passes_the_platform_response_secret_fields(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # A CLI re-recording of a platform family that mints a key or a cookie must redact it the way
    # the replay path does, or the writer refuses the case.
    given: list[Any] = []

    class _Edge:
        def __init__(self, root: Path) -> None:
            self.root = root

        def start(self) -> None:
            return None

        def stop(self) -> None:
            return None

    def capture(family: str, **kwargs: Any) -> None:
        given.append((family, kwargs.get("cases"), kwargs.get("response_secret_fields")))

    monkeypatch.setattr(recorder_v3.tempfile, "mkdtemp", lambda prefix: str(tmp_path / "run"))
    monkeypatch.setattr(recorder_v3, "FakeEdge", _Edge)
    monkeypatch.setattr(recorder_v3.pilot_replay, "record_family_to", capture)
    code = recorder_v3.main(["--family", FAMILY, "--cases", KEY_CASE, "--out", str(tmp_path)])
    expected = platform_response_secret_fields(pilot_policy.load_policy())
    assert (code, given) == (0, [(FAMILY, [KEY_CASE], expected)]), (
        f"the CLI family run answered {code} and called the family writer with {given}"
    )
