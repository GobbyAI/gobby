"""Corpus v3 loader: v2 byte digests, schema acceptance, kind, ledger-key, order and mask rules."""

from __future__ import annotations

import copy
import hashlib
import json
import tempfile
from collections.abc import Callable, Iterator, Mapping
from pathlib import Path
from typing import Any

import pytest

from scripts.parity_waivers import DIFF, PASSED, WAIVED, Waiver
from tests.contracts import corpus_v3, http_corpus, recorder_v3
from tests.contracts.comms.fake_edge import FakeEdge
from tests.contracts.http_corpus import CorpusError, classify_replay
from tests.contracts.recorder_admin import admin_daemon_environment
from tests.contracts.recorder_daemon_v3 import recorder_daemon

V2_CASE_COUNT = 17
# The schema 3 case files in manifest order. Adding or dropping a case changes this pin in the same
# change, as V2_CASE_COUNT does for schema 2, so a case cannot leave the corpus silently.
V3_CASE_FILES = (
    "config_values_patch.json",
    "mcp_http_gobby_list_tools.json",
    "mcp_stdio_gobby_list_tools.json",
    "ws_terminal_list.json",
    "cli_schema_help.json",
    "comms_channels_list.json",
    "comms_channel_create.json",
    "comms_channel_update.json",
    "comms_channel_status.json",
    "comms_send.json",
    "comms_send_missing_channel.json",
    "comms_messages.json",
    "comms_attachment.json",
    "comms_webhook_verify.json",
    "comms_webhook_receive.json",
    "comms_channel_delete.json",
    "comms_mcp_add_channel.json",
    "comms_mcp_attach_conversation.json",
    "comms_mcp_compose_status_report.json",
    "comms_mcp_detach_conversation.json",
    "comms_mcp_get_messages.json",
    "comms_mcp_link_identity.json",
    "comms_mcp_list_channels.json",
    "comms_mcp_list_conversation_attachments.json",
    "comms_mcp_list_identities.json",
    "comms_mcp_remove_channel.json",
    "comms_mcp_resolve_operator_conversation.json",
    "comms_mcp_send_attachment.json",
    "comms_mcp_send_message.json",
    "comms_mcp_send_operator_attachment.json",
    "comms_mcp_send_operator_message.json",
    "comms_mcp_send_proactive_message.json",
    "comms_mcp_set_channel_project.json",
    "comms_mcp_unlink_identity.json",
    "voice_status.json",
    "voice_status_want_tts.json",
    "voice_transcribe_missing_file.json",
    "voice_mcp_add_vocab.json",
    "voice_mcp_list_vocab.json",
    "voice_mcp_remove_vocab.json",
    "voice_mcp_clear_vocab.json",
    "admin_admission_agent_bearer_lease.json",
    "admin_admission_agent_bearer_restart.json",
    "admin_admission_agent_bearer_shutdown.json",
    "admin_admission_api_key_lease.json",
    "admin_admission_api_key_restart.json",
    "admin_admission_api_key_shutdown.json",
    "admin_admission_break_glass_lease.json",
    "admin_admission_break_glass_restart.json",
    "admin_admission_break_glass_shutdown.json",
    "admin_admission_browser_testing_live_lease.json",
    "admin_admission_browser_testing_live_restart.json",
    "admin_admission_browser_testing_live_shutdown.json",
    "admin_admission_cookie_expired_lease.json",
    "admin_admission_cookie_expired_restart.json",
    "admin_admission_cookie_expired_shutdown.json",
    "admin_admission_cookie_live_lease.json",
    "admin_admission_cookie_live_restart.json",
    "admin_admission_cookie_live_shutdown.json",
    "admin_admission_no_credential_lease.json",
    "admin_admission_no_credential_restart.json",
    "admin_admission_no_credential_shutdown.json",
    "admin_admission_selector_with_key_lease.json",
    "admin_admission_selector_with_key_restart.json",
    "admin_admission_selector_with_key_shutdown.json",
    "admin_admission_wrong_break_glass_lease.json",
    "admin_admission_wrong_break_glass_restart.json",
    "admin_admission_wrong_break_glass_shutdown.json",
    "admin_lease_handoff_accepted.json",
    "admin_lease_handoff_agent_blocker.json",
    "admin_lease_handoff_both_blockers.json",
    "admin_lease_handoff_cron_blocker.json",
    "admin_restart_already_restarting.json",
    "admin_restart_handoff_pending.json",
    "admin_restart_handoff_pending_forced.json",
    "admin_restart_holder_bearer.json",
    "admin_restart_ok.json",
    "admin_restart_protected.json",
    "admin_restart_protected_forced.json",
    "admin_restart_signed_bad_mac.json",
    "admin_restart_signed_holder.json",
    "admin_restart_signed_replayed_nonce.json",
    "admin_restart_start_refused.json",
    "admin_restart_start_refused_forced.json",
    "admin_restart_terminals.json",
    "admin_shutdown_bad_bool.json",
    "admin_shutdown_handoff_pending.json",
    "admin_shutdown_handoff_pending_forced.json",
    "admin_shutdown_holder_bearer_refused.json",
    "admin_shutdown_ok.json",
    "admin_shutdown_protected.json",
    "admin_shutdown_protected_forced.json",
    "admin_shutdown_restart_supervisor.json",
    "admin_shutdown_restart_supervisor_holder_bearer.json",
    "admin_shutdown_terminals.json",
)
FAMILIES: dict[str, dict[str, str]] = {"probe": {"parity": "proxy", "origin": "python"}}
# The frozen v3 key order, pinned here independently of the loader.
V3_CASE_ORDER = (
    "schema_version",
    "name",
    "kind",
    "family",
    "backend",
    "credential",
    "ledger_key",
    "request",
    "invocation",
    "seed",
    "response",
    "db_delta",
    "side_effects",
    "normalizers",
    "mask",
    "waiver",
    "native_response",
)


