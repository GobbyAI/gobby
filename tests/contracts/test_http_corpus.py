"""Record and replay the HTTP contract corpus against the front-door e2e daemon."""

from __future__ import annotations

import contextlib
import copy
import json
import os
import re
from pathlib import Path
from typing import Any

import httpx
import psutil
import pytest

from gobby.runtime_grants.handshake import encode_grant_header
from gobby.worker.channel import WORKER_MARKER_ENV
from scripts.parity_waivers import (
    DIFF,
    NATIVE_EXTENSION,
    PASSED,
    WAIVED,
    Waiver,
    WaiverError,
    surface_matches,
)
from tests._timing import wait_for_condition
from tests.contracts import http_corpus
from tests.e2e import conftest as e2e_fixtures
from tests.e2e import test_runtime_boundary as boundary_fixtures
from tests.e2e.conftest import daemon_auth_headers, daemon_token
from tests.e2e.test_runtime_boundary import E2E_MACHINE_ID, BoundaryHarness, _seed_identity_rows

daemon_instance = e2e_fixtures.daemon_instance
e2e_config = e2e_fixtures.e2e_config
e2e_home_dir = e2e_fixtures.e2e_home_dir
e2e_project_dir = e2e_fixtures.e2e_project_dir
boundary = boundary_fixtures.boundary

RECORD_ENV = "GOBBY_RECORD_HTTP_CONTRACTS"
# A deployment token is 16 hex digits; a repeated digit keeps secret scanners quiet.
SYNTHETIC_DEPLOYMENT_TOKEN = "f" * 16
PYTHON_CASES = http_corpus.load_cases()
# The object Rust mode adds to the recorded health body (docs/contracts/worker-protocol.md, the
# admission report).
RUST_MODE_HEALTH = {
    "admission": {
        "generation": 1,
        "state": "open",
        "failing_slot": None,
        "incomplete_generations": 0,
        "opened_worker_live": True,
    },
    "degraded": [],
    "periodic": {
        "withheld": {
            "code-index-maintenance": "withheld:not_built",
            "provider-capability-refresh": "withheld:not_built",
            "session-kg": "withheld:not_built",
        },
        "missing_owners": [],
    },
}


@pytest.fixture
def e2e_pre_daemon_setup(postgres_db: Any, postgres_schema: str) -> None:
    """Admit the e2e machine for the operator so the handshake can issue a grant."""
    from tests.fixtures.postgres import (
        TEST_USER_EMAIL,
        TEST_USER_ID,
        TEST_USER_NAME,
        TEST_USER_PASSWORD_HASH,
    )

    if not postgres_schema.replace("_", "").isalnum():
        raise RuntimeError(f"refusing to GRANT on unexpected schema {postgres_schema!r}")
    postgres_db.execute(f"GRANT USAGE ON SCHEMA {postgres_schema} TO gobby_gcode_capability")
    postgres_db.execute(
        "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA "
        f"{postgres_schema} TO gobby_gcode_capability"
    )
    postgres_db.execute(
        """
        INSERT INTO users (id, email, name, password_hash)
        VALUES (%s, %s, %s, %s)
        ON CONFLICT (id) DO NOTHING
        """,
        (TEST_USER_ID, TEST_USER_EMAIL, TEST_USER_NAME, TEST_USER_PASSWORD_HASH),
    )
    _seed_identity_rows(postgres_db, E2E_MACHINE_ID, TEST_USER_ID)


def _runs_rust_runner(harness: BoundaryHarness) -> bool:
    """Whether gdaemon marked the worker it started, which it does only in Rust mode.

    The worker is the one child that runs the fixture's backend command. An absent, ambiguous or
    unreadable worker fails the test, so an unknown mode never counts as Python mode.
    """
    backend = json.loads(harness.daemon.env["GOBBY_BACKEND_COMMAND"])
    workers = []
    for child in psutil.Process(harness.daemon.process.pid).children():
        # A child that ends during the scan is not the worker, or the count below fails.
        with contextlib.suppress(psutil.NoSuchProcess):
            if child.cmdline()[1:] == backend[1:]:
                workers.append(child)
    assert len(workers) == 1, f"expected one worker, found {len(workers)}"
    environment = workers[0].environ()
    # gdaemon sets this one in both modes, so its absence means the environment was not readable.
    assert "GOBBY_SUPERVISOR_FD" in environment, "the worker's environment is not readable"
    return WORKER_MARKER_ENV in environment


