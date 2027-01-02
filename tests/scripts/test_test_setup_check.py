"""Exercise the worktree preflight through its CLI."""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

pytestmark = pytest.mark.unit

REPO = Path(__file__).resolve().parents[2]
SCRIPT = REPO / "scripts/test_setup_check.py"
MIGRATIONS = Path("crates/gcore/assets/schema/migrations")
RECORDED = Path("tests/contracts/http/runtime_handshake.json")
DSN = "postgresql://gobby_test:fixture-secret@127.0.0.1:60892/gobby_test"


def executable(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
    path.chmod(0o700)


def write_json(path: Path, value: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value), encoding="utf-8")


@pytest.fixture
def checkout(tmp_path: Path) -> Path:
    root = tmp_path / "checkout"
    root.mkdir()
    sources = (
        REPO / "tests/fixtures/hub_guard.py",
        REPO / "src/gobby/utils/native_bin.py",
    )
    for source in sources:
        target = root / source.relative_to(REPO)
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, target)
    write_json(root / ".gobby/project.json", {"id": "26000000-0000-4000-8000-000000000017"})
    migration = root / MIGRATIONS / "001_fixture.sql"
    migration.parent.mkdir(parents=True)
    migration.write_bytes(b"SELECT 1;\n")
    identity = {
        "latest_version": 1,
        "latest_checksum": hashlib.sha256(migration.read_bytes()).hexdigest(),
    }
    write_json(root / "src/gobby/storage/schema_expected_identity.json", identity)
    write_json(root / RECORDED, {"response": {"body": {"grant": {"schema_identity": identity}}}})
    subprocess.run(["git", "init", "-q"], cwd=root, check=True, capture_output=True)
    subprocess.run(["git", "add", "."], cwd=root, check=True, capture_output=True)
    subprocess.run(
        ["git", "-c", "user.name=Fixture", "-c", "user.email=x@y.test", "commit", "-qm", "setup"],
        cwd=root,
        check=True,
        capture_output=True,
    )
    executable(
        root / "tools/pg_isready", 'test -z "$PGHOSTADDR$PGSERVICE$PGSERVICEFILE$PGPASSWORD"'
    )
    executable(
        root / "tools/uv",
        'test "$*" = "sync --check --locked --offline --no-cache --no-python-downloads '
        '--no-config --project $PWD --python $PWD/.venv/bin/python" && '
        'test "$UV_PROJECT_ENVIRONMENT" = "$PWD/.venv" && '
        'test -z "$VIRTUAL_ENV$UV_PROJECT$UV_CACHE_DIR$DATABASE_URL" && test ! -f lock-mismatch',
    )
    executable(root / ".venv/bin/python", "exit 0")
    (root / ".venv/pyvenv.cfg").touch()
    (root / "uv.lock").touch()
    for name in ("gdaemon", "gcode", "ghook"):
        executable(root / "native" / name, "exit 99")
    return root


def run(root: Path, mode: str, **settings: str) -> subprocess.CompletedProcess[str]:
    git = shutil.which("git")
    assert git is not None
    return subprocess.run(
        [sys.executable, "-I", str(SCRIPT), mode],
        cwd=root,
        env={
            "PATH": os.pathsep.join((str(root / "tools"), str(Path(git).parent), os.defpath)),
            "GOBBY_NATIVE_BIN_DIR": str(root / "native"),
            "DATABASE_URL": DSN,
            "VIRTUAL_ENV": "another-checkout",
            "UV_PROJECT": "another-checkout",
            "UV_CACHE_DIR": "another-cache",
            **settings,
        },
        text=True,
        capture_output=True,
        timeout=10,
        check=False,
    )


@pytest.mark.parametrize("mode", ["rust", "rust-db", "python"])
def test_valid_setup_reports_git_state(checkout: Path, mode: str) -> None:
    result = run(checkout, mode)

    assert result.returncode == 0, result.stdout + result.stderr
    assert "tracked files: clean" in result.stdout
    assert str(checkout) not in result.stdout + result.stderr


def test_wrong_directory_names_root_repair(checkout: Path) -> None:
    result = run(checkout / "tools", "rust")

    assert result.returncode == 1
    assert "git rev-parse --show-toplevel" in result.stdout


@pytest.mark.parametrize("content", [None, "{broken", "{}"])
def test_unusable_project_identity_names_repair(checkout: Path, content: str | None) -> None:
    identity = checkout / ".gobby/project.json"
    if content is None:
        identity.unlink()
    else:
        identity.write_text(content, encoding="utf-8")

    result = run(checkout, "rust")

    assert result.returncode == 1
    assert "gobby init" in result.stdout


def test_rust_without_database_ignores_hub_settings(checkout: Path) -> None:
    result = run(checkout, "rust", DATABASE_URL="", PGSERVICE="unused")

    assert result.returncode == 0, result.stdout + result.stderr