def _ordered(fields: Mapping[str, Any]) -> dict[str, Any]:
    rank = {key: index for index, key in enumerate(V3_CASE_ORDER)}
    return dict(sorted(fields.items(), key=lambda item: rank.get(item[0], len(rank))))


def _sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _write_corpus(
    root: Path,
    *,
    version: int,
    cases: list[dict[str, Any]],
    families: Mapping[str, Mapping[str, str]] = FAMILIES,
    startup: Mapping[str, Any] | None = None,
) -> Path:
    root.mkdir(parents=True, exist_ok=True)
    manifest: dict[str, Any] = {
        "schema_version": version,
        "cases": [f"{case['name']}.json" for case in cases],
        "families": families,
    }
    if startup is not None:
        manifest["startup"] = startup
    (root / "manifest.json").write_text(json.dumps(manifest))
    for case in cases:
        (root / f"{case['name']}.json").write_text(json.dumps(case))
    return root


def _v2_case(name: str = "probe_v2") -> dict[str, Any]:
    return {
        "schema_version": 2,
        "name": name,
        "family": "probe",
        "backend": "up",
        "credential": "none",
        "request": {
            "method": "GET",
            "path": "/api/probe",
            "query": {},
            "headers": {},
            "body": None,
        },
        "response": {"status": 200, "headers": {}, "body": None},
        "mask": [],
    }


def _v3_http(**fields: Any) -> dict[str, Any]:
    base: dict[str, Any] = {
        "schema_version": 3,
        "name": "probe_http",
        "kind": "http",
        "family": "probe",
        "backend": "up",
        "credential": "none",
        "ledger_key": "HTTP GET /api/probe",
        "request": {
            "method": "GET",
            "path": "/api/probe",
            "query": {},
            "headers": {},
            "body": None,
        },
        "response": {"status": 200, "headers": {}, "body": None},
        "mask": [],
    }
    return _ordered({**base, **fields})


def _v3_kind(
    kind: str,
    *,
    name: str,
    ledger_key: str,
    invocation: Mapping[str, Any],
    response: Any,
) -> dict[str, Any]:
    return _ordered(
        {
            "schema_version": 3,
            "name": name,
            "kind": kind,
            "family": "probe",
            "backend": "up",
            "credential": "none",
            "ledger_key": ledger_key,
            "invocation": dict(invocation),
            "response": response,
            "mask": [],
        }
    )


def _mcp(
    *,
    name: str = "probe_mcp",
    ledger_key: str = "MCP HTTP gobby:list_tasks",
    server: str = "gobby",
    tool: str = "list_tasks",
) -> dict[str, Any]:
    transport = "stdio" if ledger_key.startswith("MCP stdio ") else "http"
    return _v3_kind(
        "mcp",
        name=name,
        ledger_key=ledger_key,
        invocation={"transport": transport, "server": server, "tool": tool, "arguments": {}},
        response={"jsonrpc": "2.0", "id": 2, "result": {}},
    )


def _ws(
    *,
    name: str = "probe_ws",
    ledger_key: str = "WS message ping",
    frames: tuple[str, ...] = ('{"type": "ping"}',),
) -> dict[str, Any]:
    return _v3_kind(
        "ws",
        name=name,
        ledger_key=ledger_key,
        invocation={"frames": list(frames)},
        response=['{"type": "pong"}'],
    )


def _cli(
    *,
    name: str = "probe_cli",
    ledger_key: str = "CLI gobby status",
    argv: tuple[str, ...] = ("status",),
) -> dict[str, Any]:
    return _v3_kind(
        "cli",
        name=name,
        ledger_key=ledger_key,
        invocation={"argv": list(argv), "stdin": None},
        response={"exit": 0, "stdout": "", "stderr": ""},
    )


VALID_CASES: list[dict[str, Any]] = [
    _v3_http(),
    _mcp(name="probe_mcp_http"),
    _mcp(name="probe_mcp_stdio", ledger_key="MCP stdio gobby:list_tasks"),
    _mcp(name="probe_mcp_named", ledger_key="MCP tasks:list_tasks", server="tasks"),
    _ws(),
    _cli(),
]
V3_CASES = corpus_v3.load_cases(corpus_v3.V3_DIR)


@pytest.mark.unit
def test_v2_corpus_bytes_match_the_digests_taken_at_head() -> None:
    digests: dict[str, str] = json.loads((corpus_v3.V2_DIR / "v2_digests.json").read_text())
    manifest = corpus_v3.load_manifest(corpus_v3.V2_DIR)
    assert len(manifest["cases"]) == V2_CASE_COUNT
    assert set(digests) == {*manifest["cases"], "manifest.json", "mask_vector.json"}
    for name, digest in digests.items():
        assert _sha256(corpus_v3.V2_DIR / name) == digest, name


# The ledger and waiver manifest is frozen for this change.
# Each digest is the SHA-256 of that file at the worktree HEAD when this guard was written.
LEDGER_DIGESTS: dict[str, str] = {
    "docs/contracts/parity-waivers.json": (
        "1a53dacac2848b1e0f8989f876d8f7b27c1afc641c6fb7fc2348f15d24551c6a"
    ),
    "docs/contracts/parity-ledger.md": (
        "80ca3158a414ae23e95dee02fe9df6909d5c140cbbbcd95e3d68c029d3173a37"
    ),
}


def _ledger_mismatches(root: Path) -> list[str]:
    return [name for name, digest in LEDGER_DIGESTS.items() if _sha256(root / name) != digest]


@pytest.mark.unit
def test_ledger_and_waiver_manifest_match_the_digests_taken_at_head() -> None:
    assert _ledger_mismatches(recorder_v3.REPO_ROOT) == [], (
        "the ledger and waiver manifest must not change in a chunk's landed commit (design section 13.2)"
    )