def _credentials(harness: BoundaryHarness) -> dict[str, dict[str, str]]:
    return {
        "operator": daemon_auth_headers(harness.home),
        "grant": harness.grant_headers(),
    }


def _client(harness: BoundaryHarness) -> httpx.Client:
    """An unauthenticated client; each case's credential recipe supplies its headers."""
    return httpx.Client(base_url=harness.daemon.http_url, timeout=10.0)


def _periodic_schedule_reported(client: httpx.Client) -> bool:
    # The fixture disables code indexing. Its withheld row appears after schedule admission.
    periodic = client.get("/api/health").json()["gdaemon"]["periodic"]
    return (
        isinstance(periodic, dict)
        and periodic["withheld"].get("code-index-maintenance") == "withheld:not_built"
    )


def _write_corpus(
    root: Path,
    *,
    version: int,
    families: dict[str, dict[str, str]],
    cases: list[dict[str, Any]],
) -> None:
    manifest = {
        "schema_version": version,
        "cases": [f"{case['name']}.json" for case in cases],
        "families": families,
    }
    (root / http_corpus.MANIFEST_NAME).write_text(json.dumps(manifest))
    for case in cases:
        (root / f"{case['name']}.json").write_text(json.dumps(case))


def _synthetic_case(
    name: str, family: str, version: int = 1, backend: str = "up"
) -> dict[str, Any]:
    return {
        "schema_version": version,
        "name": name,
        "family": family,
        "backend": backend,
        "credential": "none",
        "request": {"method": "GET", "path": "/", "query": {}, "headers": {}, "body": None},
        "response": {"status": 200, "headers": {}, "body": None},
        "mask": [],
    }


SYNTHETIC_FAMILIES = {
    "health": {"parity": "native", "origin": "python"},
    "front_door": {"parity": "native", "origin": "gdaemon"},
}


@pytest.mark.unit
def test_loader_rejects_stale_schema_version(tmp_path: Path) -> None:
    _write_corpus(
        tmp_path,
        version=2,
        families=SYNTHETIC_FAMILIES,
        cases=[_synthetic_case("health_ok", "health", version=1)],
    )
    with pytest.raises(http_corpus.CorpusError, match="schema_version 1 differs from manifest 2"):
        http_corpus.load_cases(tmp_path)


@pytest.mark.unit
def test_loader_rejects_missing_or_invalid_backend(tmp_path: Path) -> None:
    good = tmp_path / "good"
    good.mkdir()
    _write_corpus(
        good,
        version=2,
        families=SYNTHETIC_FAMILIES,
        cases=[
            _synthetic_case("health_ok", "health", version=2),
            _synthetic_case("health_backend_down", "health", version=2, backend="down"),
            _synthetic_case("front_door_backend_down", "front_door", version=2, backend="down"),
            _synthetic_case("front_door_up", "front_door", version=2),
        ],
    )
    assert [case["name"] for case in http_corpus.load_cases(good)] == ["health_ok"]

    missing = _synthetic_case("health_missing", "health", version=2)
    del missing["backend"]
    invalid = [_synthetic_case("health_sideways", "health", version=2, backend="sideways")]
    for label, value in (("null", None), ("number", 0), ("list", []), ("object", {})):
        case = _synthetic_case(f"health_{label}", "health", version=2)
        case["backend"] = value
        invalid.append(case)
    for case in (missing, *invalid):
        bad = tmp_path / case["name"]
        bad.mkdir()
        _write_corpus(bad, version=2, families=SYNTHETIC_FAMILIES, cases=[case])
        with pytest.raises(http_corpus.CorpusError, match=rf"^{case['name']}\.json: backend"):
            http_corpus.load_cases(bad)


