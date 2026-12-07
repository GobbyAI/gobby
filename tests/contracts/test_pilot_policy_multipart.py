"""The send policy checks a multipart/form-data body part by part.

``check_send`` parses a write method's body as JSON only when its content type is JSON. A
multipart body goes through its own check, never a bypass: each part's field name, each file
name and each text part's content pass the string checks a JSON body's strings pass (host paths,
parent segments, run-root confinement, literal credentials). A text part is a field part or a file
part whose content type is ``text/*``; every other file part is a binary part. A binary part is
admitted only when the case declares it (the same part in the case's ``multipart`` list) and its
bytes are the bytes of a seed file under the run root. Any other content type on a write method
is refused.

Each request is built from the case's parts by ``http_corpus.request_body_arguments`` and sent
streamed, as the recorder sends it, through a PolicyTransport over a counting transport. A
refused request never reaches the counter; an admitted one reaches it with the same bytes.
Each refusal changes one thing in the admitted request.
"""

from __future__ import annotations

import base64
import json
import secrets
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import httpx
import pytest

from tests.contracts import http_corpus, pilot_policy_multipart
from tests.contracts.pilot_policy import SendRefusedError
from tests.contracts.pilot_scan import PolicyFileError
from tests.contracts.pilot_send import PolicyTransport
from tests.contracts.recorder_v3_support import send_seed_http

pytestmark = pytest.mark.unit

CONTRACTS = Path(__file__).resolve().parent
PORT = 47302
ORIGIN = f"http://127.0.0.1:{PORT}"
CASE_NAME = "synthetic_multipart_upload"
ROUTE = "/api/synthetic/uploads"
# The probe route is the policy's only pair; no family file is read.
POLICY: dict[str, Any] = {"routes": {"probe": [{"method": "POST", "route": ROUTE}]}}
NOTES = b"synthetic notes\n"
BINARY = b"\x00\x01synthetic binary\xff\xfe"
# The checkout a project seed makes under the run root's home, where a file seed lands.
SEED_FILE = Path(".gobby-home") / "projects" / CASE_NAME / "uploads" / "probe.bin"
# A host path in the scan's host-path shape, never a path of this host.
HOST_PATH = "/home/synthetic/probe-notes.txt"


def _b64(data: bytes) -> str:
    return base64.b64encode(data).decode()


DRAFT_FIELD: dict[str, str] = {"name": "draft_id", "value": "synthetic-draft"}
NOTES_FILE: dict[str, str] = {
    "name": "notes",
    "filename": "probe-notes.txt",
    "content_type": "text/plain",
    "content_base64": _b64(NOTES),
}
BINARY_FILE: dict[str, str] = {
    "name": "file",
    "filename": "probe.bin",
    "content_type": "application/octet-stream",
    "content_base64": _b64(BINARY),
}
PARTS = (DRAFT_FIELD, NOTES_FILE, BINARY_FILE)


class _Counting(httpx.BaseTransport):
    """Reads and keeps every request it receives; a refused request never arrives."""

    def __init__(self) -> None:
        self.requests: list[httpx.Request] = []

    def handle_request(self, request: httpx.Request) -> httpx.Response:
        request.read()
        self.requests.append(request)
        return httpx.Response(200, json={})


@dataclass(frozen=True)
class Run:
    """A run root whose home holds a generated bootstrap key, and that key."""

    root: Path
    operator: str


@pytest.fixture
def run(tmp_path: Path) -> Run:
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    return Run(root=home.parent, operator=operator)


def _seed(root: Path, data: bytes = BINARY) -> Path:
    path = root / SEED_FILE
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return path


def _case(declared: Sequence[Mapping[str, str]] | None) -> dict[str, Any]:
    request: dict[str, Any] = {"method": "POST", "path": ROUTE, "query": {}, "headers": {}}
    request["body"] = None
    if declared is not None:
        request[http_corpus.MULTIPART_KEY] = [dict(part) for part in declared]
    return {"name": CASE_NAME, "kind": "http", "credential": "operator", "request": request}


def _with(part: Mapping[str, str], **changed: str) -> tuple[dict[str, str], ...]:
    """The admitted parts with one part changed."""
    return tuple({**item, **changed} if item is part else dict(item) for item in PARTS)


@dataclass(frozen=True)
class Sent:
    """What reached the counting transport, and what the send raised instead."""

    counting: _Counting
    error: BaseException | None


