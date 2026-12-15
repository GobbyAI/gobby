"""Python-generated vectors for the native managed-credential writers (A1-RUNTIME, R3 and R20).

Four documents are written under ``tests/runtime_grants/vectors/``:

- ``bootstrap_json.json``: the scoped DSN ``ManagedCredentialManager._scoped_dsn`` builds, and the
  bytes and modes ``ManagedCredentialManager._materialize_bootstrap`` writes;
- ``grant_rewrite.json``: the bytes ``write_grant_file`` writes for a launch grant, the bytes
  ``rewrite_managed_grant_file`` writes for its successor, and the rewrite's refusals;
- ``capability_expiry_notice.json``: the ``inter_session_messages`` rows
  ``_report_capability_expiry`` leaves on an isolated migrated hub after each call: the calls
  that add no row, the first report, and the repeat for the same expiry that adds no second row;
- ``signed_request_mac.json``: the MAC ``signed_request_mac`` makes for each signed route, under
  the key ``derive_signed_request_key`` derives from a capability payload's signature.

Every key, password, signing secret and token is a fixed synthetic test value. Clocks are fixed,
so each document is identical on every run; ``test_a1_vectors.py`` regenerates and compares.

The R20 leak scan (``tests/contracts/pilot_scan.py``) covers these files, so each password and
transport token is written as its placeholder ``@redacted:<name>@`` wherever it appears, and the
document's ``placeholder_values_hex`` maps each name to its value's UTF-8 bytes in hex. A
consumer writes the values back (``substituted``) before comparing bytes.

Run: ``uv run python -m tests.runtime_grants.generate_a1_vectors`` with ``DATABASE_URL`` naming
the isolated test hub.
"""

from __future__ import annotations

import json
import os
import stat
import sys
import tempfile
import uuid
from collections.abc import Iterator, Mapping, Sequence
from contextlib import AbstractContextManager, contextmanager
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import patch

from starlette.datastructures import QueryParams

from gobby.runtime_grants.launch import rewrite_managed_grant_file, write_grant_file
from gobby.runtime_grants.schema import GrantBundle
from gobby.runtime_grants.signed_request import (
    PROTECTED_RUNS_OPERATION,
    PROTECTED_RUNS_PATH,
    RESTART_OPERATION,
    RESTART_PATH,
    derive_signed_request_key,
    signed_request_mac,
)
from gobby.runtime_grants.signing import sign_grant
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.hub.protocol import Row, Transaction
from gobby.storage.managed_credentials import ManagedCredentialManager
from gobby.utils import local_token
from gobby.utils.local_token import (
    AgentApiTokenClaims,
    issue_agent_api_token,
    managed_capability_signature,
)

VECTORS_DIR = Path(__file__).resolve().parent / "vectors"
GOLDEN_GRANT = Path(__file__).resolve().parent / "golden" / "direct_datastores.json"

BOOTSTRAP_FILE = "bootstrap_json.json"
GRANT_REWRITE_FILE = "grant_rewrite.json"
NOTICE_FILE = "capability_expiry_notice.json"
SIGNED_REQUEST_FILE = "signed_request_mac.json"

# Synthetic test material. None of it is a credential anything accepts outside these vectors.
SIGNING_KEY = bytes([0x5A]) * 32
GRANT_SIGNING_SECRET = "a1-vector-grant-signing-secret"
SUCCESSOR_SIGNING_SECRET = "a1-vector-grant-signing-secret-next"
ROLE_PASSWORD = "a1-vector-role-password"
SUCCESSOR_PASSWORD = "a1-vector-successor-password"

MACHINE_ID = "21000000-0000-4000-8000-000000000002"
PROJECT_ID = "a1000000-0000-4000-8000-000000000001"
SESSION_ID = "a1000000-0000-4000-8000-000000000002"
PARENT_SESSION_ID = "a1000000-0000-4000-8000-000000000003"
EXECUTION_ID = "a1000000-0000-4000-8000-000000000004"
OTHER_EXECUTION_ID = "a1000000-0000-4000-8000-000000000005"
MISSING_RUN_ID = "a1000000-0000-4000-8000-000000000006"
USER_ID = "a1000000-0000-4000-8000-000000000007"

