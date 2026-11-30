"""End to end: a v3 daemon case records and replays the catalog harness channels and seeds.

A synthetic shared family is recorded through the recorder against an isolated daemon and
replayed through ``pilot_replay`` on a fresh one, as a committed replay target does. Its cases
cover a ``git_delta`` capture over a seeded git checkout, ``provider_loopback`` requests to a
loopback fake the daemon's config points at, a run-local stub executable on the daemon's PATH,
and file and symlink seeds. They also cover a ``git_delta`` that hashes the tracked files a case
names, a group whose daemon writes to a disposable docker Qdrant, a group whose model call the
fake holds until the case boundary, and an http seed step that uploads a multipart body through
the send policy before the case's request. Each daemon group records
in one daemon and replays in another, and each case's outcome is kept apart, so one case's
failure names that case alone.
"""

from __future__ import annotations

import base64
import hashlib
import json
import re
import socket
import subprocess
from collections.abc import Callable, Iterator, Mapping, Sequence
from contextlib import contextmanager
from dataclasses import dataclass
from functools import partial
from pathlib import Path
from typing import Any

import httpx
import psycopg
import pytest

from gobby.config.embedding_keys import MCP_SCOPED_PAYLOAD_VERSION_KEY
from gobby.runner_init.mcp_stack import SCOPED_PAYLOAD_VERSION
from tests.contracts import (
    corpus_v3,
    pilot_policy,
    pilot_replay,
    pilot_writer,
    recorder_v3,
    recorder_v3_isolation,
)
from tests.contracts.catalog import daemon_cases
from tests.contracts.catalog.fakes.provider_http import LoopbackProvider
from tests.contracts.catalog.fakes.qdrant import DOCKER, docker_precondition
from tests.contracts.http_corpus import CorpusError
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.contracts.recorder_v3_seeds import case_project_id

pytestmark = pytest.mark.integration

FAMILY = "catalog_harness_probe"
LOOPBACK_GROUP = "loopback"
HEAD_TAG = "head:" + "0" * 40
FAKE = "embed"
MTIME = "2026-01-01T00:00:00Z"
TRUNK_SHA = "370f771a3f7ab6bab858639c83ba753c408b9a05"
SIDE_SHA = "427e27558468e475b080b5455c10a46e38c1733b"
SIDE_BRANCH = "synthetic-candidate"
STUB_PROVIDER = "droid"
STUB_PROVIDER_INDEX = 2
FIRST_VECTOR = [0.25, 0.5]
SECOND_VECTOR = [0.75, 1.0]
GIT_CASE = f"{FAMILY}_git_checkout"
FILE_CASE = f"{FAMILY}_file_seeds"
STUB_CASE = f"{FAMILY}_stub_on_path"
LOOPBACK_CASES = (f"{FAMILY}_loopback_first", f"{FAMILY}_loopback_second")
# Each case embeds its own text: the daemon caches an embedding by its text, so a repeated text
# would be answered from the cache and never reach the fake.
LOOPBACK_INPUTS = dict(zip(LOOPBACK_CASES, ("synthetic probe", "synthetic probe two"), strict=True))
MAIN_CASES = (GIT_CASE, FILE_CASE, STUB_CASE)
# A write to a tracked file that is already modified: the refs and the status lines stay as they
# were, so only the hash of the file's bytes tells the content changed.
GIT_PATHS_CASE = f"{FAMILY}_git_tracked_content"
# The same case under its own name (per-case seeds are keyed by name), writing other bytes.
GIT_PATHS_VARIANT = f"{FAMILY}_git_tracked_other_content"
TRACKED = "README.md"
# One length for the three texts, so the write route answers the same size for each.
SEEDED_TEXT = "Synthetic edit one.\n"
WRITTEN_TEXT = "Synthetic edit two.\n"
OTHER_TEXT = "Synthetic edit 2nd.\n"
# An http seed step uploads a multipart file before the case's own request. Its file part is a
# text part, so the send policy checks its name, file name and content as strings.
UPLOAD_CASE = f"{FAMILY}_multipart_seed"
UPLOAD_DRAFT = "synthetic-draft"
UPLOAD_FILENAME = "probe-upload.txt"
UPLOAD_TEXT = b"synthetic upload\n"
UPLOAD_PARTS = [
    {
        "name": "file",
        "filename": UPLOAD_FILENAME,
        "content_type": "text/plain",
        "content_base64": base64.b64encode(UPLOAD_TEXT).decode(),
    },
    {"name": "draft_id", "value": UPLOAD_DRAFT},
]
# The upload case comes last, so its failure leaves the group's other cases recorded.
MAIN_GROUP_CASES = (*MAIN_CASES, GIT_PATHS_CASE, UPLOAD_CASE)
QDRANT_GROUP = "qdrant"
QDRANT_CASE = f"{FAMILY}_qdrant_memory"
QDRANT_CASES = (QDRANT_CASE,)
# A case whose daemon answers before its outbound model call is answered: the generation route
# calls a configured endpoint whose fake holds the reply until the case boundary, so the
# candidate times out and the route answers while the call still waits at the fake.
HOLD_GROUP = "held"
HELD_CASE = f"{FAMILY}_held_model_call"
HELD_CASES = (HELD_CASE,)
HELD_FAKE = "llm"
HELD_ENDPOINT = "probe"
HELD_COMPLETIONS = "/v1/chat/completions"
HELD_MODELS = "/v1/models"
# A point write as the Qdrant client sends it: PUT on a collection's points.
POINTS_WRITE = re.compile(r"/collections/[^/]+/points")
# Routes the pilot inventory does not hold: the probe family's own routes block adds them.
PROBE_ROUTES = (
    "POST /api/source-control/branches/checkout",
    "GET /api/files/read",
    "GET /api/providers",
    "POST /api/files/write",
    "POST /api/memories",
    "PUT /api/memories/{memory_id}",
    "POST /api/chat/attachments",
    "GET /api/chat/attachments/limits",
)
# A route the pilot holds as refusal-only: the probe family admits its success.
PROBE_ADMITS = ("POST /api/embeddings", "POST /api/llm/generate")
HISTORY = {
    "commits": [
        {
            "branch": "trunk",
            "message": "synthetic-base",
            "files": {"README.md": "Synthetic base.\n"},
        },
        {
            "branch": SIDE_BRANCH,
            "message": "synthetic-candidate",
            "files": {"synthetic/change.txt": "Synthetic candidate change.\n"},
        },
    ],
    "expected_shas": [TRUNK_SHA, SIDE_SHA],
}


