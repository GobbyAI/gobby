"""Corpus for the native activate route, ``gruntime::activation``.

Every expectation is what ``PUT /api/config/generation-endpoints/{endpoint_name}/activate``
does under the repository's Python when its probe chain runs against
``crates/gruntime/tests/fixtures/probe_fakes.py``. Each case starts from a fresh database on
the isolated test hub and drives the route with the real ``ConfigMutations``,
``ConfigRepository``, ``ConfigRuntime`` and ``SecretStore``. The runtime publishes its
active state with the daemon's own ``ActiveStatePublisher``.

A case row holds:

- ``name``, ``segment`` (the raw path segment) and ``request``, the body as ``{"text": ...}``
  or, when it is not UTF-8, ``{"base64": ...}``;
- ``before``: the ``config_state`` revision, every ``config_store`` row as
  ``[key, value, source, is_secret, revision]`` and every secret as
  ``[name, category, plaintext]``, all read back after seeding;
- ``published``: whether the runtime had started, so an active state row exists;
- ``scenario``: what the fakes answer, as in ``tests/ai/generate_endpoint_probe_corpus.py``;
- ``expected``: ``status`` and ``body``; ``rows``, ``secrets`` and ``revision`` after the
  request, in ``before``'s shapes; ``notifications``, the payloads sent on
  ``gobby_config_changed``; ``published_after``, the ``revision``, ``pending_restart_keys``
  and ``failed_live_keys`` of the durable ``config_active_state`` row when the runtime
  published past ``before``'s revision, else ``null``; and ``log``, what the fakes received,
  as indexes into ``log_entries``.

A failed endpoint validation's 422 text is the route's own: the pydantic messages joined
with ``"; "``, without their locations, which plan 5.14 lists with them.

``{base}`` in a request, a body or a row stands for the fake endpoint's
``http://127.0.0.1:<port>``. No case scripts a retryable status, so nothing sleeps.

Python still validates the body with FastAPI (D17, ``docs/port/record.md``). A body that is not
UTF-8 fails FastAPI's decode, which answers 400 ``There was an error parsing the body``; that
case is recorded from Python whole, and the native route answers it the same. The rows marked
``"declared": true`` are the other invalid bodies: their status and every state member are
recorded from Python, which answers 422 too, but their ``body`` is the native route's fixed
text, which Python's FastAPI list differs from. The Python corpus test leaves their body out.

The generator opens the hub only through ``tests.fixtures.hub_guard.hub_database_url``. It
refuses a run in which an API key shows in a body, a fake is left running, the
secret store's home falls outside the case directory, or a second run of a case differs from
the first.

The output is deterministic: sorted keys, ASCII escapes and a trailing newline.

Run: ``DATABASE_URL=<isolated test hub> GOBBY_TEST_PROTECT=1
uv run --no-sync python -m tests.servers.routes.generate_endpoint_activation_corpus``.
"""

from __future__ import annotations

import asyncio
import base64
import json
import os
import tempfile
from collections.abc import Callable, Iterator
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, cast
from unittest.mock import patch

import httpx
import psycopg
from fastapi import APIRouter, FastAPI

from gobby.ai import codex_endpoint
from gobby.config.runtime import ConfigRuntime
from gobby.config.runtime_active_state import ActiveStatePublisher
from gobby.config.runtime_models import ConfigSnapshot
from gobby.config.values import ConfigValuesService
from gobby.servers.routes.configuration_context import ConfigurationRouteContext
from gobby.servers.routes.configuration_generation_endpoints import (
    register_generation_endpoint_routes,
)
from gobby.storage.config_mutations import (
    CONFIG_CHANGED_CHANNEL,
    ConfigMutations,
    ConfigPatch,
    SecretUpdate,
)
from gobby.storage.config_repository import ConfigRepository
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.secrets import SecretStore
from tests.ai import generate_endpoint_probe_corpus as probes
from tests.fixtures.hub_guard import hub_database_url
from tests.fixtures.postgres import isolated_migrated_database

REPO_ROOT = Path(__file__).resolve().parents[3]
OUTPUT = (
    REPO_ROOT / "crates" / "gruntime" / "tests" / "fixtures" / "endpoint_activation_corpus.json"
)

