"""Leaf helpers for the v3 recorder: the error, the seed sender, the REST tool call, the rules for
recorded db values and the provider-edge capture.

This module imports nothing from ``recorder_v3``, so the recorder and its tests can both load it
without a cycle.
"""

from __future__ import annotations

import time
import uuid
from collections.abc import Iterator, Mapping, Sequence
from contextlib import contextmanager
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import Any, Protocol

import httpx
import psutil

from gobby.communications.models import ChannelConfig
from gobby.runtime_grants.handshake import encode_grant_header
from gobby.runtime_grants.schema import GrantBundle
from gobby.storage.communications import LocalCommunicationsStore
from gobby.storage.config_mutations import ConfigMutations, ConfigPatch
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.secrets import SecretStore
from tests.contracts import http_corpus, pilot_minted
from tests.contracts.comms.fake_edge import DECODE_ERROR_KEY, PENDING_KEY
from tests.contracts.pilot_minted import MintedValueEdge

# The quiet period and the cap that bound every capture window. The recorder's other channels
# drain with the same values.
CAPTURE_QUIET_SECONDS = 0.5
CAPTURE_CAP_SECONDS = 5.0
REST_TOOL_PREFIX = "/api/mcp/"
# What a seed may answer: a success, a create, or an accepted notification with no body.
SEED_STATUSES = (200, 201, 202)
# The machine and project the recording daemons are built for. The handshake issues a grant for
# this pair, so the daemon's own machine is the one the grant names.
E2E_MACHINE_ID = "21000000-0000-4000-8000-000000000002"
E2E_PROJECT_ID = "00000000-0000-0000-0000-000000000e2e"
HANDSHAKE_PATH = "/api/runtime/handshake"
GRANT_HEADER = "X-Gobby-Runtime-Grant"
AUTH_STATUS_PATH = "/api/auth/status"
# The file in the run home where the daemon writes its own pid when it claims the home.
PID_FILE_NAME = "gobby.pid"


class RecorderError(RuntimeError):
    """A recording or replay could not run to a comparable result."""


def seed_sql_path(name: object, *, seed_dir: Path) -> Path:
    """The file a seed step's ``sql`` names: a relative ``.sql`` name whose resolved target,
    symlinks followed, stays inside ``seed_dir``. Any other name is refused before a read."""
    text = str(name)
    relative = Path(text)
    if not isinstance(name, str) or relative.is_absolute() or relative.suffix != ".sql":
        raise RecorderError(f"seed sql {text!r} is not a relative .sql name")
    resolved = (seed_dir / relative).resolve()
    if not resolved.is_relative_to(seed_dir.resolve()):
        raise RecorderError(f"seed sql {text!r} resolves outside the seed directory")
    return resolved


class ProviderEdgeLog(Protocol):
    """A provider edge's arrival log: every arrival since the last clear, in arrival order.

    Each ``clear`` ends one generation and opens the next; the recorder makes one per case.
    """

    def hits(self) -> list[dict[str, Any]]: ...

    def clear(self) -> None: ...


def apply_startup(
    entry: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    home: Path,
    machine_id: str,
    signer_secrets: Mapping[str, str] | None = None,
) -> None:
    """Apply one family's startup block before its daemon starts: config, channels, then secrets.

    The config patch is one compare-and-swap at the current revision. Each channel row is written
    with its fixed id; the store overwrites its timestamps. Each secret gets a value generated at
    run time, written under the daemon's home so the daemon decrypts it with the same key file:
    a secret a signed header declaration names gets the daemon's half of the run's signer key
    from ``signer_secrets``, any other a random value. No generated value is returned or recorded.
    """
    config: dict[str, Any] = dict(entry.get("config", {}))
    if config:
        mutations = ConfigMutations(database)
        mutations.patch_internal(
            expected_revision=mutations.repository.current_revision(),
            patch=ConfigPatch(values=config),
            source="corpus-startup",
        )
    store = LocalCommunicationsStore(database, project_id="", machine_id=machine_id)
    now = datetime.now(UTC)
    for row in entry.get("channels", []):
        store.create_channel(
            ChannelConfig(
                id=str(row["id"]),
                channel_type=str(row["channel_type"]),
                name=str(row["name"]),
                enabled=bool(row["enabled"]),
                config_json=dict(row["config"]),
                created_at=now,
                updated_at=now,
                webhook_secret=None,
            )
        )
    secrets = SecretStore(database, gobby_home=home)
    signed = signer_secrets or {}
    for name in entry.get("secrets", []):
        secrets.set(str(name), signed.get(str(name)) or f"corpus-fake-{uuid.uuid4()}")


