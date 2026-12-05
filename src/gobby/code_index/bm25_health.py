"""Health checks and targeted recovery for pg_search BM25 indexes."""

from __future__ import annotations

import time
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from typing import Any

import psycopg
from psycopg import sql
from psycopg.errors import QueryCanceled

from gobby.storage.hub.operation_deadline import current_database_operation_deadline
from gobby.storage.hub.write_fence import RawRoute, guarded

BM25_INDEXES = (
    "public.code_symbols_search_bm25",
    "public.code_content_search_bm25",
)
BM25_REPAIR_COMMAND = "gobby postgres repair-code-index"

_REPAIR_LOCK_NAME = "gobby:code-index-bm25-repair"
_CORRUPTION_SQLSTATES = {"XX000", "XX001", "XX002"}


def _row_value(row: Any, key: str, position: int) -> Any:
    if isinstance(row, Mapping):
        return row.get(key)
    return row[position]


def _verification_check(row: Any) -> dict[str, Any]:
    details = _row_value(row, "details", 2)
    return {
        "name": str(_row_value(row, "check_name", 0)),
        "passed": bool(_row_value(row, "passed", 1)),
        "details": None if details is None else str(details),
    }


def unavailable_bm25_status(error: str) -> dict[str, Any]:
    """Return the stable degraded payload when PostgreSQL cannot be inspected."""
    return _status_payload(
        [_index_payload(name, state="error", error=error) for name in BM25_INDEXES]
    )


def verify_bm25_indexes(conn: Any) -> dict[str, Any]:
    """Verify every required BM25 index without mutating it."""
    return _status_payload([_verify_index(conn, name) for name in _required_index_names(conn)])


def bm25_index_presence(conn: Any) -> dict[str, Any]:
    """Report whether every required BM25 index exists, without verifying segments.

    ``pdb.verify_index`` checksums every segment, so per-request daemon status uses
    this catalog lookup; startup, repair and ``gobby postgres status`` verify fully.
    """
    indexes = []
    for name in _required_index_names(conn):
        row = conn.execute("SELECT to_regclass(%s)::text AS index_name", (name,)).fetchone()
        present = row is not None and _row_value(row, "index_name", 0) is not None
        indexes.append(_index_payload(name, state="present" if present else "missing"))
    return {
        "healthy": all(item["state"] == "present" for item in indexes),
        "repair_command": BM25_REPAIR_COMMAND,
        "indexes": indexes,
    }


def repair_bm25_indexes(
    dsn: str,
    *,
    timeout_seconds: float = 900,
    connect_timeout: int = 5,
    lock_poll_seconds: float = 0.25,
    route: RawRoute | None = None,
) -> dict[str, Any]:
    """Verify and selectively rebuild damaged BM25 indexes.

    ``route`` names the connection inside its hub's family and, for an armed runner
    hub, runs each REINDEX in its own guarded transaction.
    """
    fence = None if route is None else route.fence
    try:
        with psycopg.connect(
            dsn,
            connect_timeout=connect_timeout,
            autocommit=True,
            # psycopg drops a None parameter, so a dormant route adds nothing.
            application_name=None if route is None else route.application_name,
        ) as conn:
            conn.execute(
                "SELECT set_config('statement_timeout', %s, false)",
                (f"{max(1, int(timeout_seconds * 1000))}ms",),
            )
            if not _acquire_repair_lock(
                conn,
                timeout_seconds=timeout_seconds,
                poll_seconds=lock_poll_seconds,
            ):
                status = verify_bm25_indexes(conn)
                if status["healthy"]:
                    return status
                return _with_status_error(
                    status,
                    f"timed out waiting for BM25 repair lock after {timeout_seconds:g}s",
                )

            try:
                before = verify_bm25_indexes(conn)
                damaged = {item["name"] for item in before["indexes"] if item["state"] == "damaged"}
                rebuild_errors: dict[str, str] = {}
                for name in damaged:
                    try:
                        with guarded(conn, fence):
                            conn.execute(
                                sql.SQL("REINDEX INDEX {}").format(_qualified_identifier(name))
                            )
                    except psycopg.Error as exc:
                        rebuild_errors[name] = _postgres_error(exc)

                after = verify_bm25_indexes(conn)
                for item in after["indexes"]:
                    name = item["name"]
                    item["repaired"] = name in damaged and item["state"] == "healthy"
                    if name in rebuild_errors:
                        item["state"] = "error"
                        item["error"] = f"REINDEX failed: {rebuild_errors[name]}"
                after["healthy"] = all(item["state"] == "healthy" for item in after["indexes"])
                return after
            finally:
                conn.execute(
                    "SELECT pg_advisory_unlock(hashtextextended(%s, 0))",
                    (_REPAIR_LOCK_NAME,),
                )
    except psycopg.Error as exc:
        return unavailable_bm25_status(_postgres_error(exc))


