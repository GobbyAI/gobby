"""Isolated Python daemon for the v3 recorder, started the way the e2e fixtures start one.

The launch route is tests/e2e/conftest.py's: the same gdaemon front door over the Python
runner, the same readiness and cleanup helpers, and the same environment. This module only
replaces the pytest fixtures that wrap them (``postgres_db``, ``e2e_config``) with plain
context managers, so the recorder runs without pytest. Teardown follows this order:
the fixture MCP servers stop first, then the daemon tree, then the caller drops the per-run
database.
"""

from __future__ import annotations

import os
import re
import secrets
import shutil
import socket
import subprocess
import tempfile
import time
from collections.abc import Callable, Iterator, Mapping, Sequence
from contextlib import AbstractContextManager, ExitStack, contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Any

import httpx
from cryptography.fernet import Fernet

from gobby.identity import hash_password
from gobby.storage.api_keys import ensure_local_api_key
from gobby.storage.config_repository import ConfigRepository
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.utils.local_token import read_managed_signing_key
from tests.contracts import (
    pilot_key_set,
    pilot_policy,
    pilot_signing,
    pilot_teardown,
    recorder_v3_engines,
)
from tests.contracts.catalog.fakes.provider_http import LoopbackProvider, ScriptedReply
from tests.contracts.catalog.harness_startup import QDRANT_URL_KEY
from tests.contracts.comms.fake_edge import FakeEdge
from tests.contracts.recorder_v3_agents import (
    FAKE_AGENTS_KEY,
    apply_run_startup,
    await_back_notice,
)
from tests.contracts.recorder_v3_code_index import (
    CODE_INDEX_PROJECT_KEY,
    index_code_index_project,
)
from tests.contracts.recorder_v3_isolation import (
    GtermHostNotReadyError,
    isolated_daemon_env,
    issued_vector_urls,
    prebuild_native_bin,
    refuse_unissued_vector_url,
    require_provider_edge,
    start_isolated_daemon,
    stores_issued_since,
)
from tests.contracts.recorder_v3_mcp_fixtures import stop_mcp_fixtures
from tests.contracts.recorder_v3_redact import KEK_NAME
from tests.contracts.recorder_v3_startup import daemon_variables
from tests.contracts.recorder_v3_support import CAPTURE_QUIET_SECONDS, E2E_MACHINE_ID, RecorderError
from tests.e2e import conftest as e2e
from tests.fixtures.gdaemon_binary import stable_checkout_gdaemon
from tests.fixtures.hub_guard import guard_worktree_override
from tests.fixtures.postgres import TEST_USER_EMAIL, TEST_USER_ID, TEST_USER_NAME

if TYPE_CHECKING:
    from tests.contracts.recorder_v3 import RunDatabase