API_KEY = probes.API_KEY
BASE_ENV = probes.BASE_ENV
# A second synthetic key, stored before a request that sends ``API_KEY``.
STORED_KEY = "sk-Hn3Wc8Rt5Yb2Jf6P"
NAME = "corpus"
PREFIX = f"ai.generation.endpoints.{NAME}"
MAX_REVISION = (1 << 53) - 1
DEPLOYMENT_TOKEN = "activation-corpus"
INVALID_BODY = {"detail": "invalid generation endpoint activation request"}
CHAT_BASE = "{base}/v1"
RESPONSES_BASE = "https://endpoint.invalid/v1"
# Stands in for ``{base}`` in a request no fake endpoint answers.
UNUSED_BASE = "http://127.0.0.1:9"
# The endpoint a case with a stored key starts from.
SEEDED_BASE = "https://seeded.invalid/v1"
SEEDED_MODEL = "synthetic/seeded"

type Json = dict[str, Any]
type Body = bytes | Callable[[int], Json]


@dataclass(frozen=True)
class Case:
    """One request, the state it meets and what the fakes answer it with."""

    name: str
    body: Body
    segment: str = NAME
    # The fakes' script, built by the probe corpus's helpers; ``None`` scripts nothing.
    probe: probes.Case | None = None
    published: bool = True
    secrets: dict[str, str] = field(default_factory=dict)
    revision: int | None = None
    reconcile_fails: bool = False
    declared: bool = False

    def request(self, revision: int) -> Json:
        raw = self.body if isinstance(self.body, bytes) else json.dumps(self.body(revision))
        if isinstance(raw, str):
            return {"text": raw}
        try:
            return {"text": raw.decode("utf-8")}
        except UnicodeDecodeError:
            return {"base64": base64.b64encode(raw).decode("ascii")}

    def scenario(self) -> Json:
        if self.probe is None:
            return {"codex": [], "http": []}
        scenario: Json = self.probe.inputs()["scenario"]
        return scenario

    def chat(self) -> bool:
        return self.probe is not None and self.probe.endpoint["wire_api"] != "responses"


# --- Requests -----------------------------------------------------------------------------


def _chat(**changes: Any) -> Callable[[int], Json]:
    def body(revision: int) -> Json:
        return {
            "expected_revision": revision,
            "protocol": "openai-compatible",
            "wire_api": "chat-completions",
            "api_base": CHAT_BASE,
            "model": probes.MODEL,
            "api_key": API_KEY,
            "tool_chat": True,
            **changes,
        }

    return body


def _responses(**changes: Any) -> Callable[[int], Json]:
    return _chat(
        **{"wire_api": "responses", "api_base": RESPONSES_BASE, "model": "synthetic/k3", **changes}
    )


def _without(member: str) -> Callable[[int], Json]:
    def body(revision: int) -> Json:
        request = _chat(api_key=None)(revision)
        del request[member]
        return request

    return body


def _stale(revision: int) -> Json:
    return _chat()(revision - 1)


def _probe_chat(protocol: str = "openai-compatible", **options: Any) -> probes.Case:
    return probes._chat(protocol, "activation", **options)


def _probe_responses(**options: Any) -> probes.Case:
    return probes._codex("activation", **options)


# --- Cases --------------------------------------------------------------------------------


def _invalid_bodies() -> Iterator[Case]:
    yield Case("body_invalid_utf8", b'{"expected_revision": 1, "model": "\xff"}')
    yield Case("body_not_json", b"expected_revision=1", declared=True)
    yield Case("body_array", b"[]", declared=True)
    # FastAPI's 422 list echoes the request, so these requests carry no key.
    yield Case("body_missing_model", _without("model"), declared=True)
    yield Case("body_unknown_member", _chat(api_key=None, extra=True), declared=True)
    yield Case("body_revision_boolean", _chat(api_key=None, expected_revision=True), declared=True)
    yield Case("body_protocol_case", _chat(api_key=None, protocol="VLLM"), declared=True)
    yield Case("body_tool_chat_empty", _chat(api_key=None, tool_chat=""), declared=True)
    yield Case("body_tool_chat_two", _chat(api_key=None, tool_chat=2), declared=True)


