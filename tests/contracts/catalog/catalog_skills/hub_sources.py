"""Hub search and install through the MCP registry with local transport fixtures."""

from __future__ import annotations

import os
import shlex
import tempfile
from contextlib import ExitStack
from pathlib import Path
from typing import TYPE_CHECKING, Any
from unittest.mock import patch

import httpx

from gobby.config.skills import HubConfig
from gobby.mcp_proxy.tools.skills import create_skills_registry
from gobby.skills.hubs.claude_plugins import ClaudePluginsProvider
from gobby.skills.hubs.clawdhub import ClawdHubProvider
from gobby.skills.hubs.github_collection import GitHubCollectionProvider
from gobby.skills.hubs.github_topic import GitHubTopicProvider
from gobby.skills.hubs.manager import HubManager
from gobby.skills.hubs.skillsmp import SkillsMPProvider
from tests.contracts.catalog.catalog_skills.local_sources import (
    OWNER_REPO,
    SKILL,
    install_result,
    local_git_remote,
    skill_text,
)
from tests.contracts.catalog.fakes.stubs import StubExecutable, StubReply
from tests.contracts.recorder_v3_isolation import install_stub_executables
from tests.skills.hubs.test_github_topic import GitHubScenario

if TYPE_CHECKING:
    from gobby.skills.hubs.manager import ProviderFactory
    from gobby.storage.hub.protocol import HubDatabase

HUB_NAME = "synthetic-catalog"
TOPIC_PATH = f"guides/{SKILL}"
RAW_FILE = f"https://raw.githubusercontent.com/{OWNER_REPO}/main/SKILL.md"
STUB_QUERY = "synthetic"
STUB_OUTPUT = "synthetic-hub-guide  v1.2.3  Synthetic documentation\n"
STUB_ERROR = "Synthetic hub unavailable\n"


def _manager(provider: str) -> HubManager:
    options: dict[str, tuple[HubConfig, ProviderFactory]] = {
        "collection": (
            HubConfig(type="github-collection", repo=OWNER_REPO, path="guides"),
            GitHubCollectionProvider,
        ),
        "topic": (HubConfig(type="github-topic", topic="synthetic-catalog"), GitHubTopicProvider),
        "plugins": (
            HubConfig(type="claude-plugins", base_url="https://claude-plugins.dev"),
            ClaudePluginsProvider,
        ),
        "market": (
            HubConfig(
                type="skillsmp",
                base_url="https://market.example.invalid",
                auth_key_name="synthetic-market",
            ),
            SkillsMPProvider,
        ),
        "stub": (HubConfig(type="clawdhub"), ClawdHubProvider),
    }
    config, factory = options[provider]
    name = "clawdhub" if provider == "stub" else HUB_NAME
    manager = HubManager({name: config}, api_keys={"synthetic-market": "synthetic-market-key"})
    manager.register_provider_factory(config.type, factory)
    return manager


def _reply(
    request: httpx.Request,
    provider: str,
    *,
    topic: GitHubScenario,
    broken: bool,
) -> httpx.Response:
    if broken:
        raise httpx.ConnectError("Synthetic market transport unavailable", request=request)
    host, path = request.url.host, request.url.path
    if provider == "topic" and host == "api.github.com":
        return topic.handler(request)
    if provider == "collection" and host == "api.github.com":
        if path == f"/repos/{OWNER_REPO}/contents/guides":
            return httpx.Response(200, json=[{"type": "dir", "name": SKILL}])
    if provider == "plugins":
        if host == "claude-plugins.dev" and path == "/api/skills":
            skill = {
                "name": SKILL,
                "description": "Synthetic plugin docs.",
                "metadata": {"rawFileUrl": RAW_FILE},
            }
            return httpx.Response(200, json={"skills": [skill]})
        if str(request.url) == RAW_FILE:
            return httpx.Response(200, text=skill_text("Read the plugin guide."))
    if provider == "market" and host == "market.example.invalid" and path == "/skills/search":
        item = {
            "id": SKILL,
            "name": SKILL,
            "description": "Synthetic market docs.",
            "githubUrl": f"https://github.com/{OWNER_REPO}/tree/main/{TOPIC_PATH}",
            "stars": 17,
        }
        return httpx.Response(200, json={"data": {"skills": [item]}})
    return httpx.Response(404, json={"error": "No matching synthetic fixture."})


