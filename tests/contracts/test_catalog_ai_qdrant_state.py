"""Exercise the Qdrant hold seed and post-answer capture without a Gobby daemon."""

from __future__ import annotations

import json
import subprocess
from collections.abc import Iterator, Mapping, Sequence
from concurrent.futures import Future, ThreadPoolExecutor
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import Mock

import httpx
import pytest

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts import corpus_v3, recorder_v3, recorder_v3_case, recorder_v3_seeds
from tests.contracts.catalog import daemon_cases
from tests.contracts.catalog.daemon_cases import CatalogRecorderDaemon
from tests.contracts.catalog.fakes.provider_http import LoopbackProvider, ScriptedReply
from tests.contracts.catalog.fakes.qdrant import DOCKER, Hold, HoldableProxy
from tests.contracts.catalog.fakes.switch_graph import SwitchGraphCapture, switch_graph_store
from tests.contracts.catalog.harness_startup import harness_startup_problem
from tests.contracts.http_corpus import CorpusError
from tests.contracts.recorder_daemon_v3 import RecorderDaemon
from tests.contracts.recorder_v3_stores import run_stores
from tests.contracts.recorder_v3_support import RecorderError

pytestmark = pytest.mark.unit

CASE = "synthetic_qdrant_state"
FAMILY = "catalog_ai"
HOLD = {"method": "GET", "path_prefix": "/work", "nth": 2}
STATE = {"channel": "qdrant_state", "match": {}}
FORBIDDEN_PORTS = {
    6333,
    6334,
    26333,
    60891,
    60892,
    60893,
    60894,
    60895,
    60896,
    60897,
    60898,
    60899,
    60900,
}


def test_case_scope_is_a_noop_for_a_plain_recorder_daemon(tmp_path: Path) -> None:
    daemon = RecorderDaemon(
        http_url="http://127.0.0.1:0",
        ws_port=0,
        home=tmp_path,
        project_dir=tmp_path,
        pid=0,
    )
    assert daemon_cases.qdrant_proxy_of(daemon) is None

    with daemon_cases.case_scope(daemon):
        pass

    error = RuntimeError("case failed")
    with pytest.raises(RuntimeError, match="case failed") as raised:
        with daemon_cases.case_scope(daemon):
            raise error

    assert raised.value is error
    assert not getattr(error, "__notes__", ())


def test_family_policy_records_qdrant_replay_debt() -> None:
    policy = Path(__file__).parent / "catalog" / FAMILY / "family-policy.md"
    assert (
        "Rust replay must arm hold_qdrant on the disposable proxy, discard case holds at teardown, "
        "and capture sorted aliases and exact collection point counts through qdrant_state "
        "after the answer."
    ) in policy.read_text(encoding="utf-8")


@pytest.fixture(autouse=True)
def _no_daemon_http(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(recorder_v3, "_send", lambda *_args, **_kwargs: {"status": 200})
    monkeypatch.setattr(recorder_v3, "check_after_activation", lambda *_args: None)


def _case(**extra: Any) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": CASE,
        "kind": "http",
        "family": FAMILY,
        "backend": "up",
        "credential": "none",
        "ledger_key": "HTTP GET /case",
        "request": {"method": "GET", "path": "/case", "query": {}, "headers": {}, "body": None},
        "response": {"status": 200, "headers": {"content-type": "application/json"}, "body": {}},
        "mask": [],
        **extra,
    }


def test_runtime_seed_kinds_stay_out_of_per_case_seeding(tmp_path: Path) -> None:
    runtime_kinds = {"http", "sql", "wait_held", "hold_qdrant"}
    prepared_kinds = {"project", "principal", "git", "file", "symlink", "files"}
    assert recorder_v3_seeds.SEED_KINDS == runtime_kinds | prepared_kinds
    assert recorder_v3_case.PILOT_SEED_KINDS == prepared_kinds
    for kind in prepared_kinds:
        assert recorder_v3_case.is_pilot(_case(seed=[{kind: {}}])), kind

    case = _case(seed=[{kind: {}} for kind in sorted(runtime_kinds)])
    assert not recorder_v3_case.is_pilot(case)
    database = Mock(spec=PostgresHubDatabase)
    seeded = recorder_v3_seeds._apply_case_seeds(
        case, database=database, run_root=tmp_path, run_token="synthetic", histories={}
    )
    assert seeded == recorder_v3_seeds.SeededCase()
    assert not database.mock_calls


