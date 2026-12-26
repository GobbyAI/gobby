"""Check whether this worktree is ready to run tests."""

from __future__ import annotations

import ast
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
from ipaddress import ip_address
from pathlib import Path
from time import monotonic
from typing import cast
from urllib.parse import urlsplit
from uuid import UUID

GUARD = Path("tests/fixtures/hub_guard.py")
NATIVE = Path("src/gobby/utils/native_bin.py")
MIGRATIONS = Path("crates/gcore/assets/schema/migrations")
SCHEMA_PIN = Path("src/gobby/storage/schema_expected_identity.json")
RECORDING = Path("tests/contracts/http/runtime_handshake.json")
GUARD_NAMES = {
    "TEST_HUB_PORTS",
    "LOOPBACK_HOSTS",
    "TEST_HUB_USER",
    "TEST_HUB_DBNAME",
    "REDIRECT_ENV",
    "PROFILE_ENV",
}
KINDS = ("rust", "rust-db", "python")
USAGE = (
    "Run uv run --no-project --offline --no-python-downloads python -I -B "
    "scripts/test_setup_check.py {rust,rust-db,python}."
)


def command(
    args: list[str], root: Path, env: dict[str, str], deadline: float
) -> subprocess.CompletedProcess[str] | None:
    remaining = deadline - monotonic()
    if remaining <= 0:
        return None
    try:
        return subprocess.run(
            args,
            cwd=root,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=remaining,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None


def worktree_status(root: Path, deadline: float) -> bool:
    env = {
        "PATH": os.environ.get("PATH", os.defpath),
        "GIT_OPTIONAL_LOCKS": "0",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
    }
    head = command(["git", "rev-parse", "--show-toplevel", "HEAD"], root, env, deadline)
    if head is None or head.returncode or len(lines := head.stdout.splitlines()) != 2:
        return False
    top, commit = lines
    if Path(top).resolve() != root or not re.fullmatch(r"(?:[a-f0-9]{40}|[a-f0-9]{64})", commit):
        return False
    tracked = command(
        ["git", "-c", "core.fsmonitor=false", "status", "--porcelain", "--untracked-files=no"],
        root,
        env,
        deadline,
    )
    if tracked is None or tracked.returncode:
        return False
    state = "changed" if tracked.stdout else "clean"
    print(f"Worktree root verified, commit {commit}, tracked files: {state}")
    return True


def json_object(path: Path) -> dict[str, object]:
    value: object = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(value, dict):
        raise ValueError("expected object")
    return cast("dict[str, object]", value)


def valid_project(root: Path) -> bool:
    try:
        value = json_object(root / ".gobby/project.json").get("id")
        return isinstance(value, str) and UUID(value).int != 0
    except (ValueError, OSError, RecursionError):
        return False


def schema_errors(root: Path) -> list[str]:
    try:
        pin = json_object(root / SCHEMA_PIN)
        migrations = list((root / MIGRATIONS).glob("[0-9]*_*.sql"))
        latest = max(migrations, key=lambda path: int(path.name.split("_", 1)[0]))
        version = int(latest.name.split("_", 1)[0])
        checksum = hashlib.sha256(latest.read_bytes()).hexdigest()
        if pin.get("latest_version") != version or pin.get("latest_checksum") != checksum:
            raise ValueError("wrong migration identity")
    except (ValueError, OSError, RecursionError):
        return [
            "Schema pin does not match the checkout migration head. Repair on this checkout with "
            "uv run python scripts/generate_schema_expected_identity.py --gdaemon "
            "target/debug/gdaemon after building gdaemon."
        ]

    try:
        current: object = json_object(root / RECORDING)
        for key in ("response", "body", "grant", "schema_identity"):
            if not isinstance(current, dict):
                raise ValueError("wrong recording shape")
            current = cast("dict[str, object]", current).get(key)
        if not isinstance(current, dict) or any(
            current.get(key) != value for key, value in pin.items()
        ):
            raise ValueError("stale recording")
    except (ValueError, OSError, RecursionError):
        return [
            "Recorded runtime_handshake.json differs from the checkout schema. Re-record on the "
            "isolated hub with GOBBY_RECORD_HTTP_CONTRACTS=1 GOBBY_TEST_PROTECT=1 uv run pytest "
            "tests/contracts/test_http_corpus.py -k test_record_http_contracts."
        ]
    return []


def literals(source: Path, names: set[str]) -> dict[str, object]:
    """Read guard constants without importing a test module or running checkout code."""
    values: dict[str, object] = {}
    for statement in ast.parse(source.read_text(encoding="utf-8")).body:
        if not isinstance(statement, ast.Assign) or len(statement.targets) != 1:
            continue
        target = statement.targets[0]
        if not isinstance(target, ast.Name) or target.id not in names:
            continue
        value = statement.value
        if (
            isinstance(value, ast.Call)
            and isinstance(value.func, ast.Name)
            and value.func.id == "frozenset"
            and len(value.args) == 1
            and not value.keywords
        ):
            value = value.args[0]
        values[target.id] = ast.literal_eval(value)
    if values.keys() != names:
        raise ValueError("missing guard constants")
    return values


def hub_endpoint(root: Path) -> tuple[str, int, str, str] | None:
    try:
        guard = literals(root / GUARD, GUARD_NAMES)
        redirects, profile = guard["REDIRECT_ENV"], guard["PROFILE_ENV"]
        if not isinstance(redirects, tuple) or not isinstance(profile, str):
            return None
        if any(not isinstance(name, str) or os.environ.get(name) for name in (*redirects, profile)):
            return None
        url = os.environ.get("DATABASE_URL", "")
        if not url or any(ord(char) < 33 or ord(char) == 127 for char in url):
            return None
        parsed = urlsplit(url)
        host, port = parsed.hostname, parsed.port
        ports, hosts = guard["TEST_HUB_PORTS"], guard["LOOPBACK_HOSTS"]
        user, database = guard["TEST_HUB_USER"], guard["TEST_HUB_DBNAME"]
        if (
            parsed.scheme not in {"postgres", "postgresql"}
            or parsed.query
            or parsed.fragment
            or host is None
            or not isinstance(hosts, set)
            or host not in hosts
            or not isinstance(ports, tuple)
            or port is None
            or port not in ports
            or not isinstance(user, str)
            or not isinstance(database, str)
            or parsed.username != user
            or parsed.path != f"/{database}"
        ):
            return None
        # A worktree can edit its guard. The probe still takes only literal loopback IPs.
        address = ip_address("127.0.0.1" if host == "localhost" else host)
        if not address.is_loopback or "%" in host:
            return None
        return str(address), port, user, database
    except (OSError, ValueError, SyntaxError, RecursionError):
        return None


def hub_error(root: Path, deadline: float) -> str | None:
    endpoint = hub_endpoint(root)
    if endpoint is None:
        return (
            "DATABASE_URL is missing or fails the isolated hub guard. Use the isolated hub export "
            "command in CONTRIBUTING.md and unset PostgreSQL redirect overrides."
        )
    ready = shutil.which("pg_isready")
    if ready is None:
        return "pg_isready is unavailable. Install the client tools (brew install libpq on macOS)."
    host, port, user, database = endpoint
    result = command(
        [ready, "-q", "-t", "1", "-h", host, "-p", str(port), "-U", user, "-d", database],
        root,
        {},
        min(deadline, monotonic() + 2),
    )
    if result is None or result.returncode:
        return (
            "The isolated hub is not ready. Start it with "
            "docker compose -f docker-compose.test.yml up -d --wait postgres-test."
        )
    return None


def python_environment_matches(root: Path, deadline: float) -> bool:
    venv = root / ".venv"
    interpreter = venv / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
    uv = shutil.which("uv")
    if (
        uv is None
        or venv.is_symlink()
        or interpreter.parent.is_symlink()
        or (venv / "pyvenv.cfg").is_symlink()
        or not (venv / "pyvenv.cfg").is_file()
        or not interpreter.is_file()
        or (root / "uv.lock").is_symlink()
        or not (root / "uv.lock").is_file()
        or (root / "pyproject.toml").is_symlink()
    ):
        return False
    # Check mode leaves the lock and environment alone. No-cache uses disposable
    # temporary storage. Explicit paths and an allowlisted environment pin the checkout.
    result = command(
        [
            uv,
            "sync",
            "--check",
            "--locked",
            "--offline",
            "--no-cache",
            "--no-python-downloads",
            "--no-config",
            "--project",
            str(root),
            "--python",
            str(interpreter),
        ],
        root,
        {"PATH": os.environ.get("PATH", os.defpath), "UV_PROJECT_ENVIRONMENT": str(venv)},
        deadline,
    )
    return result is not None and result.returncode == 0


def native_binaries_present(root: Path) -> bool:
    try:
        config = literals(root / NATIVE, {"NATIVE_BIN_DIR_ENV", "SET_MEMBERS"})
        variable, names = config["NATIVE_BIN_DIR_ENV"], config["SET_MEMBERS"]
        if not isinstance(variable, str) or not isinstance(names, tuple):
            return False
        configured = os.environ.get(variable)
        directory = root / configured if configured else Path.home() / ".gobby/bin"
        for name in names:
            if not isinstance(name, str):
                return False
            if os.name == "nt":
                name += ".exe"
            path = directory / name
            if not (path.is_file() and os.access(path, os.X_OK)) and shutil.which(name) is None:
                return False
        return bool(names)
    except (OSError, ValueError, SyntaxError, RecursionError, RuntimeError):
        return False


def main() -> int:
    deadline = monotonic() + 8
    if len(sys.argv) != 2 or sys.argv[1] not in KINDS:
        print(USAGE)
        return int(sys.argv[1:] not in (["-h"], ["--help"]))
    kind = sys.argv[1]
    try:
        root = Path.cwd().resolve()
        if not worktree_status(root, deadline):
            raise ValueError("not a worktree root")
    except (OSError, ValueError, RuntimeError):
        print('Open the Git worktree root: cd "$(git rev-parse --show-toplevel)".')
        return 1

    errors = []
    if not valid_project(root):
        errors.append(
            "Project identity is missing or invalid. Restore it with git restore -- "
            ".gobby/project.json, or initialize an unregistered checkout with gobby init."
        )
    errors.extend(schema_errors(root))
    if kind != "rust":
        if error := hub_error(root, deadline):
            errors.append(error)
    if kind == "python":
        if not python_environment_matches(root, deadline):
            errors.append("Python environment does not match this checkout. Run uv sync --frozen.")
        if not native_binaries_present(root):
            errors.append(
                "Native test binaries are missing. Run cargo build --locked -p gobby-daemon "
                "-p gobby-code -p gobby-hooks and point GOBBY_NATIVE_BIN_DIR at that output."
            )
    for error in errors:
        print(error)
    return int(bool(errors))


if __name__ == "__main__":
    raise SystemExit(main())