@pytest.mark.unit
@pytest.mark.parametrize("name", sorted(LEDGER_DIGESTS))
def test_ledger_guard_reports_a_copy_with_one_flipped_byte(tmp_path: Path, name: str) -> None:
    for other in LEDGER_DIGESTS:
        copy = tmp_path / other
        copy.parent.mkdir(parents=True, exist_ok=True)
        copy.write_bytes((recorder_v3.REPO_ROOT / other).read_bytes())
    flipped = bytearray((tmp_path / name).read_bytes())
    flipped[-1] ^= 0x01
    (tmp_path / name).write_bytes(bytes(flipped))
    assert _ledger_mismatches(tmp_path) == [name]


@pytest.mark.unit
def test_loader_reads_the_v2_and_v3_manifests_in_order() -> None:
    assert corpus_v3.load_manifest(corpus_v3.V2_DIR)["schema_version"] == 2
    assert corpus_v3.load_manifest(corpus_v3.V3_DIR)["schema_version"] == 3
    cases = corpus_v3.load_corpus()
    v2_names = [
        name.removesuffix(".json") for name in corpus_v3.load_manifest(corpus_v3.V2_DIR)["cases"]
    ]
    assert [case["name"] for case in cases[:V2_CASE_COUNT]] == v2_names
    assert len(cases) == V2_CASE_COUNT + len(V3_CASES)
    assert all(corpus_v3.case_kind(case) == "http" for case in cases[:V2_CASE_COUNT])


@pytest.mark.unit
@pytest.mark.parametrize("version", [1, 4])
def test_loader_rejects_a_manifest_schema_other_than_2_or_3(tmp_path: Path, version: int) -> None:
    root = _write_corpus(tmp_path, version=version, cases=[])
    with pytest.raises(CorpusError, match="schema_version"):
        corpus_v3.load_manifest(root)


@pytest.mark.unit
@pytest.mark.parametrize(
    ("manifest_version", "file_version"),
    [(2, 1), (2, 4), (3, 1), (3, 2)],
)
def test_loader_rejects_a_case_schema_other_than_its_manifest(
    tmp_path: Path, manifest_version: int, file_version: int
) -> None:
    case = _v3_http() if manifest_version == 3 else _v2_case()
    case["schema_version"] = file_version
    root = _write_corpus(tmp_path, version=manifest_version, cases=[case])
    with pytest.raises(CorpusError, match=f"schema_version {file_version} differs from manifest"):
        corpus_v3.load_cases(root)


@pytest.mark.unit
def test_v2_cases_load_as_http_and_carry_no_kind(tmp_path: Path) -> None:
    root = _write_corpus(tmp_path, version=2, cases=[_v2_case()])
    assert corpus_v3.case_kind(corpus_v3.load_cases(root)[0]) == "http"
    with pytest.raises(CorpusError, match="carries no kind"):
        corpus_v3.load_cases(
            _write_corpus(tmp_path / "kinded", version=2, cases=[{**_v2_case(), "kind": "http"}])
        )


@pytest.mark.unit
@pytest.mark.parametrize("case", VALID_CASES, ids=lambda case: case["name"])
def test_each_kind_loads_with_its_ledger_key(tmp_path: Path, case: dict[str, Any]) -> None:
    root = _write_corpus(tmp_path, version=3, cases=[case])
    assert corpus_v3.load_cases(root) == [case]


@pytest.mark.unit
def test_unknown_kind_is_rejected(tmp_path: Path) -> None:
    root = _write_corpus(tmp_path, version=3, cases=[_v3_http(kind="grpc")])
    with pytest.raises(CorpusError, match="unknown kind 'grpc'"):
        corpus_v3.load_cases(root)


@pytest.mark.unit
def test_v3_keys_must_follow_the_declared_order(tmp_path: Path) -> None:
    items = list(_v3_http().items())
    items[1], items[2] = items[2], items[1]
    root = _write_corpus(tmp_path, version=3, cases=[dict(items)])
    with pytest.raises(CorpusError, match="key order"):
        corpus_v3.load_cases(root)


@pytest.mark.unit
def test_v3_rejects_an_unknown_key(tmp_path: Path) -> None:
    root = _write_corpus(tmp_path, version=3, cases=[{**_v3_http(), "extra": 1}])
    with pytest.raises(CorpusError, match="unknown key 'extra'"):
        corpus_v3.load_cases(root)


@pytest.mark.unit
def test_v3_requires_its_required_keys(tmp_path: Path) -> None:
    case = _v3_http()
    del case["mask"]
    root = _write_corpus(tmp_path, version=3, cases=[case])
    with pytest.raises(CorpusError, match="missing required key 'mask'"):
        corpus_v3.load_cases(root)


@pytest.mark.unit
@pytest.mark.parametrize(
    "case",
    [
        _v3_http(ledger_key="MCP HTTP gobby:list_tasks"),
        _v3_http(ledger_key="HTTP POST /api/probe"),
        _mcp(ledger_key="WS message ping"),
        _ws(ledger_key="CLI gobby status"),
        _cli(ledger_key="HTTP GET /api/probe"),
    ],
    ids=[
        "http-with-mcp-key",
        "http-method-differs",
        "mcp-with-ws-key",
        "ws-with-cli-key",
        "cli-with-http-key",
    ],
)
def test_ledger_key_prefix_must_match_the_kind(tmp_path: Path, case: dict[str, Any]) -> None:
    root = _write_corpus(tmp_path, version=3, cases=[case])
    with pytest.raises(CorpusError, match="ledger_key"):
        corpus_v3.load_cases(root)


def _routed_http(template: str, path: str) -> dict[str, Any]:
    """An http case citing ``GET <template>`` whose request goes to ``path``."""
    request: dict[str, Any] = {
        "method": "GET",
        "path": path,
        "query": {},
        "headers": {},
        "body": None,
    }
    return _v3_http(ledger_key=f"HTTP GET {template}", request=request)


def _load_or_refusal(root: Path, cases: list[dict[str, Any]]) -> Any:
    try:
        return corpus_v3.load_cases(_write_corpus(root, version=3, cases=cases))
    except CorpusError as error:
        return f"refused: {error}"