@pytest.mark.unit
def test_mask_vector_matches_expected() -> None:
    vector = json.loads((http_corpus.CORPUS_DIR / "mask_vector.json").read_text())
    assert vector, "mask vector has no entries"
    for entry in vector:
        document = http_corpus.redact_secrets(entry["input"])
        assert http_corpus.apply_masks(document, entry["mask"]) == entry["expected"], entry


def _source_literal(source: str, pattern: str) -> str:
    match = re.search(pattern, source)
    assert match, f"source literal not found: {pattern}"
    return match[1]


@pytest.mark.unit
def test_runtime_handshake_identity_pins_source_assets() -> None:
    # Replay masks schema_identity because the answering gdaemon's build decides it.
    # The committed values are pinned to this tree's gcore migration assets instead.
    source = (Path(__file__).resolve().parents[2] / "crates/gcore/src/schema/assets.rs").read_text()
    migrations = source[source.index("pub(crate) const MIGRATIONS") :]
    migrations = migrations[: migrations.index("\n];")]
    latest_version, latest_checksum = re.findall(
        r'version: (\d+),\s*filename: "[^"]+",\s*checksum: "([0-9a-f]{64})"', migrations
    )[-1]
    pinned = {
        "runner_protocol": int(_source_literal(source, r"RUNNER_PROTOCOL_VERSION: u32 = (\d+)")),
        "baseline_version": int(_source_literal(source, r"BASELINE_VERSION: i32 = (\d+)")),
        "baseline_checksum": _source_literal(
            source, r'BASELINE_CHECKSUM: &str =\s*"([0-9a-f]{64})"'
        ),
        "latest_version": int(latest_version),
        "latest_checksum": latest_checksum,
    }
    case = json.loads((http_corpus.CORPUS_DIR / "runtime_handshake.json").read_text())
    identity = case["response"]["body"]["grant"]["schema_identity"]
    assert {key: identity[key] for key in pinned} == pinned


@pytest.mark.unit
def test_manifest_contract() -> None:
    manifest = http_corpus.load_manifest()
    assert manifest["schema_version"] == 2
    assert manifest["families"]["runtime_challenge"] == {
        "parity": "native",
        "origin": "gdaemon",
    }
    families = manifest["families"]
    assert families
    for name, family in families.items():
        assert family["parity"] in http_corpus.PARITY_VALUES, name
        assert family["origin"] in http_corpus.ORIGIN_VALUES, name
    assert manifest["cases"]
    for file_name in manifest["cases"]:
        case_path = http_corpus.CORPUS_DIR / file_name
        assert case_path.is_file(), file_name
        case = json.loads(case_path.read_text())
        assert case["family"] in families, file_name
        assert case["backend"] in http_corpus.BACKEND_VALUES, file_name
        assert case["credential"] in http_corpus.CREDENTIALS, file_name
        assert case["name"] == case_path.stem, file_name


def _synthetic_grant_body() -> dict[str, Any]:
    return {
        "grant": {
            "version": 2,
            "config_revision": 7,
            "deployment": {"token": SYNTHETIC_DEPLOYMENT_TOKEN, "fencing_epoch": 3},
            "capabilities": {
                "postgres": {
                    "mode": "direct",
                    "dsn": "postgresql://role:secret@127.0.0.1:5432/gobby",
                    "role_name": "gobby_grant_role",
                    "credential_generation": 1,
                    "valid_until": 1700000000,
                },
                "falkordb": {"mode": "direct", "host": "127.0.0.1", "port": 6379, "password": "fk"},
                "qdrant": {"mode": "direct", "url": "http://127.0.0.1:6333", "api_key": "qd"},
            },
            "issued_at": 1699990000,
            "expires_at": 1700000000,
            "payload_checksum": "sha256:abc",
            "signature": "ed25519:def",
        },
        "deployment_token": SYNTHETIC_DEPLOYMENT_TOKEN,
        "fencing_epoch": 3,
    }


