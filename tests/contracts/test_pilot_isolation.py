"""Isolation of the pilot recorder: the child environment, native binaries, writes and roles.

Nothing here may reach the operator's daemon, its database, ``~/.gobby/bin`` or any file under
the real ``~/.gobby``. Daemons start only through the recorder's own launcher on a per-run home
and a per-run database on the isolated test hub.
"""

from __future__ import annotations

import base64
import json
import os
import pwd
import secrets
import subprocess
import sys
import threading
import time
import uuid
from collections.abc import Iterator
from contextlib import contextmanager
from datetime import UTC, datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import quote

import httpx
import psycopg
import pytest
from psycopg import sql

from gobby.integrations.rtk import resolve_rtk, rtk_candidates
from gobby.utils.dev import WORKTREE_DAEMON_OVERRIDE_ENV
from tests.contracts import (
    pilot_policy,
    pilot_replay,
    pilot_scan,
    recorder_v3,
    recorder_v3_credentials,
    recorder_v3_isolation,
)
from tests.contracts.normalizers_v3 import Window
from tests.contracts.pilot_replay import RecordedCase, RecordHooks
from tests.contracts.recorder_daemon_v3 import RecorderDaemon
from tests.contracts.recorder_v3_isolation import (
    NATIVE_MEMBERS,
    RESTART_RECOVERY_KEY,
    RESTART_RECOVERY_ROUTE,
    SYSTEM_PATH_DIRS,
    RemovalRefusedError,
    RestartRecoveryPendingError,
    RoleProvenanceError,
)
from tests.contracts.recorder_v3_redact import SecretRegistry, capture_grant_file, placeholder
from tests.fixtures.external_write_audit import LOG_ENV, ROOT_ENV
from tests.fixtures.gdaemon_binary import checkout_debug_dir
from tests.fixtures.hub_guard import hub_database_url, maintenance_url

CONTRACTS = Path(__file__).resolve().parent
REPO_ROOT = CONTRACTS.parents[1]
REAL_HOME = Path(pwd.getpwuid(os.getuid()).pw_dir)
PROVIDER_KEYS = ("ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY")
REQUIRED_KEYS = frozenset(
    {
        "PATH",
        "LANG",
        "TMPDIR",
        "GOBBY_TEST_PROTECT",
        "GOBBY_NATIVE_BIN_DIR",
        "HOME",
        "GOBBY_HOME",
        "GOBBY_CONFIG",
        "PYTHONPATH",
        "GOBBY_BACKEND_COMMAND",
        "GOBBY_E2E_OWNER_PID",
        "GOBBY_E2E_OWNER_CREATE_TIME",
        ROOT_ENV,
        LOG_ENV,
        *PROVIDER_KEYS,
    }
)
RUN_ID_KEY = "GOBBY_E2E_RUN_ID"
EDGE_KEYS = ("HTTPS_PROXY", "https_proxy", "NO_PROXY", "no_proxy", "SSL_CERT_FILE")
FAMILY = "pilot_probe"
WINDOW = Window(start=datetime(2026, 3, 1, tzinfo=UTC), end=datetime(2026, 3, 2, tzinfo=UTC))
ROLE_CLASSES = ("agent", "mnt", "ix")


def _run_home(tmp_path: Path) -> Path:
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    return home


def _under(path: str, root: Path) -> bool:
    return Path(path).resolve().is_relative_to(root.resolve())


def _probe_corpus(root: Path, names: tuple[str, ...] = ("pilot_probe_status",)) -> Path:
    """A synthetic shared family of operator status probes, as raw templates and a manifest."""
    templates = root / "templates"
    templates.mkdir(parents=True)
    for name in names:
        template = {
            "schema_version": 3,
            "name": name,
            "kind": "http",
            "family": FAMILY,
            "backend": "up",
            "credential": "operator",
            "ledger_key": "HTTP GET /api/auth/status",
            "request": {
                "method": "GET",
                "path": "/api/auth/status",
                "query": {},
                "headers": {},
                "body": None,
            },
            "mask": [],
        }
        (templates / f"{name}.json").write_text(json.dumps(template))
    manifest = {
        "schema_version": 3,
        "cases": [f"{name}.json" for name in names],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
        "shared_families": [FAMILY],
    }
    (root / "manifest.json").write_text(json.dumps(manifest))
    return root


def test_daemon_env_equals_allowlist(tmp_path: Path) -> None:
    home = _run_home(tmp_path)
    run_root = home.parent
    env = recorder_v3_isolation.isolated_daemon_env(home)
    system_path = ":".join(SYSTEM_PATH_DIRS)
    assert env.get("PATH") == f"{run_root / 'path-bin'}:{system_path}", "PATH is inherited"
    optional = {RUN_ID_KEY} if RUN_ID_KEY in os.environ else set()
    assert set(env) == REQUIRED_KEYS | optional, "the child map is not the allowlist"
    assert env["HOME"] == env["GOBBY_HOME"] == str(home), "the homes are not the run home"
    assert env["GOBBY_CONFIG"] == str(home / "config.yaml"), "the config is not the run's"
    assert env["PYTHONPATH"] == str(REPO_ROOT / "src"), "PYTHONPATH names more than src"
    backend = recorder_v3_isolation.launcher_backend_command(home / "config.yaml")
    assert env["GOBBY_BACKEND_COMMAND"] == json.dumps(backend), "the backend command differs"
    assert env["GOBBY_NATIVE_BIN_DIR"] == str(run_root / "native-bin"), "bin dir not run-owned"
    assert env["GOBBY_TEST_PROTECT"] == "1", "the protect guard is not set"
    assert env["GOBBY_E2E_OWNER_PID"] == str(os.getpid()), "the owner pid is not this process"
    assert all(env[key] == "" for key in PROVIDER_KEYS), "a provider key is not emptied"
    assert env[ROOT_ENV] == str(REAL_HOME / ".gobby"), "the daemon audit watches another root"
    assert _under(env[LOG_ENV], run_root), "the daemon audit log is outside the run root"
    edge = {key: f"value-{key}" for key in EDGE_KEYS}
    with_edge = recorder_v3_isolation.isolated_daemon_env(home, edge_variables=edge)
    assert set(with_edge) == REQUIRED_KEYS | optional | set(EDGE_KEYS), "edge keys differ"
    assert all(with_edge[key] == edge[key] for key in EDGE_KEYS), "an edge value is changed"


def test_daemon_env_names_no_real_home_path(tmp_path: Path) -> None:
    home = _run_home(tmp_path)
    run_root = home.parent
    env = recorder_v3_isolation.isolated_daemon_env(home)
    for entry in env.get("PATH", "").split(":"):
        assert entry in SYSTEM_PATH_DIRS or _under(entry, run_root), "a PATH entry is foreign"
    real_gobby = REAL_HOME / ".gobby"
    for key, value in env.items():
        if key == ROOT_ENV:
            continue  # names the tree the audit watches; nothing reads or writes through it
        # A linked worktree can itself live under the real .gobby; its own paths are allowed.
        foreign = recorder_v3_isolation.real_home_paths_outside_checkout(value, watched=real_gobby)
        assert foreign == [], f"{key} names a path under the real .gobby"


