"""Static tests for the PostgreSQL Docker Compose service template."""

from __future__ import annotations

import re
from pathlib import Path
from typing import cast

import pytest
import yaml

from gobby.cli.installers.compose_env import ALWAYS_REQUIRED_COMPOSE_ENV

pytestmark = pytest.mark.unit

_REQUIRED_INTERPOLATION_RE = re.compile(r"\$\{([A-Z0-9_]+):\?")

_POSTGRES_COMMAND = [
    "postgres",
    "-c",
    "shared_preload_libraries=pg_search,pgaudit",
    "-c",
    "pgaudit.log=none",
]


@pytest.fixture
def compose_data(repo_root: Path) -> dict[str, object]:
    compose_path = repo_root / "src/gobby/data/docker-compose.services.yml"
    data = yaml.safe_load(compose_path.read_text())
    assert isinstance(data, dict)
    return data


def test_required_interpolations_name_only_always_present_variables(repo_root: Path) -> None:
    """`:?` may only guard variables every resolved runtime carries.

    Compose interpolates every service in the file even when only the postgres profile
    is active, and daemon start (and a fresh install, which has no SecretStore yet) brings
    postgres up before the FalkorDB secret is loaded.
    """
    template = repo_root / "src/gobby/data/docker-compose.services.yml"
    required = set(_REQUIRED_INTERPOLATION_RE.findall(template.read_text(encoding="utf-8")))

    assert "GOBBY_POSTGRES_PASSWORD" in required
    assert required <= set(ALWAYS_REQUIRED_COMPOSE_ENV), sorted(
        required - set(ALWAYS_REQUIRED_COMPOSE_ENV)
    )


def test_postgres_compose_templates_are_byte_equivalent(repo_root: Path) -> None:
    source = repo_root / "src/gobby/data/docker-compose.services.yml"
    gcore_asset = repo_root / "crates/gcore/assets/docker-compose.services.yml"

    assert source.is_file()
    assert not gcore_asset.exists()


def test_compose_defines_postgres_alongside_shared_services(
    compose_data: dict[str, object],
) -> None:
    services = compose_data["services"]

    assert "falkordb" in services
    assert "qdrant" in services
    assert "postgres" in services
    assert "neo4j" not in services


def test_all_published_service_ports_are_loopback_bound_by_default(
    compose_data: dict[str, object],
) -> None:
    services = compose_data["services"]

    for service in services.values():
        for published_port in service.get("ports", []):
            assert published_port.startswith(
                ("127.0.0.1:", "${GOBBY_SERVICES_BIND_ADDRESS:-127.0.0.1}:")
            )


def test_postgres_service_uses_local_build_context_and_tag(
    compose_data: dict[str, object],
) -> None:
    postgres = compose_data["services"]["postgres"]

    assert postgres["image"] == "gobby-postgres-local:18-pgsearch"
    assert postgres["container_name"] == "gobby-postgres"
    assert postgres["build"]["context"] == "./postgres-pgsearch"
    assert postgres["build"]["args"]["PG_SEARCH_VERSION"] == ("${GOBBY_PG_SEARCH_VERSION:-0.23.4}")
    assert postgres["build"]["args"]["PG_SEARCH_SHA256"] == "${GOBBY_PG_SEARCH_SHA256}"


def test_postgres_service_has_required_profiles_ports_and_volumes(
    compose_data: dict[str, object],
) -> None:
    postgres = compose_data["services"]["postgres"]

    assert set(postgres["profiles"]) == {"postgres", "all"}
    assert (
        "${GOBBY_SERVICES_BIND_ADDRESS:-127.0.0.1}:${GOBBY_POSTGRES_PORT:-60891}:5432"
        in postgres["ports"]
    )
    assert postgres["environment"]["POSTGRES_PASSWORD"] == (
        "${GOBBY_POSTGRES_PASSWORD:?GOBBY_POSTGRES_PASSWORD must be set}"
    )
    assert postgres["volumes"] == ["gobby_postgres_data:/var/lib/postgresql"]
    assert "gobby_postgres_data" in compose_data["volumes"]
    assert "gobby_pgaudit_log" not in compose_data["volumes"]


def test_postgres_service_preloads_extensions_without_audit_logging(
    compose_data: dict[str, object],
) -> None:
    """pgaudit stays preloaded for the installed extension but emits nothing (#21027).

    The explicit `pgaudit.log=none` matters: data directories initialized by earlier
    images carry `pgaudit.log = 'write'` in postgresql.conf.
    """
    assert compose_data["services"]["postgres"]["command"] == _POSTGRES_COMMAND


def test_postgres_service_reaps_orphans_outside_the_postmaster(
    compose_data: dict[str, object],
) -> None:
    """Docker's init must be PID 1, not Postgres (#26715).

    A health probe that times out orphans its `psql`. As PID 1, Postgres adopts it,
    sees it die of SIGPIPE and restarts every backend.
    """
    services = cast(dict[str, dict[str, object]], compose_data["services"])
    assert services["postgres"]["init"] is True


def test_postgres_service_has_shared_memory_for_parallel_workers(
    compose_data: dict[str, object],
) -> None:
    """Docker's 64 MB default ran out under parallel code-index queries (#26715)."""
    services = cast(dict[str, dict[str, object]], compose_data["services"])
    assert services["postgres"]["shm_size"] == "256mb"


def test_postgres_service_healthcheck_checks_readiness_and_extension_only(
    compose_data: dict[str, object],
    repo_root: Path,
) -> None:
    environment = compose_data["services"]["postgres"]["environment"]
    healthcheck = compose_data["services"]["postgres"]["healthcheck"]
    test_command = " ".join(str(part) for part in healthcheck["test"])
    template = (repo_root / "src/gobby/data/docker-compose.services.yml").read_text()

    assert "GOBBY_PGAUDIT_LOG" not in environment
    assert "pg_isready" in test_command
    assert "extname='pgaudit'" in test_command
    assert "SHOW pgaudit.log" not in test_command
    assert "/var/log/pgaudit" not in test_command
    assert "gobby_pgaudit_log" not in template
    assert "GOBBY_PGAUDIT_LOG" not in template
    assert "log_directory" not in template
    assert "verify-pgaudit-emission" not in template


def test_postgres_service_has_pg_isready_healthcheck(
    compose_data: dict[str, object],
) -> None:
    healthcheck = compose_data["services"]["postgres"]["healthcheck"]
    test_command = " ".join(str(part) for part in healthcheck["test"])

    assert "pg_isready" in test_command
    assert "${GOBBY_POSTGRES_USER:-gobby}" in test_command
    assert healthcheck["interval"] == "5s"
    assert healthcheck["timeout"] == "3s"
    assert healthcheck["retries"] == 10
