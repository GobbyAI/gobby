"""Seed the isolated daemon and record receipt by its real Python wrapper."""

import json
import os
import runpy
import sys
from pathlib import Path


def seed(home: Path, project: Path, host_dir: Path) -> None:
    from gobby.config.bootstrap_io import read_bootstrap_yaml
    from gobby.storage.api_keys import ensure_local_api_key
    from gobby.storage.hub.postgres import PostgresHubDatabase
    from tests.e2e.conftest import _seed_e2e_runtime_state, build_e2e_project
    from tests.e2e.test_runtime_boundary import E2E_MACHINE_ID, _seed_identity_rows
    from tests.fixtures.postgres import (
        TEST_USER_EMAIL,
        TEST_USER_ID,
        TEST_USER_NAME,
        TEST_USER_PASSWORD_HASH,
    )

    db = PostgresHubDatabase(os.environ["DATABASE_URL"])
    db.execute(
        """
        INSERT INTO users (id, email, name, password_hash)
        VALUES (%s, %s, %s, %s)
        ON CONFLICT (id) DO NOTHING
        """,
        (TEST_USER_ID, TEST_USER_EMAIL, TEST_USER_NAME, TEST_USER_PASSWORD_HASH),
    )
    _seed_identity_rows(db, E2E_MACHINE_ID, TEST_USER_ID)
    build_e2e_project(project)
    _seed_e2e_runtime_state(db, project, terminal_host_socket_dir=host_dir)
    bootstrap = home / "bootstrap.yaml"
    ensure_local_api_key(db, E2E_MACHINE_ID, bootstrap)
    print(json.dumps({"operator_key": read_bootstrap_yaml(bootstrap)["api_key"]}))


def run_worker(home: Path, module: str) -> None:
    from functools import wraps
    from typing import Any
    from unittest.mock import patch

    from gobby.mcp_proxy import server
    from gobby.mcp_proxy._call_tool_wrapper import (
        CanonicalCallToolWrapper,
        canonicalize_call_tool_wrapper,
    )

    @wraps(canonicalize_call_tool_wrapper)
    def record(**kwargs: Any) -> CanonicalCallToolWrapper:
        call = canonicalize_call_tool_wrapper(**kwargs)
        if call.server_name == "gobby-workflows" and call.tool_name == "get_pipeline":
            with (home / "wrapper-receipt.json").open("a", encoding="utf-8") as receipt:
                json.dump(
                    {
                        "pid": os.getpid(),
                        "server_name": call.server_name,
                        "tool_name": call.tool_name,
                        "arguments": call.arguments,
                    },
                    receipt,
                )
                receipt.write("\n")
        return call

    with patch.object(server, "canonicalize_call_tool_wrapper", record):
        runpy.run_module(module, run_name="__main__")


def main() -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("The wrapper fixture requires an isolated daemon")
    home = Path(os.environ["GOBBY_HOME"])
    sys.path.insert(0, str(Path(__file__).resolve().parents[5]))
    module = sys.argv.pop(1)
    if module == "seed":
        seed(home, Path(sys.argv[2]), Path(sys.argv[3]))
    else:
        run_worker(home, module)


if __name__ == "__main__":
    main()