REPO_ROOT = Path(__file__).resolve().parents[2]
# The fixed row id of the startup Slack channel, written before the daemon starts.
CORPUS_SLACK_CHANNEL_ID = "5b0c7a1e-3f2d-4c8a-9e61-0c0a0c0a0001"
SCHEMA_APPLY_TIMEOUT_SECONDS = 300
LIVE_CHANNEL_CAP_SECONDS = 60.0
POLL_INTERVAL_SECONDS = 0.5
PROXY_NO_PROXY = "127.0.0.1,localhost,::1"
# Starts of one daemon, each in a fresh run, when its picked ports are taken before it binds them.
PORT_BIND_ATTEMPTS = 3
# The daemon's error log text for a bind on a port another process holds.
ADDRESS_IN_USE = "Address already in use"
# One day between session expiry passes, longer than any recording or replay on one daemon:
# only the start's own pass runs, so no pass idles or expires a seeded session mid-run.
SESSION_EXPIRY_INTERVAL_MINUTES = 24 * 60
# One day between terminal host health pings, for the same reason: every ping reconciles host
# inventory, which would orphan a seeded live terminal row whose host epoch is synthetic.
TERMINAL_HOST_HEALTH_INTERVAL_SECONDS = 24 * 60 * 60
# The daemon resolves its runtime configuration from config_store rows, not from config.yaml, so
# the quiet intervals are rows the run database holds before the start.
QUIET_RUN_CONFIG: dict[str, object] = {
    "session_lifecycle.expire_check_interval_minutes": SESSION_EXPIRY_INTERVAL_MINUTES,
    "terminal_host.health_interval_seconds": TERMINAL_HOST_HEALTH_INTERVAL_SECONDS,
}
# The name of the run-owned loopback fake a home's vector store URL defaults to.
DEFAULT_VECTORS_FAKE = "vectors"
# The one token a recorded or replayed answer holds in place of the default vectors fake's base
# URL, whose port differs on every run.
DEFAULT_VECTORS_TOKEN = "@default_vectors_url@"
_QDRANT_OK = {"status": "ok", "time": 0.0}
# The vector client's start calls, answered at once, so a daemon whose startup names no vector
# store neither reaches another Qdrant nor waits on unscripted replies. The same set the
# manifest's loopback vectors fakes script for the start.
DEFAULT_VECTOR_REPLIES: tuple[ScriptedReply, ...] = (
    ScriptedReply("GET", "/", body={"title": "qdrant", "version": "1.19.0"}),
    *(
        reply
        for collection in ("memories", "tool_embeddings")
        for reply in (
            ScriptedReply(
                "GET",
                f"/collections/{collection}/exists",
                body={"result": {"exists": False}, **_QDRANT_OK},
            ),
            ScriptedReply("PUT", f"/collections/{collection}", body={"result": True, **_QDRANT_OK}),
        )
    ),
    ScriptedReply(
        "POST", "/collections/memories/points/count", body={"result": {"count": 0}, **_QDRANT_OK}
    ),
)


class RecorderDaemonError(RuntimeError):
    """The isolated daemon could not be prepared or started."""


@dataclass(frozen=True)
class RecorderDaemon:
    """A running isolated daemon: its URLs, its home and the operator bearer."""

    http_url: str
    ws_port: int
    home: Path
    project_dir: Path
    pid: int
    test_user_password: str = field(default="", repr=False)
    test_user_password_hash: str = field(default="", repr=False)
    # The startup's named git histories, which a case's git seed builds in its checkout.
    git_histories: Mapping[str, Any] = field(default_factory=dict)
    launch: (
        tuple[e2e.DaemonInstance, Callable[[], AbstractContextManager[e2e.DaemonInstance | None]]]
        | None
    ) = field(default=None, repr=False, compare=False)
    # The run's signer keys by signed header block; the daemon holds their halves as secrets.
    signer_keys: Mapping[str, pilot_signing.SignerKey] = field(default_factory=dict, repr=False)
    # Every family's issued token declarations by block name, and the run's key for each, whose
    # public half this daemon's provider edge serves as the declared key set.
    issued_tokens: Mapping[str, Mapping[str, Any]] = field(default_factory=dict)
    issued_keys: Mapping[str, pilot_key_set.RunKey] = field(default_factory=dict, repr=False)
    # The base URL of the run-owned loopback vectors fake the home's seed patch names.
    default_vectors_url: str = ""

    def operator_headers(self) -> dict[str, str]:
        """Bearer headers for the bootstrap key, read from the isolated home."""
        return e2e.daemon_auth_headers(self.home)

    def operator_token(self) -> str:
        return e2e.daemon_token(self.home)

    @property
    def envelope_key(self) -> Path:
        """The home's envelope key file, which a sealed CLI home bound to this daemon holds too."""
        return self.home / KEK_NAME


def _backend_port_is_free(port: int) -> bool:
    """The front door proxies to its runner at port + 100, so that backend port must be free."""
    if port + 100 > 65535:
        return False
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        try:
            probe.bind(("0.0.0.0", port + 100))
        except OSError:
            return False
    return True


def _free_port_pair() -> tuple[int, int]:
    """Return two front-door ports, each with its backend port free (as e2e_config).

    The four ports, each public port and its backend at +100, must be distinct: a public port
    on the other's backend puts the front door's listener on the worker's bind.
    """
    ports: list[int] = []
    while len(ports) < 2:
        port = e2e.find_free_port()
        if any(abs(port - taken) <= 100 for taken in ports) or not _backend_port_is_free(port):
            continue
        ports.append(port)
    return ports[0], ports[1]