def _send(
    run: Run,
    case: Mapping[str, Any],
    parts: Sequence[Mapping[str, str]] | None = None,
    *,
    content: bytes | None = None,
    content_type: str | None = None,
    policy: Mapping[str, Any] = POLICY,
) -> Sent:
    """Send ``parts`` (or raw ``content``) for ``case`` through the policy over a counter."""
    counting = _Counting()
    transport = PolicyTransport(
        counting, case=case, run_root=run.root, origin=ORIGIN, policy=policy, families={}
    )
    headers = {"Authorization": f"Bearer {run.operator}"}
    if content_type is not None:
        headers["Content-Type"] = content_type
    if parts is not None:
        body = http_corpus.request_body_arguments({http_corpus.MULTIPART_KEY: list(parts)})
    else:
        body = {"content": content}
    with httpx.Client(transport=transport, trust_env=False) as client:
        try:
            client.request("POST", f"{ORIGIN}{ROUTE}", headers=headers, **body)
        except Exception as error:  # the refusal, or whatever else stopped the send
            return Sent(counting, error)
    return Sent(counting, None)


def _assert_refused(sent: Sent, what: str, reasons: Sequence[str]) -> None:
    assert not sent.counting.requests, f"{what} reached the transport"
    assert isinstance(sent.error, SendRefusedError), (
        f"{what} was not refused by the policy: {sent.error!r}"
    )
    message = str(sent.error)
    assert any(reason in message for reason in reasons), (
        f"{what} was refused for another reason: {message}"
    )


def _expected_bytes(received: httpx.Request, parts: Sequence[Mapping[str, str]]) -> bytes:
    """The body the client builds from ``parts`` with the received request's boundary."""
    body = http_corpus.request_body_arguments({http_corpus.MULTIPART_KEY: list(parts)})
    rebuilt = httpx.Request(
        "POST",
        f"{ORIGIN}{ROUTE}",
        headers={"Content-Type": received.headers["content-type"]},
        **body,
    )
    return rebuilt.read()


PATH_REASONS = ("host path", "outside the run root")


def test_a_declared_multipart_body_from_a_seed_file_is_sent_unchanged(run: Run) -> None:
    _seed(run.root)
    sent = _send(run, _case(PARTS), PARTS)
    assert sent.error is None, f"the declared multipart body was refused: {sent.error!r}"
    assert len(sent.counting.requests) == 1, "the admitted body did not reach the transport"
    received = sent.counting.requests[0]
    assert received.headers["content-type"].startswith("multipart/form-data; boundary=")
    assert received.content == _expected_bytes(received, PARTS), (
        "the transport received other bytes than the client built"
    )


def test_a_host_path_in_a_field_name_is_refused(run: Run) -> None:
    _seed(run.root)
    parts = _with(DRAFT_FIELD, name=HOST_PATH)
    _assert_refused(_send(run, _case(parts), parts), "a host path field name", PATH_REASONS)


def test_a_host_path_in_a_file_name_is_refused(run: Run) -> None:
    _seed(run.root)
    parts = _with(NOTES_FILE, filename=HOST_PATH)
    _assert_refused(_send(run, _case(parts), parts), "a host path file name", PATH_REASONS)


def test_a_host_path_in_a_text_part_is_refused(run: Run) -> None:
    _seed(run.root)
    parts = _with(DRAFT_FIELD, value=f"copied from {HOST_PATH}")
    _assert_refused(_send(run, _case(parts), parts), "a host path in a text part", PATH_REASONS)


def test_a_parent_segment_in_a_file_name_is_refused(run: Run) -> None:
    _seed(run.root)
    parts = _with(NOTES_FILE, filename="../probe-notes.txt")
    _assert_refused(_send(run, _case(parts), parts), "a parent segment", ("parent segment",))


def test_a_path_outside_the_run_root_is_refused(run: Run, tmp_path: Path) -> None:
    _seed(run.root)
    parts = _with(DRAFT_FIELD, value=str(tmp_path / "elsewhere" / "probe.txt"))
    sent = _send(run, _case(parts), parts)
    _assert_refused(sent, "a path outside the run root", ("outside the run root",))


def test_a_literal_credential_in_a_text_part_is_refused(run: Run) -> None:
    _seed(run.root)
    parts = _with(DRAFT_FIELD, value=run.operator)
    _assert_refused(_send(run, _case(parts), parts), "a literal credential", ("credential",))


def test_an_undeclared_binary_part_is_refused(run: Run) -> None:
    _seed(run.root)
    declared = (DRAFT_FIELD, NOTES_FILE)
    sent = _send(run, _case(declared), PARTS)
    _assert_refused(sent, "an undeclared binary part", ("binary part",))


