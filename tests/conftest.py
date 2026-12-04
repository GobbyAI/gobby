"""Pytest configuration and shared fixtures for Gobby tests."""

import logging
import os
import shutil
import subprocess
import tempfile
from collections.abc import Callable, Generator, Iterator
from pathlib import Path
from typing import TYPE_CHECKING, Any
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

# Capture the operator location before pytest or individual tests isolate home.
# Host guards only compare paths here; tests never read or mutate this directory.
OPERATOR_GOBBY_HOME = Path.home() / ".gobby"

# Schema-per-worker Postgres fixtures (postgres_schema, postgres_canonical_seed,
# postgres_db). Tests that don't use them pay no runtime cost; the session
# fixtures only fire on first request.
pytest_plugins = [
    "tests.fixtures.postgres",
    "tests.review_coverage_helpers",
    "tests.fixtures.e2e_run_cleanup",
    "tests.fixtures.socket_paths",
    "tests.fixtures.hang_guard",
    "tests.fixtures.git_repo",
    "tests.fixtures.build_timeout",
]


@pytest.fixture
def route_hook_replay_to_app(
    monkeypatch: pytest.MonkeyPatch,
) -> "Callable[[FastAPI], None]":
    """Bind replay HTTP to the test app without dialing the operator daemon."""
    import httpx

    real_client = httpx.AsyncClient

    def route(app: "FastAPI") -> None:
        def replay_client(**kwargs: Any) -> httpx.AsyncClient:
            kwargs["transport"] = httpx.ASGITransport(app=app)
            return real_client(**kwargs)

        monkeypatch.setattr("gobby.hooks.inbox.httpx.AsyncClient", replay_client)
        monkeypatch.setattr(
            "gobby.utils.daemon_url.resolve_daemon_url", lambda *args, **kwargs: "http://test"
        )

    return route


def _ensure_isolated_bootstrap() -> None:
    """Write files_home when GOBBY_HOME is empty.

    Pre-push points GOBBY_HOME at a fresh temp dir. Session-start and
    installer code call require_files_home() / load_bootstrap() and must
    not inherit the operator ~/.gobby. Do not overwrite a bootstrap a test
    already wrote.
    """
    raw_home = os.environ.get("GOBBY_HOME")
    if raw_home is None or not raw_home.strip():
        return
    home = Path(raw_home).expanduser()
    operator_home = Path.home() / ".gobby"
    if home.resolve(strict=False) == operator_home.resolve(strict=False):
        # The daemon exports its own home to every process it spawns. That is
        # the operator's state, not an isolated home: never provision it, even
        # when a sandbox hides its bootstrap (#20712).
        return
    bootstrap = home / "bootstrap.yaml"
    if bootstrap.exists():
        return
    files_home = home / "files"
    files_home.mkdir(parents=True, exist_ok=True)
    lines = [
        "datastore_mode: local\n",
        f"files_home: {files_home}\n",
    ]
    # DATABASE_URL belongs to the PostgreSQL test fixtures. Publishing it as a
    # daemon bootstrap makes the live-hub guard mistake this test DB for the
    # operator's hub. Tests needing a configured daemon seed its bootstrap.
    bootstrap.write_text("".join(lines), encoding="utf-8")
    bootstrap.chmod(0o600)


_ensure_isolated_bootstrap()


@pytest.hookimpl(tryfirst=True)
def pytest_configure(config: pytest.Config) -> None:
    """Isolate the home before plugin configuration probes bootstrap metadata."""
    raw_home = os.environ.get("GOBBY_HOME")
    operator_home = Path.home() / ".gobby"
    if (
        raw_home
        and raw_home.strip()
        and Path(raw_home).expanduser().resolve(strict=False) != operator_home.resolve(strict=False)
    ):
        _ensure_isolated_bootstrap()
        return

    home = tempfile.TemporaryDirectory(prefix="gobby-pytest-home-")
    patcher = pytest.MonkeyPatch()
    patcher.setenv("GOBBY_HOME", home.name)
    config.add_cleanup(home.cleanup)
    config.add_cleanup(patcher.undo)
    _ensure_isolated_bootstrap()