def first_start_on_fresh_ports[Started](
    start: Callable[[], Started], *, attempts: int = PORT_BIND_ATTEMPTS
) -> Started:
    """Call ``start`` until a start keeps its ports, at most ``attempts`` times; return it.

    Another process can take a picked port before the daemon binds it. A start whose daemon
    exits before health with an address-in-use bind error in its error log is made again from
    the top: ``start`` prepares its own run database and run root and picks its ports each
    call. A start whose gterm host missed its ready deadline is made again the same way, since
    the run retries that host only on a one-day interval. Any other failure, and the last
    attempt's, is raised as is.
    """
    if attempts < 1:
        raise ValueError(f"a daemon start needs at least one attempt, not {attempts}")
    for _ in range(attempts - 1):
        try:
            return start()
        except e2e.DaemonHealthTimeoutError as error:
            if not _lost_a_picked_port(error):
                raise
        except GtermHostNotReadyError:
            continue
    return start()


@contextmanager
def started_on_fresh_ports[Started](
    start: Callable[[], AbstractContextManager[Started]],
    *,
    attempts: int = PORT_BIND_ATTEMPTS,
) -> Iterator[Started]:
    """Enter ``start()`` through ``first_start_on_fresh_ports`` and yield what it starts."""
    with ExitStack() as stack:
        yield first_start_on_fresh_ports(lambda: stack.enter_context(start()), attempts=attempts)


def _lost_a_picked_port(error: e2e.DaemonHealthTimeoutError) -> bool:
    """Whether the daemon exited before health because a picked port was already bound."""
    tail = error.error_log_tail
    exited = error.process_status.startswith("exited")
    return exited and "failed to bind" in tail and ADDRESS_IN_USE in tail


def _write_envelope_key(path: Path) -> None:
    """Write a fresh synthetic Fernet key to ``path``, created at mode 0600 and never shown."""
    path.unlink(missing_ok=True)
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, "wb") as handle:
        handle.write(Fernet.generate_key())
    path.chmod(0o600)


def _write_home(home: Path, *, database_url: str, http_port: int, ws_port: int) -> Path:
    """Write the isolated home the e2e config fixture writes; return the config path.

    The home also holds the secret store's envelope key: a synthetic key generated for this home
    at mode 0600, so each run's daemon wraps its data key with a key of its own, never one of the
    account's real home. A sealed CLI home bound to this daemon holds the same key.
    """
    home.mkdir(parents=True, exist_ok=True)
    (home / "machine_id").write_text(E2E_MACHINE_ID)
    _write_envelope_key(home / KEK_NAME)
    log_dir = home / "logs"
    log_dir.mkdir(parents=True, exist_ok=True)
    files_home = home / "files"
    files_home.mkdir(mode=0o700, exist_ok=True)
    config_path = home / "config.yaml"
    config_path.write_text(
        f"""
daemon_port: {http_port}
test_mode: true
database_url: "{home / "hub-postgres.db"}"

websocket:
  enabled: true
  port: {ws_port}
  ping_interval: 30
  ping_timeout: 10

logging:
  client: "{log_dir}/client.log"
  client_error: "{log_dir}/client_error.log"

session_lifecycle:
  idle_timeout_minutes: 60
  max_sessions_per_machine: 10
  cleanup_interval_minutes: 5

gobby-tasks:
  expansion:
    enabled: false
  validation:
    enabled: false

code_index:
  enabled: false

embeddings:
  api_base: "http://127.0.0.1:11434/v1"

memory:
  dream:
    enabled: false

session_summary:
  summary_file_path: "{home}/session_summaries"
"""
    )
    bootstrap_path = home / "bootstrap.yaml"
    bootstrap_path.write_text(
        f"""
hub_backend: postgres
database_url: {database_url}
daemon_port: {http_port}
bind_host: localhost
websocket_port: {ws_port}
files_home: {files_home}
front_door:
  enabled: true
"""
    )
    bootstrap_path.chmod(0o600)
    return config_path