@pytest.mark.unit
@pytest.mark.parametrize(
    ("template", "routed", "relabelled"),
    [
        (
            "/api/comms/channels/{channel_id}/status",
            "/api/comms/channels/c1/status",
            "/api/comms/channels",
        ),
        ("/api/probe/{probe_id}/run", "/api/probe/p1/run", "/api/probe/p1/stop"),
        ("/api/probe/{probe_id}/run", "/api/probe/p1/run", "/api/probe/p1/extra/run"),
        ("/api/probe/{probe_id}/run", "/api/probe/p1/run", "/api/probe//run"),
        ("/api/probe/{probe_id}/run", "/api/probe/p1/run", "/api/other/p1/run"),
        ("/api/probe", "/api/probe", "/api/probe/p1"),
    ],
    ids=[
        "list-relabelled-as-status",
        "literal-segment-differs",
        "parameter-spans-two-segments",
        "parameter-is-empty",
        "prefix-differs",
        "extra-segment",
    ],
)
def test_http_request_path_must_match_its_ledger_route_segment_by_segment(
    tmp_path: Path, template: str, routed: str, relabelled: str
) -> None:
    on_route = _routed_http(template, routed)
    assert _load_or_refusal(tmp_path / "routed", [on_route]) == [on_route], (
        f"a request to {routed} does not load under {template}"
    )
    off_route = _routed_http(template, relabelled)
    refusal = _load_or_refusal(tmp_path / "relabelled", [off_route])
    assert isinstance(refusal, str) and "ledger_key" in refusal, (
        f"a request to {relabelled} loads under {template} with the same method"
    )


@pytest.mark.unit
def test_a_response_collection_may_be_declared_unordered_by_a_key(tmp_path: Path) -> None:
    body = [{"name": "alpha"}, {"name": "beta"}]
    response = {"status": 200, "headers": {}, "body": body}
    declared = _v3_http(
        response=response, normalizers={"/response/body": {"name": "unordered", "key": "name"}}
    )
    assert _load_or_refusal(tmp_path / "declared", [declared]) == [declared], (
        "a collection declared unordered by a key does not load"
    )
    keyless = _v3_http(response=response, normalizers={"/response/body": {"name": "unordered"}})
    keyed_field = _v3_http(
        response=response, normalizers={"/response/body": {"name": "none", "key": "name"}}
    )
    for label, case in (("with no key", keyless), ("with a key on a field rule", keyed_field)):
        refusal = _load_or_refusal(tmp_path / label.replace(" ", "_"), [case])
        assert isinstance(refusal, str) and "normalizer" in refusal, (
            f"an unordered declaration {label} loads"
        )


@pytest.mark.unit
def test_request_is_only_for_http_and_invocation_only_for_other_kinds(tmp_path: Path) -> None:
    with_request = _ordered(
        {
            **_mcp(),
            "request": {"method": "GET", "path": "/", "query": {}, "headers": {}, "body": None},
        }
    )
    root = _write_corpus(tmp_path / "request", version=3, cases=[with_request])
    with pytest.raises(CorpusError, match="request is only for kind http"):
        corpus_v3.load_cases(root)
    http_with_invocation = _ordered({**_v3_http(), "invocation": {"server": "gobby", "tool": "t"}})
    root = _write_corpus(tmp_path / "invocation", version=3, cases=[http_with_invocation])
    with pytest.raises(CorpusError, match="invocation is only for kinds mcp, ws and cli"):
        corpus_v3.load_cases(root)


@pytest.mark.unit
@pytest.mark.parametrize(
    ("case", "match"),
    [
        (_mcp(ledger_key="MCP HTTP gobby:list_tasks", server="tasks"), "invocation"),
        (_mcp(ledger_key="MCP stdio gobby:list_tasks", server="tasks"), "invocation"),
        (_mcp(ledger_key="MCP tasks:list_tasks", server="gobby"), "invocation"),
        (_mcp(ledger_key="MCP tasks:list_tasks", server="tasks", tool="other"), "invocation"),
        (_mcp(ledger_key="MCP HTTP tasks:list_tasks", server="tasks"), "ledger_key"),
        (_ws(frames=('{"type": "pong"}',)), "frame type"),
        (_cli(argv=("sync",)), "argv"),
    ],
    ids=[
        "gobby-http-form-other-server",
        "gobby-stdio-form-other-server",
        "named-form-other-server",
        "named-form-other-tool",
        "transport-form-requires-gobby",
        "ws-frame-type-differs",
        "cli-argv0-differs",
    ],
)
def test_invocation_must_agree_with_the_ledger_key(
    tmp_path: Path, case: dict[str, Any], match: str
) -> None:
    root = _write_corpus(tmp_path, version=3, cases=[case])
    with pytest.raises(CorpusError, match=match):
        corpus_v3.load_cases(root)


def _with_transport(case: dict[str, Any], transport: str) -> dict[str, Any]:
    return {**case, "invocation": {**case["invocation"], "transport": transport}}


@pytest.mark.unit
@pytest.mark.parametrize(
    ("ledger_key", "transport"),
    [("MCP HTTP gobby:list_tasks", "stdio"), ("MCP stdio gobby:list_tasks", "http")],
    ids=["http-key-stdio-invocation", "stdio-key-http-invocation"],
)
def test_keyed_mcp_transport_must_match_the_invocation(
    tmp_path: Path, ledger_key: str, transport: str
) -> None:
    case = _with_transport(_mcp(ledger_key=ledger_key), transport)
    root = _write_corpus(tmp_path, version=3, cases=[case])
    with pytest.raises(CorpusError, match="names transport"):
        corpus_v3.load_cases(root)