@contextmanager
def declared_step(
    client: httpx.Client,
    method: str,
    path: str,
    credential: str,
    *,
    multipart: Sequence[Mapping[str, str]] | None = None,
) -> Iterator[None]:
    """Check the requests inside the block as one declared step of the client's bound case.

    ``multipart`` is the step's own part list, declared with the step so the send policy admits
    the binary parts it lists. A client that does not send through the send policy (a unit
    test's mock) is used as it is.
    """
    from tests.contracts.pilot_send import PolicyTransport

    transport = getattr(client, "_transport", None)
    if not isinstance(transport, PolicyTransport):
        yield
        return
    step: dict[str, Any] = {"method": method, "path": path}
    if multipart is not None:
        step[http_corpus.MULTIPART_KEY] = list(multipart)
    with transport.declaring(step, credential=credential):
        yield


@dataclass(frozen=True)
class HandshakeCaller:
    """A principal's own handshake: its declared credential, its headers and the body's ids."""

    credential: str
    headers: Mapping[str, str]
    machine_id: str
    project_id: str


def mint_runtime_grant(
    client: httpx.Client,
    *,
    operator: Mapping[str, str],
    caller: HandshakeCaller | None = None,
) -> str:
    """Ask the daemon's handshake for a runtime grant and return its presentation header value.

    The operator bearer authenticates the request, and the daemon issues the grant for the
    recording machine and project. With ``caller`` the principal's own credential authenticates
    it instead, naming its machine and project. The header is the grant's canonical encoding.
    """
    if caller is None:
        caller = HandshakeCaller("operator", operator, E2E_MACHINE_ID, E2E_PROJECT_ID)
    body = {"machine_id": caller.machine_id, "project_id": caller.project_id}
    with declared_step(client, "POST", HANDSHAKE_PATH, caller.credential):
        response = client.post(HANDSHAKE_PATH, json=body, headers=dict(caller.headers))
    if response.status_code != 200:
        raise RecorderError(f"the runtime handshake answered HTTP {response.status_code}")
    grant = GrantBundle.model_validate(response.json()["grant"])
    return encode_grant_header(grant)


class CredentialContext(Protocol):
    """The run state a recipe is built from: its home, its database and the case's request."""

    def headers_for(self, credential: str) -> dict[str, str]: ...


def _process_alive(pid: int) -> bool:
    """Whether ``pid`` names a running process; an exited or zombie process is not alive."""
    try:
        return bool(psutil.Process(pid).status() != psutil.STATUS_ZOMBIE)
    except psutil.Error:
        return False


def _named_daemon_pid(home: Path) -> int | None:
    """The pid the run home's pid file names: the daemon writes its own pid there at start."""
    try:
        pid = int((home / PID_FILE_NAME).read_text().strip())
    except (OSError, ValueError):
        return None
    return pid if pid > 0 else None


def _awaited_auth_status(client: httpx.Client, wait_seconds: float) -> int:
    """200 once the daemon answers it within ``wait_seconds``, else its last other status.

    The time that is left is the httpx timeout of each phase of a request (connect, read), so one
    request can end later than the deadline, but a 200 that arrives late is not accepted. The last
    sleep can pass the deadline by one poll interval, and no GET follows it. A daemon that
    answered nothing else in that time is status 0.
    """
    from tests.contracts.recorder_admin import POLL_SECONDS

    deadline = time.monotonic() + wait_seconds
    last = 0
    while (remaining := deadline - time.monotonic()) > 0:
        try:
            with declared_step(client, "GET", AUTH_STATUS_PATH, "none"):
                status = client.get(AUTH_STATUS_PATH, timeout=remaining).status_code
        except httpx.TransportError:
            status = last
        if status != 200:
            last = status
        elif time.monotonic() <= deadline:
            return status
        time.sleep(POLL_SECONDS)
    return last