def test_a_binary_part_not_from_a_seed_file_under_the_run_root_is_refused(
    run: Run, tmp_path: Path
) -> None:
    # The same bytes outside the run root do not count as a seed file.
    outside = tmp_path / "elsewhere" / "probe.bin"
    outside.parent.mkdir(parents=True)
    outside.write_bytes(BINARY)
    sent = _send(run, _case(PARTS), PARTS)
    _assert_refused(sent, "a binary part with no seed file", ("seed file",))


def test_a_json_text_body_under_a_plain_text_content_type_is_refused(run: Run) -> None:
    content = json.dumps({"draft_id": "synthetic-draft"}).encode()
    sent = _send(run, _case(None), content=content, content_type="text/plain")
    _assert_refused(sent, "a text/plain write body", ("content type",))


def _send_seed(run: Run, step_parts: Sequence[Mapping[str, str]]) -> Sent:
    """Send an http seed step listing ``step_parts`` under a case that declares no parts."""
    counting = _Counting()
    transport = PolicyTransport(
        counting, case=_case(None), run_root=run.root, origin=ORIGIN, policy=POLICY, families={}
    )
    step = {
        "method": "POST",
        "path": ROUTE,
        "credential": "operator",
        http_corpus.MULTIPART_KEY: [dict(part) for part in step_parts],
    }
    operator = {"Authorization": f"Bearer {run.operator}"}
    with httpx.Client(transport=transport, base_url=ORIGIN, trust_env=False) as client:
        try:
            send_seed_http(client, step, operator=operator)
        except Exception as error:  # the refusal, or whatever else stopped the send
            return Sent(counting, error)
    return Sent(counting, None)


def test_a_seed_step_sends_the_binary_part_it_declares_from_a_seed_file(run: Run) -> None:
    # The owning case lists no parts: the step's own list declares its binary part.
    _seed(run.root)
    sent = _send_seed(run, PARTS)
    assert sent.error is None, f"the seed step's declared binary part was refused: {sent.error!r}"
    assert len(sent.counting.requests) == 1, "the seed step did not reach the transport"
    received = sent.counting.requests[0]
    assert received.content == _expected_bytes(received, PARTS), (
        "the transport received other bytes than the seed step built"
    )


def test_a_seed_step_binary_part_with_no_seed_file_is_refused(run: Run) -> None:
    sent = _send_seed(run, PARTS)
    _assert_refused(sent, "a seed step binary part with no seed file", ("seed file",))


# The reviewed exemptions: an entry names one committed part by file and pointer with the digest
# of its name, file name, content type and bytes. It admits that exact part for the case its file
# is named after, and nothing else.
ALLOWED_KEY = "multipart_part_allowed"
REVIEWED_EXEMPTIONS = 6
COMMITTED_MULTIPART_FILES = 24
TEMPLATE = Path("tests") / "contracts" / "v3" / "templates" / f"{CASE_NAME}.json"
BINARY_POINTER = "/request/multipart/2"
DECLARED_WITHOUT_BINARY = (DRAFT_FIELD, NOTES_FILE)


def _write_template(root: Path, parts: Sequence[Mapping[str, str]] = PARTS) -> None:
    path = root / TEMPLATE
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(_case(parts)))


def _entry(part: Mapping[str, str] = BINARY_FILE) -> dict[str, str]:
    return {
        "file": TEMPLATE.as_posix(),
        "pointer": BINARY_POINTER,
        "sha256": pilot_policy_multipart.declared_part_digest(part),
        "reason": "a synthetic binary part no seed file holds",
    }


def _check(
    case: Mapping[str, Any],
    parts: Sequence[Mapping[str, str]],
    run_root: Path,
    operator: str | None,
    allowed: Sequence[pilot_policy_multipart.PartAllowance],
) -> SendRefusedError | None:
    """Check ``parts`` as the client builds them; the refusal, or None when admitted."""
    body = http_corpus.request_body_arguments({http_corpus.MULTIPART_KEY: list(parts)})
    request = httpx.Request("POST", f"{ORIGIN}{ROUTE}", **body)
    _media, _, params = request.headers["content-type"].partition(";")
    try:
        pilot_policy_multipart.check_multipart_body(
            request.read(),
            params,
            case=case,
            run_root=run_root,
            operator=operator,
            allowed=allowed,
        )
    except SendRefusedError as error:
        return error
    return None