def _embedding_reply(vector: list[float]) -> dict[str, Any]:
    return {
        "method": "POST",
        "path": "/v1/embeddings",
        "status": 200,
        "body": {
            "object": "list",
            "data": [{"object": "embedding", "index": 0, "embedding": vector}],
            "model": "probe-embed",
            "usage": {"prompt_tokens": 1, "total_tokens": 1},
        },
    }


def _qdrant_ok(result: Any) -> dict[str, Any]:
    return {"result": result, "status": "ok", "time": 0.0}


# A daemon with no Qdrant URL opens the default client, which is localhost:6333: the host's own
# Qdrant. Each daemon here points its vector store at a fake instead, so no case reads or writes
# a real collection. The fake answers the calls the daemon's vector store start makes: the
# client's version check (one minor of the installed client), the memories collection's exists
# check and create, the same for the tool collection, and the memories point count. Left
# unscripted, each is answered 404 and the start spends seconds on the failure path, long enough
# to starve the websocket readiness probe.
VECTORS = "vectors"
VECTORS_CONFIG = {"databases.qdrant.url": f"@loopback:{VECTORS}@"}
VECTOR_STORE_START = {
    "replies": [
        {"method": "GET", "path": "/", "body": {"title": "qdrant", "version": "1.19.0"}},
        {
            "method": "GET",
            "path": "/collections/memories/exists",
            "body": _qdrant_ok({"exists": False}),
        },
        {"method": "PUT", "path": "/collections/memories", "body": _qdrant_ok(True)},
        {
            "method": "GET",
            "path": "/collections/tool_embeddings/exists",
            "body": _qdrant_ok({"exists": False}),
        },
        {"method": "PUT", "path": "/collections/tool_embeddings", "body": _qdrant_ok(True)},
        {
            "method": "POST",
            "path": "/collections/memories/points/count",
            "body": _qdrant_ok({"count": 0}),
        },
    ]
}
STARTUP: dict[str, Any] = {
    "config": VECTORS_CONFIG,
    "loopback_fakes": {VECTORS: VECTOR_STORE_START},
    "git_histories": {"candidate": HISTORY},
    "stubs": [
        {
            "name": STUB_PROVIDER,
            "replies": [{"argv": None, "stdout": "", "stderr": "", "exit_code": 0}],
        }
    ],
}
LOOPBACK_STARTUP: dict[str, Any] = {
    # A group's config and fakes replace the family's, so the Qdrant sink is named again.
    # With an embedding provider configured, the daemon's start would embed every MCP tool
    # through the fake for minutes, and its websocket stays unready meanwhile; the marker says
    # that backfill is done.
    "config": {
        **VECTORS_CONFIG,
        MCP_SCOPED_PAYLOAD_VERSION_KEY: SCOPED_PAYLOAD_VERSION,
        "ai.embeddings.api_base": f"@loopback:{FAKE}@/v1",
        "ai.embeddings.model": "probe-embed",
        "ai.embeddings.dim": 2,
    },
    # Two replies in sequence: a reply cursor that restarts per case answers the first twice.
    "loopback_fakes": {
        VECTORS: VECTOR_STORE_START,
        FAKE: {"replies": [_embedding_reply(FIRST_VECTOR), _embedding_reply(SECOND_VECTOR)]},
    },
}
# The daemon embeds through the fake and writes the vector to a disposable docker Qdrant. The
# harness points the daemon's Qdrant URL at the proxy in front of that container, so the config
# names no vector store of its own.
QDRANT_STARTUP: dict[str, Any] = {
    "qdrant": {},
    "config": {
        MCP_SCOPED_PAYLOAD_VERSION_KEY: SCOPED_PAYLOAD_VERSION,
        "ai.embeddings.api_base": f"@loopback:{FAKE}@/v1",
        "ai.embeddings.model": "probe-embed",
        "ai.embeddings.dim": 2,
    },
    "loopback_fakes": {FAKE: {"replies": [_embedding_reply(FIRST_VECTOR)]}},
}
# The completion reply is held: each model call waits at the fake until its case ends.
HELD_REPLY = {
    "method": "POST",
    "path": HELD_COMPLETIONS,
    "body": {
        "id": "synthetic-held",
        "object": "chat.completion",
        "model": "probe-llm",
        "choices": [
            {
                "index": 0,
                "message": {"role": "assistant", "content": "Synthetic held answer."},
                "finish_reason": "stop",
            }
        ],
    },
}
HOLD_STARTUP: dict[str, Any] = {
    "config": {
        **VECTORS_CONFIG,
        MCP_SCOPED_PAYLOAD_VERSION_KEY: SCOPED_PAYLOAD_VERSION,
        f"ai.generation.endpoints.{HELD_ENDPOINT}.api_base": f"@loopback:{HELD_FAKE}@/v1",
        f"ai.generation.endpoints.{HELD_ENDPOINT}.model": "probe-llm",
    },
    "loopback_fakes": {
        VECTORS: VECTOR_STORE_START,
        # The seed's unheld call sets up the daemon's model client before the case; clear() at
        # the boundary skips that reply, so the case's own call is held.
        HELD_FAKE: {"replies": [{**HELD_REPLY, "before_case": True}, {**HELD_REPLY, "hold": True}]},
    },
}


