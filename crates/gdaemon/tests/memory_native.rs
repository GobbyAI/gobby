//! Real-serve acceptance coverage for the memory family cutover.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, ensure};
use axum::body::{Body, to_bytes};
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::{StatusCode, Uri};
use axum::routing::{get, post};
use axum::{Json, Router};
use gobby_core::bootstrap::{parse_hub_database_bootstrap, read_hub_database_bootstrap_file};
use gobby_core::capability_signing_key::CAPABILITY_SIGNING_KEY_FILENAME;
use gobby_core::config::FalkorConfig;
use gobby_core::falkor::GraphClient;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::FrontDoor;
use gobby_daemon::state::NodeServices;
use gobby_runtime::config_write::{ConfigWrite, commit};
use gobby_runtime::secrets::SecretStore;
use gobby_runtime::validation::candidate::{ConfigPatch, SecretUpdate};
use gobby_test_support::falkor_store::{isolated_falkor, unique_graph_name};
use gobby_test_support::full_daemon::{SeedContext, checkout_python};
use gobby_test_support::http_sender::{Credentials, agent, send_case};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::common::fixture_isolation::{FixtureRoot, assert_fixture_isolation, fixture_command};
use crate::common::gw2_harness::{
    GatewayHarness, HarnessOptions, SEED_MACHINE_ID, SEED_PROJECT_ID,
};
use crate::fixture_database::ready_database;

#[path = "memory_native/managed_browser.rs"]
mod managed_browser;

const MEMORY_LEDGER: &str =
    include_str!("../../../docs/contracts/parity-ledger-status.d/memory-skills.json");
const REMAINDER_LEDGER: &str =
    include_str!("../../../docs/contracts/parity-ledger-status.d/remainder.json");
const CORPUS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/contracts/v3");
const BOOT_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const INLINE_MEMORY: &str = "Saffron kestrel archive review memory fixture";
const UNAUTHORIZED_MEMORY: &str = "Memory from the unauthenticated transport probe";
const FOREIGN_PROJECT: &str = "00000000-0000-4000-8000-0000000000bb";
const HTTP_DREAM_START: &str = "memory_dream_dry_run_ok";
const MCP_DREAM_START: &str = "memory_mcp_memory_dream_ok";
const INVALIDATE: &str = "memory_invalidate_ok";
const MEMORY_COLLECTION: &str = "memories";
// The recorder is a client and seeds only the isolated run database. The
// running daemon, including its auth, hook policy and tool dispatch, is Rust.
const RECORD_CASES: &str = r#"
import json
import os
import signal
import sys
import traceback
from copy import deepcopy
from pathlib import Path
from urllib.parse import urlsplit

import httpx
import psutil

from gobby.memory.dream.storage import MemoryDreamStore
from gobby.storage.definitions.revisions import advance_persistent_revision
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.memories import LocalMemoryManager
from gobby.storage.projects import PERSONAL_PROJECT_ID
from gobby.sync.jsonl_io import project_backup_path
from tests.contracts import http_corpus, pilot_policy
from tests.contracts.normalizers_v3 import NormalizationError
from tests.contracts.pilot_replay import OBSERVED_TAG_PREFIX
from tests.contracts.recorder_daemon_v3 import RecorderDaemon
from tests.contracts.recorder_v3 import RunDatabase, observe_template
from tests.contracts.recorder_v3_redact import SecretRegistry, capture_response_secrets, seed_from_run_home
from tests.contracts.recorder_v3_seeds import case_project_id
from tests.contracts.recorder_v3_support import send_mcp_rest
from tests.contracts.rules_seed import seed_agent_definitions, seed_step_instance
from tests.fixtures.hub_guard import check_derived_url, check_test_hub

class ReplayEvidence(httpx.HTTPTransport):
    def __init__(self, registry, fields):
        super().__init__(trust_env=False)
        self.registry = registry
        self.fields = fields
        self.exchange = {"status": None}
        self.seeded_read = None
        self.seeded_read_verified = False
        self.project_scope = None

    def handle_request(self, request):
        self.exchange = {"method": request.method, "path": request.url.path, "status": None}
        if self.project_scope is not None:
            requests, project_id = self.project_scope
            if (request.method, request.url.path) in requests:
                request.headers["x-gobby-project-id"] = project_id
        if self.seeded_read is not None and request.method == "POST":
            path, kind, project_id, database_url = self.seeded_read
            if request.url.path == path:
                database = PostgresHubDatabase(database_url)
                try:
                    record_id = path.split("/")[-2]
                    if kind == "restore":
                        memory = LocalMemoryManager(database).get_memory(record_id, visibility="hidden")
                        self.seeded_read_verified = memory.project_id == project_id
                    else:
                        dream = MemoryDreamStore(database).get_run(record_id)
                        self.seeded_read_verified = bool(
                            dream and str(dream["project_id"]) == project_id and dream["status"] == "completed"
                        )
                    if not self.seeded_read_verified:
                        raise RuntimeError("Production reader could not verify the seeded record")
                finally:
                    database.close()
        response = super().handle_request(request)
        self.exchange["status"] = response.status_code
        response.read()
        capture_response_secrets(self.registry, response, route=request.url.path, fields=self.fields)
        try:
            self.exchange["body"] = receipt_fields(response.json())
        except ValueError:
            self.exchange["body"] = "<non-JSON body>"
        return response

def receipt_fields(value):
    if isinstance(value, dict):
        fields = {}
        for key, item in value.items():
            label = key.lower().replace("-", "_")
            if label == "headers" or label == "authorization" or "cookie" in label:
                continue
            if label in http_corpus.SECRET_KEYS or label.endswith(("_token", "_key", "_secret")):
                fields[key] = http_corpus.SECRET
            else:
                fields[key] = receipt_fields(item)
        return fields
    if isinstance(value, list):
        return [receipt_fields(item) for item in value]
    return value

def receipt_value(document, pointer):
    document = receipt_fields(document)
    if pointer is not None:
        for part in pointer.split("/")[1:]:
            key = part.replace("~1", "/").replace("~0", "~")
            if isinstance(document, dict) and key in document:
                document = document[key]
            elif isinstance(document, list) and key.isdecimal() and int(key) < len(document):
                document = document[int(key)]
            else:
                return "<absent>"
    return document

def synthetic_tool_definitions(case):
    inline = bool(case.get("expected_inline_memory"))
    if case["kind"] != "mcp" and not inline:
        return {}
    if inline:
        fixture_agent = "synthetic-memory-rule-seat"
        allowed_tools = ["Read"]
        tools = ["gobby-memory:surface_memories"]
    else:
        fixture_agent = "synthetic-memory-seat"
        allowed_tools = ["mcp__gobby__call_tool"]
        invocation = case["invocation"]
        tools = [f"{invocation['server']}:{invocation['tool']}"]
    if case["name"] == "memory_mcp_retire_review_lesson_ok":
        tools.append("gobby-review-learning:record_review_lesson")
    definitions = {}
    for step in case.get("seed", []):
        principal = step.get("principal", {})
        if principal.get("agent") != fixture_agent:
            continue
        label = principal["label"]
        principal["agent"] = f"memory-replay-{case_project_id(case['name'])}-{label}"
        definitions[label] = {
            "name": principal["agent"],
            "body": {
                "surfaces": ["persona"],
                "prompts": {"persona": "Replay one isolated Memory contract case."},
                "workflows": {
                    "rules": ["memory-acceptance-probe"] if inline else [],
                    "rule_selectors": {},
                },
            },
            "step_workflow": {"steps": [{
                "name": "replay",
                "allowed_tools": allowed_tools,
                "allowed_mcp_tools": tools,
            }]},
        }
    return definitions

def install_tool_steps(database_url, definitions, principals):
    if not definitions:
        return
    database = PostgresHubDatabase(database_url)
    try:
        seed_agent_definitions(database, list(definitions.values()))
        for label, definition in definitions.items():
            seed_step_instance(
                database, {"agent": definition["name"], "current_step": "replay"},
                session_id=principals[label].session_id, definitions=[definition],
            )
    finally:
        database.close()

def missing_definition_outcome(run, exchange):
    body = exchange.get("body", {})
    with run.connect() as connection:
        (runs,) = connection.execute("SELECT count(*) FROM memory_dream_runs").fetchone()
    passed = (
        exchange.get("status") == 200 and isinstance(body, dict)
        and body.get("success") is False and body.get("error_code") == "TOOL_BLOCKED"
        and "[unresolved-agent-definition]" in str(body.get("error", "")) and runs == 0
    )
    return {"outcome": "passed" if passed else "missing_definition_not_blocked", "dream_runs": runs}

signal.alarm(1200)
url, ws_port, project, pid, *paths = sys.argv[1:]
home = Path(os.environ["GOBBY_HOME"])
database_url = os.environ["MEMORY_REPLAY_DATABASE_URL"]
base_url = os.environ["DATABASE_URL"]
derived = urlsplit(database_url)
base = urlsplit(base_url)
dbname = derived.path.lstrip("/")
check_test_hub(base_url, os.environ)
check_derived_url(database_url, dbname)
if derived.netloc != base.netloc or not dbname.startswith(
    (f"gobby_harness_{os.getppid()}_", f"gobby_test_{os.getppid()}_")
):
    raise RuntimeError("Memory replay requires a disposable database on the isolated hub")