def _tool_chat_spellings() -> Iterator[Case]:
    for name, spelling, enabled in (
        ("off", "Off", False),
        ("t", "T", True),
        ("float_one", 1.0, True),
        ("zero", 0, False),
    ):
        yield Case(
            f"tool_chat_{name}",
            _chat(tool_chat=spelling),
            probe=_probe_chat(tool_chat=enabled),
        )


def _state_cases() -> Iterator[Case]:
    yield Case("not_published", _chat(), published=False)
    yield Case("responses_without_key", _responses(api_key=None))
    for name, key in (("empty", ""), ("absent", None)):
        yield Case(
            f"responses_{name}_key_uses_stored_key",
            _responses(api_key=key),
            probe=_probe_responses(),
            secrets={f"{PREFIX}.api_key": API_KEY},
        )


def _validation_cases() -> Iterator[Case]:
    yield Case("api_base_blank", _chat(api_base="   "))
    yield Case("api_base_not_http", _chat(api_base="ftp://endpoint.invalid/v1"))
    yield Case("model_empty", _chat(model=""))
    yield Case("responses_other_protocol", _responses(protocol="ollama"))
    yield Case("name_not_allowed", _chat(), segment="Bad")
    yield Case("api_base_stripped", _chat(api_base=f" {CHAT_BASE} "), probe=_probe_chat())


def _probe_failures() -> Iterator[Case]:
    yield Case(
        "chat_text_authentication_status",
        _chat(),
        probe=_probe_chat(text=(probes._refusal(401),), fails=True),
    )
    yield Case(
        "responses_secret_reference_key",
        _responses(api_key="$secret:probe_key"),
        probe=_probe_responses(text=(), fails=True),
    )
    yield Case(
        "vllm_auto_two_served",
        _chat(protocol="vllm", model="auto", tool_chat=False),
        probe=_probe_chat(
            "vllm",
            tool_chat=False,
            catalog=(probes._catalog("served-a", "served-b"),),
            text=(),
            fails=True,
        ),
    )


def _write_cases() -> Iterator[Case]:
    yield Case("tool_chat_false", _chat(tool_chat=False), probe=_probe_chat(tool_chat=False))
    yield Case(
        "degraded_json_and_vision",
        _chat(tool_chat=False),
        probe=_probe_chat(
            tool_chat=False,
            json_probe=(probes._reply("openai-compatible", '["ok"]'),),
            vision=(probes._reply("openai-compatible", " "),),
            degraded=("json", "vision"),
        ),
    )
    yield Case(
        "changed_key_is_written",
        _chat(),
        probe=_probe_chat(),
        secrets={f"{PREFIX}.api_key": STORED_KEY},
    )
    yield Case(
        "stored_key_is_not_rewritten",
        _chat(),
        probe=_probe_chat(),
        secrets={f"{PREFIX}.api_key": API_KEY},
    )
    # Revision 1 makes the stale request's revision 0, which the body still accepts.
    yield Case("stale_revision_after_probe", _stale, probe=_probe_chat(), revision=1)
    yield Case("revision_exhausted", _chat(), probe=_probe_chat(), revision=MAX_REVISION)
    yield Case(
        "secret_reference_key_on_chat",
        _chat(api_key="$secret:probe_key"),
        probe=_probe_chat(),
    )
    yield Case("reconcile_failed", _chat(), probe=_probe_chat(), reconcile_fails=True)
    yield Case("responses_success", _responses(), probe=_probe_responses())
    yield Case(
        "vllm_auto_one_served",
        _chat(protocol="vllm", model="auto", tool_chat=False),
        probe=_probe_chat("vllm", tool_chat=False, catalog=(probes._catalog("served-a"),)),
    )


CASES: tuple[Case, ...] = (
    *_invalid_bodies(),
    *_tool_chat_spellings(),
    *_state_cases(),
    *_validation_cases(),
    *_probe_failures(),
    *_write_cases(),
)


# --- Running a case -----------------------------------------------------------------------


class _Context:
    def __init__(self, service: ConfigValuesService) -> None:
        self.service = service

    def get_config_service(self) -> ConfigValuesService:
        return self.service


class _Runtime:
    """The real runtime; ``reconcile_fails`` makes its post-commit reconcile raise."""

    def __init__(self, runtime: ConfigRuntime, *, reconcile_fails: bool) -> None:
        self.runtime = runtime
        self.reconcile_fails = reconcile_fails

    @property
    def snapshot(self) -> ConfigSnapshot:
        return self.runtime.snapshot

    async def reconcile_local_commit(self, revision: int) -> ConfigSnapshot:
        if self.reconcile_fails:
            raise RuntimeError("the corpus case fails the reconcile")
        return await self.runtime.reconcile_local_commit(revision)