def check_after_activation(
    method: str, path: str, client: httpx.Client, daemon: Any, wait_seconds: float = 0.0
) -> None:
    """After a case on an activation route, refuse a daemon that is not the live one started.

    The run home's pid file must still name the pid recorded at start, that process must run,
    and the daemon must answer its auth status with 200. It is asked once, or with
    ``wait_seconds`` until it answers 200 or that time is up: a restarting daemon answers nothing
    useful between its two workers. An early 200 may still be the old worker's. A case on any
    other route is left alone.
    """
    from tests.contracts.pilot_policy import (
        LivenessError,
        check_activation_liveness,
        is_activation_pair,
    )

    if not is_activation_pair(method, path):
        return
    if wait_seconds > 0:
        status = _awaited_auth_status(client, wait_seconds)
    else:
        with declared_step(client, "GET", AUTH_STATUS_PATH, "none"):
            status = client.get(AUTH_STATUS_PATH).status_code
    started = int(daemon.pid)
    named = _named_daemon_pid(Path(daemon.home))
    if named is None:
        raise LivenessError("the run home names no daemon pid")
    check_activation_liveness(
        expected_pid=started, pid=named, alive=_process_alive(started), auth_status=status
    )


def recorder_credential_headers(
    client: httpx.Client,
    credential: str,
    operator: Mapping[str, str],
    context: CredentialContext | None = None,
) -> dict[str, str]:
    """The headers a recorded request sends for its credential.

    The grant credential sends the operator bearer with a runtime grant minted by the handshake
    on the same client, so the grant is the daemon's own and is minted once per request. The
    recorder-only recipes are built from the run's ``context`` at send time and never persisted;
    without a context they are refused, never sent bare.
    """
    if credential == "grant":
        header = mint_runtime_grant(client, operator=operator)
        return {**dict(operator), GRANT_HEADER: header}
    if credential in http_corpus.RECORDER_CREDENTIALS:
        if context is None:
            raise RecorderError(f"the {credential} recipe needs the run's home and database")
        return context.headers_for(credential)
    return http_corpus.credential_headers(credential, operator=operator, grant={})


def _seed_expected_status(step: Mapping[str, Any]) -> int | None:
    """The status a seed step declares it answers, or None when it declares none."""
    if "expected_status" not in step:
        return None
    declared = step["expected_status"]
    if isinstance(declared, bool) or not isinstance(declared, int) or not 100 <= declared <= 599:
        raise RecorderError(f"seed {step['path']} declares status {declared!r}, not an HTTP status")
    return int(declared)