def _apply_schema(database_url: str, home: Path) -> None:
    """Apply the checkout's gdaemon schema to the per-run database, under the isolated home.

    The step runs the stable copy of the build output, which no other process's cargo run
    removes while the schema applies.
    """
    gdaemon = stable_checkout_gdaemon(REPO_ROOT, os.environ, "gdaemon")
    env = {
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "HOME": str(home),
        "GOBBY_DATABASE_URL": database_url,
    }
    result = subprocess.run(
        [str(gdaemon), "schema", "apply"],
        env=env,
        capture_output=True,
        text=True,
        timeout=SCHEMA_APPLY_TIMEOUT_SECONDS,
        check=False,
    )
    if result.returncode != 0:
        raise RecorderDaemonError(f"gdaemon schema apply failed: {result.stderr.strip()}")


def _seed_rows(database: PostgresHubDatabase, password_hash: str) -> None:
    """Insert the user and the machine the isolated daemon registers as, as the hub seed does.

    The user's password hash is computed from a password the run generates.
    """
    with database.transaction() as connection:
        connection.execute(
            """
            INSERT INTO users (id, email, name, password_hash)
            VALUES (%s, %s, %s, %s)
            ON CONFLICT (id) DO NOTHING
            """,
            (TEST_USER_ID, TEST_USER_EMAIL, TEST_USER_NAME, password_hash),
        )
        connection.execute(
            """
            INSERT INTO machines (id, owner_user_id)
            VALUES (%s, %s)
            ON CONFLICT (id) DO NOTHING
            """,
            (E2E_MACHINE_ID, TEST_USER_ID),
        )


def seed_runtime_config(
    database: PostgresHubDatabase,
    project_root: Path,
    socket_dir: Path,
    *,
    vectors_url: str | None = None,
) -> None:
    """Write the e2e runtime state and the quiet run intervals as the daemon's config rows.

    Both go in the e2e seed's one config patch, so the configuration revision a recorded case
    reads is the same as without the quiet intervals. ``vectors_url``, the run's default vector
    store, rides the same patch; a later startup writer that names its own store replaces it.
    """
    values = dict(QUIET_RUN_CONFIG)
    if vectors_url is not None:
        values[QDRANT_URL_KEY] = vectors_url
    e2e._seed_e2e_runtime_state(
        database,
        project_root,
        terminal_host_socket_dir=socket_dir,
        extra_values=values,
    )


def default_vectors_fake() -> LoopbackProvider:
    """A run-owned loopback vectors fake, not yet started, that answers the vector client's
    start calls (``DEFAULT_VECTOR_REPLIES``)."""
    return LoopbackProvider(DEFAULT_VECTORS_FAKE, DEFAULT_VECTOR_REPLIES)


def require_five_digit_port(port: int) -> int:
    """Return ``port`` when it has five digits; refuse any other.

    A recorded size counts the characters of a config answer, the default vectors URL's port
    among them, so a port of another length would move the size. The kernel's default ephemeral
    ranges have only five-digit ports.
    """
    if not 10_000 <= port <= 65_535:
        raise RecorderError(f"the default vectors fake needs a five-digit port, not {port}")
    return port


def default_vectors_as_token(value: Any, url: str) -> Any:
    """Return a copy of ``value`` with each occurrence of ``url`` in its strings written as
    ``DEFAULT_VECTORS_TOKEN``; an empty ``url`` masks nothing.

    A match ends where no further port digit follows, so a longer port is never cut short.
    """
    if not url:
        return value
    pattern = re.compile(re.escape(url) + r"(?![0-9])")

    def rewrite(node: Any) -> Any:
        if isinstance(node, str):
            return pattern.sub(DEFAULT_VECTORS_TOKEN, node)
        if isinstance(node, Mapping):
            return {key: rewrite(item) for key, item in node.items()}
        if isinstance(node, list):
            return [rewrite(item) for item in node]
        return node

    return rewrite(value)