@pytest.mark.unit
def test_secret_redaction_is_unconditional(tmp_path: Path) -> None:
    body = _synthetic_grant_body()
    secrets = (
        "postgresql://role:secret@127.0.0.1:5432/gobby",
        '"fk"',
        '"qd"',
        SYNTHETIC_DEPLOYMENT_TOKEN,
        "sha256:abc",
        "ed25519:def",
    )
    case = _synthetic_case("runtime_handshake", "runtime_handshake")
    case["response"] = {"status": 200, "headers": {}, "body": body}
    recordings = []
    for attempt in range(2):
        out = tmp_path / f"recording-{attempt}.json"
        out.write_bytes(http_corpus.case_bytes(http_corpus.normalize_case(case)))
        recordings.append(out.read_text())
    assert recordings[0] == recordings[1]
    for secret in secrets:
        assert secret not in recordings[0], secret

    redacted = json.loads(recordings[0])["response"]["body"]
    grant = redacted["grant"]
    assert redacted["deployment_token"] == http_corpus.SECRET
    assert redacted["fencing_epoch"] == 3
    assert grant["deployment"] == {"token": http_corpus.SECRET, "fencing_epoch": 3}
    assert grant["capabilities"]["postgres"] == {
        "mode": "direct",
        "dsn": http_corpus.SECRET,
        "role_name": "gobby_grant_role",
        "credential_generation": 1,
        "valid_until": 1700000000,
    }
    assert grant["capabilities"]["falkordb"]["password"] == http_corpus.SECRET
    assert grant["capabilities"]["falkordb"]["port"] == 6379
    assert grant["capabilities"]["qdrant"]["api_key"] == http_corpus.SECRET
    assert grant["payload_checksum"] == http_corpus.SECRET
    assert grant["signature"] == http_corpus.SECRET
    assert grant["config_revision"] == 7


@pytest.mark.e2e
def test_recorder_is_deterministic(boundary: BoundaryHarness, tmp_path: Path) -> None:
    credentials = _credentials(boundary)
    with _client(boundary) as client:
        first = http_corpus.record_cases(client, PYTHON_CASES, tmp_path / "a", **credentials)
        second = http_corpus.record_cases(client, PYTHON_CASES, tmp_path / "b", **credentials)
    forbidden = (
        daemon_token(boundary.home),
        encode_grant_header(boundary.grant),
        boundary.grant.deployment.token,
    )
    for left, right in zip(first, second, strict=True):
        assert left.read_bytes() == right.read_bytes(), left.name
        text = left.read_text()
        for value in forbidden:
            assert value not in text, left.name


@pytest.mark.unit
@pytest.mark.parametrize("native_extension", [False, True])
def test_recording_preserves_waiver_contract(tmp_path: Path, native_extension: bool) -> None:
    case = _synthetic_case("waiver_recording", "health", version=2)
    waiver_id = "health.api.native-extension" if native_extension else "health.api.validation"
    native = {"status": 422, "headers": {}, "body": None}
    case.update(waiver=waiver_id, native_response=native)
    if native_extension:
        del case["response"]
    original = copy.deepcopy(case)
    with httpx.Client(
        base_url="http://corpus.test",
        transport=httpx.MockTransport(lambda request: httpx.Response(201, json={"captured": True})),
    ) as client:
        paths = http_corpus.record_cases(client, [case], tmp_path, operator={}, grant={})
    recorded = json.loads(paths[0].read_text())
    assert recorded["waiver"] == waiver_id
    assert recorded["native_response"] == native
    if native_extension:
        assert "response" not in recorded
    else:
        assert recorded["response"]["status"] == 201
        assert recorded["response"]["body"] == {"captured": True}
    result = http_corpus.classify_replay(
        recorded, native, {waiver_id: _waiver("HTTP GET /", waiver_id)}
    )
    assert result == http_corpus.ReplayResult(
        outcome=NATIVE_EXTENSION if native_extension else WAIVED,
        waiver=waiver_id,
        decision="#24963",
    )
    assert case == original


