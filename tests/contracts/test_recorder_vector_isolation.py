"""Contract for the isolated recorder daemon's vector store URL.

A recorder daemon reaches only a vector store the run issued: a run-unique store on the test
stack, one of the run's loopback fakes, or the run's disposable Qdrant proxy. A home whose
startup names no vector store is seeded with the URL of a run-owned loopback vectors fake, and
the effective URL is read back from the run database before the spawn; any other URL is refused
before the daemon starts. Every test here is pure: no daemon starts and no database is opened.
"""

from __future__ import annotations

from collections.abc import Iterator
from contextlib import contextmanager, nullcontext
from dataclasses import replace
from pathlib import Path
from typing import Any
from unittest.mock import Mock

import httpx
import pytest

from gobby.storage.config_repository import UnknownStoredConfigKeyError
from tests.contracts import (
    pilot_teardown,
    recorder_daemon_v3,
    recorder_v3_engines,
    recorder_v3_isolation,
)
from tests.contracts.catalog import daemon_cases
from tests.contracts.catalog.fakes.provider_http import LoopbackProvider
from tests.contracts.comms.fake_edge import FakeEdge
from tests.contracts.recorder_v3_stores import run_stores
from tests.contracts.recorder_v3_support import RecorderError
from tests.e2e import conftest as e2e

pytestmark = pytest.mark.unit

URL_KEY = "databases.qdrant.url"
# A run token of the synthetic kind the store names are derived from.
SYNTHETIC_TOKEN = "run_00000000feed"


def _client(base_url: str) -> httpx.Client:
    return httpx.Client(base_url=base_url, timeout=2.0, trust_env=False)