def test_real_home_guard_exempts_the_checkout_by_path_components(tmp_path: Path) -> None:
    watched = tmp_path / "home" / ".gobby"
    checkout = watched / "worktrees" / "wt"
    sibling = f"{checkout}-evil/bin"
    inside = f"{checkout}/src"
    command = json.dumps([f"{checkout}/.venv/bin/python", f"{checkout}-evil/boot.py"])
    values = {
        "a bare sibling": (sibling, [sibling]),
        "a PATH list": (f"/usr/bin:{inside}:{sibling}", [sibling]),
        "a JSON list": (command, [f"{checkout}-evil/boot.py"]),
        "a checkout path": (inside, []),
        "another home path": (f"{watched}/bin", [f"{watched}/bin"]),
    }
    for what, (value, expected) in values.items():
        found = recorder_v3_isolation.real_home_paths_outside_checkout(
            value, watched=watched, checkout=checkout
        )
        assert found == expected, f"{what} is judged wrongly"


def test_real_home_guard_judges_a_checkout_link_where_it_resolves(tmp_path: Path) -> None:
    watched = tmp_path / "home" / ".gobby"
    checkout = watched / "worktrees" / "wt"
    outside = tmp_path / "elsewhere" / "python"
    for directory in (checkout, watched / "bin", outside.parent):
        directory.mkdir(parents=True, exist_ok=True)
    (watched / "bin" / "tool").write_text("control")
    outside.write_text("control")
    (checkout / "into-home").symlink_to(watched / "bin" / "tool")
    (checkout / "out-of-home").symlink_to(outside)
    (checkout / "in-checkout").symlink_to(checkout / "into-home")
    values = {
        "a checkout link into the watched home": (f"{checkout}/into-home", True),
        "a checkout link chained into the watched home": (f"{checkout}/in-checkout", True),
        "a checkout link out of the watched home": (f"{checkout}/out-of-home", False),
    }
    for what, (value, flagged) in values.items():
        found = recorder_v3_isolation.real_home_paths_outside_checkout(
            value, watched=watched, checkout=checkout
        )
        assert found == ([value] if flagged else []), f"{what} is judged wrongly"