# Keep the recorder's standard bootstrap path inside this fixture's run root.
recorder_home = home.parent / pilot_policy.HOME_NAME
recorder_home.mkdir()
(recorder_home / "bootstrap.yaml").symlink_to(home / "bootstrap.yaml")
run = RunDatabase(dbname, database_url, base_url)
daemon = RecorderDaemon(url, int(ws_port), home, Path(project), int(pid))
operator = {"Authorization": "Bearer " + os.environ["MEMORY_REPLAY_OPERATOR_KEY"]}
mcp_caller = os.environ.get("MEMORY_REPLAY_MCP_CALLER")
missing_definition = os.environ.get("MEMORY_REPLAY_MISSING_DEFINITION") == "1"
uses_recorder_stores = os.environ.get("MEMORY_REPLAY_RECORDER_STORES") == "1"
scratch = home / "memory-replay"
scratch.mkdir()
policy = pilot_policy.load_policy()
refusal_tables = (
    ("memories", ["id"]),
    ("memory_dream_runs", ["id"]),
    ("memory_dream_snapshots", ["id"]),
    ("memory_crossrefs", ["source_id", "target_id"]),
)
project_scoped_tools = {
    "create_memory", "delete_memory", "move_memory", "restore_memory", "update_memory",
    "promote_memory_to_global", "demote_memory_from_global", "restore_memories",
    "list_check_keys", "recall_review_context", "recall_review_lessons_by_class",
    "recall_review_lessons_for_files", "record_review_lesson", "retire_review_lesson",
    "densify_knowledge_graph_cooccurrence", "recluster_knowledge_graph_entities",
}
for path in paths:
    case = json.loads(Path(path).read_text())
    name = case["name"]
    foreign = case.get("foreign_memory")
    own_memory = case.get("own_memory")
    registry = SecretRegistry()
    seed_from_run_home(registry, run_home=home, database_url=database_url)
    evidence = ReplayEvidence(registry, policy["RESPONSE_SECRET_FIELDS"])
    if name in {"memory_restore_ok", "memory_dream_revert_ok"}:
        kind = "restore" if name == "memory_restore_ok" else "dream"
        evidence.seeded_read = (
            case["request"]["path"], kind, os.environ["MEMORY_REPLAY_SEED_PROJECT"], database_url
        )
    phase = "prepare_fixture"
    try:
        surface_id = case.get("surface_caller_memory_id")
        surface_principals = {}
        if surface_id:
            recall_log = home.parent / "logs" / "daemon.log"

            def recall_stages():
                # The workerless fixture logs JSON at debug, so each task recall leaves its stages.
                recalls = []
                for line in recall_log.read_text().splitlines():
                    entry = json.loads(line)
                    if entry.get("trigger") != "task":
                        continue
                    if entry["message"] == "surface_memories failed, returning no memories":
                        recalls.append("error")
                    elif entry["message"] == "memory recall":
                        searched = any(stage.startswith("search=") for stage in entry["stages"].split())
                        recalls.append("search" if searched else "no_search")
                return recalls

            before_recall = len(recall_stages())

        def prepare_callers(principals):
            install_tool_steps(database_url, definitions, principals)
            for label, definition in definitions.items():
                principal = principals[label]
                if principal.run_id is None:
                    continue
                with run.connect() as connection:
                    registered = connection.execute(
                        "UPDATE agent_runs SET agent_name = %s "
                        "WHERE id = %s AND child_session_id = %s AND agent_name IS NULL RETURNING id",
                        (definition["name"], principal.run_id, principal.session_id),
                    ).fetchone()
                    if registered is None:
                        raise RuntimeError("Replay agent run has no unnamed matching row")
            if surface_id:
                surface_caller = principals["caller"]
                surface_principals["caller"] = surface_caller
                with run.connect() as connection:
                    connection.execute(
                        "INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type) "
                        "VALUES (%s, %s, false, 'fact', %s, 'user')",
                        (surface_id, surface_caller.project_id, case["invocation"]["arguments"]["text"]),
                    )

        if not uses_recorder_stores:
            # Caller matrices share a database across otherwise independent recordings.
            with run.connect() as connection, connection.transaction():
                connection.execute("DELETE FROM memory_dream_snapshots")
                connection.execute("DELETE FROM memory_dream_runs")
                connection.execute("DELETE FROM memories")
        if uses_recorder_stores and name == "memory_mcp_backup_memories_ok":
            backup = project_backup_path(case_project_id(name), "memories.jsonl").resolve()
            if not backup.is_relative_to(home.resolve()):
                raise RuntimeError("Memory backup requires a disposable target")
        if uses_recorder_stores and name == "memory_mcp_restore_memories_ok":
            checkout = Path(project).resolve()
            case_checkout = (recorder_home / "projects" / name).resolve()
            daemon_cwd = Path(psutil.Process(int(pid)).cwd()).resolve()
            workerless = (home.resolve().parent / ".memory-no-worker-fixture").is_file()
            expected_cwd = home.resolve().parent if workerless else checkout
            if (checkout.parent != home.resolve().parent or
                (workerless and checkout != expected_cwd / "files") or
                daemon_cwd != expected_cwd or
                not case_checkout.is_relative_to(recorder_home.resolve()) or
                not all((root / ".gobby/memories.jsonl").resolve().is_relative_to(root)
                        for root in (checkout, case_checkout))):
                raise RuntimeError("Memory restore requires the disposable checkout")
        if foreign:
            with run.connect() as connection:
                connection.execute(
                    "INSERT INTO projects (id, name) VALUES (%s, 'foreign-memory-fixture') "
                    "ON CONFLICT (id) DO NOTHING",
                    (foreign["project_id"],),
                )
                connection.execute(
                    "INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type) "
                    "VALUES (%s, %s, false, 'fact', %s, 'user')",
                    (foreign["id"], foreign["project_id"], foreign["content"]),
                )
            if own_memory:
                if case["invocation"]["tool"] == "search_memories":
                    case["response"]["result"]["project_id"] = case_project_id(name)
                else:
                    case["response"]["result"]["memories"][0]["project_id"] = case_project_id(name)
        if marker := case.get("expected_inline_memory"):
            # The inline probe runs last. Publish its rule with the fixture just before it runs.
            rule = {
                "event": "before_tool",
                "effects": [{
                    "type": "mcp_call",
                    "server": "gobby-memory",
                    "tool": "surface_memories",
                    "arguments": {"trigger": "turn", "text": marker},
                    "inject_result": True,
                    "block_on_failure": True,
                }],
            }
            with run.connect() as connection, connection.transaction():
                connection.execute(
                    "INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type) "
                    "VALUES (gen_random_uuid(), %s, true, 'fact', %s, 'user')",
                    (os.environ["MEMORY_REPLAY_SEED_PROJECT"], marker),
                )
                connection.execute(
                    "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags) "
                    "VALUES (gen_random_uuid(), 'memory-acceptance-probe', 10, %s::jsonb, true, '[\"default\"]')",
                    (json.dumps(rule),),
                )
                advance_persistent_revision(connection, "rules")
        if mcp_caller and case["kind"] == "mcp":
            case["credential"] = mcp_caller
            if mcp_caller == "agent_run:caller":
                for seed in case["seed"]:
                    principal = seed.get("principal", {})
                    if principal.get("label") == "caller":
                        principal["kind"] = "agent_run"
                    step = seed.get("http")
                    if step is not None and step.get("credential") == "session:caller":
                        step["credential"] = mcp_caller
        if mcp_caller in {"api_key:minted", "cookie:caller"} and case["kind"] == "mcp":
            invocation = case["invocation"]
            tool = invocation["tool"]
            if name == f"memory_mcp_{tool}_ok" and tool in project_scoped_tools:
                # Replay the original session's project for both the call and its HTTP seeds.
                requests = {("POST", f"/api/mcp/{invocation['server']}/tools/{tool}")}
                requests.update(
                    (step["method"], step["path"])
                    for seed in case.get("seed", [])
                    if (step := seed.get("http")) is not None
                )
                evidence.project_scope = (requests, case_project_id(name))
            if tool == "review_task_memories":
                case["response"] = {
                    "success": False,
                    "error": "missing_session_identity",
                    "message": "review_task_memories requires the calling session identity.",
                }
            elif tool == "list_memories":
                case["response"]["result"].update(memories=[], count=0)
            elif tool == "search_memories":
                case["response"]["result"]["project_id"] = PERSONAL_PROJECT_ID
            elif tool == "memory_stats":
                case["response"]["result"]["stats"]["project_id"] = None
            elif name == "memory_mcp_create_memory_ok":
                # This replay replaces the recording session with an unbound operator.
                case["response"]["result"]["memory"]["created_by_agent"] = None
        definitions = {} if missing_definition else synthetic_tool_definitions(case)
        if mcp_caller == "agent_run:caller" and name == "memory_mcp_create_memory_ok":
            case["response"]["result"]["memory"]["created_by_agent"] = definitions["caller"]["name"]
        expected = case["response"]
        refused = (
            expected["status"] >= 400 if case["kind"] == "http" else expected["success"] is False
        )
        positive_search = own_memory and case["invocation"]["tool"] == "search_memories"
        check_no_write = refused or (bool(foreign) and not positive_search)
        if check_no_write:
            # Recorder snapshots follow seeding, so the assertions isolate request effects.
            case.setdefault("db_delta", []).extend(
                {"table": table, "key": key, "columns": "all", "order": "set",
                 "recorded": {"added": [], "removed": [], "changed": []}}
                for table, key in refusal_tables
            )
        phase = "observe_case"
        actual, tags = observe_template(
            run, daemon, case, operator=operator, scratch=scratch,
            after_pass_observation=policy["after_pass_observation"],
            response_secret_fields=policy["RESPONSE_SECRET_FIELDS"],
            registry=registry, transport=evidence,
            on_principals=prepare_callers,
        )
        phase = "compare_case"
        response = actual["response"]
        if missing_definition:
            result = missing_definition_outcome(run, evidence.exchange)
        elif surface_id:
            answer = response.get("result", {})
            reshow_after_injections = expected["result"]["reshow_after_injections"]
            if (response.get("success") is not True or answer.get("trigger") != "task"
                    or answer.get("count") != 1
                    or [memory["id"] for memory in answer.get("memories", [])] != [surface_id]
                    or answer.get("reshow_after_injections") != reshow_after_injections
                    or recall_stages()[before_recall:] != ["search"]):
                result = {"outcome": "session_surface_index_missing"}
            else:
                surface_caller = surface_principals["caller"]
                invocation = deepcopy(case["invocation"])
                invocation["arguments"]["session_id"] = surface_caller.session_id
                headers = {**operator, "X-Gobby-Project-Id": surface_caller.project_id}
                key_evidence = ReplayEvidence(registry, policy["RESPONSE_SECRET_FIELDS"])
                operator_path = f"/api/mcp/{invocation['server']}/tools/{invocation['tool']}"
                with httpx.Client(base_url=url, transport=key_evidence, timeout=20) as client:
                    client.post(operator_path, headers=headers, json=invocation["arguments"])
                key_reply = key_evidence.exchange["body"]
                stages = recall_stages()[before_recall:]
                passed = (key_evidence.exchange["status"] == 200
                          and isinstance(key_reply, dict)
                          and key_reply.get("success") is True
                          and key_reply.get("result") == answer
                          and stages == ["search", "search"])
                result = {"outcome": "passed"} if passed else {
                    "outcome": "api_key_named_session_surface_mismatch",
                    "operator_exchange": key_evidence.exchange,
                    "recall_stages": stages,
                }
        elif marker := case.get("expected_inline_memory"):
            text = response.get("body", {}).get("hookSpecificOutput", {}).get("additionalContext", "")
            passed = response["status"] == 200 and '<memory-index trigger="turn">' in text and marker in text
            result = {"outcome": "passed" if passed else "native_inline_memory_missing"}
        elif positive_search and response.get("success"):
            # This synthetic search seeds two identical texts and compares exact scoped IDs.
            # Scores include recency and ranking and are exercised by the frozen replay cases.
            answer = response["result"]
            with run.connect() as connection:
                foreign_row, = connection.execute(
                    "SELECT surfaced_count FROM memories WHERE id = %s", (foreign["id"],)
                ).fetchone()
            passed = (
                answer["project_id"] == case_project_id(name)
                and [memory["id"] for memory in answer["memories"]] == [own_memory]
                and foreign_row == 0
            )
            result = {"outcome": "passed" if passed else "foreign_project_search_mismatch"}
        else:
            observed = {
                field: [entry["recorded"] for entry in actual.get(field, [])]
                for field in ("db_delta", "side_effects")
            }
            verdict = http_corpus.classify_replay(case, response, {}, observed=observed)
            outcome = "passed" if verdict.outcome == http_corpus.PASSED else verdict.outcome
            result = {"outcome": outcome, "pointer": verdict.pointer}
            if verdict.pointer is not None:
                result["expected"] = receipt_value(case, verdict.pointer)
                result["observed"] = receipt_value(actual, verdict.pointer)
            expected_tags = sorted(tag for tag in case.get("tags", []) if tag.startswith(OBSERVED_TAG_PREFIX))
            if check_no_write and any(any(delta.values()) for delta in observed["db_delta"][-len(refusal_tables):]):
                result["outcome"] = "refusal_changed_memory_rows"
            elif sorted(tags) != expected_tags:
                result = {"outcome": "observation_tags_mismatch"}
            elif verdict.outcome != http_corpus.PASSED and (
                response.get("error") == "Memory tools are not active"
                or (name == "memory_generic_rest_list"
                    and response["body"].get("error") == "Memory tools are not active")
            ):
                result["outcome"] = "native_memory_inactive"
            elif (
                verdict.outcome != http_corpus.PASSED
                and case["kind"] == "http"
                and expected["status"] != 404
                and response["status"] == 404
                and response.get("body") == {"detail": "Not Found"}
            ):
                result["outcome"] = "unclaimed_memory_http"
        if (result["outcome"] == "passed" and mcp_caller == "api_key:minted"
                and name == "memory_mcp_densify_knowledge_graph_cooccurrence_ok"):
            with httpx.Client(base_url=url, timeout=20, trust_env=False) as client:
                projectless = send_mcp_rest(client, case["invocation"], operator=operator)
            if (projectless.get("success") is not True
                    or projectless.get("result", {}).get("project_id", "missing") is not None):
                result["outcome"] = "operator_projectless_densify_scope"
    except Exception as error:
        frames = traceback.extract_tb(error.__traceback__)
        seed = any(frame.name in {"seed_http", "send_seed_http"} for frame in frames)
        exchange = evidence.exchange
        request = case.get("request", {})
        expected_status = case["response"].get("status")
        expected_body = receipt_fields(case["response"])
        if seed:
            request = next((
                step["http"] for step in case.get("seed", [])
                if "http" in step and step["http"].get("path") == exchange.get("path")
                and step["http"].get("method") == exchange.get("method")
            ), {})
            expected_status = request.get("expected_status", request.get("status", [200, 201, 202]))
            expected_body = None
            if request.get("path", "").startswith("/api/mcp/"):
                expected_body = {"success": request.get("expect") != "tool_failure"}
        elif (invocation := case.get("invocation", {})).get("transport") == "rest":
            request = {"method": "POST", "path": f"/api/mcp/{invocation['server']}/tools/{invocation['tool']}"}
            expected_status = invocation.get("expected_status", 200)
        result = {
            "outcome": "recorder_error",
            "type": type(error).__name__,
            "step": "seed_http" if seed else phase,
            "expected": {"method": request.get("method"), "path": request.get("path"),
                         "status": expected_status, "response": expected_body},
            "trace": [
                f"{Path(frame.filename).name}:{frame.lineno} {frame.name}"
                for frame in frames
            ],
        }
        if missing_definition and isinstance(error, NormalizationError):
            result = missing_definition_outcome(run, exchange)
    finally:
        evidence.close()
    if result["outcome"] != "passed":
        result.setdefault("step", "compare_case")
        result["exchange"] = evidence.exchange
        if evidence.seeded_read is not None:
            result["seeded_read_verified"] = evidence.seeded_read_verified
        body = evidence.exchange.get("body")
        if (evidence.exchange.get("path") == "/api/memories/invalidate" and
            isinstance(body, dict) and "vectors_error" in body):
            result["vectors_error"] = body["vectors_error"]
        if (name in {"memory_embeddings_reindex_ok", "memory_mcp_reindex_embeddings_ok"} and
            isinstance(body, dict) and "error" in body):
            result["reindex_error"] = body["error"]
    result = registry.redact(http_corpus.redact_secrets(result))
    receipt = json.dumps({"name": name, **result})
    if registry.remaining_hits(receipt):
        receipt = json.dumps({"name": name, "outcome": "receipt_redaction_failed"})
    print("MEMORY_REPLAY " + receipt, flush=True)