def _http(
    name: str,
    method: str,
    path: str,
    *,
    query: Mapping[str, str] | None = None,
    body: Any = None,
    group: str | None = None,
    credential: str = "operator",
    **extra: Any,
) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": name,
        "kind": "http",
        "family": FAMILY,
        "backend": "up",
        "credential": credential,
        **({"group": group} if group is not None else {}),
        "tags": [HEAD_TAG],
        "ledger_key": f"HTTP {method} {path}",
        "request": {
            "method": method,
            "path": path,
            "query": dict(query or {}),
            "headers": {},
            "body": body,
        },
        **extra,
    }


def _templates() -> list[dict[str, Any]]:
    git = _http(
        GIT_CASE,
        "POST",
        "/api/source-control/branches/checkout",
        query={"project_id": case_project_id(GIT_CASE)},
        body={"branch_name": SIDE_BRANCH},
        seed=[{"project": {}}, {"git": "candidate"}],
        side_effects=[{"channel": "git_delta", "match": {"repos": ["checkout"]}}],
        mask=["/response/body/repo_path"],
    )
    files = _http(
        FILE_CASE,
        "GET",
        "/api/files/read",
        query={"project_id": case_project_id(FILE_CASE), "path": "notes/link.txt"},
        seed=[
            {"project": {}},
            {"file": {"path": "notes/probe.txt", "text": "synthetic probe\n", "mtime": MTIME}},
            {"symlink": {"path": "notes/link.txt", "target": "probe.txt", "mtime": MTIME}},
        ],
        mask=[],
    )
    stub = _http(
        STUB_CASE,
        "GET",
        "/api/providers",
        mask=[f"/response/body/providers/{STUB_PROVIDER_INDEX}/path"],
    )
    loopback = [
        _http(
            name,
            "POST",
            "/api/embeddings",
            body={"input": [LOOPBACK_INPUTS[name]]},
            group=LOOPBACK_GROUP,
            # The route takes a runtime grant with the embed capability; the bearer alone is
            # refused with missing_grant before the daemon reaches the provider.
            credential="grant",
            side_effects=[{"channel": "provider_loopback", "match": {"fakes": [FAKE]}}],
            mask=[],
        )
        for name in LOOPBACK_CASES
    ]
    git_paths = _http(
        GIT_PATHS_CASE,
        "POST",
        "/api/files/write",
        body={
            "project_id": case_project_id(GIT_PATHS_CASE),
            "path": TRACKED,
            "content": WRITTEN_TEXT,
        },
        seed=[
            {"project": {}},
            {"git": "candidate"},
            {"file": {"path": TRACKED, "text": SEEDED_TEXT, "mtime": MTIME}},
        ],
        side_effects=[
            {"channel": "git_delta", "match": {"repos": ["checkout"], "paths": [TRACKED]}}
        ],
        mask=[],
    )
    vector = _http(
        QDRANT_CASE,
        "POST",
        "/api/memories",
        body={
            "content": "synthetic vector memory",
            "rationale": "synthetic probe rationale",
            "project_id": case_project_id(QDRANT_CASE),
        },
        group=QDRANT_GROUP,
        seed=[{"project": {}}],
        mask=["/response/body/id", "/response/body/created_at", "/response/body/updated_at"],
    )
    held_prompt = {
        "prompt": "Synthetic held prompt.",
        "provider": f"endpoint:{HELD_ENDPOINT}",
        "model": "probe-llm",
    }
    held = _http(
        HELD_CASE,
        "POST",
        "/api/llm/generate",
        body={**held_prompt, "total_timeout_seconds": 2},
        group=HOLD_GROUP,
        # The route takes a runtime grant; the bearer alone is refused with missing_grant.
        credential="grant",
        # The model client's first-call setup runs in this unheld seed call, at the configured
        # budget, so the case's 2 s budget covers only the held call itself.
        seed=[
            {
                "http": {
                    "method": "POST",
                    "path": "/api/llm/generate",
                    "credential": "grant",
                    "query": {},
                    "body": held_prompt,
                }
            }
        ],
        side_effects=[{"channel": "provider_loopback", "match": {"fakes": [HELD_FAKE]}}],
        mask=[],
    )
    upload = _http(
        UPLOAD_CASE,
        "GET",
        "/api/chat/attachments/limits",
        seed=[
            {
                "http": {
                    "method": "POST",
                    "path": "/api/chat/attachments",
                    "credential": "operator",
                    "query": {},
                    "multipart": UPLOAD_PARTS,
                }
            }
        ],
        mask=[],
    )
    return [git, files, stub, *loopback, git_paths, vector, held, upload]


ALL_CASES = (*MAIN_GROUP_CASES, *LOOPBACK_CASES, *QDRANT_CASES)


def _manifest(names: Sequence[str]) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "cases": [f"{name}.json" for name in names],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
        "shared_families": [FAMILY],
        "startup": {FAMILY: STARTUP},
        "groups": {FAMILY: {LOOPBACK_GROUP: LOOPBACK_STARTUP, QDRANT_GROUP: QDRANT_STARTUP}},
    }


def _held_manifest(names: Sequence[str]) -> dict[str, Any]:
    """The manifest with the held group as well; kept apart so the shared one stays loadable."""
    manifest = _manifest(names)
    groups = {**manifest["groups"][FAMILY], HOLD_GROUP: HOLD_STARTUP}
    return {**manifest, "groups": {FAMILY: groups}}


@dataclass(frozen=True)
class Outcome:
    """One case's result on one leg: the recorded case, or the error that stopped it."""

    case: dict[str, Any] | None = None
    error: str | None = None
    # What the case's watch saw in the run once the case was recorded, for a case that has one.
    observed: Any = None