@pytest.mark.unit
@pytest.mark.parametrize("origin", ["python", "gdaemon"])
def test_python_loader_excludes_native_extension_cases(tmp_path: Path, origin: str) -> None:
    case = _synthetic_case("native_only", "native_only", version=2)
    case.update(waiver="runtime.native-only.native-extension", native_response=case.pop("response"))
    _write_corpus(
        tmp_path,
        version=2,
        families={"native_only": {"origin": origin, "parity": "native"}},
        cases=[case],
    )
    if origin == "python":
        with pytest.raises(http_corpus.CorpusError, match="native-extension.*gdaemon"):
            http_corpus.load_cases(tmp_path)
    else:
        assert http_corpus.load_cases(tmp_path) == []


@pytest.mark.e2e
def test_case_replays_equal(boundary: BoundaryHarness) -> None:
    # Stateful cases must share a daemon: hooks_execute_replay depends on the
    # processed envelope written by hooks_execute_ok earlier in manifest order.
    waivers = http_corpus.load_replay_waivers()
    with _client(boundary) as client:
        rust_runner = _runs_rust_runner(boundary)
        if rust_runner:
            wait_for_condition(
                lambda: _periodic_schedule_reported(client),
                timeout=60.0,
                interval=0.1,
                description="the Rust periodic schedule to be reported",
            )
        for case in PYTHON_CASES:
            result, actual = http_corpus.replay_case(
                client, case, waivers=waivers, **_credentials(boundary)
            )
            if case["name"] == "health_ok" and rust_runner:
                # Compared as JSON text, because Python's == takes 1 and 1.0 for true.
                added = json.dumps(actual["body"].pop("gdaemon", None), sort_keys=True)
                assert added == json.dumps(RUST_MODE_HEALTH, sort_keys=True)
                result = http_corpus.classify_replay(http_corpus.replay_view(case), actual, waivers)
            assert result.outcome in (PASSED, WAIVED), case["name"]
            if result.outcome == WAIVED:
                assert result.waiver and result.decision, case["name"]
                print(f"{case['name']}: {WAIVED} waiver={result.waiver} decision={result.decision}")
            if case["name"] == "hooks_execute_replay":
                # Codex Interrupt freshly serializes to {}, unlike the stored
                # Claude Notification response. A fresh ID proves that the
                # same request cannot produce this replay response by execution.
                fresh = copy.deepcopy(case)
                fresh["request"]["headers"]["X-Gobby-Envelope-Id"] += "-fresh-control"
                response = http_corpus.send_case(client, fresh, **_credentials(boundary))
                assert response.status_code == 200
                assert response.json() == {}
                assert response.json() != actual["body"]


@pytest.mark.e2e
@pytest.mark.parametrize("drift", [False, True])
def test_manifest_loop_reports_waivers_and_rejects_native_drift(
    boundary: BoundaryHarness,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    drift: bool,
) -> None:
    health = copy.deepcopy(next(case for case in PYTHON_CASES if case["name"] == "health_ok"))
    with _client(boundary) as client:
        native = http_corpus.normalize_response(
            health, http_corpus.send_case(client, health, **_credentials(boundary))
        )
    health.update(name="health_waived", waiver="health.api.live-contract", native_response=native)
    health["response"]["status"] = 599  # Matching Python cannot accidentally satisfy this case.
    if drift:
        health["native_response"]["status"] = 598
    _write_corpus(
        tmp_path,
        version=2,
        families={"health": {"origin": "python", "parity": "native"}},
        cases=[health],
    )
    waiver_path = tmp_path / "parity-waivers.json"
    waiver_path.write_text(
        json.dumps(
            {
                "schema_version": 1,
                "waivers": [
                    {
                        "id": "health.api.live-contract",
                        "surface": "HTTP GET /api/health",
                        "behaviour": "Health answers the native contract.",
                        "decision": "#24963",
                        "replacement": "Native health response.",
                    }
                ],
            }
        )
    )
    waivers = http_corpus.load_replay_waivers(waiver_path)
    monkeypatch.setattr(
        "tests.contracts.test_http_corpus.PYTHON_CASES", http_corpus.load_cases(tmp_path)
    )
    monkeypatch.setattr(http_corpus, "load_replay_waivers", lambda: waivers)
    if drift:
        with pytest.raises(AssertionError, match="health_waived"):
            test_case_replays_equal(boundary)
    else:
        test_case_replays_equal(boundary)
        report = capsys.readouterr().out
        assert "Waived" in report
        assert "health.api.live-contract" in report
        assert "#24963" in report