@pytest.mark.unit
@pytest.mark.parametrize(
    ("ledger_key", "server", "transport"),
    [
        ("MCP HTTP gobby:list_tasks", "gobby", "http"),
        ("MCP stdio gobby:list_tasks", "gobby", "stdio"),
        ("MCP tasks:list_tasks", "tasks", "http"),
        ("MCP tasks:list_tasks", "tasks", "stdio"),
    ],
)
def test_mcp_transport_is_checked_only_when_the_key_names_one(
    tmp_path: Path, ledger_key: str, server: str, transport: str
) -> None:
    case = _with_transport(_mcp(ledger_key=ledger_key, server=server), transport)
    root = _write_corpus(tmp_path, version=3, cases=[case])
    assert corpus_v3.load_cases(root) == [case]


@pytest.mark.unit
def test_mcp_invocation_is_required(tmp_path: Path) -> None:
    case = _mcp()
    del case["invocation"]
    root = _write_corpus(tmp_path, version=3, cases=[case])
    with pytest.raises(CorpusError, match="invocation is required"):
        corpus_v3.load_cases(root)


def _delta(**changes: Any) -> dict[str, Any]:
    entry: dict[str, Any] = {
        "table": "probe_rows",
        "key": ["id"],
        "columns": "all",
        "normalizers": {},
        "order": "set",
    }
    for name, value in changes.items():
        if value is None:
            entry.pop(name, None)
        else:
            entry[name] = value
    return entry


@pytest.mark.unit
@pytest.mark.parametrize(
    ("entry", "match"),
    [
        (_delta(order=None), "order is required"),
        (_delta(order="sorted"), "order must be"),
        (_delta(order_by=["id"]), "order_by is not allowed with order 'set'"),
        (_delta(order="as_recorded"), "order_by is required with order 'as_recorded'"),
        (_delta(key=[]), "key is required"),
    ],
    ids=[
        "order-absent",
        "order-unknown",
        "set-with-order-by",
        "as-recorded-without-order-by",
        "no-key",
    ],
)
def test_db_delta_order_and_key_must_be_declared(
    tmp_path: Path, entry: dict[str, Any], match: str
) -> None:
    root = _write_corpus(tmp_path, version=3, cases=[_v3_http(db_delta=[entry])])
    with pytest.raises(CorpusError, match=match):
        corpus_v3.load_cases(root)


@pytest.mark.unit
def test_db_delta_accepts_set_without_order_by_and_as_recorded_with_it(tmp_path: Path) -> None:
    case = _v3_http(
        db_delta=[_delta(), _delta(table="ordered_rows", order="as_recorded", order_by=["seq"])]
    )
    root = _write_corpus(tmp_path, version=3, cases=[case])
    assert corpus_v3.load_cases(root) == [case]


@pytest.mark.unit
def test_v3_mask_pointer_matching_nothing_is_a_loader_error(tmp_path: Path) -> None:
    root = _write_corpus(
        tmp_path / "missing", version=3, cases=[_v3_http(mask=["/response/body/missing"])]
    )
    with pytest.raises(CorpusError, match="matches no recorded field"):
        corpus_v3.load_cases(root)
    root = _write_corpus(
        tmp_path / "present", version=3, cases=[_v3_http(mask=["/response/status"])]
    )
    assert len(corpus_v3.load_cases(root)) == 1


@pytest.mark.unit
def test_v2_mask_pointer_matching_nothing_stays_a_no_op(tmp_path: Path) -> None:
    case = _v2_case()
    case["mask"] = ["/response/body/missing"]
    root = _write_corpus(tmp_path, version=2, cases=[case])
    assert corpus_v3.load_cases(root) == [case]


@pytest.mark.unit
def test_normalizer_names_are_the_closed_field_set(tmp_path: Path) -> None:
    root = _write_corpus(
        tmp_path, version=3, cases=[_v3_http(normalizers={"/response/status": "set"})]
    )
    with pytest.raises(CorpusError, match="not a field normalizer"):
        corpus_v3.load_cases(root)


NATIVE_WAIVER = "wv-probe-native.native-extension"
BEHAVIOUR_WAIVER = "wv-probe-behaviour.behaviour"


def _without_response(case: dict[str, Any]) -> dict[str, Any]:
    return {key: value for key, value in case.items() if key != "response"}


@pytest.mark.unit
def test_response_is_required_unless_the_waiver_is_native_extension(tmp_path: Path) -> None:
    case = _without_response(_v3_http(waiver=BEHAVIOUR_WAIVER, native_response={"status": 200}))
    root = _write_corpus(tmp_path, version=3, cases=[case])
    with pytest.raises(CorpusError, match="missing required key 'response'"):
        corpus_v3.load_cases(root)


@pytest.mark.unit
def test_native_extension_case_loads_without_a_python_response(tmp_path: Path) -> None:
    case = _without_response(_v3_http(waiver=NATIVE_WAIVER, native_response={"status": 200}))
    root = _write_corpus(tmp_path, version=3, cases=[case])
    assert [loaded["name"] for loaded in corpus_v3.load_cases(root)] == ["probe_http"]


@pytest.mark.unit
def test_native_extension_case_cannot_carry_a_python_response(tmp_path: Path) -> None:
    case = _v3_http(waiver=NATIVE_WAIVER, native_response={"status": 200})
    root = _write_corpus(tmp_path, version=3, cases=[case])
    with pytest.raises(CorpusError, match="native-extension waiver cannot carry a response"):
        corpus_v3.load_cases(root)


@pytest.mark.unit
def test_timestamp_normalizer_may_declare_an_after_column(tmp_path: Path) -> None:
    entry = {
        "table": "probe_rows",
        "key": ["id"],
        "columns": ["id", "created_at", "updated_at"],
        "normalizers": {"updated_at": {"name": "timestamp", "after": "created_at"}},
        "order": "set",
    }
    root = _write_corpus(tmp_path, version=3, cases=[_v3_http(db_delta=[entry])])
    assert corpus_v3.load_cases(root)[0]["db_delta"] == [entry]


