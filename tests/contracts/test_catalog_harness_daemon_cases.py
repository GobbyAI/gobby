"""End to end: a v3 daemon case records and replays the catalog harness channels and seeds.

A synthetic shared family is recorded through the recorder against an isolated daemon and
replayed through ``pilot_replay`` on a fresh one, as a committed replay target does. Its cases
cover a ``git_delta`` capture over a seeded git checkout, ``provider_loopback`` requests to a
loopback fake the daemon's config points at, a run-local stub executable on the daemon's PATH,
and file and symlink seeds. Each daemon group records in one daemon and replays in another,
and each case's outcome is kept apart, so one case's failure names that case alone.
"""

from __future__ import annotations

import json
from collections.abc import Callable, Iterator, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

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
# Routes the pilot inventory does not hold: the probe family's own routes block adds them.
PROBE_ROUTES = (
    "POST /api/source-control/branches/checkout",
    "GET /api/files/read",
    "GET /api/providers",
)
# A route the pilot holds as refusal-only: the probe family admits its success.
PROBE_ADMITS = ("POST /api/embeddings",)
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


# A daemon with no Qdrant URL opens the default client, which is localhost:6333: the host's own
# Qdrant. Each daemon here points its vector store at an unscripted fake instead, so no case
# reads or writes a real collection.
VECTORS = "vectors"
VECTORS_CONFIG = {"databases.qdrant.url": f"@loopback:{VECTORS}@"}
STARTUP: dict[str, Any] = {
    "config": VECTORS_CONFIG,
    "loopback_fakes": {VECTORS: {"replies": []}},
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
        VECTORS: {"replies": []},
        FAKE: {"replies": [_embedding_reply(FIRST_VECTOR), _embedding_reply(SECOND_VECTOR)]},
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
    return [git, files, stub, *loopback]


def _manifest(names: Sequence[str]) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "cases": [f"{name}.json" for name in names],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
        "shared_families": [FAMILY],
        "startup": {FAMILY: STARTUP},
        "groups": {FAMILY: {LOOPBACK_GROUP: LOOPBACK_STARTUP}},
    }


@dataclass(frozen=True)
class Outcome:
    """One case's result on one leg: the recorded case, or the error that stopped it."""

    case: dict[str, Any] | None = None
    error: str | None = None


def _described(error: BaseException) -> str:
    return f"{type(error).__name__}: {error}"


def _record_group(group: str, names: Sequence[str], root: Path) -> dict[str, Outcome]:
    """Record one group's cases in one daemon and write each through the one writer."""
    templates = {str(template["name"]): template for template in _templates()}
    manifest = _manifest([*MAIN_CASES, *LOOPBACK_CASES])
    out = root / "committed"
    out.mkdir(parents=True)
    outcomes: dict[str, Outcome] = {}
    try:
        with recorder_v3.open_run_database() as run:
            with recorder_v3_isolation.isolated_recorder_daemon(
                run,
                run_root=root / "run",
                startup=pilot_replay.group_startup(group, FAMILY, manifest),
            ) as daemon:
                assert daemon is not None
                registry = SecretRegistry()
                for name in names:
                    try:
                        case = recorder_v3.record_template(
                            run,
                            daemon,
                            templates[name],
                            operator=daemon.operator_headers(),
                            scratch=root / "scratch",
                            registry=registry,
                            seed_registry=True,
                        )
                        pilot_writer.write_committed(
                            out / f"{name}.json", case, registry=registry, scratch_root=out
                        )
                        outcomes[name] = Outcome(case=case)
                    except Exception as error:  # one case's failure is that case's outcome
                        outcomes[name] = Outcome(error=_described(error))
    except Exception as error:  # the group daemon never served a case
        for name in names:
            outcomes.setdefault(name, Outcome(error=f"group daemon: {_described(error)}"))
    recorded = [name for name in names if outcomes[name].case is not None]
    (out / "manifest.json").write_text(json.dumps(_manifest(recorded)))
    return outcomes


def _replay_group(group: str, names: Sequence[str], root: Path) -> dict[str, Outcome]:
    """Load the group's committed cases through the loader and replay each on a fresh daemon."""
    out = root / "committed"
    try:
        manifest = corpus_v3.load_manifest(out)
        loaded = {str(case["name"]): case for case in corpus_v3.load_cases(out)}
    except CorpusError as error:
        return {name: Outcome(error=f"loader: {_described(error)}") for name in names}
    outcomes = {name: Outcome(error="not recorded") for name in names if name not in loaded}
    try:
        daemon = pilot_replay.GroupDaemon(group, FAMILY, manifest, root / "replay")
    except Exception as error:  # the replay daemon never served a case
        return {name: Outcome(error=f"group daemon: {_described(error)}") for name in names}
    try:
        for name in names:
            if name not in loaded:
                continue
            try:
                pilot_replay.replay_case(loaded[name], daemon=daemon)
                outcomes[name] = Outcome(case=loaded[name])
            except Exception as error:  # a mismatch or a harness failure fails this case alone
                outcomes[name] = Outcome(error=_described(error))
    finally:
        daemon.close()
    return outcomes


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
    return GroupRun(FAMILY, MAIN_CASES, root, _record_group(FAMILY, MAIN_CASES, root))


@pytest.fixture(scope="module")
def recorded_loopback(tmp_path_factory: pytest.TempPathFactory, probe_policy: Path) -> GroupRun:
    root = tmp_path_factory.mktemp("loopback")
    group = f"{FAMILY}/{LOOPBACK_GROUP}"
    return GroupRun(group, LOOPBACK_CASES, root, _record_group(group, LOOPBACK_CASES, root))


@pytest.fixture(scope="module")
def replayed_main(recorded_main: GroupRun, probe_policy: Path) -> Mapping[str, Outcome]:
    return _replay_group(recorded_main.group, recorded_main.names, recorded_main.root)


@pytest.fixture(scope="module")
def replayed_loopback(recorded_loopback: GroupRun, probe_policy: Path) -> Mapping[str, Outcome]:
    return _replay_group(recorded_loopback.group, recorded_loopback.names, recorded_loopback.root)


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