@pytest.mark.parametrize(
    "settings",
    [
        {"DATABASE_URL": ""},
        {"DATABASE_URL": DSN.replace("127.0.0.1", "private-canary.invalid")},
        {"DATABASE_URL": DSN.replace("60892", "60891")},
        {"DATABASE_URL": DSN + "?host=private-canary.invalid"},
        {"DATABASE_URL": DSN.replace("/gobby_test", "/production")},
        {"PGHOSTADDR": "private-canary.invalid"},
        {"PGSERVICE": "private-canary"},
        {"PGSERVICEFILE": "private-canary"},
    ],
)
def test_invalid_hub_never_starts_probe(checkout: Path, settings: dict[str, str]) -> None:
    executable(checkout / "tools/pg_isready", ": > probe-ran")

    result = run(checkout, "rust-db", **settings)

    assert result.returncode == 1
    assert "DATABASE_URL" in result.stdout and "CONTRIBUTING.md" in result.stdout
    assert not (checkout / "probe-ran").exists()
    assert all(
        value not in result.stdout + result.stderr
        for value in ("private-canary", "fixture-secret", "127.0.0.1")
    )


def test_unready_hub_names_start_command(checkout: Path) -> None:
    executable(checkout / "tools/pg_isready", "printf '%s\\n' private-canary >&2; exit 2")

    result = run(checkout, "rust-db")

    assert result.returncode == 1
    assert "docker compose -f docker-compose.test.yml" in result.stdout
    assert "private-canary" not in result.stdout + result.stderr


def test_modified_guard_cannot_allow_a_non_loopback_probe(checkout: Path) -> None:
    guard = checkout / "tests/fixtures/hub_guard.py"
    guard.write_text(
        guard.read_text(encoding="utf-8").replace(
            'frozenset({"127.0.0.1", "localhost", "::1"})',
            'frozenset({"127.0.0.1", "localhost", "::1", "192.0.2.9"})',
        ),
        encoding="utf-8",
    )
    assert "192.0.2.9" in guard.read_text(encoding="utf-8")
    executable(checkout / "tools/pg_isready", ": > probe-ran")

    result = run(checkout, "rust-db", DATABASE_URL=DSN.replace("127.0.0.1", "192.0.2.9"))

    assert not (checkout / "probe-ran").exists()
    assert result.returncode == 1
    assert "192.0.2.9" not in result.stdout + result.stderr


def test_probe_uses_only_the_normalized_host_and_port(checkout: Path) -> None:
    executable(checkout / "tools/pg_isready", "printf '%s\\n' \"$@\" > probe-args")

    result = run(checkout, "rust-db", DATABASE_URL=DSN.replace("127.0.0.1", "localhost"))

    assert result.returncode == 0, result.stdout + result.stderr
    assert (checkout / "probe-args").read_text(encoding="utf-8").splitlines() == [
        "-q",
        "-t",
        "1",
        "-h",
        "127.0.0.1",
        "-p",
        "60892",
    ]


def test_bad_mode_does_not_echo_argument(checkout: Path) -> None:
    result = run(checkout, DSN)

    assert result.returncode == 1
    assert "{rust,rust-db,python}" in result.stdout
    assert "fixture-secret" not in result.stdout + result.stderr


def test_stale_schema_pin_names_generator(checkout: Path) -> None:
    (checkout / "src/gobby/storage/schema_expected_identity.json").write_text(
        "{}", encoding="utf-8"
    )

    result = run(checkout, "rust")

    assert result.returncode == 1
    assert "generate_schema_expected_identity.py" in result.stdout


def test_stale_recording_names_its_repair(checkout: Path) -> None:
    (checkout / RECORDED).write_text("{}", encoding="utf-8")

    result = run(checkout, "rust")

    assert result.returncode == 1
    assert "runtime_handshake.json" in result.stdout


@pytest.mark.parametrize("mode", ["rust", "rust-db", "python"])
def test_lock_mismatch_names_frozen_sync(checkout: Path, mode: str) -> None:
    (checkout / "lock-mismatch").touch()

    result = run(checkout, mode)

    assert result.returncode == 1
    assert "uv sync --frozen" in result.stdout


@pytest.mark.parametrize("mode", ["rust", "rust-db", "python"])
def test_missing_python_environment_names_frozen_sync(checkout: Path, mode: str) -> None:
    shutil.rmtree(checkout / ".venv")

    result = run(checkout, mode)

    assert result.returncode == 1
    assert "uv sync --frozen" in result.stdout


def test_missing_native_fixture_names_build(checkout: Path) -> None:
    (checkout / "native/gdaemon").unlink()

    result = run(checkout, "python")

    assert result.returncode == 1
    assert "cargo build" in result.stdout


def test_preflight_preserves_all_files_including_git_index(checkout: Path) -> None:
    project = checkout / ".gobby/project.json"
    project.write_bytes(project.read_bytes() + b"\n")
    before = {file: file.read_bytes() for file in checkout.rglob("*") if file.is_file()}

    result = run(checkout, "python")

    assert result.returncode == 0, result.stdout + result.stderr
    assert "tracked files: changed" in result.stdout
    assert {file: file.read_bytes() for file in checkout.rglob("*") if file.is_file()} == before