def test_operator_passphrase_absent_in_daemon(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("GOBBY_SECRET_KEK_PASSPHRASE", secrets.token_urlsafe(32))
    env = recorder_v3_isolation.isolated_daemon_env(_run_home(tmp_path))
    names = sorted(env)  # compared by name only, so a failure never prints a value
    assert "GOBBY_SECRET_KEK_PASSPHRASE" not in names, "the operator passphrase reaches the daemon"
    assert not [name for name in names if "KEK" in name], "a key-encryption variable is passed"


def test_native_bin_dir_is_run_owned_and_chunk_built(tmp_path: Path) -> None:
    run_root = _run_home(tmp_path).parent
    bin_dir = recorder_v3_isolation.prebuild_native_bin(run_root)
    assert bin_dir.parent == run_root, "the native bin dir is not under the run root"
    env = recorder_v3_isolation.isolated_daemon_env(run_root / ".gobby-home")
    assert env["GOBBY_NATIVE_BIN_DIR"] == str(bin_dir), "the daemon is pointed elsewhere"
    sources = recorder_v3_isolation.native_bin_sources(bin_dir)
    assert set(sources) == set(NATIVE_MEMBERS), "a member is missing from the run's bin dir"
    target = checkout_debug_dir(REPO_ROOT, os.environ).resolve()
    for member, source in sources.items():
        assert source.resolve().is_relative_to(target), f"{member} is not this checkout's build"
        assert (bin_dir / member).read_bytes() == source.read_bytes(), f"{member} differs"


def _e2e_listing(home: Path) -> dict[str, tuple[str, int, int]]:
    return recorder_v3_isolation.subtree_listing(home / ".gobby" / "e2e")


def test_recording_writes_nothing_under_real_gobby_home(tmp_path: Path) -> None:
    fake_home = tmp_path / "fake-home"
    (fake_home / ".gobby" / "e2e").mkdir(parents=True)
    log = tmp_path / "control-audit.log"
    with recorder_v3_isolation.observed_writes(fake_home, log) as audit:
        (fake_home / ".gobby" / "written.txt").write_text("control")
    assert audit is not None and audit.writes, "the observer misses a write under the home"
    listed = _e2e_listing(fake_home)
    with recorder_v3_isolation.observed_writes(fake_home, tmp_path / "e2e-audit.log") as audit:
        (fake_home / ".gobby" / "e2e" / "proof.txt").write_text("control")
    assert _e2e_listing(fake_home) != listed, "the listing misses a write in the e2e subtree"
    assert audit is not None and not audit.writes, "the audit records the exempt subtree"
    before = _e2e_listing(REAL_HOME)
    with pilot_replay.provider_edge(tmp_path / "edge") as edge:
        recording = pilot_replay.record_family(
            FAMILY,
            corpus_dir=_probe_corpus(tmp_path / "corpus"),
            scratch=tmp_path / "scratch",
            edge=edge,
        )
    assert [case.name for case in recording.cases] == ["pilot_probe_status"], "nothing recorded"
    assert recording.in_process_writes == (), "the recorder wrote under the real .gobby"
    assert recording.daemon_writes == (), "the daemon wrote under the real .gobby"
    after = _e2e_listing(REAL_HOME)
    added, removed = sorted(set(after) - set(before)), sorted(set(before) - set(after))
    changed = sorted(key for key in set(after) & set(before) if after[key] != before[key])
    assert after == before, f"e2e subtree changed: +{added} -{removed} ~{changed}"


def test_write_audit_exempts_the_checkout_by_path_components(tmp_path: Path) -> None:
    fake_home = tmp_path / "fake-home"
    watched = fake_home / ".gobby"
    checkout = watched / "worktrees" / "wt"
    sibling = watched / "worktrees" / "wt-evil"
    for directory in (checkout, sibling):
        directory.mkdir(parents=True)
    with recorder_v3_isolation.observed_writes(fake_home, tmp_path / "audit.log") as audit:
        (checkout / "inside.txt").write_text("control")
        (sibling / "outside.txt").write_text("control")
    assert audit is not None and len(audit.writes) == 2, "the observer misses a write"
    kept = recorder_v3_isolation.writes_outside_checkout(
        audit.writes, watched=watched, checkout=checkout
    )
    assert [line.rsplit("/", 1)[1] for line in kept] == ["outside.txt"], "the exemption is wrong"
    daemon_lines = [
        "pid=1 open: ~/.gobby/worktrees/wt/.venv/x.pyc",
        "pid=1 open: ~/.gobby/worktrees/wt-evil/x.pyc",
        "pid=1 os.mkdir: ~/.gobby/bin",
    ]
    kept = recorder_v3_isolation.writes_outside_checkout(
        daemon_lines, watched=watched, checkout=checkout
    )
    assert kept == tuple(daemon_lines[1:]), "a daemon line outside the checkout is dropped"


def test_denied_column_never_shown_under_all_columns() -> None:
    entry = {"table": "config_store", "key": ["key"], "columns": "all", "order": "set"}
    added = recorder_v3.table_delta(
        [], [{"key": "a.b", "value": '"one"', "is_secret": False}], entry, window=WINDOW
    )
    assert added["added"] == [{"key": "a.b", "value": "@denied@", "is_secret": False}], (
        "a denied column shows its value in an added image"
    )
    changed = recorder_v3.table_delta(
        [{"key": "a.b", "value": '"one"'}], [{"key": "a.b", "value": '"two"'}], entry, window=WINDOW
    )
    assert changed["changed"] == [{"key": {"key": "a.b"}, "column": "value", "change": "changed"}]
    channel = {**entry, "table": "comms_channels", "key": ["id"]}
    removed = recorder_v3.table_delta([{"id": "c1", "config_json": {}}], [], channel, window=WINDOW)
    assert removed["removed"] == [{"id": "c1", "config_json": "@denied@"}], "config_json shown"


def test_canary_redacted_in_body_and_header_in_every_form() -> None:
    registry = SecretRegistry()
    canary = secrets.token_urlsafe(32)
    registry.register(canary, "canary")
    marker = placeholder("canary")
    raw = canary.encode()
    forms = (
        canary,
        quote(canary, safe=""),
        base64.b64encode(raw).decode(),
        base64.b64encode(raw).decode().rstrip("="),
        base64.urlsafe_b64encode(raw).decode(),
        base64.urlsafe_b64encode(raw).decode().rstrip("="),
    )
    for index, form in enumerate(forms):
        answer = {"body": f"before {form} after", "headers": {"x-canary": form}}
        # Compared first: a failure names the form by its index and never prints the canary.
        redacted = registry.redact(answer) == {
            "body": f"before {marker} after",
            "headers": {"x-canary": marker},
        }
        assert redacted, f"canary form {index} survives in a body or a header"


def test_grant_file_capture_is_path_only_and_declared_leaves_registered(tmp_path: Path) -> None:
    registry = SecretRegistry()
    token, signature, checksum = (
        secrets.token_urlsafe(32),
        secrets.token_hex(32),
        secrets.token_hex(32),
    )
    password = secrets.token_urlsafe(32)
    deployment = secrets.token_hex(8)
    grant: dict[str, Any] = {
        "managed_api_token": token,
        "signature": signature,
        "payload_checksum": checksum,
        "deployment": {"token": deployment},
        "capabilities": {
            "postgres": {
                "dsn": f"postgresql://gobby_agent_x_1:{password}@127.0.0.1:5432/run",
                "mode": "rw",
                "host": "127.0.0.1",
            }
        },
    }
    path = tmp_path / "grant.json"
    path.write_text(json.dumps(grant))
    leaves = (
        "managed_api_token",
        "signature",
        "payload_checksum",
        "capabilities.postgres.dsn#password",
    )
    capture = capture_grant_file(registry, path, leaves=leaves)
    assert capture == {"path": str(path), "present": True}, "the grant file is not path-only"
    values = {entry.value for entry in registry.entries()}  # compared first: no value is printed
    declared = {token, signature, checksum, password} <= values
    public = bool({"rw", "127.0.0.1", deployment} & values)
    assert declared, "a declared secret leaf is missing"
    assert not public, "a non-secret leaf is registered"


def _seal_values() -> list[str]:
    vector = json.loads(
        (REPO_ROOT / "crates/gruntime/tests/fixtures/secret_seal_vector.json").read_text()
    )
    found: list[str] = []

    def walk(node: Any) -> None:
        if isinstance(node, dict):
            for value in node.values():
                walk(value)
        elif isinstance(node, list):
            for value in node:
                walk(value)
        elif isinstance(node, str) and node:
            found.append(node)

    walk(vector)
    return found


def test_scan_refuses_each_bad_fixture_and_passes_corpus() -> None:
    proof = secrets.token_urlsafe(32)
    bad = {
        "agent token": "gobby-agent-v1." + secrets.token_urlsafe(24),
        "browser token": pilot_policy.BROWSER_PREFIX + secrets.token_hex(8),
        "api key": "gobby_" + secrets.token_hex(20) + "AbCdEf",
        "session cookie": "gobby_session=" + secrets.token_hex(16),
        "bearer": "Bearer " + secrets.token_hex(16),
        "set-cookie": "Set-Cookie: name=value",
        "authorization header": '{"headers": {"Authorization": "x"}}',
        "front-door header": '{"headers": {"X-Gobby-Front-Door": "x"}}',
        "users path": "/Users/someone/file",
        "home path": "/home/someone/file",
        "private path": "/private/var/tmp/file",
        "windows path": "C:\\Users\\file",
        "proof value": proof,
        "secret key": '{"api_key": "plain-value"}',
    }
    for shape, text in bad.items():
        refused = bool(pilot_scan.find_shapes(text))  # compared first: the text is never printed
        assert refused, f"the scan passes a {shape}"
    for index, value in enumerate(_seal_values()):
        refused = bool(pilot_scan.find_shapes(f'{{"v": {json.dumps(value)}}}'))
        assert refused, f"seal value {index} passes"
    assert pilot_scan.scanned_dirs(), "the scan covers no directory"
    assert pilot_scan.scan_dirs() == [], "the committed corpus does not pass the scan"


def test_remove_under_refuses_path_outside_run_root(tmp_path: Path) -> None:
    run_root = tmp_path / "run"
    outside = tmp_path / "outside"
    for directory in (run_root / "inner", outside):
        directory.mkdir(parents=True)
    with pytest.raises(RemovalRefusedError):
        recorder_v3_isolation.remove_under(outside, run_root)
    with pytest.raises(RemovalRefusedError):
        recorder_v3_isolation.remove_under(run_root, run_root)
    link = run_root / "link"
    link.symlink_to(outside, target_is_directory=True)
    with pytest.raises(RemovalRefusedError):
        recorder_v3_isolation.remove_under(link, run_root)
    assert outside.is_dir(), "a refused removal removed its target"
    recorder_v3_isolation.remove_under(run_root / "inner", run_root)
    assert not (run_root / "inner").exists(), "a path under the run root is not removed"


def _role_name(role_class: str, token: str) -> str:
    if role_class == "ix":
        return f"gobby_ix_{token}{secrets.token_hex(2)}_1"
    return f"gobby_{role_class}_{token}{secrets.token_hex(10)}_1"


def _plant_provenance(connection: Any, recorded: tuple[str, ...], created: tuple[str, ...]) -> None:
    """Record ``recorded`` in the run's provenance tables and create the ``created`` roles."""
    connection.execute("CREATE SCHEMA gobby_agent_auth")
    for table in ("principal_bindings", "principal_audit_events", "orphan_revocation_retries"):
        connection.execute(
            sql.SQL("CREATE TABLE gobby_agent_auth.{} (role_name text)").format(
                sql.Identifier(table)
            )
        )
    for name in recorded:
        connection.execute(
            "INSERT INTO gobby_agent_auth.principal_bindings (role_name) VALUES (%s)", (name,)
        )
    for name in created:
        connection.execute(sql.SQL("CREATE ROLE {} NOLOGIN").format(sql.Identifier(name)))


def _drop_roles(connection: Any, names: tuple[str, ...]) -> None:
    for name in names:
        connection.execute(sql.SQL("DROP ROLE IF EXISTS {}").format(sql.Identifier(name)))


@contextmanager
def _provenance_run(recorded: tuple[str, ...], created: tuple[str, ...]) -> Iterator[Any]:
    """A run database whose provenance tables record ``recorded``; ``created`` roles exist.

    On exit it empties the provenance it planted, so the run database's own exit cleanup finds
    nothing left of what a test called the cleanup on directly.
    """
    with recorder_v3.open_run_database() as run, run.connect() as connection:
        try:
            _plant_provenance(connection, recorded, created)
            yield run
        finally:
            connection.execute("DELETE FROM gobby_agent_auth.principal_bindings")
            _drop_roles(connection, created)


@contextmanager
def _hub() -> Iterator[Any]:
    with psycopg.connect(maintenance_url(hub_database_url()), autocommit=True) as connection:
        yield connection


def _hub_role_exists(name: str) -> bool:
    with _hub() as connection:
        row = connection.execute("SELECT 1 FROM pg_roles WHERE rolname = %s", (name,)).fetchone()
    return row is not None


def _role_exists(run: Any, name: str) -> bool:
    with run.connect() as connection:
        row = connection.execute("SELECT 1 FROM pg_roles WHERE rolname = %s", (name,)).fetchone()
    return row is not None


def _token(run: Any) -> str:
    return str(run.name).rsplit("_", 1)[1]


@pytest.mark.integration
@pytest.mark.parametrize("role_class", ROLE_CLASSES)
def test_role_cleanup_drops_recorded_role_and_keeps_control(role_class: str) -> None:
    token = secrets.token_hex(6)
    recorded, control = _role_name(role_class, token), _role_name(role_class, token)
    with _provenance_run((recorded,), (recorded, control)) as run:
        dropped = recorder_v3_isolation.cleanup_recorded_roles(run, run_token=_token(run))
        assert dropped == [recorded], f"the recorded {role_class} role is not dropped"
        assert not _role_exists(run, recorded), "the recorded role still exists"
        assert _role_exists(run, control), "a role the run does not record was dropped"


def test_rtk_unresolvable_under_daemon_env(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    planted_dir = tmp_path / "planted"
    planted_dir.mkdir()
    planted = planted_dir / "rtk"
    planted.write_text("#!/bin/sh\necho rtk 0.0.0\n")
    planted.chmod(0o755)
    monkeypatch.setenv("GOBBY_RTK_BIN", str(planted))
    monkeypatch.setenv("PATH", f"{planted_dir}:{os.environ.get('PATH', '')}")
    home = _run_home(tmp_path)
    env = recorder_v3_isolation.isolated_daemon_env(home)
    assert "GOBBY_RTK_BIN" not in sorted(env), "the planted rtk override reaches the daemon"
    for candidate in rtk_candidates(env=env, home=home):
        assert candidate != planted, "the planted rtk is a candidate"
        assert _under(str(candidate), home.parent) or str(candidate.parent) in SYSTEM_PATH_DIRS
    assert resolve_rtk(env=env, home=home) is None, "an rtk resolves under the daemon env"


SIBLING = "import json, os; print(json.dumps(dict(os.environ)))"


def test_recording_leaves_os_environ_unchanged_and_sibling_clean(tmp_path: Path) -> None:
    before = dict(os.environ)
    edge = {key: f"value-{key}" for key in EDGE_KEYS}
    env = recorder_v3_isolation.isolated_daemon_env(
        _run_home(tmp_path), base_url=hub_database_url(), edge_variables=edge
    )
    carried = {key: env.get(key) for key in EDGE_KEYS}
    assert carried == edge, "the edge variables are not carried in the child map"
    assert env.get(WORKTREE_DAEMON_OVERRIDE_ENV) == "1", "the worktree override is not in the map"
    assert _differing(dict(os.environ), before) == [], "building the map changed this environment"
    seen: list[tuple[dict[str, str], RecorderDaemon]] = []

    def spawn_sibling(case: RecordedCase, daemon: RecorderDaemon) -> None:
        result = subprocess.run(
            [sys.executable, "-I", "-c", SIBLING], capture_output=True, text=True, check=True
        )
        seen.append((json.loads(result.stdout), daemon))

    with pilot_replay.provider_edge(tmp_path / "edge") as provider:
        recording = pilot_replay.record_family(
            FAMILY,
            corpus_dir=_probe_corpus(tmp_path / "corpus"),
            scratch=tmp_path / "scratch",
            hooks=RecordHooks(on_case=spawn_sibling),
            edge=provider,
        )
    assert recording.cases and seen, "no case was recorded with a sibling spawned"
    assert _differing(dict(os.environ), before) == [], "the recording changed this environment"
    for sibling, daemon in seen:
        assert _differing(sibling, before) == [], "the sibling does not see the test's environment"
        assert str(daemon.home) not in json.dumps(sibling), "the sibling sees the run home"


def _differing(left: dict[str, str], right: dict[str, str]) -> list[str]:
    """The names whose values differ, so a failure prints names and never a value."""
    return sorted(name for name in left.keys() | right.keys() if left.get(name) != right.get(name))


def test_launcher_backend_runs_readiness_bootstrap_with_live_audit(tmp_path: Path) -> None:
    config = tmp_path / "config.yaml"
    expected = [
        sys.executable,
        str(REPO_ROOT / "tests" / "e2e" / "readiness_bootstrap.py"),
        "--observe-session-expire",
        "gobby.runner",
        "--config",
        str(config),
    ]
    assert recorder_v3_isolation.launcher_backend_command(config) == expected, (
        "the launcher's backend is not the readiness bootstrap"
    )
    run_root = tmp_path / "run"
    home = run_root / ".gobby-home"
    with (
        pilot_replay.provider_edge(tmp_path / "edge") as edge,
        recorder_v3.open_run_database() as run,
        recorder_v3_isolation.isolated_recorder_daemon(
            run, run_root=run_root, audit_root=home, edge=edge
        ) as daemon,
    ):
        assert daemon is not None and daemon.home == home, "the launcher started no daemon"
        log = recorder_v3_isolation.daemon_write_log(run_root)
        assert log.exists() and log.read_text().strip(), "the daemon's write audit is not live"
        timings = home / "logs" / "startup-timings.jsonl"
        events = (json.loads(line) for line in timings.read_text().splitlines())
        expiry_states = [
            event["state"] for event in events if event.get("stage") == "first session-expire pass"
        ]
        assert expiry_states == ["started", "completed"], "expiry must complete before readiness"


@pytest.mark.integration
def test_role_cleanup_runs_when_recording_raises() -> None:
    token = secrets.token_hex(6)
    recorded, control = _role_name("agent", token), _role_name("agent", token)
    with _provenance_run((recorded,), (recorded, control)) as run:
        with pytest.raises(RuntimeError, match="recording failed"):
            with recorder_v3_isolation.role_cleanup(run, run_token=_token(run)):
                raise RuntimeError("recording failed")
        assert not _role_exists(run, recorded), "cleanup did not run when the body raised"
        assert _role_exists(run, control), "cleanup dropped a role the run does not record"


@pytest.mark.integration
def test_run_database_exit_drops_recorded_roles_when_the_body_raises() -> None:
    token = secrets.token_hex(6)
    recorded, control = _role_name("mnt", token), _role_name("mnt", token)
    try:
        with pytest.raises(RuntimeError, match="recording failed"):
            with recorder_v3.open_run_database() as run, run.connect() as connection:
                _plant_provenance(connection, (recorded,), (recorded, control))
                raise RuntimeError("recording failed")
        assert not _hub_role_exists(recorded), "the run database exit left a recorded role"
        assert _hub_role_exists(control), "the run database exit dropped a role it does not record"
    finally:
        with _hub() as connection:
            _drop_roles(connection, (recorded, control))


@pytest.mark.integration
def test_run_database_exit_fails_on_unmatched_name_and_still_drops_database() -> None:
    foreign = f"gobby_other_{secrets.token_hex(6)}_1"
    names: list[str] = []
    with pytest.raises(RoleProvenanceError) as failure:
        with recorder_v3.open_run_database() as run, run.connect() as connection:
            names.append(run.name)
            _plant_provenance(connection, (foreign,), ())
    assert failure.value.names == (foreign,), "the exit error does not name the unmatched role"
    with _hub() as connection:
        row = connection.execute(
            "SELECT 1 FROM pg_database WHERE datname = %s", (names[0],)
        ).fetchone()
    assert row is None, "a failed role cleanup left the run database behind"


def test_role_cleanup_quotes_identifiers() -> None:
    name = 'gobby_agent_x"; DROP ROLE postgres; --_1'
    expected = [
        sql.SQL("DROP OWNED BY {}").format(sql.Identifier(name)),
        sql.SQL("DROP ROLE {}").format(sql.Identifier(name)),
    ]
    assert recorder_v3_isolation.role_drop_statements(name) == expected, (
        "a role name is not passed as one quoted identifier"
    )


@pytest.mark.integration
def test_role_cleanup_fails_run_on_unmatched_recorded_name() -> None:
    token = secrets.token_hex(6)
    matching, foreign = _role_name("agent", token), f"gobby_other_{token}_1"
    with _provenance_run((matching, foreign), (matching, foreign)) as run:
        with pytest.raises(RoleProvenanceError) as failure:
            recorder_v3_isolation.cleanup_recorded_roles(run, run_token=_token(run))
        assert failure.value.names == (foreign,), "the error does not name the unmatched role"
        assert not _role_exists(run, matching), "the matching role was not dropped first"
        assert _role_exists(run, foreign), "an unmatched recorded name was dropped"


ISSUERS = {"gobby_agent_": ["synthetic_agent_ok"], "gobby_ix_": ["synthetic_ix_ok"]}


@pytest.mark.parametrize(
    ("case_name", "classes"),
    [
        pytest.param("synthetic_other", ("agent",), id="unlisted-issuer"),
        pytest.param("synthetic_agent_ok", (), id="listed-case-issued-none"),
        pytest.param("synthetic_agent_ok", ("ix",), id="class-mismatch"),
        pytest.param("synthetic_ix_ok", ("ix", "agent"), id="second-class-beside-listed"),
    ],
)
def test_role_issuer_check_refuses_unlisted_silent_and_mismatched_cases(
    case_name: str, classes: tuple[str, ...]
) -> None:
    token = secrets.token_hex(6)
    issued = [_role_name(role_class, token) for role_class in classes]
    with pytest.raises(recorder_v3_isolation.RoleIssuerError, match=case_name):
        recorder_v3_isolation.check_role_issuers(case_name, issued, ISSUERS)


def test_role_issuer_check_admits_listed_class_and_silent_unlisted_case() -> None:
    token = secrets.token_hex(6)
    agent, interactive = _role_name("agent", token), _role_name("ix", token)
    check = recorder_v3_isolation.check_role_issuers
    assert check("synthetic_agent_ok", [agent], ISSUERS) == ("gobby_agent_",), "agent refused"
    assert check("synthetic_other", [], ISSUERS) == (), "a case that issued nothing is refused"
    assert check("synthetic_ix_ok", [interactive], ISSUERS) == ("gobby_ix_",), "ix refused"


def _issuer_outcome(case: dict[str, Any], classes: tuple[str, ...]) -> str:
    """Whether the role issuer check admits ``case`` issuing one role of each class."""
    token = secrets.token_hex(6)
    issued = [_role_name(role_class, token) for role_class in classes]
    try:
        recorder_v3_isolation.check_role_issuers(case["name"], issued, ISSUERS, case=case)
    except recorder_v3_isolation.RoleIssuerError:
        return "refused"
    return "admitted"


def test_grant_case_may_issue_the_handshake_class_and_nothing_else() -> None:
    grant_case = {"name": "synthetic_grant_status", "credential": "grant"}
    assert _issuer_outcome(grant_case, ("agent",)) == "refused", "a grant case issued agent roles"
    assert _issuer_outcome(grant_case, ("ix",)) == "admitted", (
        "an unlisted grant case may not issue the class its own grant mint issues"
    )


def test_handshake_allowance_follows_a_grant_credential_on_the_case_or_a_seed_step() -> None:
    plain = {"name": "synthetic_plain_status", "credential": "operator"}
    assert _issuer_outcome(plain, ("ix",)) == "refused", "a non-grant case issued handshake roles"
    seeded = {
        **plain,
        "name": "synthetic_seeded_status",
        "seed": [{"http": {"method": "GET", "path": "/", "credential": "grant_for:holder"}}],
    }
    assert _issuer_outcome(seeded, ("ix",)) == "admitted", (
        "a grant_for seed step does not allow the class its grant mint issues"
    )


def test_grant_for_case_may_issue_the_agent_run_handshake_class() -> None:
    plain = {"name": "synthetic_plain_status", "credential": "agent_run:holder"}
    assert _issuer_outcome(plain, ("agent",)) == "refused", "a grantless run case issued roles"
    operator_grant = {"name": "synthetic_grant_status", "credential": "grant"}
    assert _issuer_outcome(operator_grant, ("agent",)) == "refused", (
        "an operator grant case issued agent-run handshake roles"
    )
    principal_grant = {"name": "synthetic_grant_for_status", "credential": "grant_for:holder"}
    assert _issuer_outcome(principal_grant, ("agent", "mnt")) == "refused", (
        "a grant_for case issued a class no handshake of its principal issues"
    )
    assert _issuer_outcome(principal_grant, ("agent",)) == "admitted", (
        "an unlisted grant_for case may not issue the class its principal's own handshake issues"
    )


# Every invalid form as a case declares it.
INVALID_CREDENTIALS = tuple(f"invalid:{form}" for form in recorder_v3_credentials.INVALID_FORMS)


def test_only_an_invalid_grant_form_may_issue_the_grant_mint_class() -> None:
    grant_case = {"name": "synthetic_grant_status", "credential": "grant"}
    assert _issuer_outcome(grant_case, ("ix",)) == "admitted", "a grant case is refused its mint"
    admitted = {
        credential
        for credential in INVALID_CREDENTIALS
        if _issuer_outcome({"name": "synthetic_invalid_status", "credential": credential}, ("ix",))
        == "admitted"
    }
    assert admitted == pilot_policy.INVALID_GRANT_FORMS, (
        f"the invalid forms allowed the grant mint's class are {sorted(admitted)}, "
        "not exactly the invalid grant forms"
    )
    for credential in sorted(pilot_policy.INVALID_GRANT_FORMS):
        case = {"name": "synthetic_invalid_grant_status", "credential": credential}
        assert _issuer_outcome(case, ("agent",)) == "refused", (
            f"a {credential} case issued agent-run handshake roles"
        )
        seeded = {
            "name": "synthetic_seeded_invalid_status",
            "credential": "operator",
            "seed": [{"http": {"method": "GET", "path": "/", "credential": credential}}],
        }
        assert _issuer_outcome(seeded, ("ix",)) == "admitted", (
            f"a {credential} seed step does not allow the class its grant mint issues"
        )


def _record_role(run: Any, name: str) -> None:
    with run.connect() as connection:
        connection.execute(
            "INSERT INTO gobby_agent_auth.principal_bindings (role_name) VALUES (%s)", (name,)
        )


@pytest.mark.integration
def test_role_issuer_scope_reads_only_names_recorded_inside_it() -> None:
    token = secrets.token_hex(6)
    earlier, agent = _role_name("ix", token), _role_name("agent", token)
    with _provenance_run((earlier,), ()) as run:
        with recorder_v3_isolation.role_issuers_checked(run, "synthetic_agent_ok", ISSUERS):
            _record_role(run, agent)
        with pytest.raises(recorder_v3_isolation.RoleIssuerError):
            with recorder_v3_isolation.role_issuers_checked(run, "synthetic_other", ISSUERS):
                _record_role(run, _role_name("agent", token))
        with pytest.raises(recorder_v3_isolation.RoleIssuerError):
            with recorder_v3_isolation.role_issuers_checked(run, "synthetic_ix_ok", ISSUERS):
                pass
        with recorder_v3_isolation.role_issuers_checked(run, "synthetic_other", ISSUERS):
            pass


def test_recording_fails_when_a_listed_issuer_issues_no_role(tmp_path: Path) -> None:
    # A status probe under a name the policy's block lists as an issuer issues no role.
    listed = pilot_policy.load_policy()["role_issuers"]["gobby_ix_"][0]
    with pilot_replay.provider_edge(tmp_path / "edge") as edge:
        with pytest.raises(recorder_v3_isolation.RoleIssuerError) as failure:
            pilot_replay.record_family(
                FAMILY,
                corpus_dir=_probe_corpus(tmp_path / "corpus", names=(listed,)),
                scratch=tmp_path / "scratch",
                edge=edge,
            )
        assert listed in str(failure.value), "the refusal does not name the case"
        recording = pilot_replay.record_family(
            FAMILY,
            corpus_dir=_probe_corpus(tmp_path / "again"),
            scratch=tmp_path / "scratch-2",
            edge=edge,
        )
    assert [case.name for case in recording.cases] == ["pilot_probe_status"], "nothing recorded"


def test_launcher_passes_no_pipe_and_captures_hold_no_proof_shaped_value(tmp_path: Path) -> None:
    files = recorder_v3_isolation.launcher_capture_files(tmp_path / "run")
    assert len(files) >= 2, "the launcher lists no stdout and stderr capture file"
    options = recorder_v3_isolation.popen_options()
    assert options.get("stdin") is subprocess.DEVNULL, "the launcher opens a stdin pipe"
    assert options.get("pass_fds") == () and options.get("close_fds") is True, "fds are passed"
    assert subprocess.PIPE not in options.values(), "the launcher opens a pipe"
    registries: list[SecretRegistry] = []
    hits: list[str] = []

    def inspect(case: RecordedCase, daemon: RecorderDaemon) -> None:
        listed = recorder_v3_isolation.launcher_capture_files(daemon.home.parent)
        assert listed and all(path.is_file() for path in listed), "a capture file is missing"
        for path in listed:
            text = registries[-1].redact(path.read_text(errors="replace"))
            hits.extend(pilot_scan.proof_shape_hits(text, file=path.name, allowed=()))

    with pilot_replay.provider_edge(tmp_path / "edge") as edge:
        recording = pilot_replay.record_family(
            FAMILY,
            corpus_dir=_probe_corpus(tmp_path / "corpus"),
            scratch=tmp_path / "scratch",
            hooks=RecordHooks(on_started=lambda _d, reg: registries.append(reg), on_case=inspect),
            edge=edge,
        )
    assert recording.cases, "no synthetic case was served"
    assert hits == [], "a capture file holds an unregistered proof-shaped value"


HealthReply = tuple[int, dict[str, Any]]
RECOVERY_SETTLE_SECONDS = 120.0


@contextmanager
def _scripted_health(replies: list[HealthReply]) -> Iterator[tuple[int, list[str]]]:
    """A loopback server answering each GET with the next reply; the last one repeats.

    Yields its port and the request paths it served, in order.
    """
    served: list[str] = []

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            served.append(self.path)
            status, body = replies[min(len(served), len(replies)) - 1]
            data = json.dumps(body).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, format: str, *args: Any) -> None:
            return None

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield int(server.server_address[1]), served
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5.0)