def send_seed_http(
    client: httpx.Client,
    step: Mapping[str, Any],
    *,
    operator: Mapping[str, str],
    context: Any = None,
    registry: Any = None,
    edge: MintedValueEdge | ProviderEdgeLog | None = None,
) -> dict[str, str]:
    """Send one seed step, refuse a failed answer and return the header values it captures.

    Every seed answers HTTP 200, 201 for a create, or 202 for an accepted notification, unless it
    declares the one status it must answer in ``expected_status``, as a seeded refusal does; a
    declaration that is not an HTTP status integer is refused before anything is sent. A 200,
    201 or 202 seed on the REST tool route must also answer a JSON body whose ``success`` is
    true, because that route answers a tool-level failure with HTTP 200 as well. A REST tool
    seed that declares ``expect: tool_failure`` must instead answer HTTP 200 with ``success``
    false, and the key is refused on any other path. A step that declares another ``status`` (a
    started background job's 202) must answer exactly that status, and its body is not read; its
    header and edge captures are taken as for any other step. A step may declare ``status`` or
    ``expected_status``, not both. With a recipe ``context`` the step's credential sends its
    recipe's headers, then the step's own headers.

    A step's ``capture_header`` maps response header names to placeholders. Each named header
    must be in the answer; its value is registered in ``registry`` as a run-generated value and
    returned under its placeholder, so the caller substitutes it where the case names the
    placeholder and no case ever holds the value.

    A step's ``capture_edge`` does the same for values the daemon sends ``edge`` while the step
    runs (``pilot_minted``). Its pointers are declared to the edge before the step is sent, and a
    step that declares it is refused, unsent, when the run's edge keeps no such values. The run's
    edge may be any provider edge log; only one that is also a ``MintedValueEdge`` keeps them.

    A step whose ``multipart`` key lists parts sends them as ``multipart/form-data`` instead of a
    JSON body, built by ``http_corpus.request_body_arguments`` and checked by the send policy.
    """
    from tests.contracts.recorder_v3_case import case_headers

    declared = step.get("status")
    if declared is not None and (
        isinstance(declared, bool) or not isinstance(declared, int) or declared in (200, 201)
    ):
        raise RecorderError(f"seed {step['path']} declares status {declared!r}, not another int")
    path = step["path"]
    expected = _seed_expected_status(step)
    if declared is not None and expected is not None:
        raise RecorderError(f"seed {path} declares both status and expected_status")
    expects_failure = _expects_tool_failure(step)
    capture: Mapping[str, str] = step.get("capture_header") or {}
    http_corpus.check_multipart(step, f"seed {path}")
    edge_capture: Mapping[str, Any] | None = step.get("capture_edge")
    if edge_capture is not None:
        if not isinstance(edge, MintedValueEdge):
            raise RecorderError(f"seed {path} declares capture_edge and the run's edge keeps none")
        edge.declare_fields(str(edge_capture["host"]), list(edge_capture["fields"]))
    with declared_step(
        client,
        step["method"],
        path,
        step["credential"],
        multipart=step.get(http_corpus.MULTIPART_KEY),
    ):
        headers = case_headers(
            str(step["credential"]),
            context=context,
            landed=lambda: recorder_credential_headers(client, step["credential"], operator),
            request=step,
        )
        if context is not None:
            headers.update(step.get("headers") or {})
        response = client.request(
            step["method"],
            path,
            headers=headers,
            params=step.get("query"),
            **http_corpus.request_body_arguments(step),
        )
    if declared is not None:
        if response.status_code != declared:
            raise RecorderError(f"seed {path} answered {response.status_code}, not {declared}")
    elif expects_failure and response.status_code != 200:
        raise RecorderError(
            f"seed {path} expected a tool failure and answered HTTP {response.status_code}"
        )
    if expected is not None and response.status_code != expected:
        raise RecorderError(f"seed {path} answered {response.status_code}, not {expected}")
    if declared is None and expected is None and response.status_code not in SEED_STATUSES:
        raise RecorderError(f"seed {path} answered {response.status_code}")
    captured = _captured_headers(response, capture, path=path, registry=registry)
    if edge_capture is not None:
        assert isinstance(edge, MintedValueEdge), "the step was refused above without an edge"
        captured.update(_captured_edge_values(edge, edge_capture, path=path, registry=registry))
    if (
        declared is not None
        or response.status_code not in SEED_STATUSES
        or not path.startswith(REST_TOOL_PREFIX)
    ):
        return captured
    try:
        body = response.json()
    except ValueError as error:
        raise RecorderError(f"seed {path} answered no JSON body") from error
    reported = body.get("success") if isinstance(body, dict) else None
    if expects_failure and reported is not False:
        raise RecorderError(f"seed {path} expected a tool failure and answered: {body!r}")
    if not expects_failure and reported is not True:
        raise RecorderError(f"seed {path} did not report success: {body!r}")
    return captured


def _captured_headers(
    response: httpx.Response, capture: Mapping[str, str], *, path: str, registry: Any
) -> dict[str, str]:
    """The values of the headers a seed step captures, each registered before it is returned."""
    captured: dict[str, str] = {}
    for name, placeholder in capture.items():
        value = response.headers.get(name)
        if not value:
            raise RecorderError(f"seed {path} answered no {name} header to capture")
        if registry is not None:
            registry.register(value, "captured_header")
        captured[str(placeholder)] = value
    return captured


def _captured_edge_values(
    edge: MintedValueEdge, capture: Mapping[str, Any], *, path: str, registry: Any
) -> dict[str, str]:
    """The values ``edge`` kept at a step's declared pointers, each registered before return.

    The step waits until the edge holds every pointer or the cap passes, and is then refused
    naming the pointers still missing, never a value.
    """
    host = str(capture["host"])
    fields: Mapping[str, str] = capture["fields"]
    deadline = time.monotonic() + pilot_minted.MINTED_VALUE_CAP_SECONDS
    kept = edge.field_values(host)
    while set(fields) - set(kept) and time.monotonic() < deadline:
        time.sleep(pilot_minted.MINTED_VALUE_POLL_SECONDS)
        kept = edge.field_values(host)
    missing = sorted(set(fields) - set(kept))
    if missing:
        raise RecorderError(f"seed {path}: the edge {host} received no value at {missing}")
    captured: dict[str, str] = {}
    for pointer, placeholder in fields.items():
        if registry is not None:
            registry.register(kept[pointer], "minted_value")
        captured[str(placeholder)] = kept[pointer]
    return captured