ISSUED_AT = 1_767_225_600
EXPIRES_AT = ISSUED_AT + 3_000
SUCCESSOR_ISSUED_AT = ISSUED_AT + 1_200
SUCCESSOR_EXPIRES_AT = SUCCESSOR_ISSUED_AT + 3_000
CLAIMS_EXP = 1_767_229_200
LAUNCH_TOKEN_TTL_SECONDS = 3_000

HUB_PASSWORD = "a1-vector-hub-password"
HUB_CONNINFOS = (
    f"postgresql://gobby_vector_hub:{HUB_PASSWORD}@127.0.0.1:60892/gobby_vector"
    "?options=-ctimezone%3DUTC",
    "host=127.0.0.1 port=60892 dbname=gobby_vector user=gobby_vector_hub "
    f"password={HUB_PASSWORD} options=-ctimezone=UTC",
)
PLACEHOLDER_VALUES_KEY = "placeholder_values_hex"


def placeholder(name: str) -> str:
    """The pilot scan's placeholder form for the value named ``name``."""
    return f"@redacted:{name}@"


def _replace_strings(node: Any, replacements: Sequence[tuple[str, str]]) -> Any:
    if isinstance(node, str):
        for old, new in replacements:
            node = node.replace(old, new)
        return node
    if isinstance(node, Mapping):
        return {key: _replace_strings(value, replacements) for key, value in node.items()}
    if isinstance(node, list):
        return [_replace_strings(value, replacements) for value in node]
    return node


def placeholdered(document: Mapping[str, Any], values: Mapping[str, str]) -> dict[str, Any]:
    """``document`` with each named value written as its placeholder in every string, longest
    value first, and the values recorded hex-encoded under ``placeholder_values_hex``."""
    if not all(values.values()):
        raise ValueError("a placeholdered value is empty")
    ordered = sorted(values.items(), key=lambda item: len(item[1]), reverse=True)
    replaced: dict[str, Any] = _replace_strings(
        document, [(value, placeholder(name)) for name, value in ordered]
    )
    replaced[PLACEHOLDER_VALUES_KEY] = {
        name: value.encode().hex() for name, value in sorted(values.items())
    }
    return replaced


def substituted(document: Mapping[str, Any]) -> dict[str, Any]:
    """``document`` with every placeholder written back as its recorded value."""
    values = {
        placeholder(name): bytes.fromhex(encoded).decode()
        for name, encoded in document[PLACEHOLDER_VALUES_KEY].items()
    }
    body = {key: value for key, value in document.items() if key != PLACEHOLDER_VALUES_KEY}
    restored: dict[str, Any] = _replace_strings(body, sorted(values.items()))
    return restored


@dataclass(frozen=True)
class _ConninfoDatabase:
    """The credential database seen only through its conninfo: the writers vectored here run
    no query, so any query is a vector bug."""

    url: str

    @property
    def conninfo(self) -> str:
        return self.url

    def fetchone(self, sql: str, params: Sequence[Any] | Mapping[str, Any] = ()) -> Row | None:
        raise AssertionError(f"the bootstrap vector runs no query: {sql}")

    def fetchall(self, sql: str, params: Sequence[Any] | Mapping[str, Any] = ()) -> list[Row]:
        raise AssertionError(f"the bootstrap vector runs no query: {sql}")

    def transaction(self) -> AbstractContextManager[Transaction]:
        raise AssertionError("the bootstrap vector opens no transaction")


def _mode(path: Path) -> str:
    return oct(stat.S_IMODE(path.stat().st_mode))