def test_an_exempted_part_passes_only_as_its_exact_bytes_for_its_own_case(
    run: Run, tmp_path: Path
) -> None:
    # No seed file and no declaration: only the exemption could admit the binary part.
    root = tmp_path / "repo"
    _write_template(root)
    allowed = pilot_policy_multipart.load_part_allowed({ALLOWED_KEY: [_entry()]}, root=root)
    case = _case(DECLARED_WITHOUT_BINARY)
    changed = _with(BINARY_FILE, content_base64=_b64(BINARY[:-1] + b"\x00"))
    other = {**case, "name": "synthetic_other_upload"}

    def admitted(
        case: Mapping[str, Any],
        parts: Sequence[Mapping[str, str]],
        allowed: Sequence[pilot_policy_multipart.PartAllowance],
    ) -> bool:
        return _check(case, parts, run.root, run.operator, allowed) is None

    found = {
        "exact part": admitted(case, PARTS, allowed),
        "one byte changed": admitted(case, changed, allowed),
        "another case": admitted(other, PARTS, allowed),
        "no exemption": admitted(case, PARTS, ()),
    }
    expected = {
        "exact part": True,
        "one byte changed": False,
        "another case": False,
        "no exemption": False,
    }
    assert found == expected, "an exemption admits other than its exact part for its own case"


def test_an_exemption_does_not_spare_the_parts_it_does_not_name(run: Run, tmp_path: Path) -> None:
    root = tmp_path / "repo"
    _write_template(root)
    allowed = pilot_policy_multipart.load_part_allowed({ALLOWED_KEY: [_entry()]}, root=root)
    parts = _with(NOTES_FILE, filename="../probe-notes.txt")
    case = _case(DECLARED_WITHOUT_BINARY)
    refused = _check(case, parts, run.root, run.operator, allowed)
    assert refused is not None and "parent segment" in str(refused), (
        f"an exemption for one part spared another: {refused!r}"
    )


def test_the_send_policy_admits_an_exempted_part_through_the_transport(
    run: Run, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    root = tmp_path / "repo"
    _write_template(root)
    monkeypatch.setattr(pilot_policy_multipart, "REPO_ROOT", root)
    policy = {**POLICY, ALLOWED_KEY: [_entry()]}
    sent = _send(run, _case(DECLARED_WITHOUT_BINARY), PARTS, policy=policy)
    assert sent.error is None, f"the exempted part was refused: {sent.error!r}"
    assert len(sent.counting.requests) == 1, "the exempted part did not reach the transport"


@pytest.mark.parametrize(
    ("changed", "reason"),
    [
        ({"sha256": "0" * 64}, "digest"),
        ({"pointer": "/request/multipart/1"}, "digest"),
        ({"pointer": "/request/body"}, "pointer"),
        ({"file": "tests/contracts/v3/templates/absent.json"}, "file"),
        ({"reason": ""}, "empty"),
    ],
)
def test_the_loader_refuses_an_entry_that_does_not_name_its_part(
    tmp_path: Path, changed: dict[str, str], reason: str
) -> None:
    _write_template(tmp_path)
    policy = {ALLOWED_KEY: [{**_entry(), **changed}]}
    with pytest.raises(PolicyFileError) as raised:
        pilot_policy_multipart.load_part_allowed(policy, root=tmp_path)
    assert reason in str(raised.value), f"refused for another reason: {raised.value}"


def _committed_multipart_cases() -> list[tuple[Path, dict[str, Any]]]:
    found: list[tuple[Path, dict[str, Any]]] = []
    for path in sorted(CONTRACTS.rglob("*.json")):
        document = json.loads(path.read_text())
        request = document.get("request") if isinstance(document, dict) else None
        if isinstance(request, dict) and http_corpus.MULTIPART_KEY in request:
            found.append((path, document))
    return found


def test_every_committed_multipart_part_passes_under_the_reviewed_exemptions(
    tmp_path: Path,
) -> None:
    # An empty run root and no operator key: only the reviewed exemptions admit a hostile part.
    policy = json.loads((CONTRACTS / "pilot_policy.json").read_text())
    allowed = pilot_policy_multipart.load_part_allowed(policy)
    run_root = tmp_path / "run"
    run_root.mkdir()
    committed = _committed_multipart_cases()
    refused = {
        path.relative_to(CONTRACTS).as_posix(): str(error)
        for path, case in committed
        for error in [
            _check(case, case["request"][http_corpus.MULTIPART_KEY], run_root, None, allowed)
        ]
        if error is not None
    }
    found = (len(allowed), len(committed), refused)
    assert found == (REVIEWED_EXEMPTIONS, COMMITTED_MULTIPART_FILES, {}), (
        f"(exemptions, committed multipart files, refused parts) {found}"
    )