"#;
const ADMISSION_CLASSES: &[(&str, &str)] = &[
    ("local_operator", "operator"),
    ("api_key", "api_key:minted"),
    ("cookie", "cookie:caller"),
    ("managed_cookie", "browser:caller"),
    ("own_session_token", "session:caller"),
    ("agent_token", "session:caller"),
    ("none", "none"),
];

const OWNED_ROWS: &[(&str, &[&str])] = &[
    (
        "MEM-1",
        &[
            "HTTP DELETE /api/memories/{memory_id}",
            "HTTP GET /api/memories",
            "HTTP GET /api/memories/search",
            "HTTP GET /api/memories/stats",
            "HTTP GET /api/memories/{memory_id}",
            "HTTP POST /api/memories",
            "HTTP POST /api/memories/{memory_id}/demote",
            "HTTP POST /api/memories/{memory_id}/move",
            "HTTP POST /api/memories/{memory_id}/promote",
            "HTTP POST /api/memories/{memory_id}/restore",
            "HTTP PUT /api/memories/{memory_id}",
            "MCP gobby-memory:backup_memories",
            "MCP gobby-memory:create_memory",
            "MCP gobby-memory:delete_memory",
            "MCP gobby-memory:demote_memory_from_global",
            "MCP gobby-memory:get_memory",
            "MCP gobby-memory:list_memories",
            "MCP gobby-memory:memory_stats",
            "MCP gobby-memory:move_memory",
            "MCP gobby-memory:promote_memory_to_global",
            "MCP gobby-memory:restore_memories",
            "MCP gobby-memory:restore_memory",
            "MCP gobby-memory:search_memories",
            "MCP gobby-memory:update_memory",
        ],
    ),
    (
        "MEM-2",
        &[
            "HTTP GET /api/memories/graph",
            "HTTP GET /api/memories/graph/counts",
            "HTTP GET /api/memories/graph/entities",
            "HTTP GET /api/memories/graph/entities/{entity_key}/neighbors",
            "HTTP GET /api/memories/graph/rebuild/status",
            "HTTP POST /api/memories/crossrefs/rebuild",
            "HTTP POST /api/memories/embeddings/reindex",
            "HTTP POST /api/memories/graph/clear",
            "HTTP POST /api/memories/graph/rebuild",
            "HTTP POST /api/memories/invalidate",
            "HTTP POST /api/memories/reconcile",
            "MCP gobby-memory:densify_knowledge_graph_cooccurrence",
            "MCP gobby-memory:get_related_memories",
            "MCP gobby-memory:rebuild_crossrefs",
            "MCP gobby-memory:rebuild_knowledge_graph",
            "MCP gobby-memory:recluster_knowledge_graph_entities",
            "MCP gobby-memory:reindex_embeddings",
            "MCP gobby-memory:search_knowledge_graph",
        ],
    ),
    (
        "MEM-3",
        &[
            "HTTP GET /memory/dream/{run_id}",
            "HTTP POST /memory/dream",
            "HTTP POST /memory/dream/{run_id}/revert",
            "MCP gobby-memory:memory_dream",
            "MCP gobby-memory:memory_dream_decisions",
            "MCP gobby-memory:memory_dream_revert",
            "MCP gobby-memory:memory_dream_status",
        ],
    ),
    (
        "MEM-4",
        &[
            "MCP gobby-memory:review_task_memories",
            "MCP gobby-memory:surface_memories",
            "MCP gobby-review-learning:list_check_keys",
            "MCP gobby-review-learning:recall_review_context",
            "MCP gobby-review-learning:recall_review_lessons_by_class",
            "MCP gobby-review-learning:recall_review_lessons_for_files",
            "MCP gobby-review-learning:record_review_lesson",
            "MCP gobby-review-learning:retire_review_lesson",
        ],
    ),
];

fn recorded_cases() -> Result<BTreeMap<String, Value>> {
    let mut cases = BTreeMap::new();
    for entry in fs::read_dir(CORPUS)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let success_case = name.starts_with("memory_") && name.ends_with("_ok.json");
        let named_success = matches!(
            name,
            "memory_mcp_review_task_memories_closed_by_caller.json"
                | "memory_mcp_surface_memories_turn_six_words.json"
        );
        if !success_case && !named_success {
            continue;
        }
        let case: Value = serde_json::from_reader(File::open(entry.path())?)
            .with_context(|| format!("parse memory contract case {name}"))?;
        if case["response"].is_null() {
            continue;
        }
        ensure!(
            case["name"].as_str() == name.strip_suffix(".json"),
            "memory case filename differs from its recorded name"
        );
        let key = case["ledger_key"]
            .as_str()
            .with_context(|| format!("memory contract case {name} needs a ledger key"))?
            .to_owned();
        ensure!(
            !cases.contains_key(&key),
            "more than one successful contract case for {key}"
        );
        cases.insert(key, case);
    }
    Ok(cases)
}

#[test]
fn cases_cover_the_memory_cutover_ledger() -> Result<()> {
    let mut covered = BTreeSet::new();
    for (owner, rows) in OWNED_ROWS {
        for row in *rows {
            assert!(covered.insert(*row), "duplicate {owner} case {row}");
        }
    }

    let memory: Value =
        serde_json::from_str(MEMORY_LEDGER).expect("parse memory and skills ledger");
    let remainder: Value = serde_json::from_str(REMAINDER_LEDGER).expect("parse remainder ledger");
    let expected: BTreeSet<_> = memory
        .as_object()
        .expect("memory and skills ledger rows")
        .keys()
        .chain(remainder.as_object().expect("remainder ledger rows").keys())
        .map(String::as_str)
        .filter(|row| {
            row.starts_with("MCP gobby-memory:")
                || row.starts_with("MCP gobby-review-learning:")
                || (row.starts_with("HTTP ")
                    && (row.contains(" /api/memories") || row.contains(" /memory/dream")))
        })
        .collect();
    assert_eq!(
        covered
            .iter()
            .filter(|row| row.starts_with("HTTP "))
            .count(),
        25
    );
    assert_eq!(
        covered.iter().filter(|row| row.starts_with("MCP ")).count(),
        32
    );
    assert_eq!(covered, expected);
    let cases = recorded_cases()?;
    assert_eq!(
        cases.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        covered
    );
    Ok(())
}

fn http_admission_cases() -> Result<BTreeMap<(String, &'static str), Value>> {
    let mut cases = BTreeMap::new();
    for entry in fs::read_dir(CORPUS)? {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(name) = filename.to_str().and_then(|name| {
            name.strip_prefix("memory_admission_")?
                .strip_suffix(".json")
        }) else {
            continue;
        };
        let case: Value = serde_json::from_reader(File::open(entry.path())?)
            .with_context(|| format!("parse memory admission case {name}"))?;
        let Some(row) = case["ledger_key"].as_str() else {
            continue;
        };
        let (class, _) = ADMISSION_CLASSES
            .iter()
            .find(|(suffix, credential)| {
                case["credential"] == *credential && name.ends_with(*suffix)
            })
            .with_context(|| format!("unknown memory caller class in {name}"))?;
        ensure!(
            cases.insert((row.to_owned(), *class), case).is_none(),
            "duplicate memory admission case {name}"
        );
    }
    Ok(cases)
}

#[test]
fn recorded_http_cases_cover_each_caller_class() -> Result<()> {
    let cases = http_admission_cases()?;
    let rows = OWNED_ROWS
        .iter()
        .flat_map(|(_, rows)| rows.iter())
        .filter(|row| row.starts_with("HTTP "));
    let expected: BTreeSet<_> = rows
        .flat_map(|row| {
            ADMISSION_CLASSES
                .iter()
                .map(move |(class, _)| ((*row).to_owned(), *class))
        })
        .collect();
    assert_eq!(cases.keys().cloned().collect::<BTreeSet<_>>(), expected);
    Ok(())
}

struct ReplayTarget<'a> {
    url: &'a str,
    ws_port: u16,
    project: &'a Path,
    pid: u32,
    home: &'a Path,
    database_url: &'a str,
    operator_key: &'a str,
}