async def hub_http(
    db: HubDatabase,
    provider: str,
    operation: str,
) -> dict[str, Any]:
    requests: list[dict[str, Any]] = []
    topic = GitHubScenario()
    topic.add_repo(
        OWNER_REPO,
        "a" * 40,
        {f"{TOPIC_PATH}/SKILL.md": skill_text("Read the topic guide.").encode()},
    )

    def handler(request: httpx.Request) -> httpx.Response:
        requests.append({"method": request.method, "url": str(request.url)})
        return _reply(request, provider, topic=topic, broken=operation == "unreachable")

    client = httpx.AsyncClient

    def local_client(**kwargs: Any) -> httpx.AsyncClient:
        return client(**{**kwargs, "transport": httpx.MockTransport(handler), "trust_env": False})

    with tempfile.TemporaryDirectory(prefix="synthetic-hub-http-") as directory:
        root = Path(directory)
        with ExitStack() as stack:
            stack.enter_context(patch.object(httpx, "AsyncClient", side_effect=local_client))
            stack.enter_context(patch.object(tempfile, "tempdir", str(root)))
            if operation == "install" and provider in {"collection", "market"}:
                stack.enter_context(local_git_remote(root))
            registry = create_skills_registry(db, hub_manager=_manager(provider))
            if operation == "install":
                item = f"{OWNER_REPO}:{TOPIC_PATH}" if provider == "topic" else SKILL
                answer = await install_result(db, f"{HUB_NAME}:{item}", root, registry=registry)
            else:
                query = "synthetic"
                answer = await registry.call(
                    "search_hub", {"hub_name": HUB_NAME, "query": query, "limit": 5}
                )
        return {"answer": answer, "requests": requests}


def _installing_stub(root: Path) -> None:
    """The general stub can return text. Install success must also write a one-file skill."""
    stub = root / "path-bin" / "clawhub"
    stub.parent.mkdir()
    source = root / "source.md"
    source.write_text(skill_text("Read the CLI hub guide."), encoding="utf-8")
    stub.write_text(
        "#!/bin/sh\n"
        'if [ "$#" -eq 1 ] && [ "$1" = "--cli-version" ]; then\n'
        "  printf '1.0.0\\n'\n"
        "  exit 0\n"
        "fi\n"
        'if [ "$#" -eq 6 ] && [ "$1 $2 $4 $5" = "install --dir --force --" ]'
        f' && [ "$6" = "{SKILL}" ]; then\n'
        f'  /bin/cp {shlex.quote(str(source))} "$3/SKILL.md"\n'
        "  exit $?\n"
        "fi\n"
        "exit 127\n",
        encoding="utf-8",
    )
    stub.chmod(0o700)


async def hub_stub(db: HubDatabase, operation: str, *, fail: bool = False) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="synthetic-hub-stub-") as directory:
        root = Path(directory)
        if operation == "install" and not fail:
            _installing_stub(root)
        else:
            reply = (
                StubReply(None, stderr=STUB_ERROR, exit_code=1)
                if fail
                else StubReply(("search", "--limit", "5", "--", STUB_QUERY), stdout=STUB_OUTPUT)
            )
            version = StubReply(("--cli-version",), stdout="1.0.0\n")
            install_stub_executables(root, [StubExecutable("clawhub", (version, reply))])
        with (
            patch.dict(os.environ, {"PATH": f"{root / 'path-bin'}:/usr/bin:/bin"}),
            patch.object(tempfile, "tempdir", str(root)),
        ):
            registry = create_skills_registry(db, hub_manager=_manager("stub"))
            if operation == "install":
                result = await install_result(db, f"clawdhub:{SKILL}", root, registry=registry)
                return {**result, "install_residue": len(list(root.glob("clawdhub_*")))}
            result = await registry.call(
                "search_hub",
                {
                    "hub_name": "clawdhub",
                    "query": "synthetic-failure" if fail else STUB_QUERY,
                    "limit": 5,
                },
            )
            return dict(result)