def test_restart_recovery_wait_polls_health_until_recovery_reports_finished() -> None:
    replies: list[HealthReply] = [
        (503, {"detail": "backend starting"}),
        (200, {"status": "ok"}),
        (200, {"status": "ok", RESTART_RECOVERY_KEY: True}),
        (200, {"status": "ok", RESTART_RECOVERY_KEY: False}),
    ]
    with _scripted_health(replies) as (port, served):
        recorder_v3_isolation.await_restart_recovery(port, timeout=30.0)
    assert served == [RESTART_RECOVERY_ROUTE] * len(replies), (
        "the wait returned before the health route reported restart recovery finished"
    )


def _recovery_wait_failure(port: int) -> str:
    """The pending error's message, or a marker naming that the wait returned instead."""
    try:
        recorder_v3_isolation.await_restart_recovery(port, timeout=1.0)
    except RestartRecoveryPendingError as error:
        return str(error)
    return "<the wait returned>"


@pytest.mark.parametrize(
    ("body", "state"),
    [
        pytest.param({"status": "ok", RESTART_RECOVERY_KEY: True}, "true", id="pending"),
        pytest.param({"status": "ok"}, "absent", id="key-absent"),
    ],
)
def test_restart_recovery_wait_fails_at_its_deadline_naming_the_pending_state(
    body: dict[str, Any], state: str
) -> None:
    with _scripted_health([(200, body)]) as (port, served):
        failure = _recovery_wait_failure(port)
    assert RESTART_RECOVERY_KEY in failure and state in failure, (
        f"a wait whose health route kept restart recovery {state} did not fail naming it: {failure}"
    )
    assert served, "the wait never asked the health route"