#[derive(Clone, Copy)]
enum ReplayScope<'a> {
    Matrix(Option<&'a str>),
    Isolated(&'a str),
    DreamWithoutDefinition,
    RecorderGroup(&'a [String], Option<&'a str>),
    SyntheticProbes,
}

impl ReplayScope<'_> {
    fn cases(self) -> Result<Vec<Value>> {
        let mut all = recorded_cases()?;
        match self {
            Self::Isolated(_) | Self::DreamWithoutDefinition => {
                let name = if let Self::Isolated(name) = self {
                    name
                } else {
                    MCP_DREAM_START
                };
                all.into_values()
                    .find(|case| case["name"] == name)
                    .map(|case| vec![case])
                    .context("missing isolated Memory recording")
            }
            Self::Matrix(Some(_)) => Ok(all
                .into_values()
                .filter(|case| case["kind"] == "mcp")
                .collect()),
            Self::Matrix(None) => {
                all.retain(|_, case| {
                    let name = case["name"].as_str().unwrap_or_default();
                    ![HTTP_DREAM_START, MCP_DREAM_START, INVALIDATE].contains(&name)
                });
                Ok(all
                    .into_values()
                    .chain(http_admission_cases()?.into_values())
                    .collect())
            }
            Self::RecorderGroup(names, caller) => Ok(Self::Matrix(caller)
                .cases()?
                .into_iter()
                .filter(|case| {
                    case["name"]
                        .as_str()
                        .is_some_and(|name| names.iter().any(|selected| selected == name))
                })
                .collect()),
            Self::SyntheticProbes => Ok(Vec::new()),
        }
    }
}

fn write_project_boundary_cases(home: &Path) -> Result<Vec<PathBuf>> {
    let memory_id = "00000000-0000-4000-8000-0000000000bc";
    let content = "Private memory belonging to the foreign project fixture";
    [
        (
            "memory_admission_get_api_memories_own_session_token",
            "list_http",
        ),
        (
            "memory_admission_get_api_memories_search_own_session_token",
            "search_http",
        ),
        (
            "memory_admission_get_api_memories_memory_id_own_session_token",
            "get_http",
        ),
        (
            "memory_admission_delete_api_memories_memory_id_own_session_token",
            "delete_http",
        ),
        ("memory_mcp_list_memories_ok", "list_mcp"),
        ("memory_mcp_search_memories_ok", "search_mcp"),
        ("memory_mcp_get_memory_ok", "get_mcp"),
        ("memory_mcp_delete_memory_ok", "delete_mcp"),
    ]
    .into_iter()
    .map(|(fixture, check)| {
        let source = Path::new(CORPUS).join(format!("{fixture}.json"));
        let mut case: Value = serde_json::from_slice(&fs::read(source)?)?;
        let name = if check.ends_with("_http") {
            format!("memory_http_session_admission_{check}")
        } else {
            format!("memory_foreign_project_{check}")
        };
        case["name"] = json!(name);
        case["foreign_memory"] = json!({
            "id": memory_id, "project_id": FOREIGN_PROJECT, "content": content,
        });
        let seed = case["seed"]
            .as_array_mut()
            .context("the project boundary needs a seeded caller")?;
        seed.retain(|step| step.get("sql").is_none());
        if matches!(check, "list_mcp" | "search_mcp") {
            seed.push(json!({"sql": "memory_native_project_boundary.sql"}));
        }
        match check {
            "list_http" => case["request"]["query"]["project_id"] = json!(FOREIGN_PROJECT),
            "search_http" => case["request"]["query"]["q"] = json!(content),
            "get_http" | "delete_http" => {
                case["request"]["path"] = json!(format!("/api/memories/{memory_id}"));
            }
            "list_mcp" => {
                let own_id = "00000000-0000-4000-8000-0000000000bd";
                let memory = &mut case["response"]["result"]["memories"][0];
                memory["id"] = json!(own_id);
                memory["content"] = json!(content);
                case["own_memory"] = json!(own_id);
            }
            "search_mcp" => {
                case["invocation"]["arguments"]["query"] = json!(content);
                case["own_memory"] = json!("00000000-0000-4000-8000-0000000000be");
            }
            "get_mcp" | "delete_mcp" => {
                case["invocation"]["arguments"]["memory_id"] = json!(memory_id);
                case["response"] = json!({
                    "success": false,
                    "error": format!("Memory {memory_id} not found"),
                });
            }
            _ => unreachable!("unknown Memory project-boundary check"),
        }
        let path = home.join(format!("{name}.json"));
        fs::write(&path, serde_json::to_vec(&case)?)?;
        Ok(path)
    })
    .collect()
}

fn write_generic_rest_case(home: &Path) -> Result<PathBuf> {
    let name = "memory_generic_rest_list";
    let case = json!({
        "schema_version": 3,
        "name": name,
        "family": "memory",
        "kind": "http",
        "backend": "up",
        "credential": "operator",
        "request": {
            "method": "POST",
            "path": "/api/mcp/tools/call",
            "query": {},
            "headers": {},
            "body": {"server_name": "gobby-memory", "tool_name": "list_memories", "arguments": {}},
        },
        "response": {
            "status": 200,
            "headers": {"content-type": "application/json"},
            "body": {"success": true, "result": {"count": 0, "memories": []}},
        },
        "mask": [],
    });
    let path = home.join(format!("{name}.json"));
    fs::write(&path, serde_json::to_vec(&case)?)?;
    Ok(path)
}

fn replay_recorded_cases(
    target: ReplayTarget<'_>,
    scope: ReplayScope<'_>,
    workerless_probes: &[PathBuf],
) -> Result<Vec<Value>> {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let python = checkout_python(&repo);
    let mut case_names: BTreeSet<String> = scope
        .cases()?
        .into_iter()
        .map(|case| {
            case["name"]
                .as_str()
                .map(str::to_owned)
                .context("recorded memory case must have a name")
        })
        .collect::<Result<_>>()?;
    let corpus_names: Vec<_> = if let ReplayScope::RecorderGroup(names, _) = scope {
        ensure!(
            names.len() == case_names.len(),
            "incomplete Memory recorder group"
        );
        names.iter().collect()
    } else {
        let mut names: Vec<_> = case_names.iter().collect();
        names.sort_by_key(|name| {
            if name.contains("rebuild_status") {
                0
            } else if name.as_str() == MCP_DREAM_START {
                // Caller-specific matrices have one asynchronous case. Teardown follows it.
                2
            } else {
                1
            }
        });
        names
    };
    let paths_from_corpus: Vec<_> = corpus_names
        .iter()
        .map(|name| Path::new(CORPUS).join(format!("{name}.json")))
        .collect();
    let probe_paths = if matches!(
        scope,
        ReplayScope::Matrix(None) | ReplayScope::SyntheticProbes
    ) {
        let mut paths = vec![write_generic_rest_case(target.home)?];
        paths.extend(write_project_boundary_cases(target.home)?);
        paths
    } else {
        Vec::new()
    };
    for path in probe_paths.iter().chain(workerless_probes) {
        let name = path
            .file_stem()
            .and_then(|name| name.to_str())
            .context("memory probe case filename")?;
        ensure!(
            case_names.insert(name.to_owned()),
            "duplicate memory case {name}"
        );
    }
    let paths = probe_paths
        .into_iter()
        .chain(paths_from_corpus)
        .chain(workerless_probes.iter().cloned());
    let mut client = Command::new(python);
    client
        .current_dir(&repo)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("PYTHONPATH", repo.join("src"))
        .env("HOME", target.home)
        .env("GOBBY_HOME", target.home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("DATABASE_URL", std::env::var("DATABASE_URL")?)
        .env("MEMORY_REPLAY_DATABASE_URL", target.database_url)
        .env("MEMORY_REPLAY_SEED_PROJECT", SEED_PROJECT_ID)
        .env("MEMORY_REPLAY_OPERATOR_KEY", target.operator_key)
        .args(["-c", RECORD_CASES, target.url, &target.ws_port.to_string()])
        .arg(target.project)
        .arg(target.pid.to_string())
        .args(paths);
    if let ReplayScope::Matrix(Some(caller)) | ReplayScope::RecorderGroup(_, Some(caller)) = scope {
        client.env("MEMORY_REPLAY_MCP_CALLER", caller);
    }
    if matches!(scope, ReplayScope::DreamWithoutDefinition) {
        client.env("MEMORY_REPLAY_MISSING_DEFINITION", "1");
    }
    if matches!(scope, ReplayScope::RecorderGroup(..)) {
        client.env("MEMORY_REPLAY_RECORDER_STORES", "1");
    }
    let output = client
        .output()
        .context("launch the isolated memory contract client")?;
    ensure!(
        output.status.success(),
        "memory recorder exited: {}",
        output.status
    );
    let stdout = String::from_utf8(output.stdout)?;
    let mut seen = BTreeSet::new();
    let mut failures = Vec::new();
    for line in stdout
        .lines()
        .filter_map(|line| line.strip_prefix("MEMORY_REPLAY "))
    {
        let result: Value = serde_json::from_str(line).context("read a memory recorder receipt")?;
        let name = result["name"]
            .as_str()
            .context("memory recorder receipt name")?;
        ensure!(
            seen.insert(name.to_owned()),
            "duplicate memory recorder receipt {name}"
        );
        if result["outcome"] != "passed" {
            failures.push(result);
        }
    }
    ensure!(
        seen == case_names,
        "memory recorder did not exercise the selected cases"
    );
    Ok(failures)
}

pub(super) struct MemoryDependencies {
    runtime: tokio::runtime::Runtime,
    server: tokio::task::JoinHandle<()>,
    loopback: String,
    graph_name: String,
    graph_config: FalkorConfig,
    vectors: Arc<Mutex<MemoryCollection>>,
}

#[derive(Debug, Default)]
struct MemoryCollection {
    exists: bool,
    deletes: Vec<String>,
    point_deletes: Vec<(String, Value)>,
    puts: usize,
    unmatched: Vec<(String, String)>,
}

fn scoped_tool_delete(path: &str, body: &Value) -> Option<&'static str> {
    if path != "/collections/tool_embeddings/points/delete" {
        return None;
    }
    if let Some(source) = body
        .pointer("/filter/must/0/match/value")
        .and_then(Value::as_str)
    {
        return (Uuid::parse_str(source).is_ok()
            && *body
                == json!({"filter": {"must": [{"key": "source_id", "match": {"value": source}}]}}))
        .then_some("source ID filter");
    }
    if let Some(source) = body.pointer("/points/0").and_then(Value::as_str) {
        return (Uuid::parse_str(source).is_ok() && *body == json!({"points": [source]}))
            .then_some("legacy point ID");
    }
    let duplicates = body.pointer("/filter/should").and_then(Value::as_array)?;
    (!duplicates.is_empty()
        && *body == json!({"filter": {"should": duplicates}})
        && duplicates.iter().all(|entry| {
            let server = &entry["must"][0]["match"]["value"];
            let tool = &entry["must"][1]["match"]["value"];
            let id = &entry["must_not"][0]["has_id"][0];
            server.is_string()
                && tool.is_string()
                && id.as_str().is_some_and(|id| Uuid::parse_str(id).is_ok())
                && *entry
                    == json!({
                        "must": [
                            {"key": "server_id", "match": {"value": server}},
                            {"key": "tool_name", "match": {"value": tool}},
                        ],
                        "must_not": [{"has_id": [id]}],
                    })
        }))
    .then_some("duplicate tool filter")
}

