"""Every PostgreSQL connection source in src/gobby has a stated route around the write fence.

A worker mutation commits only inside a guarded transaction, so each place that builds a
connection is listed here with the reason it cannot commit an unfenced worker write: it
runs the prelude, it cannot mutate, or it never runs inside the worker. A new constructor
fails this test until it is listed, and a listed site that no longer exists fails it too.
"""

from __future__ import annotations

import ast
from pathlib import Path

import pytest

pytestmark = pytest.mark.unit

REPO_ROOT = Path(__file__).resolve().parents[3]
SOURCE_ROOT = REPO_ROOT / "src" / "gobby"
CONNECT_OWNERS = frozenset({"psycopg", "Connection", "AsyncConnection"})
POOL_CONSTRUCTORS = frozenset({"ConnectionPool", "AsyncConnectionPool"})

FENCED = "fenced: every mutating transaction runs the write-fence prelude"
READ_ONLY = "read-only: issues no mutation"
OUT_OF_WORKER = "out of worker: an operator CLI or install path the worker never runs"

# (path under src/gobby, enclosing qualified name) -> route
ROUTES: dict[tuple[str, str], str] = {
    ("storage/hub/postgres.py", "PostgresHubDatabase.__init__"): (
        f"{FENCED}; the runner pool arms at construction and its fast path is off when armed"
    ),
    ("storage/hub/postgres.py", "PostgresHubDatabase.open_runtime_async_connection"): (
        f"{READ_ONLY}: the hub-named listener socket only issues LISTEN"
    ),
    ("storage/hub/postgres_pool.py", "open_advisory_lock_connection"): (
        "hub-named session-lock holder: takes session advisory locks only; the locked body "
        "runs on the fenced pool"
    ),
    ("storage/hub/async_ops.py", "_run_child"): (
        f"{FENCED}; run_bounded_db takes the hub name and the fence from the runner database; "
        "a READ ONLY caller keeps the hub name and runs no prelude"
    ),
    ("memory/services/secondary_reconciliation.py", "memory_row_session"): (
        f"{FENCED}; every SQL slice and the crossref rebuild run the prelude"
    ),
    ("code_index/bm25_health.py", "repair_bm25_indexes"): (
        f"{FENCED}; each REINDEX runs in its own guarded transaction"
    ),
    ("mcp_proxy/oauth_keepalive.py", "oauth_server_lock"): (
        "hub-named session-lock holder: holds the OAuth lock only; the token write runs on "
        "the fenced pool"
    ),
    ("runtime_grants/lease_view.py", "RuntimeLeaseView.bind"): (
        f"{READ_ONLY}: reads the deployment row and refuses an epoch other than the launch one"
    ),
    ("storage/hub/pool_census.py", "_run_activity_census"): (
        f"{READ_ONLY}: samples pg_stat_activity"
    ),
    ("runner_init/helpers.py", "init_hub_database"): (
        f"{READ_ONLY}: a login probe that connects and closes"
    ),
    ("runner_gate.py", "_run_gate_request"): (
        f"{OUT_OF_WORKER}: the standalone Python-mode gate; gdaemon gates a marked worker"
    ),
    ("storage/schema_contract.py", "verify_catalog_test_cluster"): (
        f"{OUT_OF_WORKER}: the catalog preflight against the isolated test cluster"
    ),
    ("storage/maintenance_epoch.py", "_connect"): (
        f"{OUT_OF_WORKER}: hub restore, reached only from the postgres backup CLI"
    ),
    ("cli/hub_backup/_stores.py", "_code_collection_owners"): OUT_OF_WORKER,
    ("cli/hub_backup/_stores.py", "collect_postgres_identity"): OUT_OF_WORKER,
    ("cli/hub_backup/_stores.py", "collect_row_count_probes"): OUT_OF_WORKER,
    ("cli/hub_backup/_stores.py", "collect_schema_object_counts"): OUT_OF_WORKER,
    ("cli/hub_backup/_stores.py", "collect_source_roles"): OUT_OF_WORKER,
    ("cli/hub_backup/_stores.py", "drain_ephemeral_principals"): OUT_OF_WORKER,
    ("cli/hub_backup/_stores.py", "_server_version"): OUT_OF_WORKER,
    ("cli/hub_backup/rehearsal.py", "_database_target"): OUT_OF_WORKER,
    ("cli/installers/postgres.py", "_postgres_status_payload"): OUT_OF_WORKER,
    ("cli/installers/postgres.py", "_pg_isready"): OUT_OF_WORKER,
    ("cli/installers/postgres.py", "_probe_create_extension"): OUT_OF_WORKER,
    ("cli/installers/remote_preflight.py", "_connect_postgres"): OUT_OF_WORKER,
    ("cli/postgres_backup.py", "_collect_source_metadata"): OUT_OF_WORKER,
    ("cli/postgres_backup.py", "_reset_postgres_database"): OUT_OF_WORKER,
    ("cli/postgres_backup.py", "_run_post_restore_probes"): OUT_OF_WORKER,
}