@pytest.mark.unit
@pytest.mark.parametrize(
    ("case", "match"),
    [
        (
            _v3_http(
                db_delta=[
                    {
                        "table": "probe_rows",
                        "key": ["id"],
                        "columns": "all",
                        "normalizers": {"id": {"name": "uuid_ordinal", "after": "x"}},
                        "order": "set",
                    }
                ]
            ),
            "only the timestamp normalizer takes 'after'",
        ),
        (
            _v3_http(normalizers={"/response/body/at": {"name": "timestamp", "after": "x"}}),
            "'after' is declared only on db_delta normalizers",
        ),
        (
            _v3_http(normalizers={"response/body/at": "timestamp"}),
            "must be a JSON pointer",
        ),
    ],
    ids=["after-on-other-name", "after-outside-db-delta", "pointer-key-required"],
)
def test_after_and_pointer_keys_are_checked(
    tmp_path: Path, case: dict[str, Any], match: str
) -> None:
    root = _write_corpus(tmp_path, version=3, cases=[case])
    with pytest.raises(CorpusError, match=match):
        corpus_v3.load_cases(root)


@pytest.mark.unit
def test_v3_manifest_lists_its_cases_once() -> None:
    manifest = corpus_v3.load_manifest(corpus_v3.V3_DIR)
    names = [case["name"] for case in V3_CASES]
    assert manifest["cases"] == list(V3_CASE_FILES)
    assert names == [file_name.removesuffix(".json") for file_name in V3_CASE_FILES]
    assert len(set(names)) == len(names)


@pytest.mark.unit
def test_v3_directory_holds_the_pinned_cases_and_one_vector() -> None:
    files = {path.name for path in corpus_v3.V3_DIR.glob("*.json")}
    assert files == {*V3_CASE_FILES, "manifest.json", "grant_encoding.json"}


@pytest.mark.unit
def test_loader_refuses_a_v3_case_file_the_manifest_does_not_list(tmp_path: Path) -> None:
    root = _write_corpus(tmp_path, version=3, cases=[_v3_http(name="probe_listed")])
    (root / "probe_unlisted.json").write_text(json.dumps(_v3_http(name="probe_unlisted")))
    with pytest.raises(CorpusError, match=r"probe_unlisted\.json: .*not listed in manifest\.json"):
        corpus_v3.load_cases(root)


@pytest.mark.unit
def test_loader_accepts_a_declared_non_case_vector_beside_the_cases(tmp_path: Path) -> None:
    root = _write_corpus(tmp_path, version=3, cases=[_v3_http()])
    (root / "grant_encoding.json").write_text(json.dumps({"vector": []}))
    assert len(corpus_v3.load_cases(root)) == 1


@pytest.mark.unit
def test_v2_directory_keeps_its_unlisted_json_files(tmp_path: Path) -> None:
    root = _write_corpus(tmp_path, version=2, cases=[_v2_case()])
    (root / "mask_vector.json").write_text(json.dumps({}))
    assert len(corpus_v3.load_cases(root)) == 1


@pytest.fixture(scope="module")
def v3_replay_edge() -> Iterator[tuple[FakeEdge, Path]]:
    """One provider edge for every self-replayed case of the module, with its scratch directory.

    The edge is built before the first case's daemon and stopped after the last, as a recording
    run builds it. Each daemon clears the edge log once its startup channel is live.
    """
    with tempfile.TemporaryDirectory(prefix="v3-self-replay-") as scratch:
        edge_root = Path(scratch) / "edge"
        edge_root.mkdir()
        edge = FakeEdge(edge_root)
        edge.start()
        try:
            yield edge, Path(scratch)
        finally:
            edge.stop()


@pytest.mark.e2e
@pytest.mark.parametrize("case", V3_CASES, ids=lambda case: case["name"])
def test_v3_proxy_self_replay(case: dict[str, Any], v3_replay_edge: tuple[FakeEdge, Path]) -> None:
    """Replay one schema 3 case in its own run database and daemon.

    The daemon starts from empty state and from the case family's startup block, so no case reads
    another case's writes, and each case's daemon start counts against its own test only.
    """
    edge, scratch = v3_replay_edge
    startup = recorder_v3.startup_for(case["family"], corpus_v3.load_manifest(corpus_v3.V3_DIR))
    with (
        recorder_v3.open_run_database() as run,
        admin_daemon_environment(case["family"]),
        recorder_daemon(
            base_url=run.base_url, database_url=run.url, startup=startup, edge=edge
        ) as daemon,
    ):
        outcome = recorder_v3.replay_case(
            run,
            daemon,
            case,
            http_corpus.load_replay_waivers(),
            operator=daemon.operator_headers(),
            scratch=scratch,
            edge=edge,
        )
    assert outcome.outcome in (PASSED, WAIVED), case["name"]


# Synthetic in-test recordings: no v3 case files are needed. Each recording holds one
# db_delta entry and one pg_notify side effect, and a replay returns the recorded values.
RECORDED_DB_DELTA: dict[str, Any] = {
    "added": [{"id": 2, "state": "new"}],
    "removed": [{"id": 3, "state": "old"}],
    "changed": [{"key": {"id": 1}, "column": "state", "before": "new", "after": "done"}],
}
RECORDED_CAPTURES: list[dict[str, Any]] = [
    {"channel": "gobby_config_changed", "payload": {"key": "probe.setting"}}
]
WAIVER_ID = "parity.probe.surface-match"
SELF_REPLAY_BUILDERS = [
    pytest.param(_v3_http, id="http"),
    pytest.param(_mcp, id="mcp"),
    pytest.param(_ws, id="ws"),
    pytest.param(_cli, id="cli"),
]
CITED_BUILDERS = [
    pytest.param(_v3_http, "HTTP GET /api/probe", id="http"),
    pytest.param(_mcp, "MCP HTTP gobby:list_tasks", id="mcp"),
    pytest.param(_ws, "WS message ping", id="ws"),
    pytest.param(_cli, "CLI gobby status", id="cli"),
]


def _changed_db_column(observed: dict[str, Any]) -> dict[str, Any]:
    observed["db_delta"][0]["changed"][0]["after"] = "failed"
    return observed