def _described(error: BaseException) -> str:
    return f"{type(error).__name__}: {error}"


def _uploaded_rows(run: Any, daemon: Any) -> list[list[Any]]:
    """The attachment rows the multipart seed left in the run database, by draft."""
    with psycopg.connect(run.url) as connection:
        rows = connection.execute(
            "SELECT filename, size_bytes FROM chat_attachments WHERE draft_id = %s",
            (UPLOAD_DRAFT,),
        ).fetchall()
    return [list(row) for row in rows]


def _qdrant_traffic(run: Any, daemon: Any) -> dict[str, Any]:
    """The disposable container's name and every request its proxy forwarded so far."""
    container = getattr(daemon, "qdrant_container", None)
    proxy = getattr(daemon, "qdrant_proxy", None)
    return {
        "container": None if container is None else container.name,
        "forwarded": [] if proxy is None else proxy.forwarded(),
    }


@dataclass(frozen=True)
class HeldTraffic:
    """The completion fake of a held case, and its reply events once the case was recorded."""

    fake: LoopbackProvider
    events_after_case: list[dict[str, Any]]


def _held_traffic(run: Any, daemon: Any) -> HeldTraffic:
    fake = daemon.loopback_fakes[HELD_FAKE]
    return HeldTraffic(fake=fake, events_after_case=fake.reply_events())


# Each watched case's watch runs in the open run right after the case is recorded.
WATCHES: dict[str, Callable[[Any, Any], Any]] = {
    UPLOAD_CASE: _uploaded_rows,
    QDRANT_CASE: _qdrant_traffic,
    HELD_CASE: _held_traffic,
}


def _record_group(
    group: str,
    names: Sequence[str],
    root: Path,
    build: Callable[[Sequence[str]], dict[str, Any]] = _manifest,
) -> dict[str, Outcome]:
    """Record one group's cases in one daemon and write each through the one writer."""
    templates = {str(template["name"]): template for template in _templates()}
    manifest = build(ALL_CASES)
    out = root / "committed"
    out.mkdir(parents=True)
    outcomes: dict[str, Outcome] = {}
    try:
        with (
            pilot_replay.provider_edge(root / "record-edge") as edge,
            recorder_v3.open_run_database() as run,
        ):
            with recorder_v3_isolation.isolated_recorder_daemon(
                run,
                run_root=root / "run",
                startup=pilot_replay.group_startup(group, FAMILY, manifest),
                edge=edge,
            ) as daemon:
                assert daemon is not None
                registry = SecretRegistry()
                for name in names:
                    try:
                        # The loop goes on after a failed case, so each case releases its holds.
                        with daemon_cases.case_scope(daemon):
                            case = recorder_v3.record_template(
                                run,
                                daemon,
                                templates[name],
                                operator=daemon.operator_headers(),
                                scratch=root / "scratch",
                                edge=edge,
                                registry=registry,
                                seed_registry=True,
                            )
                        pilot_writer.write_committed(
                            out / f"{name}.json", case, registry=registry, scratch_root=out
                        )
                        watch = WATCHES.get(name)
                        observed = None if watch is None else watch(run, daemon)
                        outcomes[name] = Outcome(case=case, observed=observed)
                    except Exception as error:  # one case's failure is that case's outcome
                        outcomes[name] = Outcome(error=_described(error))
    except Exception as error:  # the group daemon never served a case
        for name in names:
            outcomes.setdefault(name, Outcome(error=f"group daemon: {_described(error)}"))
    recorded = [name for name in names if outcomes[name].case is not None]
    (out / "manifest.json").write_text(json.dumps(build(recorded)))
    return outcomes


@dataclass(frozen=True)
class Variant:
    """A committed case replayed again under its own name, changed after it was loaded."""

    name: str
    source: str
    change: Callable[[dict[str, Any]], dict[str, Any]]


def _replay_group(
    group: str, names: Sequence[str], root: Path, variants: Sequence[Variant] = ()
) -> dict[str, Outcome]:
    """Load the group's committed cases through the loader and replay each on a fresh daemon.

    Each variant replays after them on the same daemon, from its loaded source case.
    """
    out = root / "committed"
    every = [*names, *(variant.name for variant in variants)]
    try:
        manifest = corpus_v3.load_manifest(out)
        loaded = {str(case["name"]): case for case in corpus_v3.load_cases(out)}
    except CorpusError as error:
        return {name: Outcome(error=f"loader: {_described(error)}") for name in every}
    outcomes = {name: Outcome(error="not recorded") for name in names if name not in loaded}
    outcomes |= {
        variant.name: Outcome(error=f"{variant.source} not recorded")
        for variant in variants
        if variant.source not in loaded
    }
    runs = [(name, loaded[name]) for name in names if name in loaded]
    runs += [
        (variant.name, variant.change(json.loads(json.dumps(loaded[variant.source]))))
        for variant in variants
        if variant.source in loaded
    ]
    # The group daemon does not own its edge: the edge opens before it and stops after it.
    with pilot_replay.provider_edge(root / "replay-edge") as edge:
        try:
            daemon = pilot_replay.GroupDaemon(group, FAMILY, manifest, root / "replay", edge=edge)
        except Exception as error:  # the replay daemon never served a case
            return {name: Outcome(error=f"group daemon: {_described(error)}") for name in every}
        try:
            for name, case in runs:
                try:
                    with daemon_cases.case_scope(daemon.daemon):
                        pilot_replay.replay_case(case, daemon=daemon)
                    outcomes[name] = Outcome(case=case)
                except Exception as error:  # a mismatch or a harness failure fails this case alone
                    outcomes[name] = Outcome(error=_described(error))
        finally:
            daemon.close()
    return outcomes