@pytest.mark.e2e
def test_waived_replay_classifies_against_native_contract(
    boundary: BoundaryHarness, tmp_path: Path
) -> None:
    # The live boundary answers health with the Python-proxied body, so the native contract
    # is that live answer: a matching contract waives, and a drifted one diverges.
    health = next(case for case in PYTHON_CASES if case["name"] == "health_ok")
    manifest = tmp_path / "parity-waivers.json"
    manifest.write_text(
        json.dumps(
            {
                "schema_version": 1,
                "waivers": [
                    {
                        "id": "health.api.live-contract",
                        "surface": "HTTP GET /api/health",
                        "behaviour": "Health answers the live native contract.",
                        "decision": "#24963",
                        "replacement": "Native health response.",
                    }
                ],
            }
        )
    )
    waivers = http_corpus.load_replay_waivers(manifest)
    with _client(boundary) as client:
        live = http_corpus.normalize_response(
            health, http_corpus.send_case(client, health, **_credentials(boundary))
        )
        waived = {
            **copy.deepcopy(health),
            "name": "health_waived",
            "waiver": "health.api.live-contract",
            "native_response": live,
        }
        drifted = {**waived, "name": "health_drifted", "native_response": {**live, "status": 599}}
        result, _ = http_corpus.replay_case(
            client, waived, waivers=waivers, **_credentials(boundary)
        )
        assert result == http_corpus.ReplayResult(
            outcome=WAIVED, waiver="health.api.live-contract", decision="#24963"
        )
        result, _ = http_corpus.replay_case(
            client, drifted, waivers=waivers, **_credentials(boundary)
        )
        assert result.outcome == DIFF


PATCH_JOB = "HTTP PATCH /api/cron/jobs/{job_id}"
NATIVE_ONLY = "HTTP GET /api/native-only"
BEHAVIOUR_ID = "cron.patch-job.validation-500"
NATIVE_ID = "runtime.native-only.native-extension"
JSON_RESPONSE = {"status": 422, "headers": {}, "body": None}


def _waiver(surface: str, waiver_id: str) -> Waiver:
    return Waiver(
        id=waiver_id,
        surface=surface,
        behaviour="Rejects an invalid body.",
        decision="#24963",
        replacement="Native 422.",
    )


def _waived_case(
    method: str, path: str, waiver_id: str, *, native: dict[str, Any], python: bool = True
) -> dict[str, Any]:
    case: dict[str, Any] = {
        "schema_version": 2,
        "name": "waived_probe",
        "family": "cron",
        "backend": "up",
        "credential": "none",
        "request": {"method": method, "path": path, "query": {}, "headers": {}, "body": None},
        "mask": [],
        "waiver": waiver_id,
        "native_response": native,
    }
    if python:
        case["response"] = JSON_RESPONSE
    return case


def test_surface_matches_method_and_route_template() -> None:
    assert surface_matches(PATCH_JOB, "PATCH", "/api/cron/jobs/job-1")
    assert not surface_matches(PATCH_JOB, "GET", "/api/cron/jobs/job-1")
    assert not surface_matches(PATCH_JOB, "PATCH", "/api/other/job-1")
    assert not surface_matches(PATCH_JOB, "PATCH", "/api/cron/jobs/")
    assert not surface_matches(PATCH_JOB, "PATCH", "/api/cron/jobs/job-1/extra")
    assert not surface_matches("CLI gobby cron", "PATCH", "/api/cron/jobs/job-1")