impl MemoryDependencies {
    pub(super) fn verify_active_config(&self, database_url: &str, home: &Path) -> Result<()> {
        verify_active_memory_config(
            database_url,
            home,
            &[
                ("databases.qdrant.url", json!(self.loopback)),
                ("databases.falkordb.host", json!(self.graph_config.host)),
                ("databases.falkordb.port", json!(self.graph_config.port)),
                ("databases.falkordb.graph_name", json!(self.graph_name)),
            ],
        )?;
        Ok(())
    }

    pub(super) fn start() -> Result<Self> {
        let graph = isolated_falkor()?;
        let graph_config = FalkorConfig {
            host: graph.host,
            port: graph.port,
            password: Some(graph.password),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let (listener, address) = runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
            let address = listener.local_addr()?;
            Ok::<_, std::io::Error>((listener, address))
        })?;
        let vectors = Arc::new(Mutex::new(MemoryCollection {
            exists: true,
            ..MemoryCollection::default()
        }));
        let routes = dependency_routes(Arc::clone(&vectors));
        let server = runtime.spawn(async move {
            axum::serve(listener, routes)
                .await
                .expect("serve loopback memory dependencies");
        });
        Ok(Self {
            runtime,
            server,
            loopback: format!("http://{address}"),
            graph_name: unique_graph_name("memory_acceptance"),
            graph_config,
            vectors,
        })
    }

    pub(super) fn configure(&self, database_url: &str, home: &Path) -> Result<()> {
        let pool = Arc::new(Pool::build(
            database_url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-memory-acceptance-fixture".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let secrets = SecretStore::new(Arc::clone(&pool), home.to_owned());
        let password = self
            .graph_config
            .password
            .as_deref()
            .context("isolated graph password")?;
        let mut db = connect_readwrite_without_grant(database_url)?;
        let revision = db
            .query_one("SELECT revision FROM config_state WHERE id = true", &[])?
            .get(0);
        let values = json!({
            "databases.falkordb.host": self.graph_config.host,
            "databases.falkordb.port": self.graph_config.port,
            "databases.falkordb.graph_name": self.graph_name,
            "databases.falkordb.graph_search": true,
            "databases.qdrant.url": self.loopback,
            "ai.embeddings.api_base": format!("{}/v1", self.loopback),
            "ai.embeddings.model": "fixture-embedding",
            "ai.embeddings.dim": 3,
            "ai.generation.endpoints.fixture-graph.api_base": format!("{}/graph/v1", self.loopback),
            "ai.generation.endpoints.fixture-graph.model": "fixture-graph",
            "ai.generation.endpoints.fixture-graph.protocol": "openai-compatible",
            "ai.generation.endpoints.fixture-dream.api_base": format!("{}/dream/v1", self.loopback),
            "ai.generation.endpoints.fixture-dream.model": "fixture-dream",
            "ai.generation.endpoints.fixture-dream.protocol": "openai-compatible",
            "ai.generation.profile_defaults.feature_low": ["endpoint:fixture-graph/fixture-graph"],
            "memory.kg.candidates": ["endpoint:fixture-graph/fixture-graph"],
            "memory.dream.enabled": true,
            "memory.dream.candidates": ["endpoint:fixture-dream/fixture-dream"],
            // Replay checks fixed historical timestamps. Keep those rows through startup retention.
            "memory.dream.run_retention_days": 3650,
            "memory.dream.purge_delete_after_days": 3650,
            "memory_backup.enabled": true,
            "memory_backup.backup_path": home.join("memory-exports"),
        });
        let patch = ConfigPatch {
            values: serde_json::from_value::<BTreeMap<String, Value>>(values)?
                .into_iter()
                .map(|(path, value)| (path, gobby_core::json::Json::from(&value)))
                .collect(),
            unset: BTreeSet::new(),
            secrets: vec![(
                "databases.falkordb.password".to_owned(),
                SecretUpdate {
                    plaintext: password.to_owned(),
                    name: Some("memory_acceptance_graph".to_owned()),
                    category: "integration".to_owned(),
                    description: None,
                },
            )],
        };
        self.runtime.block_on(commit(
            &pool,
            &secrets,
            &ConfigWrite {
                patch: &patch,
                expected_revision: revision,
                source: "fixture",
                allow_internal: true,
                namespace: None,
            },
        ))?;
        Ok(())
    }
}

impl Drop for MemoryDependencies {
    fn drop(&mut self) {
        self.server.abort();
        if let Ok(mut graph) = GraphClient::from_config(&self.graph_config, &self.graph_name) {
            let _ = graph.delete_graph();
        }
    }
}

fn dependency_routes(vectors: Arc<Mutex<MemoryCollection>>) -> Router {
    Router::new()
        .route("/", get(|| async { Json(json!({"version": "1.13.0"})) }))
        .route("/readyz", get(|| async { "ready" }))
        .route(
            "/v1/embeddings",
            post(|Json(body): Json<Value>| async move {
                let count = body["input"].as_array().map_or(1, Vec::len);
                let items: Vec<_> = (0..count)
                    .map(|index| json!({"index": index, "embedding": [1.0, 0.0, 0.0]}))
                    .collect();
                Json(json!({"data": items}))
            }),
        )
        .route(
            "/graph/v1/chat/completions",
            post(|| async {
                Json(json!({"choices": [{"message": {"content": "{\"entities\":[]}"}}]}))
            }),
        )
        .route(
            "/dream/v1/chat/completions",
            post(|| async {
                Json(json!({"choices": [{"message": {"content": "{\"actions\":[]}"}}]}))
            }),
        )
        .route(
            "/collections",
            get(|| async { Json(json!({"status": "ok", "result": {"collections": []}})) }),
        )
        .route(
            "/aliases",
            get(|| async { Json(json!({"status": "ok", "result": {"aliases": []}, "time": 0.0})) }),
        )
        .route(
            "/collections/{collection}/exists",
            get(
                |State(vectors): State<Arc<Mutex<MemoryCollection>>>,
                 AxumPath(name): AxumPath<String>| async move {
                    let exists = name != MEMORY_COLLECTION
                        || vectors.lock().expect("collection state").exists;
                    Json(json!({"status": "ok", "result": {"exists": exists}}))
                },
            ),
        )
        .route(
            "/collections/{collection}",
            get(
                |State(vectors): State<Arc<Mutex<MemoryCollection>>>,
                 AxumPath(name): AxumPath<String>| async move {
                    if name == MEMORY_COLLECTION
                        && !vectors.lock().expect("collection state").exists
                    {
                        return (
                            StatusCode::NOT_FOUND,
                            Json(json!({"status": {"error": "collection missing"}})),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({"status": "ok", "result": {
                            "status": "green", "optimizer_status": "ok", "segments_count": 1,
                            "points_count": 0, "indexed_vectors_count": 0, "payload_schema": {},
                            "config": {
                                "params": {"vectors": {"size": 3, "distance": "Cosine"}},
                                "hnsw_config": {"m": 16, "ef_construct": 100, "full_scan_threshold": 10000},
                                "optimizer_config": {"default_segment_number": 1, "flush_interval_sec": 5},
                            },
                        }})),
                    )
                },
            )
            .put(
                |State(vectors): State<Arc<Mutex<MemoryCollection>>>,
                 AxumPath(name): AxumPath<String>| async move {
                    let mut vectors = vectors.lock().expect("collection state");
                    vectors.puts += 1;
                    if name == MEMORY_COLLECTION {
                        vectors.exists = true;
                    }
                    Json(json!({"status": "ok", "result": true}))
                },
            )
            .delete(
                |State(vectors): State<Arc<Mutex<MemoryCollection>>>,
                 AxumPath(name): AxumPath<String>| async move {
                    let mut vectors = vectors.lock().expect("collection state");
                    let expected = name == MEMORY_COLLECTION;
                    vectors.deletes.push(name);
                    if !expected {
                        return (
                            StatusCode::NOT_FOUND,
                            Json(json!({"status": {"error": "collection missing"}})),
                        );
                    }
                    vectors.exists = false;
                    (
                        StatusCode::OK,
                        Json(json!({"status": "ok", "result": true})),
                    )
                },
            ),
        )
        .route(
            "/collections/{collection}/points",
            post(|| async { Json(json!({"status": "ok", "result": []})) })
                .put(|State(vectors): State<Arc<Mutex<MemoryCollection>>>| async move {
                    vectors.lock().expect("collection state").puts += 1;
                    Json(json!({"status": "ok", "result": {"status": "completed"}}))
                }),
        )
        .route(
            "/collections/{collection}/points/search",
            post(|| async { Json(json!({"status": "ok", "result": []})) }),
        )
        .route(
            "/collections/{collection}/points/scroll",
            post(|| async {
                Json(json!({"status": "ok", "result": {"points": [], "next_page_offset": null}}))
            }),
        )
        .route(
            "/collections/{collection}/points/delete",
            post(
                |State(vectors): State<Arc<Mutex<MemoryCollection>>>,
                 uri: Uri,
                 Json(body): Json<Value>| async move {
                    vectors
                        .lock()
                        .expect("collection state")
                        .point_deletes
                        .push((uri.path().to_owned(), body));
                    Json(json!({"status": "ok", "result": {"status": "completed"}}))
                },
            ),
        )
        .fallback(
            |State(vectors): State<Arc<Mutex<MemoryCollection>>>, request: Request| async move {
                let mut vectors = vectors.lock().expect("collection state");
                vectors.unmatched.push((
                    request.method().to_string(),
                    request.uri().path().to_owned(),
                ));
                StatusCode::NOT_FOUND
            },
        )
        .with_state(vectors)
}

#[test]
fn no_worker_fixture_rejects_unsafe_homes_before_serving() -> Result<()> {
    let home = tempfile::tempdir()?;
    let other_home = tempfile::tempdir()?;
    // Even the regular serve fixture must stop at config parsing in this home.
    fs::write(home.path().join("bootstrap.yaml"), "[")?;
    fs::write(other_home.path().join("bootstrap.yaml"), "[")?;

    let fixture = crate::common::rust_serve();
    let mut unprotected = fixture_command(&fixture, home.path());
    unprotected.env_remove("GOBBY_TEST_PROTECT");
    let mut mismatched_home = fixture_command(&fixture, home.path());
    mismatched_home.env("GOBBY_HOME", other_home.path());
    let missing_marker = fixture_command(&fixture, home.path());

    for (mut command, diagnostic) in [
        (
            unprotected,
            "Memory no-worker fixture requires test protection",
        ),
        (
            mismatched_home,
            "Memory no-worker fixture home must match its working directory",
        ),
        (missing_marker, "missing Memory no-worker fixture marker"),
    ] {
        let output = command.arg("memory-no-worker").output()?;
        assert!(
            !output.status.success()
                && String::from_utf8_lossy(&output.stderr).contains(diagnostic),
            "the fixture must refuse before reading the bootstrap: {diagnostic}"
        );
    }
    Ok(())
}

struct NoWorker {
    child: Child,
    root: FixtureRoot,
}

impl NoWorker {
    fn start(
        database_url: &str,
        hub: bool,
        configure: impl FnOnce(&FixtureRoot) -> Result<()>,
    ) -> Result<Self> {
        let root = FixtureRoot::new(database_url);
        let bootstrap_path = root.bootstrap_path();
        let mut bootstrap: Value = serde_json::from_slice(&fs::read(&bootstrap_path)?)?;
        bootstrap["hub"] = json!(hub);
        bootstrap["front_door"]["routes"]["auth"] = json!("native");
        bootstrap["front_door"]["routes"]["hooks"] = json!("native");
        bootstrap["front_door"]["routes"]["memory"] = json!("native");
        fs::write(bootstrap_path, serde_json::to_vec(&bootstrap)?)?;
        fs::write(root.path().join("machine_id"), SEED_MACHINE_ID)?;
        let native_tools: Vec<_> = OWNED_ROWS
            .iter()
            .flat_map(|(_, rows)| rows.iter())
            .filter_map(|row| row.strip_prefix("MCP "))
            .collect();
        fs::write(
            root.path().join(".memory-no-worker-fixture"),
            serde_json::to_vec(&native_tools)?,
        )?;
        configure(&root)?;

        let mut command = fixture_command(&crate::common::rust_serve(), root.path());
        assert_fixture_isolation(&root, &command);
        let child = command
            .arg("memory-no-worker")
            .stdin(Stdio::null())
            .stdout(File::create(root.path().join("memory-serve.stdout"))?)
            .stderr(File::create(root.path().join("memory-serve.stderr"))?)
            .spawn()?;
        let mut serve = Self { child, root };
        serve.wait_ready()?;
        serve.assert_backend_off();
        Ok(serve)
    }

    fn wait_ready(&mut self) -> Result<()> {
        let deadline = Instant::now() + BOOT_TIMEOUT;
        let url = self.url("/api/admin/startup-progress");
        let probe = agent();
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                anyhow::bail!("memory serve child exited during boot: {status}");
            }
            if probe
                .get(&url)
                .timeout(Duration::from_millis(500))
                .call()
                .ok()
                .and_then(|response| {
                    serde_json::from_reader::<_, Value>(response.into_reader()).ok()
                })
                .is_some_and(|progress| progress["done"] == true)
            {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        anyhow::bail!("memory serve startup did not complete within {BOOT_TIMEOUT:?}");
    }

    fn wait_for_embedding_serving(
        &mut self,
        database_url: &str,
        boot_started: SystemTime,
    ) -> Result<()> {
        let machine = Uuid::parse_str(SEED_MACHINE_ID)?;
        let mut connection = connect_readwrite_without_grant(database_url)?;
        let deadline = Instant::now() + BOOT_TIMEOUT;
        // A fresh acknowledgement follows the startup rebuild. A completed switch is
        // acknowledged at its own revision, any other binding at the current one.
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                anyhow::bail!("memory serve child exited before embedding serving: {status}");
            }
            let ready: bool = connection
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM embedding_generation_acks ack \
                     JOIN config_state config ON config.id = true \
                     WHERE ack.daemon_instance_id = $1 AND ack.updated_at >= $2 \
                       AND ack.committed_revision = COALESCE( \
                           (SELECT (value::jsonb ->> 'committed_revision')::bigint \
                            FROM config_store WHERE key = 'ai.embeddings.completed_switch'), \
                           config.revision) \
                       AND ack.acknowledged \
                       AND ack.lease_expires_at > clock_timestamp())",
                    &[&machine, &boot_started],
                )?
                .get(0);
            if ready {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        anyhow::bail!("memory embedding serving did not complete within {BOOT_TIMEOUT:?}")
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.root.ports.http)
    }

    fn recorder_home(&self) -> Result<PathBuf> {
        // The recorder writes case checkouts beside its home. Give it an inner
        // directory so those checkouts and all credential files die with the fixture.
        let home = self.root.path().join("recorder-home");
        fs::create_dir(&home)?;
        for name in [
            "bootstrap.yaml",
            "machine_id",
            CAPABILITY_SIGNING_KEY_FILENAME,
        ] {
            fs::copy(self.root.path().join(name), home.join(name))?;
        }
        Ok(home)
    }

    fn assert_backend_off(&self) {
        assert!(!self.root.path().join("backend-started").exists());
        let backend = SocketAddr::from(([127, 0, 0, 1], self.root.ports.http_backend()));
        assert!(TcpStream::connect_timeout(&backend, Duration::from_millis(500)).is_err());
    }

    fn stop(mut self) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            let stderr = match fs::read(self.root.path().join("memory-serve.stderr")) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(error) => format!("could not read child stderr: {error}"),
            };
            anyhow::bail!("memory serve exited early: {status}\nstderr:\n{stderr}");
        }
        let result = Command::new("/bin/kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()?;
        ensure!(result.success(), "signal the memory serve child");
        let deadline = Instant::now() + STOP_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                ensure!(status.success(), "memory serve shutdown failed: {status}");
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        anyhow::bail!("memory serve did not shut down within {STOP_TIMEOUT:?}");
    }
}