def render_bm25_status(status: dict[str, Any]) -> list[str]:
    """Render the code-index portion of PostgreSQL status output."""
    lines = [f"Code index:  {'healthy' if status.get('healthy') else 'degraded'}"]
    for item in status.get("indexes", []):
        suffix = " (repaired)" if item.get("repaired") else ""
        lines.append(f"  {item['name']}: {item['state']}{suffix}")
        if item.get("error"):
            lines.append(f"    Error: {item['error']}")
    if not status.get("healthy"):
        lines.append(f"  Repair: {status.get('repair_command', BM25_REPAIR_COMMAND)}")
    return lines


@contextmanager
def _verification_transaction(conn: Any) -> Iterator[None]:
    """Isolate each check for both native connections and an enclosing hub transaction."""
    transaction = getattr(conn, "transaction", None)
    if callable(transaction):
        with transaction():
            yield
        return

    savepoint = conn.savepoint("gobby_bm25_verification")
    try:
        yield
    except BaseException:
        savepoint.rollback()
        raise
    finally:
        savepoint.release()


def _verify_index(conn: Any, name: str) -> dict[str, Any]:
    try:
        with _verification_transaction(conn):
            row = conn.execute(
                "SELECT to_regclass(%s)::text AS index_name",
                (name,),
            ).fetchone()
            if row is None or _row_value(row, "index_name", 0) is None:
                return _index_payload(
                    name,
                    state="missing",
                    error="required BM25 index is missing; run PostgreSQL setup/migrations",
                )
            rows = conn.execute(
                """
                SELECT check_name, passed, details
                FROM pdb.verify_index(%s::regclass, on_error_stop => true)
                """,
                (name,),
            ).fetchall()
    except psycopg.Error as exc:
        if isinstance(exc, QueryCanceled) and current_database_operation_deadline() is not None:
            raise
        state = "damaged" if exc.sqlstate in _CORRUPTION_SQLSTATES else "error"
        return _index_payload(name, state=state, error=_postgres_error(exc))

    checks = [_verification_check(row) for row in rows]
    if not checks:
        return _index_payload(
            name,
            state="error",
            error="pdb.verify_index returned no verification checks",
        )
    state = "healthy" if all(check["passed"] for check in checks) else "damaged"
    error = None
    if state == "damaged":
        error = "; ".join(
            str(check["details"] or check["name"]) for check in checks if not check["passed"]
        )
    return _index_payload(name, state=state, checks=checks, error=error)


def _acquire_repair_lock(
    conn: Any,
    *,
    timeout_seconds: float,
    poll_seconds: float,
) -> bool:
    deadline = time.monotonic() + max(0, timeout_seconds)
    while True:
        row = conn.execute(
            "SELECT pg_try_advisory_lock(hashtextextended(%s, 0)) AS acquired",
            (_REPAIR_LOCK_NAME,),
        ).fetchone()
        if row and bool(_row_value(row, "acquired", 0)):
            return True
        if time.monotonic() >= deadline:
            return False
        time.sleep(min(poll_seconds, max(0, deadline - time.monotonic())))


def _qualified_identifier(name: str) -> sql.Identifier:
    schema, index = name.split(".", 1)
    return sql.Identifier(schema, index)


def _required_index_names(conn: Any) -> tuple[str, ...]:
    """Qualify required indexes with the connection's active schema."""
    row = conn.execute("SELECT current_schema() AS schema_name").fetchone()
    value = _row_value(row, "schema_name", 0) if row else None
    schema = str(value) if value else "public"
    return tuple(f"{schema}.{name.rsplit('.', 1)[1]}" for name in BM25_INDEXES)


def _index_payload(
    name: str,
    *,
    state: str,
    checks: list[dict[str, Any]] | None = None,
    error: str | None = None,
) -> dict[str, Any]:
    return {
        "name": name,
        "state": state,
        "repaired": False,
        "checks": checks or [],
        "error": error,
    }


def _status_payload(indexes: list[dict[str, Any]]) -> dict[str, Any]:
    return {
        "healthy": all(item["state"] == "healthy" for item in indexes),
        "repair_command": BM25_REPAIR_COMMAND,
        "indexes": indexes,
    }


def _with_status_error(status: dict[str, Any], error: str) -> dict[str, Any]:
    for item in status["indexes"]:
        if item["state"] != "healthy":
            item["error"] = f"{item['error']}; {error}" if item["error"] else error
    return status


def _postgres_error(exc: psycopg.Error) -> str:
    parts: list[str] = []
    diag = getattr(exc, "diag", None)
    for value in (
        getattr(diag, "message_primary", None),
        getattr(diag, "message_detail", None),
        getattr(diag, "message_hint", None),
    ):
        if value and value not in parts:
            parts.append(str(value))
    fallback = str(exc).strip()
    if fallback and fallback not in parts:
        parts.append(fallback)
    return ": ".join(parts) or type(exc).__name__
