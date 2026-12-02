"""A CLI recording is the same every run: paced fake replies, and a fixed e2e initial commit.

A CLI verb that polls its daemon prints each distinct state it sees. When the daemon moves
through a short intermediate state, whether a poll lands inside it depends on timing, so the
printed lines would vary from run to run. A loopback fake reply that carries ``delay_ms`` holds
its answer that long, so the intermediate state the daemon holds while it waits on the fake
outlasts a poll interval and every run sees it. Both corpus loaders admit the key with the same
bounds (fake_reply_pacing_vectors.json, also replayed by http_replay/corpus_startup_tests.rs).

The e2e project's initial commit is recorded by any case whose output names the project's
history, so its SHA must not depend on the clock or on the identity the host's environment sets.
"""

from __future__ import annotations

import json
import subprocess
import threading
import time
from pathlib import Path
from typing import Any

import httpx
import pytest

from tests.contracts import corpus_v3
from tests.contracts.catalog.fakes.provider_http import LoopbackProvider, ScriptedReply
from tests.contracts.http_corpus import MANIFEST_NAME, CorpusError
from tests.e2e.conftest import build_e2e_project

pytestmark = pytest.mark.unit

VECTORS_PATH = Path(__file__).with_name("fake_reply_pacing_vectors.json")
PACED_PATH = "/v1/chat/completions"
# The poller's interval and the fake's pace, scaled down from a CLI's seconds: the pace outlasts
# the interval with room for scheduling jitter.
POLL_SECONDS = 0.2
PACE_MS = 600
# Where in the poll cycle the daemon stand-in starts; two runs start at different points.
START_OFFSETS = (0.05, 0.15)
OBSERVE_CAP_SECONDS = 10.0


def _document() -> dict[str, Any]:
    document: dict[str, Any] = json.loads(VECTORS_PATH.read_text())
    return document


def _load_detail(root: Path, family: str, fields: dict[str, Any]) -> str | None:
    """The loader's refusal detail for a one-family manifest with fields laid over it."""
    root.mkdir(parents=True)
    manifest = {
        "schema_version": 3,
        "cases": [],
        "families": {family: {"parity": "proxy", "origin": "python"}},
        **fields,
    }
    (root / MANIFEST_NAME).write_text(json.dumps(manifest))
    try:
        corpus_v3.load_manifest(root)
    except CorpusError as error:
        return str(error).removeprefix(f"{root.name}/{MANIFEST_NAME}: ")
    return None


def test_the_python_loader_gives_each_fake_reply_pacing_vector_its_shared_outcome(
    tmp_path: Path,
) -> None:
    document = _document()
    family = str(document["family"])
    vectors = {str(vector["name"]): vector for vector in document["manifest_vectors"]}
    observed = {
        name: _load_detail(tmp_path / name, family, vector["manifest"])
        for name, vector in vectors.items()
    }
    expected = {name: vector["error"] for name, vector in vectors.items()}

    assert any(error is None for error in expected.values()), "no pacing vector is admitted"
    assert any(error is not None for error in expected.values()), "no pacing vector is refused"
    assert observed == expected, "the Python loader's pacing outcomes differ from the vectors"


def _client() -> httpx.Client:
    """A client built before any timed window opens, so its setup never counts as pace."""
    return httpx.Client(trust_env=False, timeout=OBSERVE_CAP_SECONDS)


def _post(client: httpx.Client, fake: LoopbackProvider) -> httpx.Response:
    return client.post(f"{fake.base_url}{PACED_PATH}", json={"prompt": "synthetic"})


def test_a_paced_fake_reply_is_written_no_sooner_than_its_delay() -> None:
    reply = ScriptedReply(method="POST", path=PACED_PATH, body={"ok": True}, delay_ms=PACE_MS)
    with LoopbackProvider("paced", [reply]) as fake, _client() as client:
        # The request's own round trip, from send to the last byte read, and nothing else.
        elapsed_ms = _post(client, fake).elapsed.total_seconds() * 1000
        logged = [entry["path"] for entry in fake.requests()]

    assert logged == [PACED_PATH], "the paced request was not logged"
    assert elapsed_ms >= PACE_MS, (
        f"the paced reply came back after {elapsed_ms:.0f} ms, before its {PACE_MS} ms delay"
    )


def _observe(offset_s: float) -> list[int]:
    """One poller's view of a daemon stand-in that holds checkpoint 0 while it waits on a paced
    fake, then moves to checkpoint 1 and finishes. The poller keeps each distinct checkpoint it
    sees, as a CLI that prints every new checkpoint does."""
    state: dict[str, Any] = {"checkpoint": None, "terminal": False}
    lock = threading.Lock()
    reply = ScriptedReply(method="POST", path=PACED_PATH, body={"ok": True}, delay_ms=PACE_MS)
    with LoopbackProvider("paced", [reply]) as fake, _client() as client:

        def daemon() -> None:
            time.sleep(offset_s)
            with lock:
                state["checkpoint"] = {"batch": 0}
            # Only the paced request holds checkpoint 0: the client already exists.
            _post(client, fake)
            with lock:
                state["checkpoint"] = {"batch": 1}
                state["terminal"] = True

        worker = threading.Thread(target=daemon, daemon=True)
        worker.start()
        seen: list[int] = []
        last: dict[str, int] | None = None
        deadline = time.monotonic() + OBSERVE_CAP_SECONDS
        while time.monotonic() < deadline:
            with lock:
                checkpoint, terminal = state["checkpoint"], state["terminal"]
            if checkpoint is not None and checkpoint != last:
                seen.append(int(checkpoint["batch"]))
                last = checkpoint
            if terminal:
                break
            time.sleep(POLL_SECONDS)
        worker.join(timeout=OBSERVE_CAP_SECONDS)
    return seen


def test_two_poll_observations_of_a_paced_daemon_are_equal_and_see_every_checkpoint() -> None:
    observations = [_observe(offset) for offset in START_OFFSETS]

    assert observations == [[0, 1]] * len(START_OFFSETS), (
        f"the poll observations differ or miss a checkpoint: {observations}"
    )


def _initial_commit(root: Path, monkeypatch: pytest.MonkeyPatch, ambient: int) -> str:
    """The e2e project's initial commit SHA, built under an ambient identity and clock."""
    for role in ("AUTHOR", "COMMITTER"):
        monkeypatch.setenv(f"GIT_{role}_NAME", f"Ambient {role.title()} {ambient}")
        monkeypatch.setenv(f"GIT_{role}_EMAIL", f"ambient-{ambient}@example.invalid")
        monkeypatch.setenv(f"GIT_{role}_DATE", f"{1_700_000_000 + 1000 * ambient} +0000")
    root.mkdir()
    build_e2e_project(root)
    head = subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=root, capture_output=True, text=True, check=True
    )
    return head.stdout.strip()


def test_the_e2e_initial_commit_sha_ignores_the_ambient_git_identity_and_clock(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    first = _initial_commit(tmp_path / "first", monkeypatch, 1)
    second = _initial_commit(tmp_path / "second", monkeypatch, 2)

    assert len(first) == 40, f"the e2e project has no initial commit: {first!r}"
    assert first == second, (
        "the e2e project's initial commit SHA follows the ambient git identity or clock"
    )