def _exited_daemon_failure(port: int, process: subprocess.Popen[bytes]) -> str:
    """The exit error's message, or a marker naming the deadline error or a return instead."""
    try:
        recorder_v3_isolation.await_restart_recovery(port, process=process, timeout=30.0)
    except RestartRecoveryPendingError as error:
        return f"<the deadline error instead: {error}>"
    except RuntimeError as error:
        return str(error)
    return "<the wait returned>"


def test_restart_recovery_wait_fails_at_once_when_the_daemon_exits_mid_wait() -> None:
    process = subprocess.Popen([sys.executable, "-c", "pass"])
    process.wait(timeout=30.0)
    with _scripted_health([(200, {"status": "ok", RESTART_RECOVERY_KEY: True})]) as (port, _):
        begun = time.monotonic()
        failure = _exited_daemon_failure(port, process)
        elapsed = time.monotonic() - begun
    assert "exited" in failure and RESTART_RECOVERY_KEY in failure and "true" in failure, (
        f"a wait on an exited daemon did not fail naming the exit and the pending state: {failure}"
    )
    assert elapsed < 10.0, "the wait kept polling after the daemon had exited"


def _seed_pending_cron_run(run: Any, home: Path) -> str:
    """A disabled synthetic cron job with one pending run owned by the daemon's machine."""
    machine_id = (home / "machine_id").read_text().strip()
    project_id, job_id, run_id = (str(uuid.uuid4()) for _ in range(3))
    with run.connect() as connection:
        registered = connection.execute(
            "SELECT 1 FROM machines WHERE id = %s", (machine_id,)
        ).fetchone()
        assert registered is not None, "the daemon's machine is not registered at its start"
        connection.execute(
            "INSERT INTO projects (id, name) VALUES (%s, %s)",
            (project_id, "synthetic-recovery-probe"),
        )
        connection.execute(
            "INSERT INTO cron_jobs (id, project_id, name, schedule_type, interval_seconds,"
            " action_type, action_config, enabled, next_run_at)"
            " VALUES (%s, %s, %s, 'interval', 86400, 'shell', '{}'::jsonb, false, NULL)",
            (job_id, project_id, "synthetic-recovery-probe"),
        )
        connection.execute(
            "INSERT INTO cron_runs (id, cron_job_id, machine_id, triggered_at, status)"
            " VALUES (%s, %s, %s, NOW(), 'pending')",
            (run_id, job_id, machine_id),
        )
    return run_id