def build_bootstrap_vector(work: Path) -> dict[str, Any]:
    """The scoped DSN of each hub conninfo, and the bootstrap.json each one materializes."""
    cases: list[dict[str, Any]] = []
    execution = uuid.UUID(EXECUTION_ID)
    role_name = f"gobby_agent_{execution.hex}_1"
    expires_at = datetime.fromtimestamp(EXPIRES_AT, UTC)
    for index, conninfo in enumerate(HUB_CONNINFOS):
        runtime_root = work / f"conninfo-{index}" / "runtime" / "managed-executions"
        manager = ManagedCredentialManager(
            database=_ConninfoDatabase(conninfo),
            machine_id=uuid.UUID(MACHINE_ID),
            runtime_root=runtime_root,
        )
        scoped_dsn = manager._scoped_dsn(role_name, ROLE_PASSWORD, execution)
        path = manager._materialize_bootstrap(
            managed_execution_id=execution,
            role_name=role_name,
            generation=1,
            expires_at=expires_at,
            scoped_dsn=scoped_dsn,
        )
        cases.append(
            {
                "name": f"conninfo_{index}",
                "hub_conninfo": conninfo,
                "role_name": role_name,
                "password": ROLE_PASSWORD,
                "managed_execution_id": EXECUTION_ID,
                "credential_generation": 1,
                "expires_at": expires_at.isoformat(),
                "scoped_dsn": scoped_dsn,
                "path": path.relative_to(runtime_root).as_posix(),
                "bytes": path.read_text(encoding="utf-8"),
                "file_mode": _mode(path),
                "execution_dir_mode": _mode(path.parent),
                "runtime_root_mode": _mode(runtime_root),
                "directory_entries": sorted(entry.name for entry in path.parent.iterdir()),
            }
        )
    document = {
        "description": (
            "ManagedCredentialManager._scoped_dsn and _materialize_bootstrap outputs "
            "(storage/managed_credentials.py); synthetic values only"
        ),
        "cases": cases,
    }
    return placeholdered(document, {"hub_password": HUB_PASSWORD, "role_password": ROLE_PASSWORD})


@contextmanager
def _fixed_clock(seconds: int) -> Iterator[None]:
    """Fix the capability token clock, as the renewal tests do."""
    with patch("gobby.utils.local_token.time.time", return_value=float(seconds)):
        yield


def _launch_grant() -> GrantBundle:
    """The golden direct grant as an agent-run launch grant with synthetic secrets, signed."""
    document = json.loads(GOLDEN_GRANT.read_text(encoding="utf-8"))
    document["principal"] = {
        "kind": "agent_run",
        "machine_id": MACHINE_ID,
        "project_id": PROJECT_ID,
        "execution_id": EXECUTION_ID,
        "session_id": SESSION_ID,
        "code_overlay_project_id": None,
    }
    capabilities = document["capabilities"]
    capabilities["falkordb"]["password"] = "a1-vector-falkor-password"
    capabilities["qdrant"]["api_key"] = "a1-vector-qdrant-key"
    capabilities["postgres"] = {
        "mode": "direct",
        "dsn": f"user=gobby_agent_launch password={ROLE_PASSWORD} dbname=gobby_vector",
        "role_name": "gobby_agent_launch",
        "credential_generation": 1,
        "valid_until": EXPIRES_AT,
    }
    document["issued_at"] = ISSUED_AT
    document["expires_at"] = EXPIRES_AT
    document["deployment"] = {"token": "a1a1a1a1deadbe01", "fencing_epoch": 1}
    return sign_grant(GrantBundle.model_validate(document), GRANT_SIGNING_SECRET)


def _launch_token(grant: GrantBundle) -> str:
    principal = grant.principal
    with _fixed_clock(ISSUED_AT):
        return issue_agent_api_token(
            SIGNING_KEY,
            agent_run_id=str(principal.execution_id),
            session_id=str(principal.session_id),
            project_id=principal.project_id,
            machine_id=principal.machine_id,
            timeout_seconds=LAUNCH_TOKEN_TTL_SECONDS,
        )


