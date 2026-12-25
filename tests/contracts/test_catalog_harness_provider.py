"""The loopback provider fake and its request log as a ``provider_loopback`` case side effect."""

from __future__ import annotations

import json
import socket
import subprocess
import sys
import time
from collections.abc import Callable
from concurrent.futures import Future, ThreadPoolExecutor
from pathlib import Path
from typing import Any

import httpx
import pytest

from tests.contracts import corpus_v3
from tests.contracts.catalog import daemon_cases
from tests.contracts.catalog.daemon_cases import CatalogRecorderDaemon
from tests.contracts.catalog.fakes.provider_http import (
    LOOPBACK_HOST,
    UNSCRIPTED_BODY,
    LoopbackProvider,
    PortBusyError,
    ProviderLoopbackCapture,
    ScriptedReply,
)
from tests.contracts.catalog.harness_startup import harness_startup_problem
from tests.contracts.http_corpus import CorpusError
from tests.contracts.recorder_v3_support import RecorderError

pytestmark = pytest.mark.unit

CHAT = "/v1/chat/completions"
REPLIES = (
    ScriptedReply("POST", CHAT, status=503, body={"error": {"message": "synthetic overload"}}),
    ScriptedReply("POST", CHAT, body={"id": "synthetic-1", "choices": []}),
)


def _client() -> httpx.Client:
    return httpx.Client(trust_env=False, timeout=10.0)


def _listening(fake: LoopbackProvider) -> None:
    assert fake.port != 0, f"the {fake.name} fake is not listening"
    assert fake.host == LOOPBACK_HOST, f"the {fake.name} fake is bound to {fake.host}"
    assert fake.base_url == f"http://{LOOPBACK_HOST}:{fake.port}", "the base URL is not loopback"