def _other_content(case: dict[str, Any]) -> dict[str, Any]:
    """The tracked-content case under the variant's name, writing other bytes of one length."""
    body = dict(case["request"]["body"])
    body.update(project_id=case_project_id(GIT_PATHS_VARIANT), content=OTHER_TEXT)
    return {**case, "name": GIT_PATHS_VARIANT, "request": {**case["request"], "body": body}}


MAIN_VARIANTS = (Variant(GIT_PATHS_VARIANT, GIT_PATHS_CASE, _other_content),)


@dataclass(frozen=True)
class GroupRun:
    """One group's recording: where its committed cases are written, and each case's outcome."""

    group: str
    names: tuple[str, ...]
    root: Path
    outcomes: Mapping[str, Outcome]


@pytest.fixture(scope="module")
def probe_policy(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Path]:
    """The send policy sees the probe family's own policy file, and no committed family's.

    The probe's routes join the inventory from the probe's routes block, in a family directory
    outside the checkout, so nothing under ``tests/contracts/family_policy`` names the probe.
    """
    directory = tmp_path_factory.mktemp("family_policy")
    routes = [
        dict(zip(("method", "route"), entry.split(" "), strict=True)) for entry in PROBE_ROUTES
    ]
    document = {
        "family": FAMILY,
        "cannot_record": [],
        "admits": list(PROBE_ADMITS),
        "routes": {"probe": routes},
    }
    (directory / f"{FAMILY}.json").write_text(json.dumps(document))
    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(pilot_policy, "FAMILY_POLICY_DIR", directory)
        yield directory


# Each fixture starts one daemon, so no test pays for more than one start.
@pytest.fixture(scope="module")
def recorded_main(tmp_path_factory: pytest.TempPathFactory, probe_policy: Path) -> GroupRun:
    root = tmp_path_factory.mktemp("main")
    return GroupRun(FAMILY, MAIN_GROUP_CASES, root, _record_group(FAMILY, MAIN_GROUP_CASES, root))


@pytest.fixture(scope="module")
def recorded_loopback(tmp_path_factory: pytest.TempPathFactory, probe_policy: Path) -> GroupRun:
    root = tmp_path_factory.mktemp("loopback")
    group = f"{FAMILY}/{LOOPBACK_GROUP}"
    return GroupRun(group, LOOPBACK_CASES, root, _record_group(group, LOOPBACK_CASES, root))


@pytest.fixture(scope="module")
def replayed_main(recorded_main: GroupRun, probe_policy: Path) -> Mapping[str, Outcome]:
    return _replay_group(
        recorded_main.group, recorded_main.names, recorded_main.root, MAIN_VARIANTS
    )


@pytest.fixture(scope="module")
def replayed_loopback(recorded_loopback: GroupRun, probe_policy: Path) -> Mapping[str, Outcome]:
    return _replay_group(recorded_loopback.group, recorded_loopback.names, recorded_loopback.root)


@pytest.fixture(scope="module")
def recorded_qdrant(tmp_path_factory: pytest.TempPathFactory, probe_policy: Path) -> GroupRun:
    precondition = docker_precondition()
    if not precondition.available:
        pytest.skip(precondition.reason)
    root = tmp_path_factory.mktemp("qdrant")
    group = f"{FAMILY}/{QDRANT_GROUP}"
    return GroupRun(group, QDRANT_CASES, root, _record_group(group, QDRANT_CASES, root))


@pytest.fixture(scope="module")
def recorded_held(tmp_path_factory: pytest.TempPathFactory, probe_policy: Path) -> GroupRun:
    root = tmp_path_factory.mktemp("held")
    group = f"{FAMILY}/{HOLD_GROUP}"
    outcomes = _record_group(group, HELD_CASES, root, _held_manifest)
    return GroupRun(group, HELD_CASES, root, outcomes)


@pytest.fixture(scope="module")
def replayed_held(recorded_held: GroupRun, probe_policy: Path) -> Mapping[str, Outcome]:
    return _replay_group(recorded_held.group, recorded_held.names, recorded_held.root)


@pytest.fixture(scope="module")
def replayed_qdrant(recorded_qdrant: GroupRun, probe_policy: Path) -> Mapping[str, Outcome]:
    return _replay_group(recorded_qdrant.group, recorded_qdrant.names, recorded_qdrant.root)


def _effect(case: Mapping[str, Any], channel: str) -> Any:
    """The recorded items of the case's one effect on ``channel``; None when it has none."""
    effects = [e for e in case.get("side_effects", []) if e.get("channel") == channel]
    return effects[0].get("recorded") if len(effects) == 1 else None


def _body(case: Mapping[str, Any]) -> dict[str, Any]:
    response = case.get("response")
    body = response.get("body") if isinstance(response, Mapping) else None
    return dict(body) if isinstance(body, Mapping) else {}


def _observe_git(case: Mapping[str, Any]) -> dict[str, Any]:
    return {
        "current_branch": _body(case).get("current_branch"),
        "git_delta": _effect(case, "git_delta"),
    }


def _observe_file(case: Mapping[str, Any]) -> dict[str, Any]:
    body = _body(case)
    return {"name": body.get("name"), "content": body.get("content")}


def _observe_stub(case: Mapping[str, Any]) -> dict[str, Any]:
    providers = _body(case).get("providers") or []
    entry = providers[STUB_PROVIDER_INDEX] if len(providers) > STUB_PROVIDER_INDEX else {}
    return {"name": entry.get("name"), "installed": entry.get("installed")}


def _observe_loopback(case: Mapping[str, Any]) -> dict[str, Any]:
    hits = _effect(case, "provider_loopback") or []
    return {
        "embeddings": _body(case).get("embeddings"),
        "hits": [[hit.get("fake"), hit.get("method"), hit.get("path")] for hit in hits],
        "inputs": [(hit.get("body") or {}).get("input") for hit in hits],
    }