# The only callers allowed to skip the prelude: a server-enforced READ ONLY snapshot.
READ_ONLY_SNAPSHOT_SITES = frozenset(
    {
        ("storage/config_repository.py", "ConfigRepository.read"),
        ("storage/config_repository.py", "ConfigRepository.read_bounded"),
        ("storage/tasks/_queries.py", "task_read_snapshot"),
        ("mcp_proxy/tools/sessions/_readonly_query.py", "_run"),
    }
)
# The pool forwards the snapshot flag as read_only_snapshot, and only through these frames.
SNAPSHOT_FORWARDERS = frozenset(
    {
        ("storage/hub/postgres.py", "PostgresHubDatabase.bounded_transaction"),
        ("storage/hub/postgres.py", "PostgresHubDatabase.read_only_snapshot"),
        ("storage/hub/postgres.py", "PostgresHubDatabase._native_transaction"),
        ("storage/hub/postgres.py", "PostgresHubDatabase._transaction_context"),
    }
)
SNAPSHOT_KEYWORDS = frozenset({"repeatable_read_read_only", "read_only_snapshot"})
# Raw bounded reads that run READ ONLY instead of the prelude.
RAW_READ_ONLY_CALLS = frozenset({"run_bounded_db", "_run_child"})
RAW_READ_ONLY_SITES = frozenset(
    {
        ("memory/dream/related.py", "_keyword_hits_bulk"),
        ("memory/dream/related.py", "_hydrate_hits"),
        ("storage/hub/async_ops.py", "run_bounded_db"),
    }
)


def _attribute_parts(node: ast.expr) -> list[str]:
    parts: list[str] = []
    while isinstance(node, ast.Attribute):
        parts.append(node.attr)
        node = node.value
    if isinstance(node, ast.Name):
        parts.append(node.id)
    return list(reversed(parts))


class _Sites(ast.NodeVisitor):
    """Collect (enclosing qualified name, call) for the calls one predicate selects."""

    def __init__(self, tree: ast.Module) -> None:
        self._scope: list[str] = []
        self.connections: list[tuple[str, int]] = []
        self.read_only_snapshots: list[tuple[str, int]] = []
        self.raw_read_only: list[tuple[str, int]] = []
        self._psycopg_connect = {
            alias.asname or alias.name
            for node in ast.walk(tree)
            if isinstance(node, ast.ImportFrom) and node.module == "psycopg"
            for alias in node.names
            if alias.name == "connect"
        }
        self._pool_names = {
            alias.asname or alias.name
            for node in ast.walk(tree)
            if isinstance(node, ast.ImportFrom) and node.module == "psycopg_pool"
            for alias in node.names
            if alias.name in POOL_CONSTRUCTORS
        }
        self.visit(tree)

    def _scoped(self, node: ast.FunctionDef | ast.AsyncFunctionDef | ast.ClassDef) -> None:
        self._scope.append(node.name)
        self.generic_visit(node)
        self._scope.pop()

    visit_FunctionDef = _scoped
    visit_AsyncFunctionDef = _scoped
    visit_ClassDef = _scoped

    def visit_Call(self, node: ast.Call) -> None:
        parts = _attribute_parts(node.func)
        where = (".".join(self._scope), node.lineno)
        if (
            (len(parts) >= 2 and parts[-1] == "connect" and parts[-2] in CONNECT_OWNERS)
            or (len(parts) == 1 and parts[0] in self._psycopg_connect | self._pool_names)
            or (len(parts) >= 2 and parts[-1] in POOL_CONSTRUCTORS and parts[0] == "psycopg_pool")
        ):
            self.connections.append(where)
        if parts[-1:] == ["read_only_snapshot"] or any(
            keyword.arg in SNAPSHOT_KEYWORDS and not _is_false(keyword.value)
            for keyword in node.keywords
        ):
            self.read_only_snapshots.append(where)
        if (
            parts
            and parts[-1] in RAW_READ_ONLY_CALLS
            and any(
                keyword.arg == "read_only" and not _is_false(keyword.value)
                for keyword in node.keywords
            )
        ):
            self.raw_read_only.append(where)
        self.generic_visit(node)


def _is_false(value: ast.expr) -> bool:
    return isinstance(value, ast.Constant) and value.value is False


Sites = dict[tuple[str, str], list[int]]


def _scan() -> tuple[Sites, Sites, Sites]:
    connections: Sites = {}
    snapshots: Sites = {}
    raw_read_only: Sites = {}
    for path in sorted(SOURCE_ROOT.rglob("*.py")):
        relative = path.relative_to(SOURCE_ROOT).as_posix()
        sites = _Sites(ast.parse(path.read_text(encoding="utf-8"), filename=str(path)))
        for scope, line in sites.connections:
            connections.setdefault((relative, scope), []).append(line)
        for scope, line in sites.read_only_snapshots:
            snapshots.setdefault((relative, scope), []).append(line)
        for scope, line in sites.raw_read_only:
            raw_read_only.setdefault((relative, scope), []).append(line)
    return connections, snapshots, raw_read_only


def test_every_connection_constructor_has_a_fence_route() -> None:
    connections, _, _ = _scan()

    unlisted = {site: lines for site, lines in connections.items() if site not in ROUTES}
    stale = sorted(site for site in ROUTES if site not in connections)
    assert unlisted == {}, (
        "These build a PostgreSQL connection with no stated write-fence route. Fence their "
        f"mutating transactions or prove them read-only or out of the worker: {unlisted}"
    )
    assert stale == [], f"These listed routes no longer build a connection: {stale}"


def test_only_the_audited_readers_skip_the_prelude() -> None:
    _, snapshots, raw_read_only = _scan()

    # The pool's own frames forward the flag; every other caller must be audited.
    assert set(snapshots) - SNAPSHOT_FORWARDERS == READ_ONLY_SNAPSHOT_SITES
    assert set(raw_read_only) == RAW_READ_ONLY_SITES