@dataclass(frozen=True)
class RewriteInputs:
    """The successor credential ``rewrite_managed_grant_file`` writes into a launch grant."""

    managed_execution_id: str = EXECUTION_ID
    scoped_dsn: str = (
        f"user=gobby_agent_successor password={SUCCESSOR_PASSWORD} dbname=gobby_vector"
    )
    role_name: str = "gobby_agent_successor"
    credential_generation: int = 2
    issued_at: int = SUCCESSOR_ISSUED_AT
    expires_at: int = SUCCESSOR_EXPIRES_AT
    deployment_token: str = "a1a1a1a1deadbe02"
    fencing_epoch: int = 2
    signing_secret: str = SUCCESSOR_SIGNING_SECRET

    def as_json(self) -> dict[str, Any]:
        return dict(self.__dict__)


def _rewrite(path: Path, inputs: RewriteInputs) -> Path:
    """``rewrite_managed_grant_file`` with the vector's signing key and a fixed clock."""
    with (
        patch.object(local_token, "read_managed_signing_key", return_value=SIGNING_KEY),
        _fixed_clock(inputs.issued_at),
    ):
        return rewrite_managed_grant_file(
            path,
            managed_execution_id=inputs.managed_execution_id,
            scoped_dsn=inputs.scoped_dsn,
            role_name=inputs.role_name,
            credential_generation=inputs.credential_generation,
            issued_at=datetime.fromtimestamp(inputs.issued_at, UTC),
            expires_at=datetime.fromtimestamp(inputs.expires_at, UTC),
            deployment_token=inputs.deployment_token,
            fencing_epoch=inputs.fencing_epoch,
            signing_secret=inputs.signing_secret,
        )


def _refusal(path: Path, inputs: RewriteInputs) -> dict[str, Any]:
    before = path.read_bytes()
    try:
        _rewrite(path, inputs)
    except ValueError as error:
        return {
            "error": type(error).__name__,
            "message": str(error),
            "file_unchanged": path.read_bytes() == before,
        }
    raise AssertionError(f"the rewrite of {path.parent.name} was expected to refuse")


def build_grant_rewrite_vector(work: Path) -> dict[str, Any]:
    """Launch grant bytes, each successor rewrite's bytes, and the rewrite refusals."""
    grant = _launch_grant()
    token = _launch_token(grant)
    inputs = RewriteInputs()
    successor_token = ""
    cases: list[dict[str, Any]] = []
    for name, launch_token in (("with_managed_api_token", token), ("without_token", None)):
        path = work / name / "grant.json"
        write_grant_file(path, grant, managed_api_token=launch_token)
        launch_bytes = path.read_text(encoding="utf-8")
        launch_mode = _mode(path)
        dir_mode = _mode(path.parent)
        _rewrite(path, inputs)
        if launch_token is not None:
            successor_token = json.loads(path.read_text(encoding="utf-8"))["managed_api_token"]
        cases.append(
            {
                "name": name,
                "launch_bytes": launch_bytes,
                "launch_file_mode": launch_mode,
                "launch_dir_mode": dir_mode,
                "rewritten_bytes": path.read_text(encoding="utf-8"),
                "rewritten_file_mode": _mode(path),
                "directory_entries": sorted(entry.name for entry in path.parent.iterdir()),
            }
        )
    refusals: list[dict[str, Any]] = []
    for name, mode in (("group_readable", 0o640), ("other_readable", 0o604)):
        path = work / name / "grant.json"
        write_grant_file(path, grant, managed_api_token=token)
        os.chmod(path, mode)
        refusals.append({"name": name, "file_mode": oct(mode), **_refusal(path, inputs)})
    path = work / "other_execution" / "grant.json"
    write_grant_file(path, grant, managed_api_token=token)
    other = RewriteInputs(managed_execution_id=OTHER_EXECUTION_ID)
    refusals.append(
        {
            "name": "other_execution",
            "managed_execution_id": OTHER_EXECUTION_ID,
            **_refusal(path, other),
        }
    )
    document = {
        "description": (
            "write_grant_file and rewrite_managed_grant_file outputs (runtime_grants/launch.py); "
            "each capability token clock is fixed at its issued_at; synthetic values only"
        ),
        "signing_key_hex": SIGNING_KEY.hex(),
        "launch_token_ttl_seconds": LAUNCH_TOKEN_TTL_SECONDS,
        "launch_signing_secret": GRANT_SIGNING_SECRET,
        "rewrite_inputs": inputs.as_json(),
        "cases": cases,
        "refusals": refusals,
    }
    return placeholdered(
        document,
        {
            "role_password": ROLE_PASSWORD,
            "successor_password": SUCCESSOR_PASSWORD,
            "launch_managed_api_token": token,
            "successor_managed_api_token": successor_token,
        },
    )