def effective_vector_url(database: PostgresHubDatabase) -> object:
    """The vector store URL the daemon will resolve from the run database's config rows.

    A stored key the registry no longer knows is skipped: the daemon's first boot drops it.
    """
    snapshot = ConfigRepository(database).read(resolve_secrets=False, unknown_keys="skip")
    return snapshot.values.get(QDRANT_URL_KEY)


def worktree_override_accepted(base_url: str) -> bool:
    """Whether the hub guard accepts the base URL for the linked-worktree daemon override.

    The guard is given a copy of this environment, so nothing here writes ``os.environ``.
    """
    return guard_worktree_override(dict(os.environ), base_url, None)


@contextmanager
def recorder_daemon(
    *,
    base_url: str,
    database_url: str,
    startup: Mapping[str, Any] | None = None,
    edge: FakeEdge | None = None,
) -> Iterator[RecorderDaemon]:
    """Start one isolated daemon on ``database_url`` and stop it on exit.

    ``base_url`` is the guarded DATABASE_URL the run derives from; ``database_url`` is the run's
    own database. The caller owns the database and drops it after this context exits. ``startup``
    is one family's startup block: its config, channel rows and secrets are written before the
    daemon starts. ``edge`` is the provider edge the daemon's outbound HTTPS is routed through;
    without one the daemon is refused before anything is prepared.
    """
    require_provider_edge(edge, "a recorder daemon")
    with isolated_daemon(database_url, base_url, startup, edge) as daemon:
        yield daemon


@contextmanager
def own_run_daemon(
    *, startup: Mapping[str, Any] | None = None, edge: FakeEdge | None = None
) -> Iterator[tuple[RunDatabase, RecorderDaemon]]:
    """A run database of its own and a recorder daemon started on it, both closed on exit.

    A start that loses a picked port is made again in a fresh run database, whose daemon has a
    fresh temporary run root and freshly picked ports. A missing provider edge is refused before
    any run database opens.
    """
    from tests.contracts import recorder_v3

    require_provider_edge(edge, "a recorder daemon in its own run")

    @contextmanager
    def own_run() -> Iterator[tuple[RunDatabase, RecorderDaemon]]:
        with (
            recorder_v3.open_run_database() as run,
            recorder_daemon(
                base_url=run.base_url, database_url=run.url, startup=startup, edge=edge
            ) as daemon,
        ):
            yield run, daemon

    with started_on_fresh_ports(own_run) as started:
        yield started


def provider_edge_variables(edge: FakeEdge) -> dict[str, str]:
    """The child-map variables that route the daemon's HTTPS through the edge.

    The loopback addresses stay direct, and the test authority is the trust root.
    """
    host, port = edge.address
    return {
        "HTTPS_PROXY": f"http://{host}:{port}",
        "https_proxy": f"http://{host}:{port}",
        "NO_PROXY": PROXY_NO_PROXY,
        "no_proxy": PROXY_NO_PROXY,
        "SSL_CERT_FILE": str(edge.ca_path()),
    }


def _await_quiet(edge: FakeEdge) -> None:
    """Return once the edge log has been unchanged for the quiet period."""
    last_count = len(edge.hits())
    last_change = time.monotonic()
    while time.monotonic() - last_change < CAPTURE_QUIET_SECONDS:
        time.sleep(0.05)
        count = len(edge.hits())
        if count != last_count:
            last_count, last_change = count, time.monotonic()


def _await_live_channel(daemon: RecorderDaemon, edge: FakeEdge) -> None:
    """Wait until the startup Slack channel is active, then clear the edge log.

    Startup hits (the channel's initialization) fall before any capture window, so the log is
    cleared only once the channel is live and the edge has been quiet.
    """
    deadline = time.monotonic() + LIVE_CHANNEL_CAP_SECONDS
    status: dict[str, Any] = {}
    # A readiness poll of the daemon's own loopback port, never proxied.
    with httpx.Client(
        base_url=daemon.http_url,
        headers=daemon.operator_headers(),
        timeout=10.0,
        trust_env=False,
        follow_redirects=False,
    ) as client:
        while True:
            response = client.get(f"/api/comms/channels/{CORPUS_SLACK_CHANNEL_ID}/status")
            status = response.json() if response.status_code == 200 else {}
            if status.get("active") is True and status.get("init_error") is None:
                break
            if time.monotonic() >= deadline:
                raise RecorderDaemonError(f"the startup Slack channel is not live: {status}")
            time.sleep(POLL_INTERVAL_SECONDS)
    _await_quiet(edge)
    edge.clear()