def _removed_db_row(observed: dict[str, Any]) -> dict[str, Any]:
    observed["db_delta"][0]["removed"] = []
    return observed


def _dropped_pg_notify(observed: dict[str, Any]) -> dict[str, Any]:
    observed["side_effects"][0] = []
    return observed


def _changed_side_effect(observed: dict[str, Any]) -> dict[str, Any]:
    observed["side_effects"][0][0]["payload"]["key"] = "other.setting"
    return observed


MUTATIONS = [
    pytest.param(_changed_db_column, id="changed-db-column"),
    pytest.param(_removed_db_row, id="removed-db-row"),
    pytest.param(_dropped_pg_notify, id="dropped-pg-notify"),
    pytest.param(_changed_side_effect, id="changed-side-effect"),
]


def _with_recording(case: dict[str, Any]) -> dict[str, Any]:
    """Give a case one db_delta entry and one pg_notify side effect, each with its recording."""
    case["db_delta"] = [
        {**_delta(columns=["id", "state"]), "recorded": copy.deepcopy(RECORDED_DB_DELTA)}
    ]
    case["side_effects"] = [
        {
            "channel": "pg_notify",
            "match": {"channels": ["gobby_config_changed"]},
            "normalizers": {},
            "recorded": copy.deepcopy(RECORDED_CAPTURES),
        }
    ]
    return _ordered(case)


def _replayed(case: Mapping[str, Any]) -> dict[str, Any]:
    """The observation an unchanged replay of the recording returns, in entry order."""
    return {
        "db_delta": [copy.deepcopy(entry["recorded"]) for entry in case["db_delta"]],
        "side_effects": [copy.deepcopy(entry["recorded"]) for entry in case["side_effects"]],
    }


def _cited(
    build: Callable[[], dict[str, Any]], surface: str
) -> tuple[dict[str, Any], dict[str, Waiver]]:
    case = _with_recording(build())
    case["waiver"] = WAIVER_ID
    case["native_response"] = copy.deepcopy(case["response"])
    waiver = Waiver(
        id=WAIVER_ID, surface=surface, behaviour="probe", decision="#25938", replacement="probe"
    )
    return _ordered(case), {WAIVER_ID: waiver}


@pytest.mark.unit
@pytest.mark.parametrize("build", SELF_REPLAY_BUILDERS)
def test_unchanged_recording_passes_on_self_replay(build: Callable[[], dict[str, Any]]) -> None:
    case = _with_recording(build())
    result = classify_replay(case, case["response"], {}, observed=_replayed(case))
    assert result.outcome == PASSED


@pytest.mark.unit
@pytest.mark.parametrize("build", SELF_REPLAY_BUILDERS)
@pytest.mark.parametrize("mutate", MUTATIONS)
def test_changed_recording_diffs_on_self_replay(
    build: Callable[[], dict[str, Any]], mutate: Callable[[dict[str, Any]], dict[str, Any]]
) -> None:
    case = _with_recording(build())
    result = classify_replay(case, case["response"], {}, observed=mutate(_replayed(case)))
    assert result.outcome == DIFF


@pytest.mark.unit
def test_diff_names_the_first_differing_json_pointer() -> None:
    case = _with_recording(_v3_http())
    observed = _changed_db_column(_replayed(case))
    result = classify_replay(case, case["response"], {}, observed=observed)
    assert result.outcome == DIFF
    assert result.pointer == "/db_delta/0/recorded/changed/0/after"


@pytest.mark.unit
@pytest.mark.parametrize(("build", "surface"), CITED_BUILDERS)
def test_unchanged_recording_is_waived_on_cited_classify(
    build: Callable[[], dict[str, Any]], surface: str
) -> None:
    case, waivers = _cited(build, surface)
    result = classify_replay(case, case["native_response"], waivers, observed=_replayed(case))
    assert result.outcome == WAIVED


@pytest.mark.unit
@pytest.mark.parametrize(("build", "surface"), CITED_BUILDERS)
@pytest.mark.parametrize("mutate", MUTATIONS)
def test_changed_recording_diffs_on_cited_classify(
    build: Callable[[], dict[str, Any]],
    surface: str,
    mutate: Callable[[dict[str, Any]], dict[str, Any]],
) -> None:
    case, waivers = _cited(build, surface)
    observed = mutate(_replayed(case))
    result = classify_replay(case, case["native_response"], waivers, observed=observed)
    assert result.outcome == DIFF


COMMUNICATIONS_FAMILY: dict[str, dict[str, str]] = {
    "communications": {"parity": "proxy", "origin": "python"}
}
CORPUS_SLACK_CHANNEL_ID = "5b0c7a1e-3f2d-4c8a-9e61-0c0a0c0a0001"
# The startup entry for the communications family, as the committed manifest will declare it.
COMMUNICATIONS_STARTUP: dict[str, Any] = {
    "config": {"communications.enabled": True},
    "channels": [
        {
            "id": CORPUS_SLACK_CHANNEL_ID,
            "channel_type": "slack",
            "name": "corpus-slack",
            "enabled": True,
            "config": {
                "bot_token": "$secret:corpus_slack_bot_token",
                "signing_secret": "$secret:corpus_slack_signing_secret",
                "default_destination": "C0CORPUS0001",
            },
        }
    ],
    "secrets": ["corpus_slack_bot_token", "corpus_slack_signing_secret"],
}


def _startup_corpus(root: Path, startup: Mapping[str, Any]) -> Path:
    """A schema 3 corpus with no cases, declaring the communications family and a startup block."""
    return _write_corpus(
        root,
        version=3,
        cases=[],
        families={**FAMILIES, **COMMUNICATIONS_FAMILY},
        startup=startup,
    )


def _refusal(root: Path) -> str | None:
    """The loader's refusal text for the corpus at root, or None when every case loads."""
    try:
        corpus_v3.load_cases(root)
    except CorpusError as error:
        return str(error)
    return None