NOTICE_ROWS_SQL = (
    "SELECT jsonb_build_object("
    "'id', id::text, 'from_session', from_session::text, 'to_session', to_session::text, "
    "'content', content, 'priority', priority, 'message_type', message_type, "
    "'metadata_json', metadata_json::text, 'delivered_at_is_null', delivered_at IS NULL, "
    "'columns', (SELECT jsonb_agg(key ORDER BY key) FROM jsonb_object_keys(to_jsonb(m)) AS key)"
    ")::text AS row FROM inter_session_messages AS m ORDER BY id"
)


def _seed_notice_rows(database: PostgresHubDatabase) -> None:
    """A user, machine and project, the parent and child sessions, and the child's live run."""
    with database.transaction() as connection:
        connection.execute(
            "INSERT INTO users (id, email, name, password_hash) VALUES (%s, %s, %s, %s)",
            (USER_ID, f"{USER_ID}@vector.invalid", "vector", "unused"),
        )
        connection.execute(
            "INSERT INTO machines (id, owner_user_id) VALUES (%s, %s)", (MACHINE_ID, USER_ID)
        )
        connection.execute(
            "INSERT INTO projects (id, name) VALUES (%s, %s)", (PROJECT_ID, "a1-vector")
        )
        sessions = ((PARENT_SESSION_ID, "a1-vector/parent"), (SESSION_ID, "a1-vector/child"))
        for seq, (session, external) in enumerate(sessions, start=1):
            connection.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,"
                " seq_num) VALUES (%s, %s, %s, 'claude', %s, 'active', %s)",
                (session, external, MACHINE_ID, PROJECT_ID, seq),
            )
        connection.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,"
            " provider, prompt, status) VALUES (%s, %s, %s, %s, 'claude', 'synthetic', 'running')",
            (EXECUTION_ID, MACHINE_ID, PARENT_SESSION_ID, SESSION_ID),
        )


def _claims(run_id: str | None) -> AgentApiTokenClaims:
    return AgentApiTokenClaims(
        session_id=SESSION_ID,
        project_id=PROJECT_ID,
        machine_id=MACHINE_ID,
        iat=CLAIMS_EXP - 3_600,
        exp=CLAIMS_EXP,
        agent_run_id=run_id,
        kind="agent_run",
    )


def _rows(database: PostgresHubDatabase) -> list[Any]:
    return [json.loads(str(row["row"])) for row in database.fetchall(NOTICE_ROWS_SQL)]