def _logged(entries: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return [{key: value for key, value in entry.items() if key != "arrival"} for entry in entries]


def test_the_fake_answers_a_route_script_in_order_and_logs_every_request() -> None:
    with LoopbackProvider("synthetic_llm", REPLIES) as fake, _client() as client:
        _listening(fake)
        statuses = [
            client.post(f"{fake.base_url}{CHAT}", json={"model": "synthetic", "turn": n})
            for n in range(3)
        ]
        unscripted = client.get(f"{fake.base_url}/v1/models", params={"limit": "2"})
        entries = fake.requests()
    assert [answer.status_code for answer in statuses] == [503, 200, 200], "script order differs"
    assert statuses[2].json() == {"id": "synthetic-1", "choices": []}, "the last reply repeats"
    assert unscripted.status_code == 404, "an unscripted route is not 404"
    assert unscripted.json() == UNSCRIPTED_BODY, "the unscripted body differs"
    arrivals = [entry["arrival"] for entry in entries]
    assert arrivals == sorted(arrivals) and len(set(arrivals)) == 4, f"arrivals: {arrivals}"
    posted = {"method": "POST", "path": CHAT, "query": {}, "content_type": "application/json"}
    assert _logged(entries) == [
        *({**posted, "body": {"model": "synthetic", "turn": n}} for n in range(3)),
        {
            "method": "GET",
            "path": "/v1/models",
            "query": {"limit": "2"},
            "content_type": None,
            "body": None,
        },
    ], f"the request log differs: {entries}"


def _refusal(call: Callable[[], object]) -> str | None:
    try:
        call()
    except PortBusyError as error:
        return str(error)
    return None


def test_a_busy_fixed_port_is_refused_and_a_free_one_is_bound() -> None:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as held:
        held.bind((LOOPBACK_HOST, 0))
        held.listen(1)
        busy = held.getsockname()[1]
        fake = LoopbackProvider("synthetic_busy", REPLIES, port=busy)
        refusal = _refusal(fake.start)
        fake.stop()
    assert refusal is not None, f"the fake bound the busy port {busy}"
    assert str(busy) in refusal, f"the refusal does not name the port: {refusal}"
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind((LOOPBACK_HOST, 0))
        free = probe.getsockname()[1]
    with LoopbackProvider("synthetic_free", REPLIES, port=free) as fake:
        assert fake.port == free, f"the fake took {fake.port}, not the free fixed port {free}"


# GETs argv[1] and writes "<status> <body>" to argv[2], once its parent is no longer argv[3].
GET_SCRIPT = """
import os, pathlib, sys, time, urllib.error, urllib.request
url, answer, parent = sys.argv[1], pathlib.Path(sys.argv[2]), int(sys.argv[3])
while os.getppid() == parent:
    time.sleep(0.01)
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
try:
    reply = opener.open(url, timeout=10)
except urllib.error.HTTPError as error:
    reply = error
staged = answer.with_suffix(".staged")
staged.write_text(f"{reply.status} {reply.read().decode()}")
staged.replace(answer)
"""


# Sends argv[3] as the content-length of a POST to argv[1]:argv[2] with a 3-byte body, then
# writes the answer's status, or "none", to argv[4], once its parent is no longer argv[5].
RAW_POST_SCRIPT = """
import os, pathlib, socket, sys, time
host, port, length = sys.argv[1:4]
answer, parent = pathlib.Path(sys.argv[4]), int(sys.argv[5])
while os.getppid() == parent:
    time.sleep(0.01)
head = f"POST /v1/models HTTP/1.1\\r\\nHost: {host}\\r\\nContent-Length: {length}\\r\\n\\r\\n"
with socket.create_connection((host, int(port)), timeout=5) as conn:
    conn.sendall(head.encode() + b"abc")
    try:
        status = conn.recv(64).split(b" ")[1].decode()
    except (TimeoutError, IndexError):
        status = "none"
staged = answer.with_suffix(".staged")
staged.write_text(status)
staged.replace(answer)
"""


def _run_detached(script: str, answer: Path, *args: object) -> str:
    """Run ``script`` in a process whose parent has exited, so it is no descendant of this one."""
    shell = '"$0" -c "$@" "$$" &'
    argv = ["/bin/sh", "-c", shell, sys.executable, script, *map(str, args)]
    subprocess.run(argv, check=True)
    deadline = time.monotonic() + 20.0
    while not answer.exists():
        assert time.monotonic() < deadline, "the detached process wrote no answer"
        time.sleep(0.02)
    return answer.read_text()


def _get_detached(url: str, answer: Path) -> tuple[int, Any]:
    """GET ``url`` from a process outside this one's tree."""
    status, body = _run_detached(GET_SCRIPT, answer, url, answer).split(" ", 1)
    return int(status), json.loads(body)


@pytest.mark.parametrize("length", ["100000", "synthetic"], ids=["incomplete", "malformed"])
def test_a_fixed_port_fake_refuses_an_outside_body_without_reading_it(
    tmp_path: Path, length: str
) -> None:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind((LOOPBACK_HOST, 0))
        free = probe.getsockname()[1]
    reply = ScriptedReply("POST", "/v1/models", body={"turn": 1})
    with LoopbackProvider("synthetic_fixed", (reply,), port=free) as fake:
        answer = tmp_path / "outside"
        status = _run_detached(RAW_POST_SCRIPT, answer, LOOPBACK_HOST, free, length, answer)
        logged = fake.requests()
    assert status == "404", f"a process outside the tree got {status} for content-length {length}"
    assert logged == [], f"its request is logged: {logged}"


def test_a_fixed_port_fake_serves_only_its_own_process_tree(tmp_path: Path) -> None:
    replies = [ScriptedReply("GET", "/v1/models", body={"turn": turn}) for turn in (1, 2)]
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind((LOOPBACK_HOST, 0))
        free = probe.getsockname()[1]
    with LoopbackProvider("synthetic_fixed", replies, port=free) as fake, _client() as client:
        url = f"{fake.base_url}/v1/models"
        outside = _get_detached(url, tmp_path / "outside")
        logged_after_outside = fake.requests()
        child_answer = tmp_path / "child"
        subprocess.run([sys.executable, "-c", GET_SCRIPT, url, child_answer, "0"], check=True)
        own = client.get(url).json()
        entries = fake.requests()
    assert outside == (404, UNSCRIPTED_BODY), f"a process outside the tree got {outside}"
    assert logged_after_outside == [], f"its request is logged: {logged_after_outside}"
    assert child_answer.read_text() == '200 {"turn": 1}', "the child got another reply"
    assert own == {"turn": 2}, f"this process got {own}"
    assert len(entries) == 2, f"the log holds {entries}"


def test_the_capture_is_the_listed_fakes_requests_of_the_case_in_arrival_order() -> None:
    first = LoopbackProvider("synthetic_first", REPLIES)
    second = LoopbackProvider("synthetic_second", (ScriptedReply("GET", "/api/tags"),))
    other = LoopbackProvider("synthetic_other", (ScriptedReply("GET", "/health"),))
    fakes = {fake.name: fake for fake in (first, second, other)}
    with first, second, other, _client() as client:
        for fake in fakes.values():
            _listening(fake)
        client.post(f"{first.base_url}{CHAT}", json={"before": "the case"})
        with ProviderLoopbackCapture(fakes, ["synthetic_first", "synthetic_second"]) as capture:
            client.get(f"{second.base_url}/api/tags")
            client.get(f"{other.base_url}/health")
            client.post(f"{first.base_url}{CHAT}", json={"model": "synthetic"})
            drained = capture.drain()
    assert drained == [
        {
            "fake": "synthetic_second",
            "method": "GET",
            "path": "/api/tags",
            "query": {},
            "content_type": None,
            "body": None,
        },
        {
            "fake": "synthetic_first",
            "method": "POST",
            "path": CHAT,
            "query": {},
            "content_type": "application/json",
            "body": {"model": "synthetic"},
        },
    ], f"the capture differs from the case's listed requests: {drained}"


def _corpus(root: Path, effect: dict[str, Any]) -> Path:
    case = {
        "schema_version": 3,
        "name": "synthetic_loopback",
        "kind": "http",
        "family": "synthetic",
        "backend": "up",
        "credential": "none",
        "ledger_key": "HTTP GET /api/synthetic",
        "request": {
            "method": "GET",
            "path": "/api/synthetic",
            "query": {},
            "headers": {},
            "body": None,
        },
        "response": {"status": 200, "headers": {}, "body": None},
        "side_effects": [effect],
        "mask": [],
    }
    manifest = {
        "schema_version": 3,
        "cases": ["synthetic_loopback.json"],
        "families": {"synthetic": {"parity": "proxy", "origin": "python"}},
    }
    root.mkdir(parents=True)
    (root / "manifest.json").write_text(json.dumps(manifest))
    (root / "synthetic_loopback.json").write_text(json.dumps(case))
    return root


def _load_refusal(root: Path) -> str | None:
    try:
        corpus_v3.load_cases(root)
    except CorpusError as error:
        return str(error)
    return None


def test_the_loader_accepts_a_provider_loopback_effect_that_lists_its_fakes(
    tmp_path: Path,
) -> None:
    listed = {"channel": "provider_loopback", "match": {"fakes": ["synthetic_llm"]}}
    accepted = _load_refusal(_corpus(tmp_path / "listed", listed))
    assert accepted is None, f"the loader refused a provider_loopback effect: {accepted}"
    for what, match in {
        "no fakes": {},
        "an empty list": {"fakes": []},
        "a blank name": {"fakes": [""]},
        "a non-list": {"fakes": "synthetic_llm"},
    }.items():
        effect = {"channel": "provider_loopback", "match": match}
        refusal = _load_refusal(_corpus(tmp_path / what.replace(" ", "-"), effect))
        assert refusal is not None and "fakes" in refusal, f"{what} loads: {refusal}"


HELD_BODY = {"id": "synthetic-held", "choices": []}
HELD = (ScriptedReply("POST", CHAT, body=HELD_BODY, hold=True),)
HELD_FAKE = "synthetic_held"
# How long a test waits for a request to reach the fake, and for a released reply.
ARRIVAL_SECONDS = 5.0
ANSWER_SECONDS = 10.0


class CaseFailed(Exception):
    """A synthetic failure raised inside a case."""


def _post(fake: LoopbackProvider, timeout: float = ANSWER_SECONDS) -> tuple[int, Any]:
    with httpx.Client(trust_env=False, timeout=timeout) as client:
        answer = client.post(f"{fake.base_url}{CHAT}", json={"model": "synthetic"})
    return answer.status_code, answer.json()


def _gone_post(fake: LoopbackProvider) -> str:
    """A client that gives up on its request before any reply comes."""
    try:
        _post(fake, timeout=0.5)
    except httpx.TimeoutException as error:
        return type(error).__name__
    return "answered"


def _arrival(fake: LoopbackProvider) -> int | None:
    """The first logged request's arrival number, once one reaches the fake."""
    deadline = time.monotonic() + ARRIVAL_SECONDS
    while time.monotonic() < deadline:
        entries = fake.requests()
        if entries:
            return int(entries[0]["arrival"])
        time.sleep(0.02)
    return None


def _events(fake: LoopbackProvider, arrival: int | None, last: str = "released") -> list[str]:
    """The request's reply events, once ``last`` is among them or the arrival wait runs out.

    The client can read its reply before the handler logs ``replied``, so the events settle.
    """
    deadline = time.monotonic() + ARRIVAL_SECONDS
    while True:
        events = [item["event"] for item in fake.reply_events() if item["arrival"] == arrival]
        if last in events or time.monotonic() >= deadline:
            return events
        time.sleep(0.02)


def _settled(future: Future[Any]) -> Any:
    return future.result(timeout=ANSWER_SECONDS)


def test_a_held_reply_waits_until_the_case_capture_ends() -> None:
    with LoopbackProvider(HELD_FAKE, HELD) as fake, ThreadPoolExecutor(1) as pool:
        with ProviderLoopbackCapture({HELD_FAKE: fake}, [HELD_FAKE]) as capture:
            answer = pool.submit(_post, fake)
            arrival = _arrival(fake)
            pending = fake.pending()
            drained = capture.drain()
            answered_inside = answer.done()
        settled = _settled(answer)
        events = _events(fake, arrival, "replied")
    assert pending == [arrival], f"the request {arrival} is not held: pending {pending}"
    assert not answered_inside, "the held reply was answered before the case ended"
    assert [(item["method"], item["path"]) for item in drained] == [("POST", CHAT)], drained
    assert settled == (200, HELD_BODY), f"the released reply differs: {settled}"
    assert events == ["held", "released", "replied"], f"the reply events differ: {events}"


def test_a_held_reply_is_released_when_the_case_raises() -> None:
    pending: list[int] = []
    with LoopbackProvider(HELD_FAKE, HELD) as fake, ThreadPoolExecutor(1) as pool:
        with (
            pytest.raises(CaseFailed),
            ProviderLoopbackCapture({HELD_FAKE: fake}, [HELD_FAKE]),
        ):
            answer = pool.submit(_post, fake)
            arrival = _arrival(fake)
            pending = fake.pending()
            raise CaseFailed("synthetic failure mid-case")
        settled = _settled(answer)
        left = fake.pending()
    assert pending == [arrival], f"the request {arrival} is not held: pending {pending}"
    assert settled == (200, HELD_BODY), f"a failed case kept its held reply: {settled}"
    assert left == [], f"held replies outlived the failed case: {left}"


def test_a_reply_held_before_the_case_boundary_stays_held_until_the_capture_ends() -> None:
    # A seed step's request arrives before the boundary restarts the fake's log and replies.
    with LoopbackProvider(HELD_FAKE, HELD) as fake, ThreadPoolExecutor(1) as pool:
        answer = pool.submit(_post, fake)
        arrival = _arrival(fake)
        fake.clear()
        with ProviderLoopbackCapture({HELD_FAKE: fake}, [HELD_FAKE]):
            pending = fake.pending()
            answered_inside = answer.done()
        settled = _settled(answer)
    assert pending == [arrival], f"the boundary dropped the held request {arrival}: {pending}"
    assert not answered_inside, "the boundary answered the held reply"
    assert settled == (200, HELD_BODY), f"the released reply differs: {settled}"


def test_stopping_the_fake_releases_a_held_reply() -> None:
    with ThreadPoolExecutor(1) as pool:
        with LoopbackProvider(HELD_FAKE, HELD) as fake:
            answer = pool.submit(_post, fake)
            arrival = _arrival(fake)
            pending = fake.pending()
        settled = _settled(answer)
        left = fake.pending()
    assert pending == [arrival], f"the request {arrival} is not held: pending {pending}"
    assert settled == (200, HELD_BODY), f"the stopped fake kept its held reply: {settled}"
    assert left == [], f"held replies outlived the fake: {left}"


def test_a_held_reply_whose_client_is_gone_leaves_nothing_pending() -> None:
    with ThreadPoolExecutor(1) as pool:
        with LoopbackProvider(HELD_FAKE, HELD) as fake:
            gone = pool.submit(_gone_post, fake)
            arrival = _arrival(fake)
            outcome = _settled(gone)
            pending = fake.pending()
            started = time.monotonic()
        stop_seconds = time.monotonic() - started
        left = fake.pending()
        events = _events(fake, arrival)
    assert outcome == "ReadTimeout", f"the client was answered while held: {outcome}"
    assert pending == [arrival], f"the request {arrival} is not held: pending {pending}"
    assert left == [] and "released" in events, f"left {left}, events {events}"
    assert stop_seconds < ARRIVAL_SECONDS, f"the stop waited {stop_seconds:.1f} s on the reply"


PLAIN_FAKE = "synthetic_plain"
LISTS_HELD = {"channel": "provider_loopback", "match": {"fakes": [HELD_FAKE]}}
LISTS_PLAIN = {"channel": "provider_loopback", "match": {"fakes": [PLAIN_FAKE]}}


def _daemon(home: Path, fakes: dict[str, LoopbackProvider]) -> CatalogRecorderDaemon:
    """A catalog daemon as the case sequence sees it; only its fakes are used here."""
    return CatalogRecorderDaemon(
        http_url="http://127.0.0.1:1",
        ws_port=1,
        home=home,
        project_dir=home,
        pid=0,
        loopback_fakes=fakes,
    )


def test_loopback_refuses_until_the_matching_stub_and_resets_per_case(tmp_path: Path) -> None:
    name = "probe-revive"
    startup = {
        "stubs": [{"name": name, "replies": [{"argv": None}]}],
        "loopback_fakes": {
            "probe": {
                "down_until_stub": {"name": name, "argv": ["wake"]},
                "replies": [{"method": "GET", "path": "/ready", "body": {"ready": True}}],
            },
        },
    }
    assert harness_startup_problem(startup) is None
    with daemon_cases.harness_startup(startup, tmp_path) as (_, started), _client() as client:
        daemon = _daemon(tmp_path, dict(started.fakes))
        fake = started.fakes["probe"]
        url = f"{fake.base_url}/ready"
        stub = str(tmp_path / "path-bin" / name)
        with daemon_cases.case_scope(daemon):
            with pytest.raises(ConnectionRefusedError):
                socket.create_connection((fake.host, fake.port), timeout=1).close()
            subprocess.run([stub, "skip"], check=True, timeout=10)
            with pytest.raises(ConnectionRefusedError):
                socket.create_connection((fake.host, fake.port), timeout=1).close()
            subprocess.run([stub, "wake"], check=True, timeout=10)
            assert client.get(url).json() == {"ready": True}
        with pytest.raises(ConnectionRefusedError):
            socket.create_connection((fake.host, fake.port), timeout=1).close()

        subprocess.run([stub, "wake"], check=True, timeout=10)
        effect = {"channel": "provider_loopback", "match": {"fakes": ["probe"]}}
        daemon_cases.case_boundary(daemon, [effect], None)
        with daemon_cases.loopback_capture(daemon, effect):
            assert client.get(url).json() == {"ready": True}
        with pytest.raises(ConnectionRefusedError):
            socket.create_connection((fake.host, fake.port), timeout=1).close()


def test_a_held_reply_is_released_when_its_case_scope_ends(tmp_path: Path) -> None:
    # The case lists no capture here: the scope's end alone releases the hold.
    with LoopbackProvider(HELD_FAKE, HELD) as fake, ThreadPoolExecutor(1) as pool:
        with daemon_cases.case_scope(_daemon(tmp_path, {HELD_FAKE: fake})):
            answer = pool.submit(_post, fake)
            arrival = _arrival(fake)
            pending = fake.pending()
            answered_inside = answer.done()
        settled = _settled(answer)
        left = fake.pending()
    assert pending == [arrival], f"the request {arrival} is not held: pending {pending}"
    assert not answered_inside, "the held reply was answered before the case ended"
    assert settled == (200, HELD_BODY), f"the case end kept its held reply: {settled}"
    assert left == [], f"held replies outlived the case: {left}"


def test_a_case_that_fails_before_its_capture_opens_releases_its_held_reply(
    tmp_path: Path,
) -> None:
    # A seed step's model call is held, and the case fails before the boundary or any capture.
    pending: list[int] = []
    with LoopbackProvider(HELD_FAKE, HELD) as fake, ThreadPoolExecutor(1) as pool:
        with (
            pytest.raises(CaseFailed),
            daemon_cases.case_scope(_daemon(tmp_path, {HELD_FAKE: fake})),
        ):
            answer = pool.submit(_post, fake)
            arrival = _arrival(fake)
            pending = fake.pending()
            raise CaseFailed("synthetic seed failure before the capture opens")
        settled = _settled(answer)
        left = fake.pending()
    assert pending == [arrival], f"the request {arrival} is not held: pending {pending}"
    assert settled == (200, HELD_BODY), f"the failed case kept its held reply: {settled}"
    assert left == [], f"held replies outlived the failed case: {left}"


def _boundary_refusal(daemon: CatalogRecorderDaemon, effects: list[dict[str, Any]]) -> str | None:
    try:
        daemon_cases.case_boundary(daemon, effects, None)
    except RecorderError as error:
        return str(error)
    return None


@pytest.mark.parametrize("effects", [[], [LISTS_PLAIN]], ids=["no-capture", "other-fake"])
def test_a_case_that_leaves_out_a_held_fake_is_refused_at_its_boundary(
    tmp_path: Path, effects: list[dict[str, Any]]
) -> None:
    with LoopbackProvider(HELD_FAKE, HELD) as held, LoopbackProvider(PLAIN_FAKE, REPLIES) as plain:
        daemon = _daemon(tmp_path, {HELD_FAKE: held, PLAIN_FAKE: plain})
        refusal = _boundary_refusal(daemon, effects)
    assert refusal is not None and HELD_FAKE in refusal, (
        f"a case leaving out the held fake opens: {refusal}"
    )


def test_the_boundary_opens_a_case_that_lists_its_held_fake(tmp_path: Path) -> None:
    # A fake that holds nothing may be left out; the held one is listed.
    with LoopbackProvider(HELD_FAKE, HELD) as held, LoopbackProvider(PLAIN_FAKE, REPLIES) as plain:
        daemon = _daemon(tmp_path, {HELD_FAKE: held, PLAIN_FAKE: plain})
        refusal = _boundary_refusal(daemon, [LISTS_HELD])
    assert refusal is None, f"a case listing its held fake is refused: {refusal}"


def _statuses_around_clear(replies: tuple[ScriptedReply, ...]) -> tuple[list[int], list[int]]:
    with LoopbackProvider("synthetic_boundary", replies) as fake, _client() as client:
        before = [client.post(f"{fake.base_url}{CHAT}", json={}).status_code for _ in range(2)]
        fake.clear()
        after = [client.post(f"{fake.base_url}{CHAT}", json={}).status_code for _ in range(2)]
    return before, after


def test_a_before_case_reply_is_served_until_the_boundary_and_skipped_after_it() -> None:
    replies = (
        ScriptedReply("POST", CHAT, status=201, before_case=True),
        ScriptedReply("POST", CHAT, status=200),
    )
    before, after = _statuses_around_clear(replies)
    assert before == [201, 200], f"the sequence before the boundary: {before}"
    assert after == [200, 200], f"clear() replayed the before-case reply: {after}"


def test_an_unflagged_sequence_restarts_at_the_boundary() -> None:
    replies = (
        ScriptedReply("POST", CHAT, status=201),
        ScriptedReply("POST", CHAT, status=200),
    )
    before, after = _statuses_around_clear(replies)
    assert before == [201, 200], f"the sequence before the boundary: {before}"
    assert after == [201, 200], f"the sequence after the boundary: {after}"


def _fake_entry(hold: Any, key: str = "hold") -> dict[str, Any]:
    reply = {"method": "POST", "path": CHAT, key: hold}
    return {"loopback_fakes": {"synthetic_llm": {"replies": [reply]}}}


@pytest.mark.parametrize(
    "port",
    [
        6333,
        6334,
        11434,
        26333,
        26379,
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
    ],
)
def test_the_startup_shape_refuses_a_reserved_loopback_port(port: int) -> None:
    entry = _fake_entry(False)
    entry["loopback_fakes"]["synthetic_llm"]["port"] = port
    assert harness_startup_problem(entry) == (
        f"loopback fake synthetic_llm port {port} is reserved for a service"
    )


@pytest.mark.parametrize("flag", [True, False])
def test_the_startup_shape_accepts_a_boolean_before_case(flag: bool) -> None:
    problem = harness_startup_problem(_fake_entry(flag, "before_case"))
    assert problem is None, f"a before_case of {flag} is refused: {problem}"


@pytest.mark.parametrize("flag", ["yes", 1, None], ids=["text", "integer", "null"])
def test_the_startup_shape_refuses_a_non_boolean_before_case(flag: Any) -> None:
    problem = harness_startup_problem(_fake_entry(flag, "before_case"))
    assert problem is not None and "before_case is a boolean" in problem, (
        f"a before_case of {flag!r} is not refused as a non-boolean: {problem}"
    )


@pytest.mark.parametrize("hold", [True, False])
def test_the_startup_shape_accepts_a_boolean_hold(hold: bool) -> None:
    problem = harness_startup_problem(_fake_entry(hold))
    assert problem is None, f"a hold of {hold} is refused: {problem}"


@pytest.mark.parametrize("hold", ["yes", 1, None, {}], ids=["text", "integer", "null", "object"])
def test_the_startup_shape_refuses_a_non_boolean_hold(hold: Any) -> None:
    problem = harness_startup_problem(_fake_entry(hold))
    assert problem is not None and "hold is a boolean" in problem, (
        f"a hold of {hold!r} is not refused as a non-boolean: {problem}"
    )


def test_the_loader_accepts_a_provider_loopback_effect_in_request_order(tmp_path: Path) -> None:
    match = {"fakes": ["synthetic_llm"], "order": "request"}
    ordered = {"channel": "provider_loopback", "match": match}
    accepted = _load_refusal(_corpus(tmp_path / "ordered", ordered))
    assert accepted is None, f"the loader refused a request-ordered capture: {accepted}"


@pytest.mark.parametrize("order", ["requests", "arrival", "", 1, None], ids=repr)
def test_the_loader_refuses_an_unknown_provider_loopback_order(tmp_path: Path, order: Any) -> None:
    match = {"fakes": ["synthetic_llm"], "order": order}
    effect = {"channel": "provider_loopback", "match": match}
    refusal = _load_refusal(_corpus(tmp_path / "unknown-order", effect))
    assert refusal is not None and "order" in refusal and "synthetic_loopback" in refusal, (
        f"an order of {order!r} loads or is refused without naming the case: {refusal}"
    )


ORDER_FAKE = "synthetic_concurrent"
ORDER_REPLIES = (
    ScriptedReply("POST", "/v1/choice", body={"choice": "synthetic"}),
    ScriptedReply("GET", "/v1/models", body={"data": []}),
)


def _captured_order(tmp_path: Path, match: dict[str, Any]) -> list[tuple[str, str]]:
    # The POST arrives first, as the concurrent model call can when the host is loaded.
    with LoopbackProvider(ORDER_FAKE, ORDER_REPLIES) as fake, _client() as client:
        daemon = _daemon(tmp_path, {ORDER_FAKE: fake})
        effect = {"channel": "provider_loopback", "match": {"fakes": [ORDER_FAKE], **match}}
        daemon_cases.case_boundary(daemon, [effect], None)
        with daemon_cases.loopback_capture(daemon, effect) as capture:
            client.post(f"{fake.base_url}/v1/choice", json={"question": "synthetic"})
            client.get(f"{fake.base_url}/v1/models")
            drained = capture.drain()
    return [(item["method"], item["path"]) for item in drained]


def test_a_provider_loopback_capture_keeps_arrival_order_by_default(tmp_path: Path) -> None:
    captured = _captured_order(tmp_path, {})
    assert captured == [("POST", "/v1/choice"), ("GET", "/v1/models")], (
        f"the default capture is not in arrival order: {captured}"
    )


def test_a_request_ordered_capture_sorts_by_request_not_arrival(tmp_path: Path) -> None:
    captured = _captured_order(tmp_path, {"order": "request"})
    assert captured == [("GET", "/v1/models"), ("POST", "/v1/choice")], (
        f"the request-ordered capture follows arrival: {captured}"
    )