def fill_captured(value: Any, captured: Mapping[str, str]) -> Any:
    """``value`` with every captured placeholder inside its strings replaced by its value."""
    if isinstance(value, str):
        for placeholder, replacement in captured.items():
            value = value.replace(placeholder, replacement)
        return value
    if isinstance(value, Mapping):
        return {key: fill_captured(item, captured) for key, item in value.items()}
    if isinstance(value, list):
        return [fill_captured(item, captured) for item in value]
    return value


def with_captured_headers(case: Mapping[str, Any], captured: Mapping[str, str]) -> dict[str, Any]:
    """A copy of ``case`` whose request headers carry the captured values for their placeholders."""
    request = case.get("request")
    if not captured or not isinstance(request, Mapping):
        return dict(case)
    headers = fill_captured(dict(request.get("headers") or {}), captured)
    return {**case, "request": {**request, "headers": headers}}


def with_captured_values(case: Mapping[str, Any], captured: Mapping[str, str]) -> dict[str, Any]:
    """``with_captured_headers``, with the request body's placeholders filled as well."""
    filled = with_captured_headers(case, captured)
    request = filled.get("request")
    if not captured or not isinstance(request, Mapping) or "body" not in request:
        return filled
    return {**filled, "request": {**request, "body": fill_captured(request["body"], captured)}}


def _expects_tool_failure(step: Mapping[str, Any]) -> bool:
    """Whether ``step`` declares an expected tool failure, refusing the key where it cannot apply.

    The key is checked before the step is sent, so a refused declaration sends nothing.
    """
    if "expect" not in step:
        return False
    if step["expect"] != "tool_failure":
        raise RecorderError(f"seed {step['path']}: expect must be 'tool_failure'")
    if not str(step["path"]).startswith(REST_TOOL_PREFIX):
        raise RecorderError(f"seed {step['path']}: expect applies only under {REST_TOOL_PREFIX}")
    return True


def send_mcp_rest(
    client: httpx.Client, invocation: Mapping[str, Any], *, operator: Mapping[str, str]
) -> Any:
    """Call one proxied tool through its REST route and return the JSON body the route answers.

    The body is the recording. Only an answer other than the invocation's ``expected_status``
    (200 when it declares none) is refused here; what a tool-level result means is left to the
    case.
    """
    server, tool = invocation["server"], invocation["tool"]
    expected = invocation.get("expected_status", 200)
    response = client.post(
        f"{REST_TOOL_PREFIX}{server}/tools/{tool}",
        headers=dict(operator),
        json=invocation["arguments"],
    )
    if response.status_code != expected:
        raise RecorderError(f"REST tool {server}:{tool} answered {response.status_code}")
    try:
        return response.json()
    except ValueError as error:
        raise RecorderError(f"REST tool {server}:{tool} answered no JSON body") from error


def _carries_secret(value: Any) -> bool:
    """True when a secret-keyed field sits anywhere in the value; redaction would change it."""
    return bool(http_corpus.redact_secrets(value) != value)


def recorded_db_delta(value: Mapping[str, Any], case_name: str) -> dict[str, Any]:
    """Redact one db_delta value for writing: secret-keyed fields never reach a recording.

    Added and removed rows are redacted in full, the same rule the comparison applies to both
    sides, so the stored value and the comparison agree. A changed value in a secret-keyed column,
    or one that carries a secret-keyed field, is refused: writing it would commit the secret, and
    masking it would hide its change from the comparison. A decision is needed for those.
    """
    changed: list[dict[str, Any]] = []
    for item in value["changed"]:
        column = item["column"]
        if item.get("change") == "changed" and "before" not in item and "after" not in item:
            changed.append({**item, "key": http_corpus.redact_secrets(item["key"])})
            continue
        if (
            column in http_corpus.SECRET_KEYS
            or _carries_secret(item["before"])
            or _carries_secret(item["after"])
        ):
            raise RecorderError(
                f"{case_name}: a changed value in secret-keyed column {column!r} cannot be "
                "recorded; the case needs a decision"
            )
        changed.append({**item, "key": http_corpus.redact_secrets(item["key"])})
    return {
        "added": http_corpus.redact_secrets(value["added"]),
        "removed": http_corpus.redact_secrets(value["removed"]),
        "changed": changed,
    }