def _recovery_finished_within(http_url: str, timeout: float) -> bool:
    """Whether the daemon's health route reports restart recovery finished before ``timeout``."""
    deadline = time.monotonic() + timeout
    with httpx.Client(trust_env=False, verify=False) as client:
        while time.monotonic() < deadline:
            try:
                response = client.get(f"{http_url}{RESTART_RECOVERY_ROUTE}", timeout=5.0)
            except httpx.HTTPError:
                response = None
            if response is not None and response.status_code == 200:
                if response.json().get(RESTART_RECOVERY_KEY) is False:
                    return True
            time.sleep(0.2)
    return False


def _cron_run_status(run: Any, run_id: str) -> str:
    with run.connect() as connection:
        row = connection.execute("SELECT status FROM cron_runs WHERE id = %s", (run_id,)).fetchone()
    return "<missing>" if row is None else str(row[0])


@pytest.mark.integration
def test_isolated_daemon_start_waits_for_restart_recovery_so_a_seeded_pending_row_survives(
    tmp_path: Path,
) -> None:
    run_root = tmp_path / "run"
    with (
        pilot_replay.provider_edge(tmp_path / "edge") as edge,
        recorder_v3.open_run_database() as run,
        recorder_v3_isolation.isolated_recorder_daemon(
            run, run_root=run_root, audit_root=run_root / ".gobby-home", edge=edge
        ) as daemon,
    ):
        assert daemon is not None, "the launcher started no daemon"
        run_id = _seed_pending_cron_run(run, daemon.home)
        settled = _recovery_finished_within(daemon.http_url, RECOVERY_SETTLE_SECONDS)
        assert settled, "the daemon's restart recovery never finished"
        status = _cron_run_status(run, run_id)
    assert status == "pending", (
        f"a pending cron run seeded once the daemon start returned was closed as {status}: "
        "the start returned before restart recovery finished"
    )