@pytest.mark.unit
def test_mcp_rest_transport_loads_with_any_json_response(tmp_path: Path) -> None:
    rest = _v3_kind(
        "mcp",
        name="probe_mcp_rest",
        ledger_key="MCP gobby-communications:list_channels",
        invocation={
            "transport": "rest",
            "server": "gobby-communications",
            "tool": "list_channels",
            "arguments": {},
        },
        response=[{"name": "corpus-slack"}],
    )
    refusal = _refusal(_write_corpus(tmp_path, version=3, cases=[rest]))
    assert refusal is None, f"the loader refused a rest case: {refusal}"


@pytest.mark.unit
def test_provider_edge_channel_requires_a_hosts_list(tmp_path: Path) -> None:
    listed = _v3_http(
        side_effects=[{"channel": "provider_edge", "match": {"hosts": ["slack.com"]}}]
    )
    refusal = _refusal(_write_corpus(tmp_path / "hosts", version=3, cases=[listed]))
    assert refusal is None, f"the loader refused a provider_edge side effect: {refusal}"
    bare = _v3_http(side_effects=[{"channel": "provider_edge", "match": {}}])
    with pytest.raises(CorpusError, match="hosts"):
        corpus_v3.load_cases(_write_corpus(tmp_path / "bare", version=3, cases=[bare]))


@pytest.mark.unit
def test_startup_block_rejects_undeclared_families_and_unknown_keys(tmp_path: Path) -> None:
    valid = {"communications": COMMUNICATIONS_STARTUP}
    assert corpus_v3.load_cases(_startup_corpus(tmp_path / "valid", valid)) == []
    with pytest.raises(CorpusError, match="voice"):
        corpus_v3.load_cases(_startup_corpus(tmp_path / "undeclared", {**valid, "voice": {}}))
    unknown = {"communications": {**COMMUNICATIONS_STARTUP, "bogus_key": 1}}
    with pytest.raises(CorpusError, match="bogus_key"):
        corpus_v3.load_cases(_startup_corpus(tmp_path / "unknown", unknown))


@pytest.mark.unit
def test_startup_secret_names_are_lowercase_identifiers(tmp_path: Path) -> None:
    valid = {"communications": COMMUNICATIONS_STARTUP}
    assert corpus_v3.load_cases(_startup_corpus(tmp_path / "valid", valid)) == []
    bad = {"communications": {**COMMUNICATIONS_STARTUP, "secrets": ["Bad Name"]}}
    with pytest.raises(CorpusError, match="Bad Name"):
        corpus_v3.load_cases(_startup_corpus(tmp_path / "bad", bad))


@pytest.mark.unit
def test_startup_channel_ids_must_be_uuids(tmp_path: Path) -> None:
    valid = {"communications": COMMUNICATIONS_STARTUP}
    assert corpus_v3.load_cases(_startup_corpus(tmp_path / "valid", valid)) == []
    channel = {**COMMUNICATIONS_STARTUP["channels"][0], "id": "not-a-uuid"}
    bad = {"communications": {**COMMUNICATIONS_STARTUP, "channels": [channel]}}
    with pytest.raises(CorpusError, match="not-a-uuid"):
        corpus_v3.load_cases(_startup_corpus(tmp_path / "bad", bad))


@pytest.mark.unit
def test_mcp_jsonrpc_transports_still_require_an_envelope(tmp_path: Path) -> None:
    envelope = _mcp()
    loaded = corpus_v3.load_cases(_write_corpus(tmp_path / "envelope", version=3, cases=[envelope]))
    assert loaded == [envelope]
    bare = {**_mcp(), "response": []}
    with pytest.raises(CorpusError, match="wrong shape"):
        corpus_v3.load_cases(_write_corpus(tmp_path / "bare", version=3, cases=[bare]))


# The admin lifecycle credential recipes (R6). Each is materialized by the recorder alone, at
# send time, and never persisted; a case names only the recipe.
ADMIN_LIFECYCLE_RECIPES = (
    "api_key",
    "break_glass",
    "break_glass_wrong",
    "cookie_live",
    "cookie_expired",
    "browser_testing_live",
    "agent_bearer",
    "signed_restart",
    "holder_bearer",
)


def _load_refusal(root: Path) -> str | None:
    """The loader's refusal for a corpus, or None when every case loads."""
    try:
        corpus_v3.load_cases(root)
    except CorpusError as error:
        return str(error)
    return None


@pytest.mark.unit
@pytest.mark.parametrize("recipe", ADMIN_LIFECYCLE_RECIPES)
def test_loader_accepts_each_admin_lifecycle_credential_recipe(tmp_path: Path, recipe: str) -> None:
    root = _write_corpus(tmp_path, version=3, cases=[_v3_http(credential=recipe)])
    assert _load_refusal(root) is None, f"the loader refuses the {recipe} recipe"


@pytest.mark.unit
def test_loader_still_refuses_an_unknown_credential_recipe(tmp_path: Path) -> None:
    root = _write_corpus(tmp_path, version=3, cases=[_v3_http(credential="bogus_recipe")])
    with pytest.raises(CorpusError, match=r"credential 'bogus_recipe' is unknown"):
        corpus_v3.load_cases(root)


@pytest.mark.unit
def test_loader_accepts_a_recorder_fixture_seed_step(tmp_path: Path) -> None:
    """A seed step may name a recorder fixture, which the recorder applies before the snapshot."""
    case = _v3_http(seed=[{"fixture": "probe_fixture"}])
    root = _write_corpus(tmp_path, version=3, cases=[case])
    assert _load_refusal(root) is None, "the loader refuses a fixture seed step"


@pytest.mark.unit
def test_loader_accepts_a_shutdown_marker_side_effect(tmp_path: Path) -> None:
    """The shutdown marker a request writes is a side effect with its own channel."""
    effect = {"channel": "shutdown_marker", "match": {"file": "shutdown_source.json"}}
    root = _write_corpus(tmp_path, version=3, cases=[_v3_http(side_effects=[effect])])
    assert _load_refusal(root) is None, "the loader refuses a shutdown_marker side effect"