@pytest.fixture(autouse=True)
def isolated_darwin_cache_locations(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """Point Darwin's per-user temp and cache grants at this test's own temporary roots.

    The real per-user temp dir holds every pytest home, so an unredirected
    toolchain grant covers the test's sensitive roots and the sandbox contract
    refuses it. Every test gets the redirect, not only the agent suite.
    """
    original = os.confstr
    roots = {65537: str(tmp_path / "darwin-temp"), 65538: str(tmp_path / "darwin-cache")}

    def confstr(name: str | int) -> str | None:
        if isinstance(name, int) and name in roots:
            return roots[name]
        return original(name)

    monkeypatch.setattr(os, "confstr", confstr)


@pytest.fixture(scope="session", autouse=True)
def _checkout_schema_contract_gdaemon() -> Iterator[None]:
    """Pin schema-contract gdaemon calls at this checkout's own gdaemon build.

    The installed ``~/.gobby/bin`` binary is never the schema authority: it can lack this
    checkout's migrations. The build happens on first schema use, through cargo's shared
    target cache, and a failed build raises instead of falling back. Session-scoped and
    autouse so the choice is active before the session-scoped postgres fixtures run their
    first schema apply/sweep, and it cannot vary between test modules. Calls run a stable
    copy of the build, because each xdist worker's own cargo run replaces the build output.
    """
    from gobby.utils.native_bin import native_bin_name, resolve_native_bin
    from tests.fixtures.gdaemon_binary import stable_checkout_gdaemon

    repo_root = Path(__file__).resolve().parents[1]
    binary_name = native_bin_name("gdaemon")

    def resolve(name: str) -> str | None:
        if name == "gdaemon":
            return str(stable_checkout_gdaemon(repo_root, os.environ, binary_name))
        return resolve_native_bin(name)

    monkeypatch = pytest.MonkeyPatch()
    monkeypatch.setattr("gobby.storage.schema_contract.resolve_native_bin", resolve)
    yield
    monkeypatch.undo()


@pytest.fixture(autouse=True)
def _allow_worktree_daemon(monkeypatch: pytest.MonkeyPatch) -> None:
    """Disarm the linked-worktree daemon guard for the suite, only past the DATABASE_URL guard.

    Agents run these tests from linked worktrees; without the override every
    ``gobby start``/``runner.main`` test would hit the refusal (#21031). The override
    is set only when tests/fixtures/hub_guard.py accepts DATABASE_URL as the isolated
    test hub, so a run against the live hub gets the refusal instead.
    """
    from gobby.utils.dev import WORKTREE_DAEMON_OVERRIDE_ENV
    from tests.fixtures.hub_guard import guard_worktree_override

    if guard_worktree_override(dict(os.environ), os.environ.get("DATABASE_URL"), None):
        monkeypatch.setenv(WORKTREE_DAEMON_OVERRIDE_ENV, "1")
    else:
        # An override inherited from the caller's shell must not outlive a refusal.
        monkeypatch.delenv(WORKTREE_DAEMON_OVERRIDE_ENV, raising=False)


@pytest.fixture(autouse=True)
def _unconfigured_codex_seat_index() -> Iterator[None]:
    """Leave no test's stored /clear row read behind: each HookManager configures one,
    over a database the next test no longer has."""
    from gobby.hooks.terminal_context import configure_codex_seat_index

    yield
    configure_codex_seat_index(None)


@pytest.fixture(autouse=True)
def _unarmed_write_fence(monkeypatch: pytest.MonkeyPatch) -> None:
    """Start every test with the process write fence unarmed and no launch epoch exported.

    A marked ``run_gobby`` arms the fence for its whole process, so without this reset one
    worker test would arm every later test's runner pools. Fence tests arm it explicitly.
    """
    from gobby.storage.hub import write_fence

    monkeypatch.setattr(write_fence, "_armed_epoch", None)
    monkeypatch.delenv(write_fence.EPOCH_ENV, raising=False)


@pytest.fixture(autouse=True)
def _clear_service_launch_marker(monkeypatch: pytest.MonkeyPatch) -> None:
    """Start every test outside the service-admission branch.

    A service-launched daemon that predates the runner's marker scrub exports
    the marker to every agent shell, sending ``runner.main``/``run_gobby`` tests
    down the service-claim path. Service-admission tests set it explicitly.
    """
    from gobby.runner_pid_file import SERVICE_LAUNCH_ENV, SERVICE_NONCE_ENV

    monkeypatch.delenv(SERVICE_LAUNCH_ENV, raising=False)
    monkeypatch.delenv(SERVICE_NONCE_ENV, raising=False)


@pytest.fixture(autouse=True)
def _clear_terminal_route_latch(monkeypatch: pytest.MonkeyPatch) -> None:
    """Start every test without gdaemon's latched terminal route.

    gdaemon exports its latched route to every agent shell, sending wiring tests
    into the latch check against a bootstrap they never configured. Route-latch
    tests set it explicitly.
    """
    monkeypatch.delenv("GOBBY_TERMINAL_ROUTE", raising=False)


@pytest.fixture(autouse=True)
def _clear_sandbox_cargo_environment(monkeypatch: pytest.MonkeyPatch) -> None:
    """Clear the invoking reviewer's Gobby sandbox routing while preserving its Cargo target.

    Tests that exercise Gobby sandbox routing set these variables explicitly.
    """
    for name in (
        "GOBBY_SANDBOX_CARGO_TARGET",
        "GOBBY_SANDBOX_CARGO_WORKSPACE",
    ):
        monkeypatch.delenv(name, raising=False)


@pytest.fixture(autouse=True)
def _clear_provider_credentials(monkeypatch: pytest.MonkeyPatch) -> None:
    """Start every test without the runner's provider credentials.

    Native spawns pass allowlisted provider env through from os.environ, so a real
    key would land in recorded spawn fakes and print in any failing diff. Tests that
    need one set a dummy explicitly.
    """
    from gobby.agents.credential_inventory import CLI_DENIED_AMBIENT_KEYS
    from gobby.agents.spawners.auth_env import CLI_ENV_ALLOWLIST

    for keys in (*CLI_ENV_ALLOWLIST.values(), *CLI_DENIED_AMBIENT_KEYS.values()):
        for key in keys:
            monkeypatch.delenv(key, raising=False)


@pytest.fixture(autouse=True)
def _clear_invoking_agent_identity(monkeypatch: pytest.MonkeyPatch) -> None:
    """Start every test outside the invoking agent's identity, as CI runs.

    Spawned agent shells export their session, project, run token, and terminal ids,
    which project resolution and daemon auth headers prefer over fixtures. Tests that
    need one set it explicitly.
    """
    from gobby.agents import constants
    from gobby.storage.managed_credentials import MANAGED_EXECUTION_BOOTSTRAP_ENV
    from gobby.utils.local_token import GOBBY_MANAGED_EXECUTION_ID_ENV

    identity_names = {
        name
        for name in constants.ALL_TERMINAL_ENV_VARS
        if name.startswith("GOBBY_") and name != "GOBBY_DAEMON_URL"
    } | {
        GOBBY_MANAGED_EXECUTION_ID_ENV,
        MANAGED_EXECUTION_BOOTSTRAP_ENV,
        *constants.IDENTITY_ENV_VARS,
    }
    for name in identity_names:
        monkeypatch.delenv(name, raising=False)


@pytest.fixture(autouse=True)
def _assert_postgres_pools_bounded() -> Iterator[None]:
    """Require each test to release every PostgreSQL pool it creates."""
    from gobby.storage.hub.postgres import _OPEN_DATABASES

    open_before = set(_OPEN_DATABASES)
    yield
    leaked = _OPEN_DATABASES - open_before
    assert not leaked, f"test left {len(leaked)} PostgresHubDatabase pool(s) open"


def pytest_addoption(parser: pytest.Parser) -> None:
    """Register CLI flags for opt-in local-only test suites."""
    parser.addoption(
        "--run-sandbox",
        action="store_true",
        default=False,
        help="run sandbox compatibility tests that require local CLI binaries",
    )


def pytest_xdist_auto_num_workers(config: pytest.Config) -> int:
    """Bound auto workers to the local managed PostgreSQL lock capacity."""
    del config
    return min(os.cpu_count() or 1, 8)


def pytest_collection_modifyitems(config: pytest.Config, items: list[pytest.Item]) -> None:
    """Sort e2e tests to run last, reducing port collision risk with production daemon."""
    run_sandbox = bool(config.getoption("--run-sandbox"))
    skip_sandbox = pytest.mark.skip(reason="sandbox compatibility tests require --run-sandbox")
    non_e2e = []
    e2e = []
    for item in items:
        if "tests/integration/sandbox/" in str(item.fspath) and not run_sandbox:
            item.add_marker(skip_sandbox)
        if item.get_closest_marker("e2e") or "tests/e2e" in str(item.fspath):
            e2e.append(item)
        else:
            non_e2e.append(item)
    items[:] = non_e2e + e2e


if TYPE_CHECKING:
    from fastapi import FastAPI

    from gobby.config.app import DaemonConfig
    from gobby.storage.hub.protocol import HubDatabase
    from gobby.storage.mcp import LocalMCPManager
    from gobby.storage.projects import LocalProjectManager
    from gobby.storage.sessions import SessionManager
    from gobby.terminals.composer_ledger import ComposerLedger
    from tests.fixtures.isolated_checkout import (
        IsolatedCheckoutFactory,
        IsolatedCheckoutProject,
    )


_GOBBY_LOGGER_NAMES = ("gobby", "gobby.hooks", "gobby.mcp.server", "gobby.mcp.client")


def _reset_process_global_state() -> None:
    """Reset process-owned registries that must not cross test boundaries."""
    import opentelemetry.metrics._internal as metrics_internal
    from opentelemetry import trace
    from opentelemetry.util._once import Once

    from gobby.agents import terminal_delivery
    from gobby.storage import schema_contract
    from gobby.telemetry import providers as telemetry_providers
    from gobby.terminals.composer_ledger import bind_composer_ledger

    api_tracer_provider = trace._TRACER_PROVIDER
    api_meter_provider = metrics_internal._METER_PROVIDER
    owned_tracer_provider = telemetry_providers._OWNED_TRACER_PROVIDER
    owned_meter_provider = telemetry_providers._OWNED_METER_PROVIDER

    telemetry_providers.shutdown_providers()
    for api_provider, owned_provider in (
        (api_tracer_provider, owned_tracer_provider),
        (api_meter_provider, owned_meter_provider),
    ):
        if api_provider is not None and api_provider is not owned_provider:
            shutdown = getattr(api_provider, "shutdown", None)
            if callable(shutdown):
                shutdown()

    trace._TRACER_PROVIDER = None
    trace._TRACER_PROVIDER_SET_ONCE = Once()
    metrics_internal._METER_PROVIDER = None
    metrics_internal._METER_PROVIDER_SET_ONCE = Once()

    terminal_delivery.detach_shielded_terminal_deliveries()
    terminal_delivery.reset_terminal_delivery_offload()
    terminal_delivery.reopen_terminal_delivery_admission()

    # The gdaemon schema-identity probe is cached per installed binary; a probe a
    # test faked must not answer for a later test's binary.
    schema_contract._probe_installed_file.cache_clear()

    # Terminal wiring binds the daemon's composer ledger for every composer gate.
    bind_composer_ledger(None)


@pytest.fixture(autouse=True)
def _restore_process_global_state() -> Generator[None]:
    """Isolate OpenTelemetry, terminal-delivery, runtime, ledger and probe-cache state per test.

    OpenTelemetry provider registration uses process-global one-shot guards.
    Terminal delivery also owns process-global admission and in-flight task
    state. Tests that initialize telemetry or patch ``asyncio.create_task`` can
    otherwise poison every later runner lifecycle in the serial suite.
    """
    _reset_process_global_state()
    try:
        yield
    finally:
        _reset_process_global_state()


@pytest.fixture(autouse=True)
def _restore_agy_version_gate() -> Generator[None]:
    """Drop the published AGY support record around every test.

    ``gobby.providers.version_gate`` caches the probe result in a module
    global. Any test that calls ``ensure_agy_support`` publishes a real record
    that otherwise leaks into every later test expecting the unpublished
    sentinel.
    """
    from gobby.providers.version_gate import reset_agy_support_for_tests

    reset_agy_support_for_tests()
    try:
        yield
    finally:
        reset_agy_support_for_tests()


@pytest.fixture(autouse=True)
def _restore_gobby_logger_state() -> Generator[None]:
    """Snapshot and restore the gobby logger tree around every test.

    ``setup_otel_logging`` (and ``init_telemetry`` by extension) mutate the
    ``gobby`` logger and its sub-loggers: they set ``propagate=False``, attach
    rotating file + OTel handlers, and bump the level. Without teardown, those
    mutations leak across test modules — most visibly, ``propagate=False``
    silently hides warnings from pytest's ``caplog`` in downstream tests, which
    attaches its handler to root and relies on propagation. This must be
    suite-wide: any test that boots telemetry or a real daemon is a polluter.
    """
    snapshots = []
    for name in _GOBBY_LOGGER_NAMES:
        logger = logging.getLogger(name)
        snapshots.append((name, logger.level, logger.propagate, logger.handlers[:]))
    try:
        yield
    finally:
        for name, level, propagate, original_handlers in snapshots:
            logger = logging.getLogger(name)
            for handler in logger.handlers[:]:
                if handler not in original_handlers:
                    handler.close()
                    logger.removeHandler(handler)
            for handler in original_handlers:
                if handler not in logger.handlers:
                    logger.addHandler(handler)
            logger.setLevel(level)
            logger.propagate = propagate


@pytest.fixture
def temp_dir() -> Iterator[Path]:
    """Create a temporary directory for test files."""
    with tempfile.TemporaryDirectory() as tmpdir:
        yield Path(tmpdir)


@pytest.fixture
def composer_ledger() -> "ComposerLedger":
    """The bound composer ledger every gate reads; the process-state reset unbinds it.

    Seed a clean seat with ``record_spawn(terminal_id, "")``, a human draft with
    ``observe_write(terminal_id, origin="operator", kind="text", payload=...)`` and
    held daemon text with ``origin="daemon"``. An unseeded terminal reads unknown.
    """
    from gobby.terminals.composer_ledger import ComposerLedger, bind_composer_ledger

    ledger = ComposerLedger()
    bind_composer_ledger(ledger)
    return ledger


@pytest.fixture
def stub_srt_verifier() -> Iterator[MagicMock]:
    """Pass the managed-SRT gate without the pinned install; unit spawn modules opt in."""
    with patch("gobby.agents.sandbox_gate.verify_srt_installation_for_launch") as verifier:
        yield verifier


@pytest.fixture(scope="session")
def repo_root() -> Path:
    """Return the repository root for tests that inspect checked-in files."""
    return Path(__file__).resolve().parents[1]


@pytest.fixture
def enable_log_propagation() -> Iterator[None]:
    """Enable log propagation for caplog tests.

    The gobby package logger has propagate=False to avoid duplicate logs in production.
    This fixture temporarily enables propagation so caplog can capture logs.
    """
    import logging

    gobby_logger = logging.getLogger("gobby")
    original_propagate = gobby_logger.propagate
    gobby_logger.propagate = True
    yield
    gobby_logger.propagate = original_propagate


@pytest.fixture(scope="session")
def safe_db_dir() -> Iterator[Path]:
    """Session-scoped temp directory for safe database.

    This directory persists for the entire test session to avoid the race condition
    where the database file is deleted before all tests finish using it.
    """
    with tempfile.TemporaryDirectory() as tmpdir:
        yield Path(tmpdir)


@pytest.fixture(scope="session")
def safe_gobby_home_dir() -> Iterator[Path]:
    """Session-scoped temp directory for safe Gobby home.

    The home is seeded with the machine identity the process resolved before
    home isolation, or an identity created only in this temporary home.
    Collection-time ``require_machine_id()`` calls and the
    schema seed's machines row both use that identity; without the file, any
    ``clear_cache()`` (e.g. tests/adapters/test_codex_machine_id.py) makes the
    next derivation mint a fresh uuid under this empty home, orphaning every
    machine-scoped row for the rest of the session.
    """
    from gobby.utils.machine_id import get_machine_id

    with tempfile.TemporaryDirectory() as tmpdir:
        home = Path(tmpdir)
        with patch.dict(os.environ, {"GOBBY_HOME": str(home)}):
            machine_id = get_machine_id()
            if machine_id:
                (home / "machine_id").write_text(f"{machine_id}\n")
            yield home


@pytest.fixture
def temp_db(postgres_db: "HubDatabase") -> Iterator["HubDatabase"]:
    """Yield the PostgreSQL hub database used by storage tests."""
    yield postgres_db


class NonLocalHubDatabase:
    """HubDatabase proxy that is deliberately not a HubDatabase instance."""

    dialect = "postgres"

    def __init__(self, inner: "HubDatabase") -> None:
        self._inner = inner

    def transaction(self) -> Any:
        return self._inner.transaction()

    def transaction_immediate(self, lock: Any) -> Any:
        return self._inner.transaction_immediate(lock)

    def advisory_lock(self, lock: Any) -> Any:
        return self._inner.advisory_lock(lock)

    def execute(self, sql: str, params: Any = ()) -> Any:
        return self._inner.execute(sql, params)

    def executemany(self, sql: str, rows: Any) -> Any:
        return self._inner.executemany(sql, rows)

    def fetchone(self, sql: str, params: Any = ()) -> Any:
        return self._inner.fetchone(sql, params)

    def fetchall(self, sql: str, params: Any = ()) -> Any:
        return self._inner.fetchall(sql, params)

    def safe_update(self, table: str, values: Any, where: str, where_params: Any = ()) -> Any:
        return self._inner.safe_update(table, values, where, where_params)

    def apply_migrations(self) -> None:
        self._inner.apply_migrations()

    def close(self) -> None:
        self._inner.close()


@pytest.fixture
def non_local_hub_db(hub_db: "HubDatabase") -> NonLocalHubDatabase:
    """Wrap hub_db in an adapter that fails HubDatabase isinstance checks."""
    return NonLocalHubDatabase(hub_db)


@pytest.fixture(params=["postgres"])
def hub_db(
    postgres_db: "HubDatabase",
) -> Iterator["HubDatabase"]:
    """Yield a migrated PostgreSQL hub-database adapter.

    Tests that work through the ``HubDatabase`` protocol depend on this fixture
    instead of ``temp_db``. Depend directly on ``postgres_db`` so pytest applies
    the same setup order as ``temp_db(postgres_db)`` in cross-suite runs.
    """
    yield postgres_db


@pytest.fixture
def session_manager(temp_db: "HubDatabase") -> "SessionManager":
    """Create a session manager with temp database."""
    from gobby.storage.sessions import SessionManager

    return SessionManager(temp_db)


@pytest.fixture
def project_manager(temp_db: "HubDatabase") -> "LocalProjectManager":
    """Create a project manager with temp database."""
    from gobby.storage.projects import LocalProjectManager

    return LocalProjectManager(temp_db)


@pytest.fixture
def mcp_manager(temp_db: "HubDatabase") -> "LocalMCPManager":
    """Create an MCP manager with temp database."""
    from gobby.storage.mcp import LocalMCPManager

    return LocalMCPManager(temp_db)


@pytest.fixture
def fast_stop_hook_grace_window() -> Iterator[AsyncMock]:
    """Avoid real 5s shutdown delays in runner tests."""
    with patch(
        "gobby.runner_lifecycle._await_critical_stop_hook_grace_window",
        new=AsyncMock(),
    ) as mock_wait:
        yield mock_wait


@pytest.fixture
def mock_config() -> MagicMock:
    """Create a runner mock config with WebSocket disabled by default."""
    from tests.runner_helpers import apply_safe_runner_config_defaults

    config = MagicMock()
    config.daemon_port = 60887
    config.websocket = None
    return apply_safe_runner_config_defaults(config)


@pytest.fixture
def mock_config_with_websocket() -> MagicMock:
    """Create a runner mock config with WebSocket enabled."""
    from tests.runner_helpers import apply_safe_runner_config_defaults

    config = MagicMock()
    config.daemon_port = 60887
    config.websocket = MagicMock()
    config.websocket.enabled = True
    config.websocket.port = 60888
    config.websocket.ping_interval = 30
    config.websocket.ping_timeout = 10
    return apply_safe_runner_config_defaults(config)


def _init_git_repo(repo_path: Path) -> None:
    repo_path.mkdir()
    subprocess.run(
        ["git", "init", "-q", "-b", "main"],
        cwd=repo_path,
        check=True,
        timeout=10,
    )
    (repo_path / "README.md").write_text("test project\n")
    for name, value in (("user.name", "Gobby Tests"), ("user.email", "gobby-tests@example.com")):
        subprocess.run(["git", "config", name, value], cwd=repo_path, check=True, timeout=10)
    subprocess.run(["git", "add", "README.md"], cwd=repo_path, check=True, timeout=10)
    subprocess.run(
        [
            "git",
            "-c",
            "user.name=Gobby Tests",
            "-c",
            "user.email=gobby-tests@example.com",
            "commit",
            "--no-gpg-sign",
            "-q",
            "-m",
            "initial",
        ],
        cwd=repo_path,
        check=True,
        timeout=10,
    )


@pytest.fixture
def sample_project(
    project_manager: "LocalProjectManager",
    tmp_path: Path,
) -> dict[str, Any]:
    """Create a sample DB project with a marker and checkout on the pinned local machine.

    The checkout is registered on whichever machine id the test already treats as
    local (read at call time, never re-pinned), so sessions the test registers with
    its own pinned machine id keep passing the machine-ownership check.
    """
    from gobby.utils.machine_id import require_machine_id
    from tests.fixtures.isolated_checkout import install_isolated_checkout_project

    isolated = install_isolated_checkout_project(
        project_manager.db,
        tmp_path / "isolated-checkout",
        machine_id=require_machine_id(),
    )
    return isolated.project.to_dict()


@pytest.fixture
def isolated_checkout_factory(tmp_path: Path) -> "IsolatedCheckoutFactory":
    """Create isolated-checkout projects on the machine the test already treats as local.

    Replaces `LocalProjectManager(db).create(name=..., repo_path=...)`: each call
    gets its own checkout directory under tmp_path (or the `root` the test needs,
    such as a session cwd) plus a matching marker. The
    checkout is registered on the currently pinned local machine (read at call time,
    never re-pinned), so sessions the test registers against its own machine id keep
    passing the machine-ownership check.
    """
    from gobby.utils.machine_id import require_machine_id
    from tests.fixtures.isolated_checkout import install_isolated_checkout_project

    counter = 0

    def make(
        db: "HubDatabase",
        name: str,
        *,
        root: "str | Path | None" = None,
    ) -> "IsolatedCheckoutProject":
        nonlocal counter
        counter += 1
        checkout_root = (
            Path(root) if root is not None else tmp_path / "checkouts" / f"{counter}-{name}"
        )
        return install_isolated_checkout_project(
            db,
            checkout_root,
            name=name,
            machine_id=require_machine_id(),
        )

    return make


@pytest.fixture
def sample_git_project(
    project_manager: "LocalProjectManager",
    sample_project: dict[str, Any],
    tmp_path: Path,
) -> dict[str, Any]:
    """Create a sample project with a real git repo."""
    repo_path = tmp_path / "test-project"
    _init_git_repo(repo_path)
    from tests.fixtures.isolated_checkout import write_project_marker

    write_project_marker(repo_path, project_id=sample_project["id"], name="test-project")
    project = project_manager.update(
        sample_project["id"],
        repo_path=str(repo_path),
    )
    assert project is not None
    # Project rows no longer carry repo_path; expose the fixture's checkout root so
    # tests that run git inside it keep a single source for the path.
    return {**project.to_dict(), "repo_path": str(repo_path)}


@pytest.fixture
def default_config() -> "DaemonConfig":
    """Create a default DaemonConfig for testing."""
    from gobby.config.app import DaemonConfig

    return DaemonConfig()


@pytest.fixture
def mock_machine_id() -> Iterator[str]:
    """Mock the machine ID for consistent testing."""
    machine_id = "test-machine-id-12345"
    with patch("gobby.utils.machine_id.get_machine_id", return_value=machine_id):
        yield machine_id


@pytest.fixture
def mock_llm_service() -> MagicMock:
    """Create a mock LLM service for testing."""
    service = MagicMock()
    service.generate.return_value = "Mock LLM response"
    return service


@pytest.fixture
def mock_daemon_config() -> "MagicMock":
    """Create a mock daemon configuration for CLI tests.

    Provides daemon_port, websocket.port, logging directory,
    and disables the UI.
    """
    config = MagicMock()
    config.daemon_port = 60887
    config.websocket.port = 60888
    temp_root = Path(tempfile.gettempdir())
    config.logging.dir = os.environ.get("GOBBY_LOGGING_DIR", str(temp_root))
    config.ui.enabled = False
    # A bare MagicMock attribute is truthy; leave the managed-SRT preflight off
    # so CLI start tests never probe the machine's SRT install (#21033).
    config.agent_sandbox.enabled = False
    config.web_chat_sandbox.enabled = False
    config.databases.falkordb.password = None
    return config


@pytest.fixture(scope="session")
def _session_machine_identity(safe_gobby_home_dir: Path) -> str | None:
    """The machine identity resolved once for the whole test session."""
    from gobby.utils.machine_id import get_machine_id

    return get_machine_id()


@pytest.fixture(autouse=True)
def _stable_machine_identity(_session_machine_identity: str | None) -> Iterator[None]:
    """Re-pin the process machine-id cache after every test.

    Tests may clear or repoint the cache (tests/adapters/test_codex_machine_id.py)
    and tests may redirect GOBBY_HOME to homes with no machine_id file; the first
    identity derivation after such a clear would otherwise mint a fresh uuid that
    no schema seed has enrolled, cascading MachineNotRegistered / FK failures
    through every DB-backed test that follows.
    """
    yield
    if _session_machine_identity is not None:
        from gobby.utils import machine_id as machine_id_module

        with machine_id_module._cache_lock:
            machine_id_module._cached_machine_id = _session_machine_identity


@pytest.fixture(autouse=True)
def _clear_pending_message_reservations() -> Iterator[None]:
    """Clear in-flight pending-message reservations around every test.

    Reservations are process-wide and outlive a test's enricher, so a message
    id reused by a later test would otherwise read as held by a concurrent hook.
    """
    from gobby.hooks.pending_message_reservations import clear_pending_message_reservations

    clear_pending_message_reservations()
    yield
    clear_pending_message_reservations()


@pytest.fixture(autouse=True)
def _clear_worker_staging() -> Iterator[None]:
    """Clear receipt staging around every test.

    Production scopes hook handling to one delivery with worker_staging_scope()
    on the adapter worker thread (adapter_execution.run_adapter); tests that
    call RuleEngine.evaluate or hook handlers directly bypass that scope and
    bind a buffer into the pytest thread's own context, so staged one-shot
    payloads would otherwise accumulate there and leak into later tests'
    staged-effects metadata.
    """
    from gobby.hooks.receipt_effects import take_worker_staging

    take_worker_staging()
    yield
    take_worker_staging()


@pytest.fixture(autouse=True)
def reset_code_index_enabled_resolver(monkeypatch: pytest.MonkeyPatch) -> None:
    """Daemon startup installs a process-wide code-index resolver; each test starts unset (pins)."""
    from gobby.code_index import gcode_gateway

    monkeypatch.setattr(gcode_gateway, "_code_index_enabled", None)


@pytest.fixture(autouse=True)
def protect_production_resources(
    request: pytest.FixtureRequest,
    temp_dir: Path,
    safe_gobby_home_dir: Path,
) -> Iterator[None]:
    """
    Defensive fixture to prevent tests from touching production resources.

    Forces all tests to use temporary paths for home and logging,
    unless explicitly opting out with @pytest.mark.no_config_protection.

    """
    if request.node.get_closest_marker("no_config_protection"):
        yield
        return

    import os

    # Use function-scoped temp_dir for logs (per-test isolation)
    safe_logs_dir = temp_dir / "logs"
    safe_logs_dir.mkdir(exist_ok=True)

    safe_hooks_dir = temp_dir / "hooks"
    safe_hooks_dir.mkdir(exist_ok=True)

    # The home is shared by the whole session while the database resets per test, so a
    # workspace ownership receipt left by one test would refuse the next test's project
    # of the same name. Each test starts with no agent workspaces.
    shutil.rmtree(safe_gobby_home_dir / "agents_workspaces", ignore_errors=True)

    # Set environment variables as a first line of defense
    safe_config_file = safe_logs_dir / "config-test.yaml"
    env_vars = {
        "GOBBY_TEST_PROTECT": "1",  # Enable safety switch in app.py and cli/utils.py
        "GOBBY_HOME": str(safe_gobby_home_dir),
        "GOBBY_CONFIG_FILE": str(safe_config_file),  # Redirect config reads/writes
        "GOBBY_LOGGING_DIR": str(safe_logs_dir),
        "GOBBY_HOOKS_DIR": str(safe_hooks_dir),
    }

    with patch.dict(os.environ, env_vars):
        from gobby.config import app

        # Capture the REAL export_config_to_yaml to find rogue references
        try:
            _real_export_config_to_yaml: Any = app.export_config_to_yaml
        except AttributeError:
            _real_export_config_to_yaml = None

        def safe_export_config_to_yaml(config: Any, config_file: str | None = None) -> None:
            """Redirect config export to safe temp path during tests."""
            assert _real_export_config_to_yaml is not None
            if config_file is None:
                config_file = str(safe_config_file)
            else:
                # Redirect production paths to safe location
                resolved = Path(config_file).expanduser().resolve()
                real_gobby_home = Path("~/.gobby").expanduser().resolve()
                try:
                    if resolved.is_relative_to(real_gobby_home):
                        config_file = str(safe_config_file)
                except (ValueError, OSError):
                    pass
            _real_export_config_to_yaml(config, config_file=config_file)

        if _real_export_config_to_yaml is not None:
            p_export = patch(
                "gobby.config.app.export_config_to_yaml",
                side_effect=safe_export_config_to_yaml,
            )
            p_export.start()

        yield

        if _real_export_config_to_yaml is not None:
            p_export.stop()