# The run's gterm host decides its start before the daemon sends its startup notice, and a
# recording daemon retries a failed start only on a one-day health interval, so a host that
# missed its ready deadline under load stays down for the whole run.
GTERM_HOST_KEY = "gterm_host"
HOST_READY = {"enabled": True, "running": True, "failure_reason": None, "last_error": None}
HOST_TIMED_OUT = {
    "enabled": True,
    "running": False,
    "failure_reason": "host_start_timeout",
    "last_error": "gterm control socket never appeared",
}


@pytest.mark.parametrize(
    "host",
    [
        pytest.param({GTERM_HOST_KEY: HOST_READY}, id="running"),
        pytest.param({GTERM_HOST_KEY: {**HOST_TIMED_OUT, "enabled": False}}, id="disabled"),
        pytest.param({}, id="unreported"),
    ],
)
def test_readiness_admits_a_running_disabled_or_unreported_gterm_host(
    host: dict[str, Any],
) -> None:
    body = {"status": "ok", RESTART_RECOVERY_KEY: False, **host}
    with _scripted_health([(200, body)]) as (port, served):
        recorder_v3_isolation.await_restart_recovery(port, timeout=30.0)
    assert served == [RESTART_RECOVERY_ROUTE], "the wait did not settle on one health answer"


def _host_not_ready_failure(port: int) -> str:
    """The not-ready error's message, or a marker naming that the wait returned instead."""
    try:
        recorder_v3_isolation.await_restart_recovery(port, timeout=30.0)
    except recorder_v3_isolation.GtermHostNotReadyError as error:
        return str(error)
    return "<the wait returned>"