def _run(
    daemon: CatalogRecorderDaemon,
    *,
    seed: Sequence[Mapping[str, Any]] = (),
    effects: Sequence[Mapping[str, Any]] = (),
) -> recorder_v3.Observation:
    observed, _ = recorder_v3._run_case(
        recorder_v3.RunDatabase("synthetic", "unused", "unused"),
        daemon,
        _case(seed=seed, side_effects=effects),
        operator={},
        scratch=daemon.project_dir,
    )
    return observed


def _daemon(
    root: Path, *, proxy: HoldableProxy | None = None, fake: LoopbackProvider | None = None
) -> CatalogRecorderDaemon:
    return CatalogRecorderDaemon(
        "http://127.0.0.1:1",
        0,
        root / "home",
        root,
        0,
        loopback_fakes={} if fake is None else {fake.name: fake},
        qdrant_proxy=proxy,
    )


def test_hold_seed_pins_the_second_matching_request_until_case_exit(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    replies = [
        ScriptedReply("GET", "/other"),
        ScriptedReply("POST", "/work"),
        ScriptedReply("GET", "/work"),
    ]
    with (
        LoopbackProvider("synthetic-upstream", replies) as upstream,
        ThreadPoolExecutor(max_workers=1) as pool,
        HoldableProxy(upstream.base_url) as proxy,
        httpx.Client(base_url=proxy.base_url, trust_env=False, timeout=10) as client,
    ):
        assert proxy.host == "127.0.0.1"
        assert proxy.port not in FORBIDDEN_PORTS | {0, upstream.port}
        holds: list[Hold] = []
        pending: list[Future[int | None]] = []
        original_hold = proxy.hold

        def arm(method: str, path_prefix: str, *, nth: int = 1) -> Hold:
            hold = original_hold(method, path_prefix, nth=nth)
            holds.append(hold)
            return hold

        def held_request() -> int | None:
            try:
                return client.get("/work").status_code
            except httpx.RemoteProtocolError:
                return None

        def send_seed(*_args: Any, **_kwargs: Any) -> dict[str, str]:
            assert client.get("/other").status_code == 200
            assert client.post("/work").status_code == 200
            assert client.get("/work").status_code == 200
            pending.append(pool.submit(held_request))
            assert len(holds) == 1
            assert holds[0].wait_arrived(timeout=5), "the second matching request was not held"
            assert not pending[0].done()
            assert len(proxy.forwarded()) == 3
            return {}

        monkeypatch.setattr(proxy, "hold", arm)
        monkeypatch.setattr(recorder_v3, "send_seed_http", send_seed)
        try:
            _run(_daemon(tmp_path, proxy=proxy), seed=[{"hold_qdrant": HOLD}, {"http": {}}])
        except recorder_v3.RecorderError as error:
            pytest.fail(f"the hold seed was not dispatched: {error}")
        assert pending[0].result(timeout=5) in (None, 200)
        assert not proxy._holds, "the completed case retained its hold"


def test_failed_seed_after_an_armed_hold_clears_it(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    proxy = HoldableProxy("http://127.0.0.1:1")
    primary = RuntimeError("synthetic later seed failure")

    def send_seed(_client: Any, step: Mapping[str, Any], **_kwargs: Any) -> dict[str, str]:
        if step["path"] == "/arm":
            proxy.hold("GET", "/work")
            return {}
        raise primary

    monkeypatch.setattr(recorder_v3, "send_seed_http", send_seed)
    with pytest.raises(RuntimeError, match="synthetic later seed failure") as caught:
        _run(
            _daemon(tmp_path, proxy=proxy),
            seed=[{"http": {"path": "/arm"}}, {"http": {"path": "/fail"}}],
        )
    assert caught.value is primary
    assert proxy._pinning("GET", "/work") is None, "the failed case left a hold for the next case"


@pytest.mark.parametrize("stage", ["seed", "send"])
def test_release_failure_preserves_the_primary_exception(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, stage: str
) -> None:
    fake = LoopbackProvider("synthetic-release", [])
    primary = RuntimeError("synthetic primary failure")
    releases: list[None] = []

    def fail_send(*_args: Any, **_kwargs: Any) -> None:
        raise primary

    def fail_release() -> None:
        releases.append(None)
        raise RuntimeError("synthetic release failure")

    monkeypatch.setattr(recorder_v3, "send_seed_http" if stage == "seed" else "_send", fail_send)
    monkeypatch.setattr(fake, "release_held", fail_release)
    with pytest.raises(RuntimeError, match="synthetic primary failure") as caught:
        _run(
            _daemon(tmp_path, fake=fake),
            seed=[{"http": {}}] if stage == "seed" else [],
            effects=[{"channel": "provider_loopback", "match": {"fakes": [fake.name]}}],
        )
    assert caught.value is primary
    assert releases, "the recorder skipped release during cleanup"
    assert any("synthetic release failure" in note for note in getattr(primary, "__notes__", []))


def _load(tmp_path: Path, **extra: Any) -> list[dict[str, Any]]:
    case_file = f"{CASE}.json"
    manifest = {
        "schema_version": 3,
        "cases": [case_file],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
        "shared_families": [FAMILY],
        "startup": {FAMILY: {"qdrant": {}}},
    }
    case = _case(**extra)
    ordered_case = {key: case[key] for key in corpus_v3.V3_KEY_ORDER if key in case}
    (tmp_path / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
    (tmp_path / case_file).write_text(json.dumps(ordered_case), encoding="utf-8")
    return corpus_v3.load_cases(tmp_path)


def test_loader_accepts_the_hold_seed_and_state_capture(tmp_path: Path) -> None:
    extra = {"seed": [{"hold_qdrant": HOLD}], "side_effects": [STATE]}
    try:
        loaded = _load(tmp_path, **extra)
    except CorpusError as error:
        pytest.fail(f"the loader refused the case: {error}")
    assert loaded == [_case(**extra)]


@pytest.mark.parametrize(
    ("payload", "reason"),
    [
        (None, "object"),
        ({**HOLD, "nth": 0}, "nth"),
        ({**HOLD, "path_prefix": "work"}, "path_prefix"),
    ],
)
def test_loader_names_the_case_and_invalid_hold_value(
    tmp_path: Path, payload: Any, reason: str
) -> None:
    with pytest.raises(CorpusError, match=rf"{CASE}.*hold_qdrant.*{reason}"):
        _load(tmp_path, seed=[{"hold_qdrant": payload}])


def test_loader_refuses_an_unknown_qdrant_state_match_key(tmp_path: Path) -> None:
    with pytest.raises(CorpusError, match=rf"{CASE}.*qdrant_state.*surprise"):
        _load(tmp_path, side_effects=[{**STATE, "match": {"surprise": True}}])


def test_loader_accepts_a_qdrant_state_wait(tmp_path: Path) -> None:
    effect = {
        **STATE,
        "match": {"wait_for_absent": {"collection": "retired", "deadline_seconds": 30}},
    }
    assert _load(tmp_path, side_effects=[effect]) == [_case(side_effects=[effect])]


@pytest.mark.parametrize("state", ["staged", "promoted"])
def test_loader_accepts_switch_graph_seed_with_a_qdrant_wait(tmp_path: Path, state: str) -> None:
    effect = {
        **STATE,
        "match": {
            "wait_for_absent": {"collection": "retired", "deadline_seconds": 30},
            "switch_graph": state,
        },
    }
    assert _load(tmp_path, side_effects=[effect]) == [_case(side_effects=[effect])]


def test_loader_refuses_switch_graph_seed_without_a_qdrant_wait(tmp_path: Path) -> None:
    effect = {**STATE, "match": {"switch_graph": "promoted"}}
    with pytest.raises(CorpusError, match=rf"{CASE}.*qdrant_state.*requires wait_for_absent"):
        _load(tmp_path, side_effects=[effect])


def test_switch_graph_requires_the_run_issued_falkor_endpoint() -> None:
    stores = replace(run_stores("run_graph"), has_qdrant=False)
    config = {
        "databases.falkordb.host": "127.0.0.1",
        "databases.falkordb.port": 26379,
        "databases.falkordb.graph_name": stores.graph_name,
    }
    assert switch_graph_store(config, [stores]) is stores
    for overrides in (
        {"databases.falkordb.host": "fixture.invalid"},
        {"databases.falkordb.port": 16379},
        {"databases.falkordb.graph_name": run_stores("run_other").graph_name},
        {"databases.falkordb.graph_name": "unrelated_graph"},
    ):
        with pytest.raises(RecorderError, match="switch_graph needs"):
            switch_graph_store({**config, **overrides}, [stores])
    with pytest.raises(RecorderError, match="graph-only store"):
        switch_graph_store(config, [replace(stores, has_qdrant=True)])


def test_switch_graph_snapshot_records_divergent_state(monkeypatch: pytest.MonkeyPatch) -> None:
    graph = Mock()
    graph.ro_query.side_effect = [
        SimpleNamespace(result_set=[["staged", 2, [1.0, 0.0], 2, [0.0, 1.0]]]),
        SimpleNamespace(result_set=[[2]]),
    ]
    client = Mock()
    client.select_graph.return_value = graph
    monkeypatch.setattr(SwitchGraphCapture, "_client", lambda _: client)
    stores = run_stores("run_snapshot")
    snapshot = SwitchGraphCapture(stores).snapshot()
    client.select_graph.assert_called_once_with(stores.graph_name)
    assert snapshot == {
        "entities": [
            {
                "label": "staged",
                "embedding_dim": 2,
                "embedding_matches_expected": False,
                "staged_dim": 2,
                "staged_vector_absent": False,
            }
        ],
        "index_dims": [2],
    }
    client.close.assert_called_once_with()


@pytest.mark.parametrize("deadline", [True, 0, -1, float("inf"), "30"])
def test_loader_refuses_a_qdrant_state_wait_without_a_positive_deadline(
    tmp_path: Path, deadline: object
) -> None:
    effect = {
        **STATE,
        "match": {"wait_for_absent": {"collection": "retired", "deadline_seconds": deadline}},
    }
    with pytest.raises(CorpusError, match=rf"{CASE}.*qdrant_state.*deadline_seconds"):
        _load(tmp_path, side_effects=[effect])


def test_family_policy_records_qdrant_fixture_replay_debt() -> None:
    policy = Path(__file__).parent / "catalog" / FAMILY / "family-policy.md"
    assert (
        "Rust replay must create the declared Qdrant startup collections and aliases "
        "in the disposable container before starting the daemon."
    ) in policy.read_text(encoding="utf-8")


def test_family_policy_records_qdrant_wait_replay_debt() -> None:
    policy = Path(__file__).parent / "catalog" / FAMILY / "family-policy.md"
    assert (
        "Rust replay must poll the disposable Qdrant in qdrant_state until the declared "
        "collection is absent, then capture state or fail the case at its declared deadline."
    ) in policy.read_text(encoding="utf-8")


def _docker(*args: str) -> str:
    return subprocess.run(
        [str(DOCKER), *args], capture_output=True, text=True, timeout=60, check=True
    ).stdout.strip()


def _container_present(container_id: str) -> bool:
    return bool(_docker("ps", "-a", "--filter", f"id={container_id}", "--format", "{{.ID}}"))


@pytest.fixture
def tracked_containers() -> Iterator[list[str]]:
    tracked: list[str] = []
    yield tracked
    for container_id in tracked:
        if _container_present(container_id):
            _docker("rm", "-f", container_id)


def _track_container(harness: daemon_cases.StartedHarness, tracked: list[str]) -> HoldableProxy:
    assert harness.qdrant_container is not None and harness.qdrant_proxy is not None
    container_id = _docker("inspect", "--format", "{{.Id}}", harness.qdrant_container.name)
    assert len(container_id) == 64 and _container_present(container_id)
    tracked.append(container_id)
    assert harness.qdrant_container.port not in FORBIDDEN_PORTS | {0}
    proxy = harness.qdrant_proxy
    assert proxy.host == "127.0.0.1"
    assert proxy.port not in FORBIDDEN_PORTS | {0, harness.qdrant_container.port}
    return proxy


@pytest.mark.parametrize(
    ("fixture", "problem"),
    [
        ({"unknown": []}, "unknown"),
        ({"collections": {"points": True}}, "dimension"),
        ({"collections": {"a/b": 4}}, "name"),
        ({"aliases": {"active": "missing"}}, "missing"),
        ({"collections": {"points": 4}, "aliases": {"points": "points"}}, "alias"),
    ],
)
def test_qdrant_startup_rejects_malformed_fixtures(fixture: object, problem: str) -> None:
    error = harness_startup_problem({"qdrant": fixture})
    assert error is not None and problem in error


@pytest.mark.parametrize("switch", ["memory", "code_index"])
def test_qdrant_startup_refuses_conflicting_vector_engine(switch: str) -> None:
    expected = "a qdrant startup fixture cannot be combined with memory or code_index engines"
    assert harness_startup_problem({"qdrant": {}, "engines": {switch: True}}) == expected
    assert harness_startup_problem({"qdrant": {}, "engines": {switch: False}}) is None
    assert harness_startup_problem({"qdrant": {}, "engines": {"graph": True}}) is None


def test_qdrant_startup_seeds_collections_then_aliases(
    tmp_path: Path, tracked_containers: list[str]
) -> None:
    startup = {
        "qdrant": {
            "collections": {"vectors@synthetic": 4, "retired": 2},
            "aliases": {"vectors": "vectors@synthetic"},
        }
    }
    with daemon_cases.harness_startup(startup, tmp_path) as (_, started):
        proxy = _track_container(started, tracked_containers)
        with httpx.Client(base_url=proxy.base_url, trust_env=False, timeout=10) as client:
            config = client.get("/collections/vectors").raise_for_status().json()
        assert config["result"]["config"]["params"]["vectors"]["size"] == 4
        assert daemon_cases.qdrant_state_capture(_daemon(tmp_path, proxy=proxy)).drain() == [
            {
                "aliases": [{"alias_name": "vectors", "collection_name": "vectors@synthetic"}],
                "collections": [
                    {"name": "retired", "points_count": 0},
                    {"name": "vectors@synthetic", "points_count": 0},
                ],
            }
        ]
    assert not _container_present(tracked_containers[0])


def test_qdrant_state_records_sorted_aliases_and_counts_after_the_answer(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, tracked_containers: list[str]
) -> None:
    with daemon_cases.harness_startup({"qdrant": {}}, tmp_path) as (_, started):
        proxy = _track_container(started, tracked_containers)

        def send(*_args: Any, **_kwargs: Any) -> dict[str, int]:
            with httpx.Client(base_url=proxy.base_url, trust_env=False, timeout=10) as client:
                for name in ("zeta", "alpha"):
                    client.put(
                        f"/collections/{name}", json={"vectors": {"size": 2, "distance": "Cosine"}}
                    ).raise_for_status()
                client.post(
                    "/collections/aliases",
                    json={
                        "actions": [
                            {"create_alias": {"alias_name": "z-link", "collection_name": "alpha"}},
                            {"create_alias": {"alias_name": "a-link", "collection_name": "zeta"}},
                        ]
                    },
                ).raise_for_status()
                client.put(
                    "/collections/zeta/points?wait=true",
                    json={"points": [{"id": 7, "vector": [1, 0]}]},
                ).raise_for_status()
            return {"status": 200}

        monkeypatch.setattr(recorder_v3, "_send", send)
        try:
            observed = _run(_daemon(tmp_path, proxy=proxy), effects=[STATE])
        except (KeyError, recorder_v3.RecorderError) as error:
            pytest.fail(f"the recorder did not drain the qdrant_state capture: {error!r}")
        assert observed.side_effects == [
            [
                {
                    "aliases": [
                        {"alias_name": "a-link", "collection_name": "zeta"},
                        {"alias_name": "z-link", "collection_name": "alpha"},
                    ],
                    "collections": [
                        {"name": "alpha", "points_count": 0},
                        {"name": "zeta", "points_count": 1},
                    ],
                }
            ]
        ]
    assert not _container_present(tracked_containers[0])


@pytest.mark.parametrize("disappears", [True, False])
def test_qdrant_state_waits_after_the_answer(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, disappears: bool
) -> None:
    replies = [
        ScriptedReply("GET", "/aliases", body={"result": {"aliases": []}}),
        ScriptedReply(
            "GET",
            "/collections",
            body={"result": {"collections": [{"name": "retired"}]}},
        ),
        ScriptedReply("POST", "/collections/retired/points/count", body={"result": {"count": 0}}),
    ]
    if disappears:
        replies.append(ScriptedReply("GET", "/collections", body={"result": {"collections": []}}))
    effect = {
        **STATE,
        "match": {
            "wait_for_absent": {
                "collection": "retired",
                "deadline_seconds": 3 if disappears else 0.2,
            }
        },
    }
    with (
        LoopbackProvider("fake-qdrant", replies) as upstream,
        HoldableProxy(upstream.base_url) as proxy,
    ):

        def send(*_args: Any, **_kwargs: Any) -> dict[str, int]:
            assert not upstream.requests()
            return {"status": 200}

        monkeypatch.setattr(recorder_v3, "_send", send)
        daemon = _daemon(tmp_path, proxy=proxy)
        if disappears:
            observed = _run(daemon, effects=[effect])
            assert observed.side_effects == [[{"aliases": [], "collections": []}]]
        else:
            with pytest.raises(recorder_v3.RecorderError, match=rf"{CASE}.*retired.*0.2"):
                _run(daemon, effects=[effect])
            assert all(request["path"] == "/collections" for request in upstream.requests())


def test_qdrant_teardown_removes_the_container_by_id_after_case_failure(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, tracked_containers: list[str]
) -> None:
    def fail_send(*_args: Any, **_kwargs: Any) -> None:
        raise RuntimeError("synthetic case failure")

    monkeypatch.setattr(recorder_v3, "_send", fail_send)
    with pytest.raises(RuntimeError, match="synthetic case failure"):
        with daemon_cases.harness_startup({"qdrant": {}}, tmp_path) as (_, started):
            proxy = _track_container(started, tracked_containers)
            _run(_daemon(tmp_path, proxy=proxy))
    assert not _container_present(tracked_containers[0])