async def _inline[T](operation: Callable[[], T]) -> T:
    return operation()


def _state(database: PostgresHubDatabase, store: SecretStore) -> Json:
    rows = database.fetchall(
        "SELECT key, value, source, is_secret, revision FROM config_store ORDER BY key"
    )
    state = database.fetchone("SELECT revision FROM config_state")
    secrets = sorted([info.name, info.category, store.get(info.name)] for info in store.list())
    return {
        "revision": None if state is None else state["revision"],
        "rows": [
            [row["key"], row["value"], row["source"], row["is_secret"], row["revision"]]
            for row in rows
        ],
        "secrets": secrets,
    }


def _seed(database: PostgresHubDatabase, store: SecretStore, case: Case) -> None:
    repository = ConfigRepository(database, secret_store=store)
    repository.reconcile_registry()
    if case.secrets:
        # A stored key needs a complete endpoint around it, so a chat baseline comes with it.
        ConfigMutations(database, secret_store=store).patch(
            expected_revision=repository.current_revision(),
            patch=ConfigPatch(
                values={f"{PREFIX}.api_base": SEEDED_BASE, f"{PREFIX}.model": SEEDED_MODEL},
                secrets={
                    key: SecretUpdate(plaintext, category="general")
                    for key, plaintext in case.secrets.items()
                },
            ),
        )
    if case.revision is not None:
        with database.transaction() as conn:
            conn.execute("UPDATE config_state SET revision = %s", (case.revision,))


def _named(value: Json, base: str | None) -> Json:
    """Return ``value`` with the fake endpoint's base written ``{base}``."""
    text = json.dumps(value)
    if base is not None:
        text = text.replace(base, "{base}")
    named: Json = json.loads(text)
    return named


def _app(service: ConfigValuesService) -> FastAPI:
    app = FastAPI()
    router = APIRouter(prefix="/api/config")
    register_generation_endpoint_routes(router, cast(ConfigurationRouteContext, _Context(service)))
    app.include_router(router)
    return app


async def _send(app: FastAPI, segment: str, raw: bytes) -> httpx.Response:
    async with httpx.AsyncClient(
        transport=httpx.ASGITransport(app=app), base_url="http://corpus", trust_env=False
    ) as client:
        return await client.put(
            f"/api/config/generation-endpoints/{segment}/activate",
            content=raw,
            headers={"content-type": "application/json"},
        )


def _raw(request: Json, base: str) -> bytes:
    if "base64" in request:
        return base64.b64decode(request["base64"])
    text: str = request["text"]
    return text.replace("{base}", base).encode("utf-8")


def _published_after(database: PostgresHubDatabase, revision: int) -> Json | None:
    """Return what the durable active state row says of a publish past ``revision``."""
    row = database.fetchone(
        "SELECT revision, state::text AS state FROM config_active_state"
        " WHERE deployment_token = %s",
        (DEPLOYMENT_TOKEN,),
    )
    if row is None or row["revision"] <= revision:
        return None
    # Read as text, as gruntime's active-state reader does, so no hub codec decides its shape.
    state: Json = json.loads(row["state"])
    return {
        "revision": row["revision"],
        "pending_restart_keys": sorted(state["pending_restart_keys"]),
        "failed_live_keys": {
            key: {"revision": failure["revision"], "subscriber": failure["subscriber"]}
            for key, failure in sorted(state["failed_live_keys"].items())
        },
    }