# The checkout switches from trunk to the side branch, and the capture holds that HEAD move.
GIT_EXPECTED = {
    "current_branch": SIDE_BRANCH,
    "git_delta": [
        {
            "repo": "checkout",
            "delta": {
                "head": {
                    "before": {"ref": "refs/heads/trunk", "sha": TRUNK_SHA},
                    "after": {"ref": f"refs/heads/{SIDE_BRANCH}", "sha": SIDE_SHA},
                }
            },
        }
    ],
}
# The read goes through the seeded symlink to the seeded file: the daemon resolves the link
# before it reads, so the answer names the file the link points at.
FILE_EXPECTED = {"name": "probe.txt", "content": "synthetic probe\n"}
# The daemon finds the stub on its PATH.
STUB_EXPECTED = {"name": STUB_PROVIDER, "installed": True}


# One request reaches the fake per case, and its reply sequence restarts at each case boundary.
# The second case is answered with the first reply again, not the second.
def _loopback_expected(name: str) -> dict[str, Any]:
    return {
        "embeddings": [FIRST_VECTOR],
        "hits": [[FAKE, "POST", "/v1/embeddings"]],
        "inputs": [[LOOPBACK_INPUTS[name]]],
    }


MAIN_EXPECTED: dict[str, tuple[Callable[[Mapping[str, Any]], dict[str, Any]], dict[str, Any]]] = {
    GIT_CASE: (_observe_git, GIT_EXPECTED),
    FILE_CASE: (_observe_file, FILE_EXPECTED),
    STUB_CASE: (_observe_stub, STUB_EXPECTED),
}


def test_manifest_accepts_the_stub_and_loopback_startup_keys(tmp_path: Path) -> None:
    (tmp_path / "manifest.json").write_text(json.dumps(_manifest([])))
    try:
        corpus_v3.load_manifest(tmp_path)
        refusal = None
    except CorpusError as error:
        refusal = str(error)
    assert refusal is None, f"the loader refuses the startup keys: {refusal}"


# Each misshapen qdrant entry, with the words its refusal must carry.
BAD_QDRANT_ENTRIES = {
    "a list": ({"qdrant": []}, "qdrant must be an object"),
    "null": ({"qdrant": None}, "qdrant must be an object"),
    "an option": ({"qdrant": {"port": 1}}, "qdrant has unknown options"),
    "its own url": (
        {"qdrant": {}, "config": {"databases.qdrant.url": "http://127.0.0.1:1"}},
        "config names no databases.qdrant.url",
    ),
}


@pytest.mark.parametrize("shape", sorted(BAD_QDRANT_ENTRIES))
def test_manifest_refuses_a_misshapen_qdrant_startup_key(tmp_path: Path, shape: str) -> None:
    entry, named = BAD_QDRANT_ENTRIES[shape]
    manifest = {**_manifest([]), "groups": {FAMILY: {QDRANT_GROUP: entry}}}
    (tmp_path / "manifest.json").write_text(json.dumps(manifest))
    try:
        corpus_v3.load_manifest(tmp_path)
        refusal = None
    except CorpusError as error:
        refusal = str(error)
    assert refusal is not None and named in refusal, f"a qdrant entry as {shape}: {refusal}"


def test_apply_seed_passes_over_file_and_symlink_steps() -> None:
    # Neither step touches the run database, so an unreachable one proves no step reached it.
    unreachable = recorder_v3.RunDatabase(name="unused", url="postgresql://unused", base_url="")
    steps = [step for step in _templates()[1]["seed"] if "project" not in step]
    try:
        recorder_v3.apply_seed(unreachable, steps)
        refusal = None
    except recorder_v3.RecorderError as error:
        refusal = str(error)
    assert refusal is None, f"apply_seed refuses a per-case file seed: {refusal}"


@pytest.mark.parametrize("name", MAIN_CASES)
def test_main_group_case_records_its_channel(name: str, recorded_main: GroupRun) -> None:
    observe, expected = MAIN_EXPECTED[name]
    outcome = recorded_main.outcomes[name]
    assert outcome.error is None, f"{name} was not recorded: {outcome.error}"
    assert outcome.case is not None and observe(outcome.case) == expected


@pytest.mark.parametrize("name", LOOPBACK_CASES)
def test_loopback_case_records_its_requests_to_the_fake(
    name: str, recorded_loopback: GroupRun
) -> None:
    outcome = recorded_loopback.outcomes[name]
    assert outcome.error is None, f"{name} was not recorded: {outcome.error}"
    assert outcome.case is not None and _observe_loopback(outcome.case) == _loopback_expected(name)


@pytest.mark.parametrize("name", MAIN_CASES)
def test_main_group_case_replays_on_a_fresh_daemon(
    name: str, recorded_main: GroupRun, replayed_main: Mapping[str, Outcome]
) -> None:
    observe, expected = MAIN_EXPECTED[name]
    recorded = recorded_main.outcomes[name].case
    assert recorded is not None and observe(recorded) == expected, f"{name} recorded no channel"
    assert replayed_main[name].error is None, f"{name} does not replay: {replayed_main[name].error}"


@pytest.mark.parametrize("name", LOOPBACK_CASES)
def test_loopback_case_replays_on_a_fresh_daemon(
    name: str, recorded_loopback: GroupRun, replayed_loopback: Mapping[str, Outcome]
) -> None:
    recorded = recorded_loopback.outcomes[name].case
    assert recorded is not None and _observe_loopback(recorded) == _loopback_expected(name), (
        f"{name} recorded no request to the fake"
    )
    outcome = replayed_loopback[name]
    assert outcome.error is None, f"{name} does not replay: {outcome.error}"