def test_waiver_binds_to_the_case_surface() -> None:
    waivers = {BEHAVIOUR_ID: _waiver(PATCH_JOB, BEHAVIOUR_ID)}
    native = JSON_RESPONSE
    with pytest.raises(WaiverError, match="is not waiver"):
        http_corpus.classify_replay(
            _waived_case("GET", "/api/other", BEHAVIOUR_ID, native=native), native, waivers
        )
    with pytest.raises(WaiverError, match="is not waiver"):
        http_corpus.classify_replay(
            _waived_case("PATCH", "/api/other/job-1", BEHAVIOUR_ID, native=native),
            native,
            waivers,
        )
    result = http_corpus.classify_replay(
        _waived_case("PATCH", "/api/cron/jobs/job-1", BEHAVIOUR_ID, native=native),
        native,
        waivers,
    )
    assert result == http_corpus.ReplayResult(
        outcome=WAIVED, waiver=BEHAVIOUR_ID, decision="#24963"
    )


def test_behaviour_waiver_diverges_from_its_native_contract() -> None:
    waivers = {BEHAVIOUR_ID: _waiver(PATCH_JOB, BEHAVIOUR_ID)}
    case = _waived_case("PATCH", "/api/cron/jobs/job-1", BEHAVIOUR_ID, native=JSON_RESPONSE)
    drifted = {**JSON_RESPONSE, "status": 500}
    assert http_corpus.classify_replay(case, drifted, waivers).outcome == DIFF


def test_native_extension_cannot_cite_a_python_response() -> None:
    waivers = {NATIVE_ID: _waiver(NATIVE_ONLY, NATIVE_ID)}
    native = {"status": 200, "headers": {}, "body": None}
    case = _waived_case("GET", "/api/native-only", NATIVE_ID, native=native)
    with pytest.raises(http_corpus.CorpusError, match="cannot cite a Python response"):
        http_corpus.classify_replay(case, native, waivers)


def test_native_only_case_classifies_against_its_native_contract() -> None:
    waivers = {NATIVE_ID: _waiver(NATIVE_ONLY, NATIVE_ID)}
    native = {"status": 200, "headers": {}, "body": None}
    case = _waived_case("GET", "/api/native-only", NATIVE_ID, native=native, python=False)
    assert http_corpus.classify_replay(case, native, waivers) == http_corpus.ReplayResult(
        outcome=NATIVE_EXTENSION, waiver=NATIVE_ID, decision="#24963"
    )
    drifted = {**native, "status": 500}
    assert http_corpus.classify_replay(case, drifted, waivers).outcome == DIFF


@pytest.mark.e2e
@pytest.mark.skipif(os.environ.get(RECORD_ENV) != "1", reason=f"set {RECORD_ENV}=1 to re-record")
def test_record_http_contracts(boundary: BoundaryHarness) -> None:
    with _client(boundary) as client:
        written = http_corpus.record_cases(
            client, PYTHON_CASES, http_corpus.CORPUS_DIR, **_credentials(boundary)
        )
    assert len(written) == len(PYTHON_CASES)


@pytest.mark.unit
@pytest.mark.parametrize(
    "recipe",
    [
        "api_key",
        "break_glass",
        "break_glass_wrong",
        "cookie_live",
        "cookie_expired",
        "browser_cookie_live",
        "agent_bearer",
        "signed_restart",
        "signed_restart_bad_mac",
        "holder_bearer",
    ],
)
def test_admin_lifecycle_recipes_are_known_and_left_to_the_recorder(recipe: str) -> None:
    """The loader knows each admin lifecycle recipe; the plain sender never materializes one.

    The recipes are materialized by the v3 recorder alone, from the run's home and database, so
    the schema 2 sender keeps refusing them rather than sending a request without its credential.
    """
    assert recipe in http_corpus.CREDENTIALS, f"{recipe} is not a known credential recipe"
    with pytest.raises(http_corpus.CorpusError, match="unknown credential recipe"):
        http_corpus.credential_headers(recipe, operator={}, grant={})