impl Drop for NoWorker {
    fn drop(&mut self) {
        if self.child.try_wait().ok() == Some(None) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn seed_startup(database_url: &str) -> Result<()> {
    let mut db = connect_readwrite_without_grant(database_url)?;
    // Match the recorder's machine owner in tests/fixtures/postgres.py.
    let user = Uuid::parse_str("20000000-0000-4000-8000-000000000001")?;
    db.execute(
        "INSERT INTO users (id, email, name, password_hash) \
         VALUES ($1, 'test-user@gobby.local', 'Gobby Test User', 'fixture') \
         ON CONFLICT (id) DO NOTHING",
        &[&user],
    )?;
    db.execute(
        "INSERT INTO config_store (key, value) VALUES ('test_mode', 'true') \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        &[],
    )?;
    db.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'memory-fixture')
         ON CONFLICT (id) DO NOTHING",
        &[&SEED_PROJECT_ID],
    )?;
    Ok(())
}

pub(super) fn publish_memory_config(database_url: &str, home: &Path, project: &Path) -> Result<()> {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new(checkout_python(&repo))
        .current_dir(&repo)
        .env_clear()
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("DATABASE_URL", std::env::var("DATABASE_URL")?)
        .env("MEMORY_REPLAY_DATABASE_URL", database_url)
        .args(["-m", "tests.contracts.memory_acceptance_stores", "publish"])
        .arg(home)
        .arg(project)
        .stderr(Stdio::null())
        .output()
        .context("publish isolated Memory configuration")?;
    let receipt = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.success()
            && receipt
                .trim()
                .strip_prefix("ACTIVE ")
                .and_then(|revision| revision.parse::<u64>().ok())
                .is_some(),
        "Memory configuration publication failed: {}",
        RecorderStores::failure_line(&receipt),
    );
    Ok(())
}

fn verify_active_memory_config(
    database_url: &str,
    home: &Path,
    expected: &[(&str, Value)],
) -> Result<gobby_runtime::config::StateDocument> {
    let token = gobby_core::grant::deployment_token(home);
    let mut connection = connect_readwrite_without_grant(database_url)?;
    let row = connection
        .query_opt(
            "SELECT active.revision, active.state::text, durable.revision \
             FROM config_active_state active CROSS JOIN config_state durable \
             WHERE active.deployment_token = $1 AND durable.id = true",
            &[&token],
        )?
        .context("isolated Memory configuration was not published")?;
    let revision: i64 = row.get(0);
    let current_revision: i64 = row.get(2);
    ensure!(
        revision > 0,
        "the Memory configuration has no active revision"
    );
    ensure!(
        revision == current_revision,
        "the published Memory configuration is stale"
    );
    let document: gobby_runtime::config::StateDocument = serde_json::from_str(row.get(1))
        .map_err(|_| anyhow::anyhow!("the published Memory configuration is unreadable"))?;
    for (key, expected) in expected {
        assert_live_config_key(&document, key)?;
        ensure!(
            document.active_values.get(*key) == Some(expected),
            "the published Memory configuration does not match the fixture for {key}"
        );
    }
    eprintln!("Active Memory configuration revision {revision} verified");
    Ok(document)
}

fn assert_live_config_key(
    document: &gobby_runtime::config::StateDocument,
    key: &str,
) -> Result<()> {
    ensure!(
        !document
            .pending_restart_keys
            .iter()
            .any(|pending| pending == key)
            && !document.failed_live_keys.contains_key(key),
        "the published Memory configuration has not activated {key}"
    );
    Ok(())
}

fn write_inline_memory_case(home: &Path) -> Result<PathBuf> {
    let name = "memory_inline_injection";
    let case = json!({
        "schema_version": 3,
        "name": name,
        "family": "memory",
        "kind": "http",
        "backend": "up",
        "credential": "agent_run:seat",
        "seed": [{"project": {}}, {"principal": {
            "kind": "agent_run", "label": "seat", "agent": "synthetic-memory-rule-seat",
            "fixed_session": true,
        }}],
        "request": {
            "method": "POST",
            "path": "/api/hooks/execute",
            "query": {},
            "headers": {"X-Gobby-Envelope-Id": name},
            "body": {
                "schema_version": 1,
                "response_capability": "hook-response.v1",
                "enqueued_at": "2099-01-01T00:00:00Z",
                "critical": false,
                "hook_type": "pre-tool-use",
                "source": "claude",
                "input_data": {
                    "session_id": "memory_inline_injection/seat",
                    "machine_id": SEED_MACHINE_ID,
                    "cwd": "@checkout@",
                    "terminal_context": {"gobby_agent_run_id": "@run_id:seat@"},
                    "tool_name": "Read",
                    "tool_input": {"file_path": "@checkout@/synthetic.txt"},
                },
            },
        },
        "response": {"status": 200, "body": {}},
        "expected_inline_memory": INLINE_MEMORY,
    });
    let path = home.join(format!("{name}.json"));
    fs::write(&path, serde_json::to_vec(&case)?)?;
    Ok(path)
}

fn write_surface_caller_case(home: &Path) -> Result<PathBuf> {
    let name = "memory_surface_session_and_api_key";
    let mut case: Value = serde_json::from_slice(&fs::read(
        Path::new(CORPUS).join("memory_mcp_surface_memories_turn_six_words.json"),
    )?)?;
    case["name"] = json!(name);
    case["invocation"]["arguments"]["trigger"] = json!("task");
    case["invocation"]["arguments"]["text"] = json!("Obsidian capybara tuning mandolin sapphire");
    case["surface_caller_memory_id"] = json!(Uuid::new_v4());
    let path = home.join(format!("{name}.json"));
    fs::write(&path, serde_json::to_vec(&case)?)?;
    Ok(path)
}

fn reject_rest_transport_identity(serve: &NoWorker, database_url: &str) -> Result<()> {
    let arguments = json!({"content": UNAUTHORIZED_MEMORY, "rationale": "Synthetic test row"});
    let canonical = json!({
        "server_name": "gobby-memory",
        "tool_name": "create_memory",
        "arguments": arguments,
    });
    let client = agent();
    for (path, body) in [
        ("/api/mcp/tools/call", canonical),
        ("/api/mcp/gobby-memory/tools/create_memory", arguments),
    ] {
        let case = json!({
            "name": "memory_rest_mcp_headers_are_not_identity",
            "credential": "none",
            "request": {
                "method": "POST",
                "path": path,
                "query": {},
                "headers": {
                    "mcp-session-id": "foreign-transport-session",
                    "mcp-protocol-version": "2025-06-18",
                },
                "body": body,
            },
        });
        let answer = send_case(&client, &serve.url(""), &case, &Credentials::default())?;
        assert_eq!(
            answer["response"]["status"], 401,
            "REST authority at {path}"
        );
    }
    let mut db = connect_readwrite_without_grant(database_url)?;
    let effects = db.query_one(
        "SELECT count(*) FROM memories WHERE content = $1",
        &[&UNAUTHORIZED_MEMORY],
    )?;
    assert_eq!(effects.get::<_, i64>(0), 0, "unadmitted REST wrote memory");
    Ok(())
}