def test_the_seed_patch_carries_the_default_vectors_url(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    seeded: list[dict[str, object]] = []

    def capture(_database: Any, _root: Path, **options: Any) -> None:
        seeded.append(dict(options["extra_values"]))

    monkeypatch.setattr(e2e, "_seed_e2e_runtime_state", capture)
    recorder_daemon_v3.seed_runtime_config(
        Mock(), tmp_path, tmp_path / "sockets", vectors_url="http://127.0.0.1:47001"
    )
    assert len(seeded) == 1
    assert seeded[0][URL_KEY] == "http://127.0.0.1:47001"
    # The quiet intervals ride the same patch, so the start revision does not move.
    for key, value in recorder_daemon_v3.QUIET_RUN_CONFIG.items():
        assert seeded[0][key] == value


def test_the_default_vectors_fake_answers_every_init_route_at_once() -> None:
    fake = recorder_daemon_v3.default_vectors_fake()
    assert isinstance(fake, LoopbackProvider)
    with fake, _client(fake.base_url) as client:
        for reply in recorder_daemon_v3.DEFAULT_VECTOR_REPLIES:
            response = client.request(reply.method, reply.path)
            assert response.status_code == 200, (reply.method, reply.path)
            assert response.json() == reply.body
    routes = {(reply.method, reply.path) for reply in recorder_daemon_v3.DEFAULT_VECTOR_REPLIES}
    assert ("GET", "/") in routes


@pytest.mark.parametrize(
    "url",
    [
        None,
        "",
        "http://localhost:6333",
        "http://127.0.0.1:6333",
        "http://127.0.0.1:26333",
        "http://127.0.0.1:47001/",
        "http://localhost:47001",
    ],
)
def test_a_vector_url_outside_the_issued_set_is_refused(url: str | None) -> None:
    issued = recorder_v3_isolation.issued_vector_urls((), ("http://127.0.0.1:47001",))
    with pytest.raises(RecorderError, match="vector store"):
        recorder_v3_isolation.refuse_unissued_vector_url(url, issued)


def test_a_store_without_qdrant_issues_no_vector_url() -> None:
    stores = replace(run_stores(SYNTHETIC_TOKEN), has_qdrant=False)
    issued = recorder_v3_isolation.issued_vector_urls((stores,), ())
    with pytest.raises(RecorderError, match="vector store"):
        recorder_v3_isolation.refuse_unissued_vector_url(stores.qdrant_url, issued)


def test_each_issued_kind_is_admitted() -> None:
    stores = run_stores(SYNTHETIC_TOKEN)
    fake = LoopbackProvider("synthetic-fake", [])
    proxy = Mock(base_url="http://127.0.0.1:47002")
    started = daemon_cases.StartedHarness(fakes={"synthetic-fake": fake}, qdrant_proxy=proxy)
    issued = recorder_v3_isolation.issued_vector_urls((stores,), started.loopback_urls)
    for url in (stores.qdrant_url, fake.base_url, proxy.base_url):
        assert recorder_v3_isolation.refuse_unissued_vector_url(url, issued) == url


def _below_the_launch(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, effective: str | None
) -> dict[str, Any]:
    """Stand in for every step of ``isolated_daemon`` that would touch a database or process."""
    seen: dict[str, Any] = {"launches": 0}
    socket_dir = tmp_path / "sockets"
    socket_dir.mkdir()

    def seed(_database: Any, _root: Path, _sockets: Path, **options: Any) -> None:
        seen["seeded"] = options.get("vectors_url")

    def read_url(_database: Any) -> str | None:
        seen["read_before_launch"] = seen["launches"] == 0
        url = seen.get("effective", effective)
        return seen.get("seeded") if url is None else url

    @contextmanager
    def launch(*_args: Any, **_options: Any) -> Iterator[Any]:
        seen["launches"] += 1
        with _client(str(seen["seeded"])) as client:
            seen["fake_status_at_spawn"] = client.get("/").status_code
        yield Mock(http_url="http://127.0.0.1:1", ws_port=2, pid=3)

    monkeypatch.setattr(recorder_daemon_v3, "worktree_override_accepted", lambda _: True)
    monkeypatch.setattr(e2e, "create_host_socket_dir", lambda: socket_dir)
    monkeypatch.setattr(e2e, "build_e2e_project", Mock())
    monkeypatch.setattr(recorder_daemon_v3, "_free_port_pair", lambda: (10001, 10002))
    monkeypatch.setattr(recorder_daemon_v3, "_write_home", lambda home, **_: home / "config.yaml")
    monkeypatch.setattr(recorder_daemon_v3, "prebuild_native_bin", Mock())
    monkeypatch.setattr(recorder_daemon_v3, "_apply_schema", Mock())
    monkeypatch.setattr(recorder_daemon_v3, "PostgresHubDatabase", lambda _: Mock())
    monkeypatch.setattr(recorder_daemon_v3, "hash_password", lambda _: "synthetic hash")
    monkeypatch.setattr(recorder_daemon_v3, "_seed_rows", Mock())
    monkeypatch.setattr(recorder_daemon_v3, "seed_runtime_config", seed)
    monkeypatch.setattr(recorder_daemon_v3, "ensure_local_api_key", Mock())
    monkeypatch.setattr(recorder_daemon_v3, "read_managed_signing_key", Mock())
    monkeypatch.setattr(recorder_daemon_v3, "effective_vector_url", read_url)
    monkeypatch.setattr(recorder_daemon_v3, "provider_edge_variables", lambda _: {})
    monkeypatch.setattr(recorder_daemon_v3, "isolated_daemon_env", lambda *_a, **_k: {})
    monkeypatch.setattr(recorder_daemon_v3, "start_isolated_daemon", launch)
    monkeypatch.setattr(recorder_daemon_v3, "stop_mcp_fixtures", Mock())
    monkeypatch.setattr(recorder_v3_engines, "_stores", [])
    monkeypatch.setattr(pilot_teardown, "stop_run_hosts", Mock())
    return seen


def test_a_home_with_no_vector_store_spawns_on_its_own_default_fake(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    seen = _below_the_launch(monkeypatch, tmp_path, None)
    edge = Mock(spec=FakeEdge)
    with recorder_daemon_v3.isolated_daemon("run", "base", None, edge, run_root=tmp_path / "run"):
        assert seen["launches"] == 1
    url = seen["seeded"]
    assert isinstance(url, str) and url.startswith("http://127.0.0.1:")
    assert seen["read_before_launch"] is True
    assert seen["fake_status_at_spawn"] == 200
    # The default fake is the run's: it stops with the daemon's scope.
    with pytest.raises(httpx.ConnectError), _client(url) as client:
        client.get("/")


@pytest.mark.parametrize("effective", ["http://localhost:6333", "http://127.0.0.1:6333"])
def test_an_unissued_effective_url_is_refused_before_the_spawn(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, effective: str
) -> None:
    seen = _below_the_launch(monkeypatch, tmp_path, effective)
    edge = Mock(spec=FakeEdge)
    with pytest.raises(RecorderError, match="vector store"):
        with recorder_daemon_v3.isolated_daemon(
            "run", "base", None, edge, run_root=tmp_path / "run"
        ):
            pytest.fail("the refused daemon should never start")
    assert seen["launches"] == 0
    with pytest.raises(httpx.ConnectError), _client(str(seen["seeded"])) as client:
        client.get("/")


def test_a_restart_onto_an_unissued_url_is_refused_before_the_replacement_spawns(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    seen = _below_the_launch(monkeypatch, tmp_path, None)
    edge = Mock(spec=FakeEdge)
    with recorder_daemon_v3.isolated_daemon(
        "run", "base", None, edge, run_root=tmp_path / "run"
    ) as daemon:
        assert daemon.launch is not None
        _, start = daemon.launch
        # A case's seed moves the stored URL off the run's issued set before a restart.
        seen["effective"] = "http://localhost:6333"
        with pytest.raises(RecorderError, match="vector store"):
            with start():
                pytest.fail("the replacement daemon should never start")
        assert seen["launches"] == 1


def test_a_restart_refuses_a_store_issued_after_its_startup(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    seen = _below_the_launch(monkeypatch, tmp_path, None)
    edge = Mock(spec=FakeEdge)
    with recorder_daemon_v3.isolated_daemon(
        "run", "base", None, edge, run_root=tmp_path / "run"
    ) as daemon:
        assert daemon.launch is not None
        _, start = daemon.launch
        # A later group's daemon is issued a store while this run is still retained.
        later = run_stores("run_00000000cafe")
        recorder_v3_engines._stores.append(later)
        seen["effective"] = later.qdrant_url
        with pytest.raises(RecorderError, match="vector store"):
            with start():
                pytest.fail("the replacement daemon should never start")
        assert seen["launches"] == 1


def test_a_stored_removed_key_does_not_hide_the_effective_url(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The daemon's first boot drops a stored key its registry no longer knows, and the read
    before the spawn happens while the row is still there."""

    class StoredRemovedKey:
        def __init__(self, _database: Any) -> None: ...

        def read(self, *, unknown_keys: str = "raise", **_options: Any) -> Any:
            if unknown_keys != "skip":
                raise UnknownStoredConfigKeyError("synthetic.removed_key")
            return Mock(values={URL_KEY: "http://127.0.0.1:47001"})

    monkeypatch.setattr(recorder_daemon_v3, "ConfigRepository", StoredRemovedKey)
    assert recorder_daemon_v3.effective_vector_url(Mock()) == "http://127.0.0.1:47001"


@pytest.mark.parametrize("port", [0, 1024, 9999, 65536])
def test_a_default_vectors_port_without_five_digits_is_refused_before_the_spawn(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, port: int
) -> None:
    """A recorded size counts the URL's characters, so the port's digit count may not move."""
    seen = _below_the_launch(monkeypatch, tmp_path, None)
    fake = nullcontext(Mock(base_url=f"http://127.0.0.1:{port}", port=port))
    monkeypatch.setattr(recorder_daemon_v3, "default_vectors_fake", lambda: fake)
    with pytest.raises(RecorderError, match="five-digit port"):
        with recorder_daemon_v3.isolated_daemon(
            "run", "base", None, Mock(spec=FakeEdge), run_root=tmp_path / "run"
        ):
            pytest.fail("the refused daemon should never start")
    assert seen["launches"] == 0


@pytest.mark.parametrize("port", [10000, 65535])
def test_a_five_digit_default_vectors_port_is_admitted(port: int) -> None:
    assert recorder_daemon_v3.require_five_digit_port(port) == port


def test_a_passed_loopback_url_is_admitted_at_the_spawn(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    seen = _below_the_launch(monkeypatch, tmp_path, "http://127.0.0.1:47003")
    edge = Mock(spec=FakeEdge)
    # The launch stand-in probes the seeded default fake, which is still up at the spawn.
    with recorder_daemon_v3.isolated_daemon(
        "run",
        "base",
        None,
        edge,
        run_root=tmp_path / "run",
        loopback_urls=("http://127.0.0.1:47003",),
    ):
        assert seen["launches"] == 1


def test_a_daemon_carries_its_default_vectors_url(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    seen = _below_the_launch(monkeypatch, tmp_path, None)
    edge = Mock(spec=FakeEdge)
    with recorder_daemon_v3.isolated_daemon(
        "run", "base", None, edge, run_root=tmp_path / "run"
    ) as daemon:
        assert daemon.default_vectors_url == seen["seeded"]


def test_the_default_vectors_url_is_recorded_as_one_fixed_token() -> None:
    url = "http://127.0.0.1:47001"
    token = recorder_daemon_v3.DEFAULT_VECTORS_TOKEN
    answer: dict[str, Any] = {
        "status": 200,
        "body": {
            "qdrant": {"mode": "direct", "url": url, "api_key": ""},
            "values": [f"{url}/collections/memories", "http://127.0.0.1:470011", "other"],
            "fake": "http://127.0.0.1:47002",
        },
    }
    masked = recorder_daemon_v3.default_vectors_as_token(answer, url)
    assert masked["body"]["qdrant"]["url"] == token
    assert masked["body"]["values"] == [
        f"{token}/collections/memories",
        "http://127.0.0.1:470011",
        "other",
    ]
    # Another loopback URL, and the answer outside its strings, are left as they were.
    assert masked["body"]["fake"] == "http://127.0.0.1:47002"
    assert masked["status"] == 200
    assert answer["body"]["qdrant"]["url"] == url, "the answer itself is not changed"


def test_a_replay_on_another_port_reads_the_same_token() -> None:
    recorded = recorder_daemon_v3.default_vectors_as_token(
        {"url": "http://127.0.0.1:47001"}, "http://127.0.0.1:47001"
    )
    replayed = recorder_daemon_v3.default_vectors_as_token(
        {"url": "http://127.0.0.1:52002"}, "http://127.0.0.1:52002"
    )
    assert recorded == replayed == {"url": recorder_daemon_v3.DEFAULT_VECTORS_TOKEN}
    # A recorded token read back through the mask stays the token.
    assert recorder_daemon_v3.default_vectors_as_token(recorded, "http://127.0.0.1:52002") == (
        recorded
    )


def test_a_daemon_without_a_default_vectors_url_masks_nothing() -> None:
    answer = {"url": "http://127.0.0.1:47001"}
    assert recorder_daemon_v3.default_vectors_as_token(answer, "") == answer


def _earlier_run_store() -> Any:
    return run_stores(SYNTHETIC_TOKEN)


def test_a_store_an_earlier_run_issued_is_refused_for_a_later_daemon(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    earlier = _earlier_run_store()
    seen = _below_the_launch(monkeypatch, tmp_path, earlier.qdrant_url)
    # An earlier daemon of this process was issued the store before this run began.
    monkeypatch.setattr(recorder_v3_engines, "_stores", [earlier])
    edge = Mock(spec=FakeEdge)
    with pytest.raises(RecorderError, match="vector store"):
        with recorder_daemon_v3.isolated_daemon(
            "run", "base", None, edge, run_root=tmp_path / "run"
        ):
            pytest.fail("a daemon on another run's store should never start")
    assert seen["launches"] == 0


def test_a_store_issued_during_this_runs_startup_is_admitted(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    earlier = _earlier_run_store()
    own = run_stores("run_00000000beef")
    seen = _below_the_launch(monkeypatch, tmp_path, own.qdrant_url)
    monkeypatch.setattr(recorder_v3_engines, "_stores", [earlier])

    def startup_writers(*_args: Any, **_options: Any) -> tuple[dict[str, Any], tuple[str, ...]]:
        recorder_v3_engines._stores.append(own)
        return {}, ()

    monkeypatch.setattr(recorder_daemon_v3, "apply_signed_startup", startup_writers)
    monkeypatch.setattr(recorder_daemon_v3, "serve_issued_keys", lambda _edge: ({}, {}))
    edge = Mock(spec=FakeEdge)
    with recorder_daemon_v3.isolated_daemon(
        "run", "base", {"engines": {"memory": True}}, edge, run_root=tmp_path / "run"
    ) as daemon:
        assert seen["launches"] == 1
        assert seen["read_before_launch"] is True
        assert seen["fake_status_at_spawn"] == 200
    assert recorder_v3_engines.issued_stores() == (earlier, own)
    assert daemon.default_vectors_url == seen["seeded"]


def test_the_default_vectors_url_survives_the_catalog_harness_wrapper() -> None:
    daemon = recorder_daemon_v3.RecorderDaemon(
        "http://127.0.0.1:10001",
        10002,
        Path("home"),
        Path("root"),
        101,
        default_vectors_url="http://127.0.0.1:47001",
    )
    fake = LoopbackProvider("synthetic-fake", [])
    wrapped = daemon_cases.with_fakes(
        daemon, daemon_cases.StartedHarness(fakes={"synthetic-fake": fake})
    )
    assert isinstance(wrapped, daemon_cases.CatalogRecorderDaemon)
    assert wrapped.default_vectors_url == "http://127.0.0.1:47001"