def apply_signed_startup(
    startup: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    home: Path,
    project_root: Path,
    families: Mapping[str, Mapping[str, Any]] | None = None,
) -> tuple[dict[str, pilot_signing.SignerKey], tuple[str, ...]]:
    """Apply one daemon's startup entry with fresh signer keys for every signed header the
    family files declare (``families`` when given): each secret a declaration names receives
    the daemon's half. Return the keys the run's sender signs with, held in memory, and the
    files the run startup installed on the run PATH."""
    signer_keys, signer_secrets = pilot_signing.run_signers(families)
    written = apply_run_startup(
        startup,
        database=database,
        home=home,
        project_root=project_root,
        machine_id=E2E_MACHINE_ID,
        signer_secrets=signer_secrets,
    )
    return signer_keys, written


def serve_issued_keys(
    edge: pilot_key_set.KeySetEdge,
    families: Mapping[str, Mapping[str, Any]] | None = None,
) -> tuple[dict[str, Mapping[str, Any]], dict[str, pilot_key_set.RunKey]]:
    """Every family's issued token declarations by block name (the family files on disk when
    ``families`` is None), and one run's fresh key for each, whose public half ``edge`` now
    serves at the declaration's key set URL. The keys stay in memory."""
    families = families if families is not None else pilot_policy.load_family_policies()
    declarations = {
        str(entry): declaration
        for document in families.values()
        for entry, declaration in (document.get("issued_tokens") or {}).items()
    }
    return declarations, pilot_key_set.serve_run_key_sets(edge, declarations)