@pytest.mark.parametrize("wake", [True, False], ids=["stub-called", "stub-skipped"])
def test_down_loopback_stub_changes_the_recorded_and_replayed_answer(
    tmp_path: Path, probe_policy: Path, monkeypatch: pytest.MonkeyPatch, wake: bool
) -> None:
    name = f"{FAMILY}_stub_wake"
    group = "stub-wake"
    stub_name = "probe-revive"
    memory_id = "b45d126a-4c6f-4c97-9db3-794f5107596f"
    seed_path = f"/api/memories/{memory_id}"
    seed_file = "probe-memory.sql"
    (tmp_path / seed_file).write_text(
        "INSERT INTO memories (id, project_id, content) VALUES "
        f"('{memory_id}', '{case_project_id(name)}', 'original probe memory');"
    )
    monkeypatch.setattr(
        recorder_v3, "apply_seed", partial(recorder_v3.apply_seed, seed_dir=tmp_path)
    )
    # The replay's group key reads each SQL seed through the module's seed directory.
    monkeypatch.setattr(recorder_v3, "SEED_DIR", tmp_path)
    template = _http(
        name,
        "POST",
        "/api/embeddings",
        body={"input": ["synthetic embedding after stub"]},
        group=group,
        credential="grant",
        seed=[
            {"project": {}},
            {"sql": seed_file},
            *(
                {
                    "http": {
                        "method": "PUT",
                        "path": seed_path,
                        "credential": "operator",
                        "body": {"content": f"probe update {index}"},
                    }
                }
                for index in range(1 if wake else 2)
            ),
        ],
        side_effects=[{"channel": "provider_loopback", "match": {"fakes": [FAKE]}}],
        mask=[],
    )
    monkeypatch.setattr(__name__ + "._templates", lambda: [template])

    def manifest(names: Sequence[str]) -> dict[str, Any]:
        base = _manifest(names)
        base["groups"][FAMILY][group] = {
            **LOOPBACK_STARTUP,
            "stubs": [{"name": stub_name, "replies": [{"argv": ["wake"]}]}],
            "loopback_fakes": {
                **LOOPBACK_STARTUP["loopback_fakes"],
                FAKE: {
                    "down_until_stub": {"name": stub_name, "argv": ["wake"]},
                    "replies": [_embedding_reply(FIRST_VECTOR)],
                },
            },
        }
        return base

    start = daemon_cases.harness_startup
    send = recorder_v3.send_seed_http
    statuses: list[int] = []
    active: tuple[LoopbackProvider, Path] | None = None

    @contextmanager
    def observe_start(
        startup: Mapping[str, Any] | None, run_root: Path
    ) -> Iterator[tuple[Mapping[str, Any] | None, daemon_cases.StartedHarness]]:
        nonlocal active
        with start(startup, run_root) as (rest, started):
            active = started.fakes[FAKE], run_root / "path-bin" / stub_name
            yield rest, started

    def observe_seed(
        client: httpx.Client, step: Mapping[str, Any], **kwargs: Any
    ) -> dict[str, str]:
        assert step["path"] == seed_path
        assert active is not None
        fake, stub = active
        with pytest.raises(ConnectionRefusedError):
            socket.create_connection((fake.host, fake.port), timeout=1).close()
        hooks = client.event_hooks["response"]
        hooks.append(seed_status)
        try:
            headers = send(client, step, **kwargs)
        finally:
            hooks.remove(seed_status)
        assert fake.requests() == []
        # The test process runs the stub, standing in for a daemon that runs a recovery stub.
        if wake:
            subprocess.run([stub, "wake"], check=True, timeout=10)
        return headers

    def seed_status(response: httpx.Response) -> None:
        statuses.append(response.status_code)

    monkeypatch.setattr(daemon_cases, "harness_startup", observe_start)
    monkeypatch.setattr(recorder_v3, "send_seed_http", observe_seed)
    group_key = f"{FAMILY}/{group}"
    outcome = _record_group(group_key, [name], tmp_path, build=manifest)[name]
    assert outcome.error is None, outcome.error
    assert outcome.case is not None
    assert outcome.case["response"]["status"] == (200 if wake else 400)
    # Skipping the wake leaves the recorded answer degraded and the fake with zero HTTP hits.
    assert len(_effect(outcome.case, "provider_loopback")) == int(wake)
    replayed = _replay_group(group_key, [name], tmp_path)[name]
    assert replayed.error is None, replayed.error
    # With the fake down, the second consumer fails after two seeds. Nothing here asserts a
    # daemon recovery cooldown.
    assert statuses == [200] * (2 if wake else 4)