fn replay_without_worker(
    database_url: &str,
    serve: NoWorker,
    scope: ReplayScope<'_>,
    invalidate_vectors: Option<&Mutex<MemoryCollection>>,
) -> Result<Vec<Value>> {
    let key = read_hub_database_bootstrap_file(&serve.root.bootstrap_path())?
        .and_then(|bootstrap| bootstrap.api_key)
        .context("the isolated daemon must publish an operator API key")?;
    let home = serve.recorder_home()?;
    let probes = if matches!(scope, ReplayScope::SyntheticProbes) {
        reject_rest_transport_identity(&serve, database_url)?;
        vec![
            write_surface_caller_case(&home)?,
            write_inline_memory_case(&home)?,
        ]
    } else {
        Vec::new()
    };
    let before = invalidate_vectors.map(|vectors| {
        let vectors = vectors.lock().expect("collection state");
        (vectors.point_deletes.len(), vectors.puts)
    });
    let result = replay_recorded_cases(
        ReplayTarget {
            url: &serve.url(""),
            ws_port: serve.root.ports.websocket,
            project: &serve.root.files_home(),
            pid: serve.child.id(),
            home: &home,
            database_url,
            operator_key: &key,
        },
        scope,
        &probes,
    );
    let after = invalidate_vectors.map(|vectors| {
        vectors
            .lock()
            .expect("collection state")
            .point_deletes
            .len()
    });
    serve.assert_backend_off();
    serve.stop()?;
    if let (Some(vectors), Some((before, startup_puts)), Some(after), Ok(failures)) =
        (invalidate_vectors, before, after, &result)
    {
        let vectors = vectors.lock().expect("collection state");
        let (startup, remaining) = vectors.point_deletes.split_at(before);
        let (replay, shutdown) = remaining.split_at(after - before);
        let startup_selectors: Option<Vec<_>> = startup
            .iter()
            .map(|(path, body)| scoped_tool_delete(path, body))
            .collect();
        assert!(
            failures.is_empty(),
            "Native invalidate receipts: {failures:?}\nQdrant requests: {vectors:?}"
        );
        assert!(
            startup_selectors.is_some()
                && matches!(replay, [(path, body)] if path == "/collections/memories/points/delete" && *body == json!({"filter": {"must": []}}))
                && shutdown.is_empty()
                && vectors.puts == startup_puts
                && vectors.exists
                && vectors.deletes.is_empty()
                && vectors.unmatched.is_empty(),
            "Native invalidate must clear only memory points and preserve the collection: startup={startup:?}, replay={replay:?}, shutdown={shutdown:?}, extra puts={}, collection deletes={:?}, unmatched={:?}, exists={}",
            vectors.puts - startup_puts,
            vectors.deletes,
            vectors.unmatched,
            vectors.exists
        );
        eprintln!(
            "Native invalidate verified: startup tool delete selectors {:?}, one global memories point delete with {{\"must\":[]}}, no collection deletes or unmatched requests, collection preserved",
            startup_selectors.expect("classified startup requests")
        );
    }
    result
}

fn assert_workerless_replay(hub: bool, scope: ReplayScope<'_>) -> Result<()> {
    let failures = if let ReplayScope::Matrix(caller) = scope {
        replay_workerless_groups(hub, caller, None)?
    } else {
        let database =
            ready_database().context("Memory replay requires the isolated test database")?;
        let database_url = database.url();
        seed_startup(database_url)?;
        let dependencies = MemoryDependencies::start()?;
        let invalidate = matches!(scope, ReplayScope::Isolated(INVALIDATE));
        let boot_started = SystemTime::now();
        let mut serve = NoWorker::start(database_url, hub, |root| {
            dependencies.configure(database_url, root.path())?;
            publish_memory_config(database_url, root.path(), &root.files_home())?;
            dependencies.verify_active_config(database_url, root.path())
        })?;
        if invalidate
            && let Err(error) = serve.wait_for_embedding_serving(database_url, boot_started)
        {
            serve.stop()?;
            return Err(error);
        }
        replay_without_worker(
            database_url,
            serve,
            scope,
            invalidate.then_some(&*dependencies.vectors),
        )?
    };
    assert_workerless_receipts(&failures)
}

fn assert_workerless_receipts(failures: &[Value]) -> Result<()> {
    let mut counts = BTreeMap::new();
    for receipt in failures {
        let outcome = receipt["outcome"]
            .as_str()
            .context("memory receipt outcome")?;
        *counts.entry(outcome).or_insert(0) += 1;
    }
    assert!(
        failures.is_empty(),
        "Native memory outcomes: {counts:?}\nReceipts: {failures:?}"
    );
    Ok(())
}

const HUB_API_KEY_GROUPS: [&str; 4] = [
    "memory/mcp",
    "memory/mcp_global",
    "memory/mcp_reindex",
    "memory/mcp_stats",
];

fn replay_workerless_groups(
    hub: bool,
    caller: Option<&str>,
    only_group: Option<&str>,
) -> Result<Vec<Value>> {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let python = checkout_python(&repo);
    let mut groups = recorder_groups(ReplayScope::Matrix(caller))?;
    if let Some(selected) = only_group {
        let group_names: BTreeSet<_> = groups.iter().map(|(group, _)| group.as_str()).collect();
        let expected: BTreeSet<_> = HUB_API_KEY_GROUPS.into_iter().collect();
        ensure!(
            group_names == expected,
            "API-key rows must cover all recorder groups"
        );
        groups.retain(|(group, _)| group == selected);
        ensure!(
            groups.len() == 1,
            "missing API-key recorder group {selected}"
        );
    }
    let mut failures = Vec::new();
    for (group, names) in groups {
        let database =
            ready_database().context("Memory replay requires the isolated test database")?;
        let database_url = database.url();
        seed_startup(database_url)?;
        let scope = if names.is_empty() {
            ReplayScope::SyntheticProbes
        } else {
            ReplayScope::RecorderGroup(&names, caller)
        };
        let mut stores = None;
        let boot_started = SystemTime::now();
        let serve = NoWorker::start(database_url, hub, |root| {
            let fixture = RecorderStores::start(
                &python,
                &repo,
                database_url,
                root.path(),
                &root.files_home(),
                &group,
            )?;
            let verified = fixture.verify_active_config(database_url, root.path());
            stores = Some(fixture);
            verified
        });
        let result = serve.and_then(|mut serve| {
            if let Err(error) = serve.wait_for_embedding_serving(database_url, boot_started) {
                serve.stop()?;
                return Err(error);
            }
            replay_without_worker(database_url, serve, scope, None)
        });
        failures.extend(finish_recorder_group(&group, stores, result)?);
    }
    Ok(failures)
}

#[test]
fn workerless_hub_session() -> Result<()> {
    assert_workerless_replay(true, ReplayScope::Matrix(None))?;
    Ok(())
}

#[test]
fn workerless_hub_managed_agent() -> Result<()> {
    assert_workerless_replay(true, ReplayScope::Matrix(Some("agent_run:caller")))?;
    Ok(())
}

fn replay_hub_api_key_group(group: &str) -> Result<Vec<Value>> {
    replay_workerless_groups(true, Some("api_key:minted"), Some(group))
}

#[test]
fn workerless_hub_api_key_mcp() -> Result<()> {
    let failures = replay_hub_api_key_group("memory/mcp")?;
    assert_workerless_receipts(&failures)
}

#[test]
fn workerless_hub_api_key_mcp_global() -> Result<()> {
    let failures = replay_hub_api_key_group("memory/mcp_global")?;
    assert_workerless_receipts(&failures)
}

#[test]
fn workerless_hub_api_key_mcp_reindex() -> Result<()> {
    let failures = replay_hub_api_key_group("memory/mcp_reindex")?;
    assert_workerless_receipts(&failures)
}

#[test]
fn workerless_hub_api_key_mcp_stats() -> Result<()> {
    let failures = replay_hub_api_key_group("memory/mcp_stats")?;
    assert_workerless_receipts(&failures)
}

#[test]
fn workerless_hub_cookie() -> Result<()> {
    assert_workerless_replay(true, ReplayScope::Matrix(Some("cookie:caller")))?;
    Ok(())
}

#[test]
fn workerless_standalone_session() -> Result<()> {
    assert_workerless_replay(false, ReplayScope::Matrix(None))?;
    Ok(())
}

#[test]
fn workerless_standalone_managed_agent() -> Result<()> {
    assert_workerless_replay(false, ReplayScope::Matrix(Some("agent_run:caller")))?;
    Ok(())
}

#[test]
fn workerless_standalone_api_key() -> Result<()> {
    assert_workerless_replay(false, ReplayScope::Matrix(Some("api_key:minted")))?;
    Ok(())
}

#[test]
fn workerless_standalone_cookie() -> Result<()> {
    assert_workerless_replay(false, ReplayScope::Matrix(Some("cookie:caller")))?;
    Ok(())
}

#[test]
fn workerless_hub_http_dream_start() -> Result<()> {
    assert_workerless_replay(true, ReplayScope::Isolated(HTTP_DREAM_START))?;
    Ok(())
}

#[test]
fn workerless_hub_mcp_dream_start() -> Result<()> {
    assert_workerless_replay(true, ReplayScope::Isolated(MCP_DREAM_START))?;
    Ok(())
}

#[test]
fn workerless_hub_invalidate() -> Result<()> {
    assert_workerless_replay(true, ReplayScope::Isolated(INVALIDATE))?;
    Ok(())
}

#[test]
fn workerless_standalone_http_dream_start() -> Result<()> {
    assert_workerless_replay(false, ReplayScope::Isolated(HTTP_DREAM_START))?;
    Ok(())
}

#[test]
fn workerless_standalone_mcp_dream_start() -> Result<()> {
    assert_workerless_replay(false, ReplayScope::Isolated(MCP_DREAM_START))?;
    Ok(())
}

#[test]
fn workerless_standalone_invalidate() -> Result<()> {
    assert_workerless_replay(false, ReplayScope::Isolated(INVALIDATE))?;
    Ok(())
}

fn select_proxy_memory(home: &Path) -> Result<()> {
    let path = home.join("bootstrap.yaml");
    let text = fs::read_to_string(&path)?;
    let yaml = gobby_runtime::yaml::load(&text).context("parse the seeded fixture bootstrap")?;
    let mut bootstrap: Value = serde_json::from_str(&gobby_runtime::json::dumps(&yaml))?;
    bootstrap["front_door"]["routes"]["memory"] = json!("proxy");
    fs::write(path, serde_json::to_vec(&bootstrap)?)?;
    Ok(())
}