@contextmanager
def isolated_daemon(
    database_url: str,
    base_url: str,
    startup: Mapping[str, Any] | None,
    edge: FakeEdge | None,
    *,
    run_root: Path | None = None,
    audit_root: Path | None = None,
    path_bin_entries: Sequence[str] = (),
    loopback_urls: Sequence[str] = (),
) -> Iterator[RecorderDaemon]:
    """Start one daemon through the recorder's own launcher, with an explicit child map.

    The run root is the e2e project directory and holds the run home, the run-owned native bin
    directory and the write-audit log. A root the caller does not pass is a fresh temporary
    directory, removed on exit; a passed root is left for the caller. A missing provider edge
    is refused before any directory, project or process is prepared. ``path_bin_entries``
    names the files this start already wrote into the run's ``path-bin``; startup declares its
    own PATH files alongside them.

    The home's vector store URL is seeded with a run-owned loopback vectors fake, which stops
    when this scope exits; a startup that names its own store replaces it. Before the spawn the
    effective URL is read back from the run database and refused unless the run issued it: an
    issued store, the fake, or one of ``loopback_urls`` (the run's harness fakes and proxy).
    """
    present_edge = require_provider_edge(edge, "an isolated daemon")
    if not worktree_override_accepted(base_url):
        raise RecorderDaemonError("the hub guard refused the worktree daemon override")
    owned = run_root is None
    root = (run_root or Path(tempfile.mkdtemp(prefix="gobby_v3_"))).resolve()
    root.mkdir(parents=True, exist_ok=True)
    socket_dir = e2e.create_host_socket_dir()
    database: PostgresHubDatabase | None = None
    password = secrets.token_urlsafe(32)
    vectors_scope = ExitStack()
    try:
        e2e.build_e2e_project(root, initial_branch="main")
        home = root / ".gobby-home"
        http_port, ws_port = _free_port_pair()
        config_path = _write_home(
            home, database_url=database_url, http_port=http_port, ws_port=ws_port
        )
        prebuild_native_bin(root)
        _apply_schema(database_url, home)
        database = PostgresHubDatabase(database_url)
        password_hash = hash_password(password)
        _seed_rows(database, password_hash)
        vectors = vectors_scope.enter_context(default_vectors_fake())
        require_five_digit_port(vectors.port)
        seed_runtime_config(database, root, socket_dir, vectors_url=vectors.base_url)
        ensure_local_api_key(database, E2E_MACHINE_ID, home / "bootstrap.yaml")
        # The persistent capability key exists before the start, so it is registered before the
        # first case and the daemon reads the same key rather than creating one.
        read_managed_signing_key(home / "bootstrap.yaml")
        signer_keys: dict[str, pilot_signing.SignerKey] = {}
        written: tuple[str, ...] = ()
        issued_tokens: dict[str, Mapping[str, Any]] = {}
        issued_keys: dict[str, pilot_key_set.RunKey] = {}
        # The process-wide issue log before this run's startup writers: only what they add is
        # this run's own.
        stores_before = recorder_v3_engines.issued_stores()
        if startup is not None:
            signer_keys, written = apply_signed_startup(
                startup, database=database, home=home, project_root=root
            )
            # Served before the start, so the daemon's first key-set fetch reads this run's.
            issued_tokens, issued_keys = serve_issued_keys(present_edge)
        # Every startup writer has run, so the run's own stores are fixed now: a store issued
        # later belongs to another run, and none of this run's spawns may reach it.
        own_stores = stores_issued_since(stores_before, recorder_v3_engines.issued_stores())
        issued = issued_vector_urls(own_stores, (*loopback_urls, vectors.base_url))
        # The seeding pool is closed before the start: a daemon a replay module shares across
        # its tests holds no pool of this process open past the test that started it.
        database.close()
        database = None
        env = isolated_daemon_env(
            home,
            base_url=base_url,
            edge_variables=provider_edge_variables(present_edge),
            audit_root=audit_root,
            path_bin_entries=(*path_bin_entries, *written) if written else path_bin_entries,
        )
        env.update(daemon_variables(startup))

        def launch() -> AbstractContextManager[e2e.DaemonInstance | None]:
            # Before a restart every case seed has run too: the URL this spawn will resolve is
            # in the rows now, so each spawn reads it first.
            reader = PostgresHubDatabase(database_url)
            try:
                refuse_unissued_vector_url(effective_vector_url(reader), issued)
            finally:
                reader.close()
            return start_isolated_daemon(
                root, (config_path, http_port, ws_port), env=env, host_socket_dir=socket_dir
            )

        with launch() as instance:
            try:
                assert instance is not None
                daemon = RecorderDaemon(
                    http_url=instance.http_url,
                    ws_port=instance.ws_port,
                    home=home,
                    project_dir=root,
                    pid=instance.pid,
                    test_user_password=password,
                    test_user_password_hash=password_hash,
                    git_histories=dict((startup or {}).get("git_histories") or {}),
                    launch=(instance, launch),
                    signer_keys=signer_keys,
                    issued_tokens=issued_tokens,
                    issued_keys=issued_keys,
                    default_vectors_url=vectors.base_url,
                )
                if startup is not None and startup.get("channels"):
                    _await_live_channel(daemon, present_edge)
                if startup is not None and startup.get(FAKE_AGENTS_KEY):
                    await_back_notice(home)
                if startup is not None and startup.get(CODE_INDEX_PROJECT_KEY):
                    index_code_index_project(
                        run_root=root,
                        home=home,
                        daemon_url=daemon.http_url,
                        database_url=database_url,
                    )
                yield daemon
            finally:
                # A fixture MCP server runs under the run root, and the start checks that no
                # process of the run is left as its scope exits, so the fixtures stop here.
                stop_mcp_fixtures(root)
    finally:
        # The daemon has stopped by now, so its default vectors fake stops first.
        vectors_scope.close()
        if database is not None:
            database.close()
        # A backstop for fixtures started before a start that never reached its scope.
        stop_mcp_fixtures(root)
        pilot_teardown.stop_run_hosts(socket_dir, root)
        shutil.rmtree(socket_dir, ignore_errors=True)
        if owned:
            shutil.rmtree(root, ignore_errors=True)