async def _activate(
    case: Case,
    case_dir: Path,
    url: str,
    database: PostgresHubDatabase,
    store: SecretStore,
    before: Json,
) -> Json:
    probe = case.probe or probes.Case(case.name, probes._chat_endpoint("openai-compatible"))
    environment = probes._environment(probe, case_dir)
    (case_dir / "scenario.json").write_text(
        json.dumps(case.scenario(), sort_keys=True), encoding="utf-8"
    )
    runtime = ConfigRuntime(
        ConfigRepository(database, secret_store=store),
        active_state_publisher=ActiveStatePublisher(database, store, DEPLOYMENT_TOKEN),
    )
    wrapped = _Runtime(runtime, reconcile_fails=case.reconcile_fails)
    if case.published:
        await runtime.start()
    service = ConfigValuesService(
        runtime=wrapped,
        mutations=ConfigMutations(database, secret_store=store),
        run_blocking=_inline,
    )
    app = _app(service)
    request = case.request(before["revision"])
    base: str | None = None
    listener = await psycopg.AsyncConnection.connect(url, autocommit=True)
    try:
        await listener.execute(f"LISTEN {CONFIG_CHANGED_CHANNEL}")
        with (
            patch.dict(os.environ, environment, clear=True),
            patch.object(codex_endpoint, "get_gobby_home", return_value=case_dir / "home"),
        ):
            if case.chat():
                with probes._fake_endpoint(case_dir) as port:
                    base = f"http://127.0.0.1:{port}"
                    os.environ["HTTP_PROXY"] = base
                    response = await _send(app, case.segment, _raw(request, base))
            else:
                response = await _send(app, case.segment, _raw(request, UNUSED_BASE))
        notifications = [
            notify.payload async for notify in listener.notifies(timeout=0.5, stop_after=4)
        ]
    finally:
        await listener.close()
        await runtime.close()
        processes = probes._end_fakes(case_dir)
    if processes["left running"]:
        raise AssertionError(f"{case.name}: a fake was left running: {processes}")
    if API_KEY in response.text or STORED_KEY in response.text:
        raise AssertionError(f"{case.name}: the response shows an API key")
    if case.declared and response.status_code != 422:
        raise AssertionError(f"{case.name}: Python answered {response.status_code}, not 422")
    expected = {
        "status": response.status_code,
        "body": INVALID_BODY if case.declared else response.json(),
        **_state(database, store),
        "notifications": notifications,
        "published_after": _published_after(database, before["revision"]),
        "log": [json.loads(line) for line in probes._lines(case_dir / "log.jsonl")],
    }
    return {
        "name": case.name,
        "segment": case.segment,
        "request": request,
        "before": before,
        "published": case.published,
        "scenario": case.scenario(),
        **({"declared": True} if case.declared else {}),
        "expected": _named(expected, base),
    }


async def record_case(case: Case, case_dir: Path) -> Json:
    """Run Python's activate route for ``case`` in the empty ``case_dir`` and return its row."""
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise AssertionError("set GOBBY_TEST_PROTECT=1")
    url = hub_database_url()
    store_home = case_dir / "store"
    store_home.mkdir()
    with isolated_migrated_database(url) as case_url:
        database = PostgresHubDatabase(case_url)
        try:
            store = SecretStore(database, gobby_home=store_home)
            if not Path(store.gobby_home).resolve().is_relative_to(case_dir):
                raise AssertionError(f"{case.name}: the secret store's home is outside the case")
            _seed(database, store, case)
            before = _state(database, store)
            return await _activate(case, case_dir, case_url, database, store, before)
        finally:
            database.close()


def build_document() -> Json:
    """Run every case twice and return the corpus, refusing a case whose runs differ."""
    rows = []
    entries: list[Json] = []
    for case in CASES:
        runs = []
        for _attempt in range(2):
            with tempfile.TemporaryDirectory(prefix="gobby-activation-corpus-") as directory:
                runs.append(asyncio.run(record_case(case, Path(directory).resolve())))
        if render(runs[0]) != render(runs[1]):
            raise AssertionError(f"{case.name}: two runs recorded different rows")
        row = runs[0]
        log = row["expected"]["log"]
        for entry in log:
            if entry not in entries:
                entries.append(entry)
        row["expected"]["log"] = [entries.index(entry) for entry in log]
        rows.append(row)
    return {"base_env": BASE_ENV, "cases": rows, "log_entries": entries}


def expected_log(document: Json, row: Json) -> list[Json]:
    """Return the fakes' log that ``row`` of a corpus document expects."""
    return [document["log_entries"][index] for index in row["expected"]["log"]]


def render(document: Json) -> str:
    """Serialize the document deterministically."""
    return json.dumps(document, ensure_ascii=True, indent=1, sort_keys=True) + "\n"


def main() -> None:
    OUTPUT.write_text(render(build_document()), encoding="utf-8")


if __name__ == "__main__":
    main()