class ProviderEdgeCapture:
    """The arrivals at one provider edge for the listed hosts, in arrival order.

    Each capture item is the request signature (host, method and path) and the arrival's
    sanitized ``semantic`` fields: destination, text, attachment filename and the SHA-256 of the
    uploaded bytes. An arrival logged with no ``semantic`` (an edge that keeps signatures only)
    is captured as its signature, which then differs from a recording that carries semantics.
    An arrival the edge could not decode keeps its ``DECODE_ERROR_KEY`` marker, so it differs
    from a well-formed request that sends no semantic field. A request still in flight keeps its
    ``PENDING_KEY`` marker, so it differs from any recording and is refused by the recorder.
    A capture is a host-filtered view of the edge's current generation: entering it does not
    clear the edge. The case boundary is the one ``clear`` the recorder makes per edge per case,
    before any view of that edge exists, so every view of one edge in a case shares that case's
    generation and reports only its own hosts. Headers and raw bodies are never kept.
    """

    def __init__(self, edge: ProviderEdgeLog, hosts: Sequence[str]) -> None:
        self._edge = edge
        self._hosts = frozenset(hosts)

    def __enter__(self) -> ProviderEdgeCapture:
        """Begin viewing the edge's current generation; the edge log is left as it is."""
        return self

    def __exit__(self, *exc: object) -> None:
        """The log is left as the request left it, for ``drain`` to read."""

    def hits(self) -> list[dict[str, Any]]:
        """A detached snapshot of the listed hosts' hits in the edge log, in start order."""
        return [
            {
                "host": arrival["host"],
                "method": arrival["method"],
                "path": arrival["path"],
                **({"semantic": dict(arrival["semantic"])} if "semantic" in arrival else {}),
                **{key: arrival[key] for key in (DECODE_ERROR_KEY, PENDING_KEY) if key in arrival},
            }
            for arrival in self._edge.hits()
            if arrival["host"] in self._hosts
        ]

    def drain(self) -> list[dict[str, Any]]:
        """Return a detached snapshot of the listed hits once they settle, or at the cap.

        The listed hits settle when neither their count nor how many of them are pending has
        changed for the quiet period and none is pending. A pending hit keeps the drain waiting
        up to the cap, which then returns the snapshot with its pending marker. Hits for other
        hosts neither delay nor enter the capture.
        """
        started = time.monotonic()
        snapshot = self.hits()
        state, last_change = _settle_state(snapshot), started
        while True:
            time.sleep(0.05)
            now = time.monotonic()
            snapshot = self.hits()
            current = _settle_state(snapshot)
            if current != state:
                state, last_change = current, now
            quiet = now - last_change >= CAPTURE_QUIET_SECONDS and state[1] == 0
            if quiet or now - started >= CAPTURE_CAP_SECONDS:
                return snapshot


def _settle_state(snapshot: Sequence[Mapping[str, Any]]) -> tuple[int, int]:
    """The hits in a capture snapshot and how many of them are still pending."""
    return len(snapshot), sum(1 for hit in snapshot if hit.get(PENDING_KEY) is True)


def refuse_pending_captures(case_name: str, side_effects: Sequence[Any]) -> None:
    """Refuse to record a case whose captures hold a request that was still in flight.

    A pending hit records only that a request began, not what it sent, so writing it as a golden
    value would pin an unfinished request.
    """
    for index, items in enumerate(side_effects):
        if not isinstance(items, list):
            continue
        if any(isinstance(item, Mapping) and item.get(PENDING_KEY) is True for item in items):
            raise RecorderError(
                f"{case_name}: side effect {index} captured a provider request still in flight "
                "at the capture cap; it cannot be recorded"
            )