def build_notice_vector(database_url: str) -> dict[str, Any]:
    """The capability_expired notice rows after each call, on an isolated migrated hub."""
    from gobby.servers.routes.runtime_handshake import _report_capability_expiry
    from tests.fixtures.postgres import isolated_migrated_database

    with isolated_migrated_database(database_url) as url:
        database = PostgresHubDatabase(url)
        try:
            _seed_notice_rows(database)
            server = SimpleNamespace(services=SimpleNamespace(database=database))
            calls: list[dict[str, Any]] = []
            for name, run_id in (
                ("no_agent_run_claim", None),
                ("run_not_found", MISSING_RUN_ID),
                ("first_report", EXECUTION_ID),
                ("repeat_same_exp", EXECUTION_ID),
            ):
                _report_capability_expiry(server, _claims(run_id))
                calls.append({"name": name, "agent_run_id": run_id, "rows": _rows(database)})
        finally:
            database.close()
    metadata = {
        "child_session_id": SESSION_ID,
        "dedupe_key": str(CLAIMS_EXP),
        "event": "capability_expired",
        "run_id": EXECUTION_ID,
    }
    payload = json.dumps(metadata, sort_keys=True)
    return {
        "description": (
            "_report_capability_expiry (servers/routes/runtime_handshake.py) through "
            "notify_parent_of_recovery (agents/resume_finalization.py) on an isolated migrated "
            "hub: every row after each call, in order. sent_at is the write clock and is not "
            "kept; no row is ever delivered. agent_runs.parent_session_id is NOT NULL, so a run "
            "with no parent is reachable only as a run id that names no run."
        ),
        "parent_session_id": PARENT_SESSION_ID,
        "child_session_id": SESSION_ID,
        "agent_run_id": EXECUTION_ID,
        "claims_exp": CLAIMS_EXP,
        "dedupe_payload": payload,
        "id_name": f"gobby:agent-recovery:{PARENT_SESSION_ID}:{payload}",
        "calls": calls,
    }


def build_signed_request_vector() -> dict[str, Any]:
    """The MAC of one request for each signed route, and of the queries that need decoding."""
    payload = "eyJzeW50aGV0aWMiOiJwYXlsb2FkIn0"
    nonce = "synthetic-nonce"
    key = derive_signed_request_key(managed_capability_signature(SIGNING_KEY, payload))
    restart = ("POST", RESTART_PATH, RESTART_OPERATION)
    protected_runs = ("GET", PROTECTED_RUNS_PATH, PROTECTED_RUNS_OPERATION)
    cases = []
    for name, (method, path, operation), query, body in (
        ("restart_with_body", restart, "", '{"reason":"caf\u00e9"}'),
        ("protected_runs", protected_runs, "", ""),
        ("repeated_and_unsorted_query", protected_runs, "b=2&a=2&a=1", ""),
        ("decoded_query", protected_runs, "name=a+b%20%C3%A9%F0%9F%99%82&del=%7F", ""),
        ("blank_and_bare_query", protected_runs, "blank=&&bare&=unnamed", ""),
        ("invalid_utf8_query", protected_runs, "bad=%FF%C3", ""),
    ):
        mac = signed_request_mac(
            key,
            operation=operation,
            method=method,
            path=path,
            query=QueryParams(query).multi_items(),
            body=body.encode(),
            nonce=nonce,
            encoded_payload=payload,
        )
        cases.append(
            {
                "name": name,
                "operation": operation,
                "method": method,
                "path": path,
                "query": query,
                "body": body,
                "mac": mac,
            }
        )
    return {
        "signing_key_hex": SIGNING_KEY.hex(),
        "encoded_payload": payload,
        "nonce": nonce,
        "cases": cases,
    }


def build_documents(database_url: str) -> dict[str, dict[str, Any]]:
    """Every vector document by file name, built in a private temporary directory."""
    with tempfile.TemporaryDirectory(prefix="a1-vectors-") as directory:
        work = Path(directory)
        return {
            BOOTSTRAP_FILE: build_bootstrap_vector(work / "bootstrap"),
            GRANT_REWRITE_FILE: build_grant_rewrite_vector(work / "grant"),
            NOTICE_FILE: build_notice_vector(database_url),
            SIGNED_REQUEST_FILE: build_signed_request_vector(),
        }


def render(document: Mapping[str, Any]) -> str:
    return json.dumps(document, indent=2, sort_keys=True) + "\n"


def main() -> int:
    database_url = os.environ.get("DATABASE_URL")
    if not database_url:
        print("DATABASE_URL must name the isolated test hub", file=sys.stderr)
        return 2
    VECTORS_DIR.mkdir(exist_ok=True)
    for name, document in build_documents(database_url).items():
        (VECTORS_DIR / name).write_text(render(document), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