def _sha256(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


# Refs and status lines are the same before and after the write; the file's hash is not.
GIT_PATHS_EXPECTED = [
    {
        "repo": "checkout",
        "delta": {
            "files": {
                "before": {TRACKED: _sha256(SEEDED_TEXT)},
                "after": {TRACKED: _sha256(WRITTEN_TEXT)},
            }
        },
    }
]


def test_a_git_delta_records_the_content_hash_of_each_named_path(recorded_main: GroupRun) -> None:
    outcome = recorded_main.outcomes[GIT_PATHS_CASE]
    assert outcome.error is None, f"{GIT_PATHS_CASE} was not recorded: {outcome.error}"
    assert outcome.case is not None
    recorded = _effect(outcome.case, "git_delta")
    assert recorded == GIT_PATHS_EXPECTED, f"the git_delta is {recorded}, without the file hashes"


def test_a_git_delta_replay_fails_when_the_replayed_content_differs(
    recorded_main: GroupRun, replayed_main: Mapping[str, Outcome]
) -> None:
    refusal = replayed_main[GIT_PATHS_VARIANT].error
    assert refusal is not None and "side_effects differs" in refusal, (
        f"other bytes in the tracked file replay as the recorded case: {refusal}"
    )
    assert "/delta/files" in refusal, f"the replay names no file hash: {refusal}"
    replayed = replayed_main[GIT_PATHS_CASE]
    assert replayed.error is None, f"{GIT_PATHS_CASE} does not replay: {replayed.error}"


def test_a_multipart_seed_step_uploads_its_file_before_the_case(recorded_main: GroupRun) -> None:
    outcome = recorded_main.outcomes[UPLOAD_CASE]
    assert outcome.error is None, f"{UPLOAD_CASE} was not recorded: {outcome.error}"
    assert outcome.observed == [[UPLOAD_FILENAME, len(UPLOAD_TEXT)]], (
        f"the seeded upload left {outcome.observed}"
    )


def test_a_multipart_seed_case_replays_on_a_fresh_daemon(
    recorded_main: GroupRun, replayed_main: Mapping[str, Outcome]
) -> None:
    recorded = recorded_main.outcomes[UPLOAD_CASE]
    assert recorded.error is None, f"{UPLOAD_CASE} was not recorded: {recorded.error}"
    outcome = replayed_main[UPLOAD_CASE]
    assert outcome.error is None, f"{UPLOAD_CASE} does not replay: {outcome.error}"


def _points_writes(observed: Any) -> list[dict[str, Any]]:
    """The point writes the proxy forwarded to the container and the container accepted."""
    forwarded = observed.get("forwarded", []) if isinstance(observed, Mapping) else []
    return [
        entry
        for entry in forwarded
        if entry.get("method") == "PUT"
        and POINTS_WRITE.fullmatch(str(entry.get("path")))
        and entry.get("status") == 200
    ]


def _container_left(name: str) -> bool:
    listed = subprocess.run(
        [str(DOCKER), "ps", "-aq", "--filter", f"name=^{name}$"],
        capture_output=True,
        text=True,
        timeout=60,
        check=True,
    )
    return bool(listed.stdout.strip())


def test_a_qdrant_group_case_writes_its_vector_to_the_disposable_container(
    recorded_qdrant: GroupRun,
) -> None:
    outcome = recorded_qdrant.outcomes[QDRANT_CASE]
    assert outcome.error is None, f"{QDRANT_CASE} was not recorded: {outcome.error}"
    assert _points_writes(outcome.observed), f"no point write reached Qdrant: {outcome.observed}"
    name = outcome.observed["container"]
    assert not _container_left(name), f"the Qdrant container {name} outlived its group"


def test_a_qdrant_group_case_replays_on_a_fresh_daemon(
    recorded_qdrant: GroupRun, replayed_qdrant: Mapping[str, Outcome]
) -> None:
    outcome = replayed_qdrant[QDRANT_CASE]
    assert outcome.error is None, f"{QDRANT_CASE} does not replay: {outcome.error}"


def _held_traffic_of(outcome: Outcome) -> HeldTraffic:
    assert outcome.error is None, f"{HELD_CASE} was not recorded: {outcome.error}"
    assert isinstance(outcome.observed, HeldTraffic), f"no held traffic: {outcome.observed}"
    return outcome.observed


def _events_of(events: Sequence[Mapping[str, Any]], arrival: int) -> list[str]:
    return [str(item["event"]) for item in events if item["arrival"] == arrival]


def test_a_held_model_call_answers_its_case_before_the_reply_is_released(
    recorded_held: GroupRun,
) -> None:
    outcome = recorded_held.outcomes[HELD_CASE]
    traffic = _held_traffic_of(outcome)
    assert outcome.case is not None
    # The case answered while its model call waited at the fake: the candidate timed out, and
    # the capture, drained before the boundary, holds that one call. The daemon's model listing
    # probe, unscripted and answered 404, may come before it and is not held; the capture holds
    # no other call.
    response = outcome.case.get("response") or {}
    assert response.get("status") == 500, f"the held call did not time out: {response}"
    hits = _effect(outcome.case, "provider_loopback") or []
    calls = [[hit.get("method"), hit.get("path")] for hit in hits]
    completions = [call for call in calls if call[1] == HELD_COMPLETIONS]
    assert completions == [["POST", HELD_COMPLETIONS]], f"the captured calls: {calls}"
    others = [call for call in calls if call[1] != HELD_COMPLETIONS]
    assert all(call == ["GET", HELD_MODELS] for call in others), f"the captured calls: {calls}"
    arrivals = [
        entry["arrival"] for entry in traffic.fake.requests() if entry["path"] == HELD_COMPLETIONS
    ]
    assert arrivals, "the held call is not in the fake's log"
    first = arrivals[0]
    # Right after the case the boundary had released the reply, and no reply was written before
    # that release. The daemon gave up on the call, so whether the late write lands is open.
    after_case = _events_of(traffic.events_after_case, first)
    assert after_case[:2] == ["held", "released"], f"events after the case: {after_case}"
    final = _events_of(traffic.fake.reply_events(), first)
    assert final[:2] == ["held", "released"], f"a reply came before its release: {final}"


def test_no_held_reply_outlives_its_group(recorded_held: GroupRun) -> None:
    traffic = _held_traffic_of(recorded_held.outcomes[HELD_CASE])
    held = [item["arrival"] for item in traffic.fake.reply_events() if item["event"] == "held"]
    released = [
        item["arrival"] for item in traffic.fake.reply_events() if item["event"] == "released"
    ]
    assert held, "the group held no reply"
    assert traffic.fake.pending() == [], f"replies still held: {traffic.fake.pending()}"
    assert sorted(released) == sorted(held), f"held {held}, released {released}"


def test_a_held_case_replays_on_a_fresh_daemon(
    recorded_held: GroupRun, replayed_held: Mapping[str, Outcome]
) -> None:
    _held_traffic_of(recorded_held.outcomes[HELD_CASE])
    outcome = replayed_held[HELD_CASE]
    assert outcome.error is None, f"{HELD_CASE} does not replay: {outcome.error}"