def test_readiness_refuses_a_gterm_host_that_missed_its_start() -> None:
    replies: list[HealthReply] = [
        (200, {"status": "ok", RESTART_RECOVERY_KEY: True, GTERM_HOST_KEY: HOST_TIMED_OUT}),
        (200, {"status": "degraded", RESTART_RECOVERY_KEY: False, GTERM_HOST_KEY: HOST_TIMED_OUT}),
    ]
    with _scripted_health(replies) as (port, served):
        failure = _host_not_ready_failure(port)
    assert GTERM_HOST_KEY in failure and "host_start_timeout" in failure, (
        f"a finished start whose gterm host is down did not fail naming its reason: {failure}"
    )
    assert served == [RESTART_RECOVERY_ROUTE] * 2, (
        "the host was judged before restart recovery reported finished"
    )


def test_a_start_whose_gterm_host_is_not_ready_is_made_again() -> None:
    from tests.contracts.recorder_daemon_v3 import first_start_on_fresh_ports

    calls: list[int] = []

    def start() -> str:
        calls.append(len(calls))
        if len(calls) == 1:
            raise recorder_v3_isolation.GtermHostNotReadyError("gterm_host was host_start_timeout")
        return "started"

    assert first_start_on_fresh_ports(start) == "started"
    assert calls == [0, 1], "a start whose gterm host missed its start was not made again"


def test_the_last_start_whose_gterm_host_is_not_ready_raises() -> None:
    from tests.contracts.recorder_daemon_v3 import first_start_on_fresh_ports

    calls: list[int] = []

    def start() -> str:
        calls.append(len(calls))
        raise recorder_v3_isolation.GtermHostNotReadyError("gterm_host was host_start_timeout")

    with pytest.raises(recorder_v3_isolation.GtermHostNotReadyError, match="host_start_timeout"):
        first_start_on_fresh_ports(start, attempts=2)
    assert calls == [0, 1], "the start was not made exactly as many times as its attempts allow"


def _refuse_the_host(*_args: object, **_kwargs: object) -> None:
    raise recorder_v3_isolation.GtermHostNotReadyError("gterm_host not running: host_start_timeout")


def test_a_start_refused_for_its_gterm_host_stops_its_daemon_and_run_hosts(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    import psutil

    from tests.contracts import pilot_teardown
    from tests.e2e import conftest as e2e

    stopped: list[int] = []
    hosts: list[tuple[Path, Path]] = []

    def stop_tree(pid: int, *_args: object, **_kwargs: object) -> None:
        stopped.append(pid)
        process = psutil.Process(pid)
        process.kill()
        process.wait(timeout=30.0)

    def stop_hosts(socket_dir: Path, run_root: Path, *_args: object, **_kwargs: object) -> None:
        hosts.append((socket_dir, run_root))

    command = [sys.executable, "-c", "import time; time.sleep(60)"]
    monkeypatch.setattr(e2e, "native_daemon_command", lambda _env, _backend: command)
    monkeypatch.setattr(e2e, "wait_for_daemon_health", lambda *_a, **_k: None)
    monkeypatch.setattr(e2e, "probe_daemon_websocket", lambda *_a, **_k: None)
    monkeypatch.setattr(recorder_v3_isolation, "await_startup_notice", lambda *_a, **_k: None)
    monkeypatch.setattr(recorder_v3_isolation, "await_restart_recovery", _refuse_the_host)
    monkeypatch.setattr(pilot_teardown, "stop_daemon_tree", stop_tree)
    monkeypatch.setattr(pilot_teardown, "stop_run_hosts", stop_hosts)
    project = tmp_path / "project"
    project.mkdir()
    sockets = tmp_path / "sockets"
    sockets.mkdir()
    config = tmp_path / recorder_v3_isolation.HOME_NAME / "config.yaml"
    env = {"PATH": os.pathsep.join(recorder_v3_isolation.SYSTEM_PATH_DIRS)}
    with pytest.raises(recorder_v3_isolation.GtermHostNotReadyError):
        with recorder_v3_isolation.start_isolated_daemon(
            project, (config, 1, 2), env=env, host_socket_dir=sockets
        ):
            pass
    assert len(stopped) == 1, f"the refused start stopped {len(stopped)} daemon tree(s), not one"
    assert not psutil.pid_exists(stopped[0]), "the refused start's daemon survived"
    assert hosts == [(sockets, project)], "the refused start did not stop its run's gterm hosts"


def test_a_replay_group_start_refused_for_its_gterm_host_closes_its_run_and_root(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from types import SimpleNamespace

    from tests.contracts.recorder_daemon_v3 import first_start_on_fresh_ports

    events: list[str] = []
    roots: list[Path] = []

    @contextmanager
    def run_database() -> Iterator[Any]:
        events.append("open")
        try:
            yield SimpleNamespace(name="gobby_harness_1_0123456789ab", url="", base_url="")
        finally:
            events.append("close")

    @contextmanager
    def daemon(run: object, *, run_root: Path, **_options: Any) -> Iterator[Any]:
        roots.append(run_root)
        if len(roots) == 1:
            _refuse_the_host()
        yield SimpleNamespace(home=run_root / "home")

    monkeypatch.setattr(recorder_v3, "open_run_database", run_database)
    monkeypatch.setattr(recorder_v3_isolation, "isolated_recorder_daemon", daemon)
    monkeypatch.setattr(pilot_replay, "_seed_registry", lambda *_a, **_k: None)
    starts: list[Path] = []

    class _Edge:
        def hits(self) -> list[dict[str, Any]]:
            return []

        def clear(self) -> None:
            return None

    def start() -> pilot_replay.GroupDaemon:
        root = tmp_path / f"group-{len(starts)}"
        starts.append(root)
        return pilot_replay.GroupDaemon("family", "family", {}, root, edge=_Edge())

    group = first_start_on_fresh_ports(start)
    assert events == ["open", "close", "open"], (
        f"the refused start's run database was not closed before the next start: {events}"
    )
    group.close()
    assert roots == [tmp_path / "group-0", tmp_path / "group-1"], (
        f"the refused start's run root was handed to the next start: {roots}"
    )
    assert events == ["open", "close", "open", "close"], "the started group's run was not closed"
