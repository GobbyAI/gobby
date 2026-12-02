"""Recorder seed waits against real loopback requests without starting a daemon."""

from concurrent.futures import Future, ThreadPoolExecutor
from pathlib import Path
from threading import Event
from typing import Any

import httpx
import pytest

from tests.contracts import recorder_v3
from tests.contracts.catalog.daemon_cases import CatalogRecorderDaemon
from tests.contracts.catalog.fakes.provider_http import LoopbackProvider, ScriptedReply
from tests.contracts.recorder_v3_seeds import SeedError

pytestmark = pytest.mark.unit


@pytest.fixture
def harness(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> CatalogRecorderDaemon:
    fake = LoopbackProvider("synthetic-model", [ScriptedReply("GET", "/held", hold=True)])
    monkeypatch.setattr(recorder_v3, "_send", lambda *_args, **_kwargs: {"status": 200})
    monkeypatch.setattr(recorder_v3, "check_after_activation", lambda *_args: None)
    return CatalogRecorderDaemon(
        "http://127.0.0.1:1", 0, tmp_path / "home", tmp_path, 0, loopback_fakes={fake.name: fake}
    )


def _wait(fake: str, count: int, timeout: float) -> dict[str, Any]:
    return {"wait_held": {"fake": fake, "count": count, "timeout_seconds": timeout}}


def _record(
    harness: CatalogRecorderDaemon, steps: list[dict[str, Any]]
) -> SeedError | recorder_v3.RecorderError | None:
    case = {
        "name": "synthetic_seed_wait",
        "request": {"method": "GET", "path": "/case"},
        "seed": steps,
        "side_effects": [
            {"channel": "provider_loopback", "match": {"fakes": list(harness.loopback_fakes)}}
        ],
    }
    try:
        recorder_v3._run_case(
            recorder_v3.RunDatabase("synthetic", "unused", "unused"),
            harness,
            case,
            operator={},
            scratch=harness.project_dir,
        )
    except (SeedError, recorder_v3.RecorderError) as error:
        return error
    return None


def test_seed_waits_for_two_requests_before_capture_opens(
    harness: CatalogRecorderDaemon, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = harness.loopback_fakes["synthetic-model"]
    may_send = Event()
    pending = fake.pending
    clear = fake.clear

    def probe() -> list[int]:
        may_send.set()
        return pending()

    def start_capture() -> None:
        assert len(pending()) == 2
        clear()

    def request() -> int:
        assert may_send.wait(timeout=8)
        return httpx.get(f"{fake.base_url}/held", timeout=10).status_code

    monkeypatch.setattr(fake, "pending", probe)
    monkeypatch.setattr(fake, "clear", start_capture)
    with ThreadPoolExecutor(max_workers=2) as pool, fake:
        requests: list[Future[int]] = []

        def send_seed(*_args: Any, **_kwargs: Any) -> dict[str, str]:
            requests.extend(pool.submit(request) for _ in range(2))
            return {}

        monkeypatch.setattr(recorder_v3, "send_seed_http", send_seed)
        try:
            error = _record(harness, [{"http": {}}, _wait(fake.name, 2, 5)])
            assert error is None, str(error)
            assert [response.result(timeout=10) for response in requests] == [200, 200]
        finally:
            may_send.set()


def test_seed_wait_refuses_on_timeout_and_reports_the_count(harness: CatalogRecorderDaemon) -> None:
    error = _record(harness, [_wait("synthetic-model", 2, 0.02)])
    assert isinstance(error, SeedError), str(error)
    assert "'synthetic-model'" in str(error)
    assert "held 0 of 2" in str(error)


def test_seed_wait_refuses_an_unknown_fake_and_lists_known_fakes(
    harness: CatalogRecorderDaemon,
) -> None:
    error = _record(harness, [_wait("absent-model", 1, 5)])
    assert isinstance(error, SeedError), str(error)
    assert "unknown loopback fake 'absent-model'" in str(error)
    assert "known fakes: synthetic-model" in str(error)