fn assert_proxy_replay(scope: ReplayScope<'_>) -> Result<()> {
    let dependencies = Arc::new(MemoryDependencies::start()?);
    let settings = Arc::clone(&dependencies);
    let gateway = GatewayHarness::start(HarnessOptions {
        native_mount: true,
        configure: Some(Box::new(move |context| {
            select_proxy_memory(context.home).map_err(|error| error.to_string())?;
            settings
                .configure(context.database_url, context.home)
                .map_err(|error| error.to_string())
        })),
        ..HarnessOptions::default()
    });
    if matches!(scope, ReplayScope::Isolated(HTTP_DREAM_START)) {
        let deadline = Instant::now() + BOOT_TIMEOUT;
        loop {
            let (status, health) = gateway.get("/api/health");
            let admission = &health["gdaemon"]["admission"];
            if admission["state"] == "open" {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "Proxy worker admission did not open within {BOOT_TIMEOUT:?}: HTTP {status}, admission {admission}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let (url, ws_port, home, project, pid) = gateway.replay_target();
    let result = replay_recorded_cases(
        ReplayTarget {
            url: &url,
            ws_port,
            project: &project,
            pid,
            home: &home,
            database_url: gateway.database_url(),
            operator_key: &gateway.operator_key(),
        },
        scope,
        &[],
    );
    gateway.teardown();
    let failures = result?;
    let vectors = dependencies.vectors.lock().expect("collection state");
    assert!(
        failures.is_empty(),
        "Proxy memory receipts: {failures:?}\nQdrant requests: {vectors:?}"
    );
    if matches!(scope, ReplayScope::Isolated(INVALIDATE)) {
        assert_eq!(
            vectors.deletes,
            [MEMORY_COLLECTION.to_owned()],
            "collection DELETE requests"
        );
    }
    Ok(())
}

fn recorder_groups(scope: ReplayScope<'_>) -> Result<Vec<(String, Vec<String>)>> {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let cases = scope.cases()?;
    let plan = Command::new(checkout_python(&repo))
        .current_dir(&repo)
        .args(["-m", "tests.contracts.memory_acceptance_stores", "plan"])
        .args(
            cases
                .iter()
                .map(|case| case["name"].as_str().expect("case name")),
        )
        .stderr(Stdio::null())
        .output()?;
    ensure!(plan.status.success(), "Memory recorder grouping failed");
    let mut groups: Vec<(String, Vec<String>)> = serde_json::from_slice(&plan.stdout)?;
    ensure!(
        groups.iter().map(|(_, names)| names.len()).sum::<usize>() == cases.len(),
        "Memory recorder groups do not cover the selected corpus"
    );
    // Synthetic caller probes seed foreign rows. Give them a separate database from
    // recorded rows whose results include whole-store counts and effects.
    if matches!(scope, ReplayScope::Matrix(None)) {
        groups.push(("memory".into(), Vec::new()));
    }
    Ok(groups)
}

#[test]
fn proxy_recorded_memory_rows() -> Result<()> {
    let groups = recorder_groups(ReplayScope::Matrix(None))?;
    let mut failures = Vec::new();
    for (group, names) in &groups {
        let stores = Arc::new(Mutex::new(None));
        let configured = Arc::clone(&stores);
        let group_name = group.clone();
        let gateway = GatewayHarness::try_start_with_native_tools(
            HarnessOptions {
                native_mount: true,
                configure: Some(Box::new(move |context| {
                    select_proxy_memory(context.home).map_err(|error| error.to_string())?;
                    let fixture = RecorderStores::start_gateway(context, &group_name)
                        .map_err(|error| error.to_string())?;
                    *configured.lock().expect("Memory recorder stores") = Some(fixture);
                    Ok(())
                })),
                ..HarnessOptions::default()
            },
            &[],
        );
        let result = gateway.map_err(anyhow::Error::from).and_then(|gateway| {
            let (url, ws_port, home, project, pid) = gateway.replay_target();
            let result = replay_recorded_cases(
                ReplayTarget {
                    url: &url,
                    ws_port,
                    project: &project,
                    pid,
                    home: &home,
                    database_url: gateway.database_url(),
                    operator_key: &gateway.operator_key(),
                },
                if names.is_empty() {
                    ReplayScope::SyntheticProbes
                } else {
                    ReplayScope::RecorderGroup(names, None)
                },
                &[],
            );
            gateway.teardown();
            result
        });
        let stores = stores.lock().expect("Memory recorder stores").take();
        failures.extend(finish_recorder_group(group, stores, result)?);
    }
    assert!(failures.is_empty(), "Proxy memory receipts: {failures:?}");
    Ok(())
}

fn finish_recorder_group(
    group: &str,
    stores: Option<RecorderStores>,
    result: Result<Vec<Value>>,
) -> Result<Vec<Value>> {
    let cleanup = stores.map(RecorderStores::finish).transpose();
    match (result, cleanup) {
        (Ok(receipts), Ok(_)) => Ok(receipts),
        (Ok(receipts), Err(cleanup)) => anyhow::bail!(
            "clean Memory recorder group {group}: {cleanup:#}\nReplay receipts: {receipts:?}"
        ),
        (Err(run), Ok(_)) => Err(run).context(format!("run Memory recorder group {group}")),
        (Err(run), Err(cleanup)) => anyhow::bail!(
            "run Memory recorder group {group}: {run:#}\nCleanup failure: {cleanup:#}"
        ),
    }
}

struct RecorderStores {
    child: Child,
    output: BufReader<ChildStdout>,
    run_token: String,
}

impl RecorderStores {
    fn start_gateway(context: &SeedContext<'_>, group: &str) -> Result<Self> {
        Self::start(
            context.python,
            context.repo_root,
            context.database_url,
            context.home,
            context.project_dir,
            group,
        )
    }

    fn start(
        python: &Path,
        repo: &Path,
        database_url: &str,
        home: &Path,
        project: &Path,
        group: &str,
    ) -> Result<Self> {
        let mut command = Command::new(python);
        command
            .current_dir(repo)
            .env_clear()
            .env("HOME", home)
            .env("GOBBY_HOME", home)
            .env("GOBBY_TEST_PROTECT", "1")
            .env("DATABASE_URL", std::env::var("DATABASE_URL")?)
            .env("MEMORY_REPLAY_DATABASE_URL", database_url)
            .args([
                "-m",
                "tests.contracts.memory_acceptance_stores",
                "serve",
                group,
            ])
            .arg(home)
            .arg(project)
            .arg(SEED_MACHINE_ID)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(password) = std::env::var_os("GOBBY_TEST_FALKOR_PASSWORD") {
            command.env("GOBBY_TEST_FALKOR_PASSWORD", password);
        }
        let mut child = command.spawn().context("start Memory recorder stores")?;
        let output = BufReader::new(child.stdout.take().expect("recorder stdout"));
        let mut fixture = Self {
            child,
            output,
            run_token: String::new(),
        };
        let mut identity = String::new();
        fixture.output.read_line(&mut identity)?;
        let token = identity.trim().strip_prefix("TOKEN run_");
        ensure!(
            token.is_some_and(
                |token| token.len() == 12 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
            ),
            "Memory recorder stores did not identify their run: {}",
            Self::failure_line(&identity),
        );
        fixture.run_token = identity.trim().trim_start_matches("TOKEN ").to_owned();
        eprintln!("Memory recorder group {group}: {}", identity.trim());
        let mut ready = String::new();
        fixture.output.read_line(&mut ready)?;
        ensure!(
            ready.trim() == "READY",
            "Memory recorder stores did not start: {}",
            Self::failure_line(&ready),
        );
        Ok(fixture)
    }

    fn verify_active_config(&self, database_url: &str, home: &Path) -> Result<()> {
        use gobby_core::embedding_generation::{CollectionNameResolver, ProjectionSourceKind};

        let token = &self.run_token;
        let document = verify_active_memory_config(
            database_url,
            home,
            &[
                ("databases.qdrant.url", json!("http://127.0.0.1:26333")),
                (
                    "databases.qdrant.collection_prefix",
                    json!(format!("code_symbols_{token}_")),
                ),
                ("databases.falkordb.host", json!("127.0.0.1")),
                ("databases.falkordb.port", json!(26379)),
                (
                    "databases.falkordb.graph_name",
                    json!(format!("corpus_kg_{token}")),
                ),
            ],
        )?;
        const KEY: &str = "ai.embeddings.completed_switch";
        assert_live_config_key(&document, KEY)?;
        let names = CollectionNameResolver::for_run(&format!("corpus_{token}"))?;
        let expected = json!({
            "memories": names.physical_names[&ProjectionSourceKind::Memory],
            "tool_embeddings": names.physical_names[&ProjectionSourceKind::Tool],
        });
        ensure!(
            document
                .active_values
                .get(KEY)
                .and_then(|value| value.get("physical_names"))
                == Some(&expected),
            "the published Memory configuration does not match the fixture for {KEY}.physical_names"
        );
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.child.stdin.take();
        let mut receipt = String::new();
        self.output.read_line(&mut receipt)?;
        let clean =
            "CLEAN run-owned Qdrant inventory before=0 after=0; run graph removed if present";
        ensure!(
            self.child.wait()?.success() && receipt.trim() == clean,
            "Memory recorder stores did not report successful cleanup: {}",
            Self::failure_line(&receipt),
        );
        eprintln!("{clean}");
        Ok(())
    }

    fn failure_line(line: &str) -> &str {
        let line = line.trim();
        if line.is_empty() {
            return "<no receipt>";
        }
        match line.strip_prefix("ERROR ") {
            Some(class)
                if !class.is_empty()
                    && class
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') =>
            {
                line
            }
            _ => "<unexpected receipt>",
        }
    }
}

impl Drop for RecorderStores {
    fn drop(&mut self) {
        // EOF leaves cleanup in the fixture even when the serving harness unwinds.
        self.child.stdin.take();
        let _ = self.child.wait();
    }
}

#[test]
fn proxy_http_dream_start() -> Result<()> {
    assert_proxy_replay(ReplayScope::Isolated(HTTP_DREAM_START))?;
    Ok(())
}

#[test]
fn proxy_mcp_dream_start() -> Result<()> {
    assert_proxy_replay(ReplayScope::DreamWithoutDefinition)?;
    assert_proxy_replay(ReplayScope::Isolated(MCP_DREAM_START))
}

#[test]
fn proxy_invalidate() -> Result<()> {
    assert_proxy_replay(ReplayScope::Isolated(INVALIDATE))?;
    Ok(())
}

#[tokio::test]
async fn node_keeps_relaying_memory_to_its_hub() -> Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let hub = Router::new().fallback(|request: Request| async move {
        axum::Json(json!({
            "answer_from": "isolated-hub",
            "method": request.method().as_str(),
            "path": request.uri().path(),
        }))
    });
    let server = tokio::spawn(async move { axum::serve(listener, hub).await });
    let bootstrap = parse_hub_database_bootstrap(&format!(
        "datastore_mode: remote\nhub_daemon_url: http://{address}\napi_key: memory-node-fixture\n\
         front_door:\n  enabled: true\n  routes:\n    memory: native\n"
    ))?
    .context("memory node bootstrap")?;
    let home = tempfile::tempdir()?;
    let (node, _claim) =
        NodeServices::prepare(&bootstrap, &home.path().join("bootstrap.yaml"), home.path())?
            .context("isolated memory node owner")?;
    let front_door = FrontDoor::node(node, false);
    for (row, case) in recorded_cases()? {
        let (method, path) = if row.starts_with("HTTP ") {
            (
                case["request"]["method"].as_str().context("HTTP method")?,
                case["request"]["path"]
                    .as_str()
                    .context("HTTP memory path")?
                    .to_owned(),
            )
        } else {
            let invocation = &case["invocation"];
            let server = invocation["server"].as_str().context("MCP server")?;
            let tool = invocation["tool"].as_str().context("MCP tool")?;
            ("POST", format!("/api/mcp/{server}/tools/{tool}"))
        };
        let request = Request::builder()
            .method(method)
            .uri(path.as_str())
            .body(Body::empty())?;
        let response = front_door.handle(request, address, false).await;
        assert_eq!(response.status().as_u16(), 200, "node relay for {row}");
        let answer: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(
            answer,
            json!({"answer_from": "isolated-hub", "method": method, "path": path}),
            "node relay for {row}"
        );
    }
    server.abort();
    Ok(())
}
