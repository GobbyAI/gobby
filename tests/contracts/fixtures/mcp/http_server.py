"""Scripted fixture MCP server over streamable HTTP on a loopback port, for the mux family.

Run by path, standalone:
``python -I http_server.py --script <script.json> --port <n> --ready-file <path>``.
It serves the script shape of ``stdio_server.py`` (loaded from its sibling file by path, so the
process needs no ``tests.*`` import) at ``http://127.0.0.1:<port>/mcp``. Port 0 binds a free
port. Once the listener accepts connections the server writes its URL, and nothing else, to the
ready file, so a recorder knows the bound port before its first case.
"""

from __future__ import annotations

import argparse
import importlib.util
import os
import socket
import sys
from pathlib import Path
from types import ModuleType
from typing import Any

HOST = "127.0.0.1"
MCP_PATH = "/mcp"
READY_POLL_SECONDS = 0.05
STDIO_SERVER = Path(__file__).resolve().with_name("stdio_server.py")


def server_url(port: int) -> str:
    """The streamable HTTP endpoint the server serves on ``port``."""
    return f"http://{HOST}:{port}{MCP_PATH}"


def _script_module() -> ModuleType:
    spec = importlib.util.spec_from_file_location("mux_fixture_stdio_server", STDIO_SERVER)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"{STDIO_SERVER} does not load as a module")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _write_ready(ready_file: Path, url: str) -> None:
    """Write the URL whole: a reader sees either no file or the complete URL."""
    partial = ready_file.with_name(f".{ready_file.name}.partial")
    partial.write_text(url, encoding="utf-8")
    os.replace(partial, ready_file)


def serve(script_path: Path, *, port: int, ready_file: Path) -> None:
    """Serve the script on ``port`` until the process is stopped; write the URL when ready."""
    import anyio
    import uvicorn

    module = _script_module()
    server = module.build_server(module.load_script(script_path))
    app = server.streamable_http_app(streamable_http_path=MCP_PATH, host=HOST)
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listener.bind((HOST, port))
    bound = int(listener.getsockname()[1])
    config = uvicorn.Config(app, log_level="warning", lifespan="on")
    web = uvicorn.Server(config)

    async def announce() -> None:
        while not web.started:
            if web.should_exit:
                return
            await anyio.sleep(READY_POLL_SECONDS)
        _write_ready(ready_file, server_url(bound))

    async def run() -> None:
        async with anyio.create_task_group() as group:
            group.start_soon(announce)
            await web.serve(sockets=[listener])
            group.cancel_scope.cancel()

    anyio.run(run)


def main(argv: list[str] | None = None) -> int:
    """Parse ``--script``, ``--port`` and ``--ready-file`` and serve."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0] if __doc__ else None)
    parser.add_argument("--script", type=Path, required=True)
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--ready-file", type=Path, required=True)
    arguments: Any = parser.parse_args(sys.argv[1:] if argv is None else argv)
    serve(arguments.script, port=arguments.port, ready_file=arguments.ready_file)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
