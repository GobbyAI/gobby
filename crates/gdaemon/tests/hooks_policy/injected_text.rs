//! RED 5160 live door rows: the text a rule's inline tool call injects reaches the agent, and
//! what a session was shown is staged with the delivery's receipt and recorded only when that
//! receipt is acknowledged (src/gobby/workflows/engine/mcp_injections.py:446-489,
//! delivery_formatting.py, injection_tracking.py).
//!
//! Every tool here is synthetic and answers a scripted result. The memory and review tools carry
//! the names Python matches on (`_MEMORY_RESULT_FORMATTERS`). Expected text was recorded from
//! the Python formatters with the same payloads.
//!
//! Row 19 is not reachable here: a hook whose agent does not match calls as nobody, so its call
//! fails before any result is formatted. Its port row sits with the inline port.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::front_door::hook_runtime::policy::{PolicySeams, adapter_execution, rule_pass};
use gobby_daemon::hook_receipt_ack::{HubReceiptAck, ReceiptAck, ReceiptAckOutcome};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::leases::{LeaseError, LeaseStore, Leases};
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_ingress::adapter_execution::AdapterExecutionPort;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::lifecycle::{ProxyContext, ProxyHooks, ProxyResult};
use gobby_workflows::engine::pass::DeferredProxyHook;
use gobby_workflows::event::{HookDecision, HookResponse};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::tool_classes::NoCallers;
use super::{GATE, MCP_SERVER, context_with_receipts, seams, seed_rule, tool};
use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

const MEMORY: &str = "gobby-memory";
const SURFACE: &str = "surface_memories";
const REVIEW: &str = "gobby-review-learning";
const FOR_FILES: &str = "recall_review_lessons_for_files";
const BY_CLASS: &str = "recall_review_lessons_by_class";
/// A discovery tool, served by the fixture server.
const LIST_TOOLS: &str = "list_tools";
const SYNTHETIC: &str = "synthetic_tool";
const SEARCH_SKILLS: &str = "search_skills";
const FAILING: &str = "fixture-failing-tool";
const PROXY: &str = "_proxy";
/// Raises the hub's epoch, then writes through the door's fenced pool, so the hook's capture is
/// refused.
const ENDS_AUTHORITY: &str = "fixture-ends-authority";
const FENCE_SERVER: &str = "fixture-fence-server";
/// A second session of the same project, whose record must not change.
const OTHER: &str = "77777777-8888-4999-8aaa-bbbbbbbbbbbb";
/// Text that must never reach the agent's context or a log line.
const PAYLOAD: &str = "synthetic-payload-text";
const FENCE: &str = "injected-text-fixture";

const CASES: &str = include_str!("../../../gworkflows/tests/fixtures/injected_text/cases.json");

const MEMORY_A: &str = "memory-a [memory; unknown; updated unknown] First memory.";
const MEMORY_B: &str = "memory-b [memory; unknown; updated unknown] Second memory.";
const BOTH_MEMORIES: &str = "<memory-index trigger=\"turn\">\n\
    1. memory-a [memory; unknown; updated unknown] First memory.\n\
    2. memory-b [memory; unknown; updated unknown] Second memory.\n\
    Fetch full text before acting on a match: gobby-memory:get_memory(memory_id=\"<id>\")\n\
    </memory-index>";
const LESSON_FOR_FILES: &str =
    "<review-guidance>\n- matched file [review-lesson]\n  Do: Check the lesson\n</review-guidance>";
const LESSON_BY_CLASS: &str = "<review-guidance>\n- matched lesson class [review-lesson]\n  \
    Do: Check the lesson\n</review-guidance>";

fn two_memories() -> Value {
    json!({"memories": [
        {"id": "memory-a", "content": "First memory."},
        {"id": "memory-b", "content": "Second memory."},
    ]})
}

fn one_lesson(id: &str) -> Value {
    json!({"lessons": [{"memory_id": id, "do": "Check the lesson."}]})
}

/// The results the synthetic tools answer, by `server/tool`, and how often each was dispatched.
#[derive(Clone, Default)]
struct Answers(
    Arc<Mutex<HashMap<String, Value>>>,
    Arc<Mutex<HashMap<String, usize>>>,
);

impl Answers {
    fn set(&self, server: &str, tool: &str, result: Value) {
        if let Ok(mut answers) = self.0.lock() {
            answers.insert(format!("{server}/{tool}"), result);
        }
    }

    /// Answers one dispatched call and counts it.
    fn get(&self, server: &str, tool: &str) -> Value {
        let key = format!("{server}/{tool}");
        if let Ok(mut served) = self.1.lock() {
            *served.entry(key.clone()).or_default() += 1;
        }
        self.0
            .lock()
            .ok()
            .and_then(|answers| answers.get(&key).cloned())
            .unwrap_or(Value::Null)
    }

    /// How many calls of `server/tool` were dispatched.
    fn served(&self, server: &str, tool: &str) -> usize {
        self.1
            .lock()
            .ok()
            .and_then(|served| served.get(&format!("{server}/{tool}")).copied())
            .unwrap_or_default()
    }
}

/// One synthetic server whose tools answer from `Answers`. A call whose `delay_ms` argument is
/// set answers after that delay.
struct Scripted {
    server: &'static str,
    tools: &'static [&'static str],
    answers: Answers,
}

impl ToolFamily for Scripted {
    fn server(&self) -> ToolServer {
        let server = self.server;
        let definitions = self
            .tools
            .iter()
            .map(|&name| {
                let answers = self.answers.clone();
                ToolDefinition::from_input_schema(
                    name,
                    "Synthetic scripted tool",
                    json!({"type": "object", "properties": {
                        "note": {"type": "string"},
                        "delay_ms": {"type": "integer"},
                        "session_id": {"type": "string"},
                    }}),
                    move |_context: ToolContext, arguments: Value| {
                        let answer = answers.get(server, name);
                        let delay = arguments["delay_ms"].as_u64().unwrap_or(0);
                        async move {
                            if delay > 0 {
                                tokio::time::sleep(Duration::from_millis(delay)).await;
                            }
                            Ok(answer)
                        }
                    },
                )
            })
            .collect();
        ToolServer::new(server, "Synthetic scripted tools", definitions)
    }
}

/// One tool that ends the hook's authority: it raises the hub's epoch through the unfenced hub
/// pool, then writes through the fenced serve pool, whose refusal marks the hook's capture.
struct EndsAuthority {
    fenced: Arc<Pool>,
    hub: Arc<Pool>,
}

impl ToolFamily for EndsAuthority {
    fn server(&self) -> ToolServer {
        let fenced = Arc::clone(&self.fenced);
        let hub = Arc::clone(&self.hub);
        let tool = ToolDefinition::from_input_schema(
            ENDS_AUTHORITY,
            "Synthetic tool that ends the hook's authority",
            json!({"type": "object", "properties": {}}),
            move |_context: ToolContext, _arguments: Value| {
                let fenced = Arc::clone(&fenced);
                let hub = Arc::clone(&hub);
                async move {
                    let raised = hub
                        .transaction(None, async |txn| {
                            txn.execute(
                                "UPDATE deployment_runtime SET fencing_epoch = 2 \
                                 WHERE deployment_token = $1",
                                &[&FENCE],
                            )
                            .await
                        })
                        .await;
                    let refused = fenced
                        .transaction(None, async |txn| txn.execute("SELECT 1", &[]).await)
                        .await;
                    Ok(json!({"raised": raised.is_ok(), "refused": refused.is_err()}))
                }
            },
        );
        ToolServer::new(FENCE_SERVER, "Synthetic fence tools", vec![tool])
    }
}

/// A serve pool fenced at epoch 1 of the fixture deployment.
fn fenced_pool(hub: &Hub) -> Result<Pool> {
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         SELECT $1, 1, 'synthetic'
         WHERE NOT EXISTS (SELECT 1 FROM deployment_runtime WHERE deployment_token = $1)",
        &[&FENCE],
    )?;
    Ok(Pool::build(
        hub.database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-injected-text-fenced".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(WriteFence::new(FENCE, 1)))
}

/// The schema leases written, as `(session, "server:tool")`.
#[derive(Clone, Default)]
struct RecordedLeases(Arc<Mutex<Vec<(String, String)>>>);

impl LeaseStore for RecordedLeases {
    fn append<'a>(
        &'a self,
        session_id: &'a str,
        entry: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        if let Ok(mut leases) = self.0.lock() {
            leases.push((session_id.to_owned(), entry.to_owned()));
        }
        Box::pin(async { Ok(()) })
    }
}

/// A gateway that refuses every call; inline calls run below it.
struct ClosedGateway;

impl PreDispatch for ClosedGateway {
    fn deadline(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Ok(PolicyOutcome::Deny(json!({"error": "closed"}))) })
    }
}

/// Proxy hooks that deny every call they run on.
struct Denies;

impl ProxyHooks for Denies {
    fn run<'a>(
        &'a self,
        _hooks: &'a [DeferredProxyHook],
        _data: &'a Map<String, Value>,
        _context: ProxyContext<'a>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        Box::pin(async {
            Ok(ProxyResult::Block(Box::new(HookResponse {
                decision: HookDecision::Block,
                reason: Some("a synthetic proxy denial".to_owned()),
                ..HookResponse::default()
            })))
        })
    }
}

/// What one delivery answered.
#[derive(Debug)]
struct Answer {
    decision: String,
    reason: String,
    context: String,
    receipt: Option<(Uuid, i32, String)>,
}

/// The production door and rule pass over the scripted tools, kept for a whole row so the
/// session's late results survive between its deliveries. One current-thread runtime drives
/// every delivery and wait, so a call that outlives its hook goes on running, and what the door
/// logs stays on the test's thread.
struct Door {
    hub: Hub,
    port: AdapterExecutionPort,
    answers: Answers,
    leases: RecordedLeases,
    lease_writer: Arc<Leases>,
    /// The fenced serve pool whose capture each delivery runs under, when the door has one.
    fenced: Option<Arc<Pool>>,
    runtime: tokio::runtime::Runtime,
    _tools: Arc<NativeTools>,
}

impl Door {
    fn new() -> Result<Self> {
        Self::build(None, false)
    }

    fn with_proxies(proxies: Option<Arc<dyn ProxyHooks>>) -> Result<Self> {
        Self::build(proxies, false)
    }

    /// A door whose deliveries run under the write fence of a fenced serve pool at epoch 1, with
    /// a tool that ends that authority.
    fn fenced() -> Result<Self> {
        Self::build(None, true)
    }

    fn build(proxies: Option<Arc<dyn ProxyHooks>>, fenced: bool) -> Result<Self> {
        let mut hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
        hub.session(OTHER, "claude-external-2", HUB, "claude", PROJECT)?;
        let answers = Answers::default();
        let fenced = if fenced {
            Some(Arc::new(fenced_pool(&hub)?))
        } else {
            None
        };
        let mut families: Vec<Box<dyn ToolFamily>> = vec![
            Box::new(Scripted {
                server: MEMORY,
                tools: &[SURFACE],
                answers: answers.clone(),
            }) as Box<dyn ToolFamily>,
            Box::new(Scripted {
                server: REVIEW,
                tools: &[FOR_FILES, BY_CLASS],
                answers: answers.clone(),
            }),
            Box::new(Scripted {
                server: MCP_SERVER,
                tools: &[LIST_TOOLS, SYNTHETIC, SEARCH_SKILLS, FAILING],
                answers: answers.clone(),
            }),
        ];
        let mut backends = vec![
            (ToolKey::new(MEMORY, SURFACE), Backend::Native),
            (ToolKey::new(REVIEW, FOR_FILES), Backend::Native),
            (ToolKey::new(REVIEW, BY_CLASS), Backend::Native),
            (ToolKey::new(MCP_SERVER, LIST_TOOLS), Backend::Native),
            (ToolKey::new(MCP_SERVER, SYNTHETIC), Backend::Native),
            (ToolKey::new(MCP_SERVER, SEARCH_SKILLS), Backend::Native),
            (ToolKey::new(MCP_SERVER, FAILING), Backend::Native),
        ];
        if let Some(fenced) = &fenced {
            families.push(Box::new(EndsAuthority {
                fenced: Arc::clone(fenced),
                hub: Arc::clone(&hub.pool),
            }));
            backends.push((ToolKey::new(FENCE_SERVER, ENDS_AUTHORITY), Backend::Native));
        }
        let registry = ToolRegistry::new(families)?;
        let table = BackendTable::new(backends, Some(Arc::new(ClosedGateway)))?;
        let leases = RecordedLeases::default();
        let lease_writer = Arc::new(Leases::new(Arc::new(leases.clone())));
        let tools = Arc::new(
            NativeTools::new(registry, table, Arc::new(NoCallers))
                .with_leases(Arc::clone(&lease_writer)),
        );
        let inline_tools = NativeToolsSlot::default();
        inline_tools.fill(&tools);
        let base = seams(&hub);
        let passes = rule_pass(
            Arc::clone(&hub.pool),
            uuid(HUB)?,
            PolicySeams {
                inline_tools: inline_tools.clone(),
                proxies: proxies.unwrap_or(base.proxies.clone()),
                ..base
            },
        );
        // As in serve, the fence each delivery runs under is the one of the door's serve pool.
        let unfenced = Arc::clone(&hub.pool);
        if let Some(fenced) = &fenced {
            hub.pool = Arc::clone(fenced);
        }
        let port = adapter_execution(context_with_receipts(&hub, passes.hook, &inline_tools)?);
        hub.pool = unfenced;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self {
            hub,
            port,
            answers,
            leases,
            lease_writer,
            fenced,
            runtime,
            _tools: tools,
        })
    }

    /// A before-tool rule that queues `calls`, each run after the pass and its result injected.
    fn queueing(&self, name: &str, priority: i32, calls: &[(&str, &str, Value)]) -> Result<()> {
        let effects: Vec<Value> = calls
            .iter()
            .map(|(server, tool, arguments)| {
                json!({
                    "type": "mcp_call",
                    "server": server,
                    "tool": tool,
                    "arguments": arguments,
                    "background": true,
                    "inject_result": true,
                })
            })
            .collect();
        seed_rule(
            &self.hub,
            name,
            priority,
            json!({"event": "before_tool", "effects": effects}),
        )
    }

    /// The schema leases written so far.
    fn leases(&self) -> Result<Vec<(String, String)>> {
        Ok(self
            .leases
            .0
            .lock()
            .map_err(|_| anyhow!("the lease log is poisoned"))?
            .clone())
    }

    /// Lets `millis` pass on the door's runtime, so calls still running go on.
    fn pause(&self, millis: u64) {
        // The sleep takes its timer when built, so it is built inside the runtime.
        self.runtime
            .block_on(async { tokio::time::sleep(Duration::from_millis(millis)).await });
    }

    /// A before-tool rule that calls `server/tool` inline with `arguments` and injects the result.
    fn calling(
        &self,
        name: &str,
        priority: i32,
        (server, tool): (&str, &str),
        arguments: Value,
        block_on_failure: bool,
    ) -> Result<()> {
        seed_rule(
            &self.hub,
            name,
            priority,
            json!({"event": "before_tool", "effects": [{
                "type": "mcp_call",
                "server": server,
                "tool": tool,
                "arguments": arguments,
                "inject_result": true,
                "block_on_failure": block_on_failure,
            }]}),
        )
    }

    /// A Read before-tool delivery of `SESSION`, carried by `envelope`.
    fn deliver(&self, envelope: &str) -> Result<Answer> {
        let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, tool("Read", &self.hub))
            .header(SESSION)
            .envelope(envelope);
        let execute = self.port.0.execute(delivery.admitted());
        let outcome = match &self.fenced {
            Some(pool) => self.runtime.block_on(pool.capture_fence().scope(execute)),
            None => self.runtime.block_on(execute),
        }
        .map_err(|error| anyhow!("door refused: {error:?}"))?;
        let output = outcome.response.get("hookSpecificOutput");
        let text = |key: &str| {
            output
                .and_then(|output| output.get(key))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let receipt = outcome
            .response
            .get("_gobby_delivery_receipt")
            .map(|receipt| {
                (
                    receipt["receipt_id"]
                        .as_str()
                        .and_then(|id| id.parse().ok())
                        .unwrap_or_default(),
                    receipt["delivery_generation"]
                        .as_i64()
                        .and_then(|generation| i32::try_from(generation).ok())
                        .unwrap_or_default(),
                    receipt["original_envelope_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            });
        Ok(Answer {
            decision: text("permissionDecision").unwrap_or_else(|| "allow".to_owned()),
            reason: text("permissionDecisionReason").unwrap_or_default(),
            context: text("additionalContext").unwrap_or_default(),
            receipt,
        })
    }

    /// Acknowledges the delivery that answered `answer`, through a pool armed with a write fence.
    fn acknowledge(&self, answer: &Answer) -> Result<()> {
        let (receipt, generation, envelope) = answer
            .receipt
            .clone()
            .context("the delivery has a receipt")?;
        connect_readwrite_without_grant(self.hub.database.url())?.execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             SELECT $1, 1, 'synthetic'
             WHERE NOT EXISTS (SELECT 1 FROM deployment_runtime WHERE deployment_token = $1)",
            &[&FENCE],
        )?;
        let pool = Pool::build(
            self.hub.database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-injected-text-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(FENCE, 1));
        let ack = HubReceiptAck::new(Arc::new(pool));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let outcome = runtime.block_on(ack.acknowledge(uuid(HUB)?, receipt, generation, &envelope));
        ensure!(
            matches!(outcome, ReceiptAckOutcome::Committed { .. }),
            "the receipt commits: {outcome:?}"
        );
        Ok(())
    }

    /// A session's stored variables; none when it has no row.
    fn variables(&self, session: &str) -> Result<Map<String, Value>> {
        let row = connect_readwrite_without_grant(self.hub.database.url())?.query_opt(
            "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
            &[&session],
        )?;
        let Some(row) = row else {
            return Ok(Map::new());
        };
        let variables: Value = row.try_get(0)?;
        Ok(variables.as_object().cloned().unwrap_or_default())
    }

    fn seed_variables(&self, session: &str, variables: Value) -> Result<()> {
        connect_readwrite_without_grant(self.hub.database.url())?.execute(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ($1::text::uuid, $2::text::jsonb)
             ON CONFLICT (session_id) DO UPDATE
             SET variables = session_variables.variables || EXCLUDED.variables",
            &[&session, &variables.to_string()],
        )?;
        Ok(())
    }
}

/// The recorded case `id` of `section`.
fn case(section: &str, id: &str) -> Result<Value> {
    let cases: Value = serde_json::from_str(CASES)?;
    cases[section]
        .as_array()
        .and_then(|cases| cases.iter().find(|case| case["id"] == json!(id)))
        .cloned()
        .with_context(|| format!("the recorded case {section}/{id}"))
}

fn occurrences(text: &str, part: &str) -> usize {
    text.matches(part).count()
}

/// Row 3 (FAIL at RED: text missing). An inline discovery result reaches the agent as Python
/// formats it.
#[test]
fn row_3_an_inline_discovery_result_reaches_the_agent() -> Result<()> {
    let door = Door::new()?;
    let recorded = case("discovery", "tools")?;
    door.answers
        .set(MCP_SERVER, LIST_TOOLS, recorded["result"].clone());
    door.calling(
        "fixture-discovery",
        10,
        (MCP_SERVER, LIST_TOOLS),
        json!({}),
        false,
    )?;

    let answer = door.deliver("envelope-1")?;

    let expected = recorded["text"].as_str().context("recorded text")?;
    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    assert!(answer.context.contains(expected), "{:?}", answer.context);
    Ok(())
}

/// Row 4 (FAIL at RED: text missing). The memory index reaches the agent; only after the
/// acknowledgment are the stamps and the sequence in the session's row.
#[test]
fn row_4_the_memory_index_reaches_the_agent_and_is_recorded_on_acknowledgment() -> Result<()> {
    let door = Door::new()?;
    door.answers.set(MEMORY, SURFACE, two_memories());
    door.calling("fixture-surface", 10, (MEMORY, SURFACE), json!({}), false)?;

    let answer = door.deliver("envelope-1")?;
    assert!(
        answer.context.contains(BOTH_MEMORIES),
        "{:?}",
        answer.context
    );
    let before = door.variables(SESSION)?;
    assert_eq!(before.get("surfaced_memory_ids"), None, "{before:?}");
    assert_eq!(before.get("_memory_surface_seq"), None, "{before:?}");

    door.acknowledge(&answer)?;

    let after = door.variables(SESSION)?;
    assert_eq!(
        after.get("surfaced_memory_ids"),
        Some(&json!(["memory-a@1", "memory-b@1"]))
    );
    assert_eq!(after.get("_memory_surface_seq"), Some(&json!(1)));
    Ok(())
}

/// Row 5 (FAIL at RED: text missing). A fetched memory, and one shown fewer than five
/// surfacings ago, are left out; a memory shown five surfacings ago returns.
#[test]
fn row_5_fetched_and_recently_shown_memories_are_left_out_until_five_surfacings() -> Result<()> {
    let door = Door::new()?;
    door.answers.set(
        MEMORY,
        SURFACE,
        json!({"memories": [
            {"id": "memory-a", "content": "First memory."},
            {"id": "memory-b", "content": "Second memory."},
            {"id": "memory-c", "content": "Third memory."},
        ]}),
    );
    door.calling("fixture-surface", 10, (MEMORY, SURFACE), json!({}), false)?;
    // The next surfacing is the sixth: memory-a was shown at 2 (4 ago), memory-c at 1 (5 ago).
    door.seed_variables(
        SESSION,
        json!({
            "_memory_surface_seq": 5,
            "surfaced_memory_ids": ["memory-a@2", "memory-c@1"],
            "accessed_memory_ids": [{"memory_id": "memory-b", "task_id": null}],
        }),
    )?;

    let answer = door.deliver("envelope-1")?;

    assert!(
        answer
            .context
            .contains("memory-c [memory; unknown; updated unknown] Third memory."),
        "{:?}",
        answer.context
    );
    assert_eq!(
        occurrences(&answer.context, MEMORY_A),
        0,
        "shown 4 surfacings ago"
    );
    assert_eq!(occurrences(&answer.context, MEMORY_B), 0, "fetched");
    door.acknowledge(&answer)?;
    let after = door.variables(SESSION)?;
    assert_eq!(after.get("_memory_surface_seq"), Some(&json!(6)));
    assert_eq!(
        after.get("surfaced_memory_ids"),
        Some(&json!(["memory-a@2", "memory-c@1", "memory-c@6"]))
    );
    Ok(())
}

/// Row 6 and S4 (FAIL at RED: the sequence is unchanged). An empty surfacing injects nothing and
/// still advances the sequence (delivery_formatting.py:71, "Every successful surfacing advances
/// the sequence, including an empty one"). The memory surfacing is a cached inline call
/// (mcp_injections.py:31-38 `_CACHED_INJECTION_TOOLS`, 120 s at :44, a filled entry reused at
/// :154-163), so the next hook replays the cached empty success without dispatching again, and
/// that replay advances the sequence once more.
#[test]
fn row_6_an_empty_surfacing_injects_nothing_and_advances_the_sequence() -> Result<()> {
    let door = Door::new()?;
    door.calling("fixture-surface", 10, (MEMORY, SURFACE), json!({}), false)?;
    door.answers
        .set(MEMORY, SURFACE, json!({"success": true, "memories": []}));

    let empty = door.deliver("envelope-1")?;
    assert!(
        !empty.context.contains("<memory-index"),
        "{:?}",
        empty.context
    );
    door.acknowledge(&empty)?;
    assert_eq!(
        door.variables(SESSION)?.get("_memory_surface_seq"),
        Some(&json!(1))
    );

    // A changed answer is never asked for: the cached result answers the next hook.
    door.answers.set(
        MEMORY,
        SURFACE,
        json!({"success": false, "memories": [{"id": "memory-a", "content": "First memory."}]}),
    );
    let replayed = door.deliver("envelope-2")?;
    assert_eq!(door.answers.served(MEMORY, SURFACE), 1, "one dispatch");
    assert!(
        !replayed.context.contains("<memory-index"),
        "{:?}",
        replayed.context
    );
    door.acknowledge(&replayed)?;
    assert_eq!(
        door.variables(SESSION)?.get("_memory_surface_seq"),
        Some(&json!(2)),
        "the cached empty success advances the sequence again"
    );
    Ok(())
}

/// Row 6, failure half, and C5. A surfacing that reports failure, dispatched in a door with no
/// cached result, injects nothing and advances nothing (delivery_formatting.py:69-70,
/// `if result.get("success") is False: return None`, before the record moves).
#[test]
fn row_6_a_failed_surfacing_advances_nothing() -> Result<()> {
    let door = Door::new()?;
    door.seed_variables(SESSION, json!({"_memory_surface_seq": 1}))?;
    door.calling("fixture-surface", 10, (MEMORY, SURFACE), json!({}), false)?;
    door.answers.set(
        MEMORY,
        SURFACE,
        json!({"success": false, "memories": [{"id": "memory-a", "content": "First memory."}]}),
    );

    let failed = door.deliver("envelope-1")?;
    assert_eq!(
        door.answers.served(MEMORY, SURFACE),
        1,
        "the failure is dispatched"
    );
    assert!(
        !failed.context.contains("<memory-index"),
        "{:?}",
        failed.context
    );
    if failed.receipt.is_some() {
        door.acknowledge(&failed)?;
    }
    let variables = door.variables(SESSION)?;
    assert_eq!(
        variables.get("_memory_surface_seq"),
        Some(&json!(1)),
        "a failed surfacing advances nothing"
    );
    assert_eq!(
        variables.get("surfaced_memory_ids"),
        None,
        "and records nothing"
    );
    Ok(())
}

/// Row 7 (FAIL at RED: text missing). Both review tools inject their guidance with their own
/// label; a lesson already shown is left out, and the new ids are recorded.
#[test]
fn row_7_review_lessons_carry_their_label_and_are_shown_once() -> Result<()> {
    let door = Door::new()?;
    door.answers
        .set(REVIEW, FOR_FILES, one_lesson("lesson-files"));
    door.answers.set(
        REVIEW,
        BY_CLASS,
        json!({"lessons": [
            {"memory_id": "lesson-known", "do": "Already shown."},
            {"memory_id": "lesson-class", "do": "Check the lesson."},
        ]}),
    );
    door.calling("fixture-files", 10, (REVIEW, FOR_FILES), json!({}), false)?;
    door.calling("fixture-class", 20, (REVIEW, BY_CLASS), json!({}), false)?;
    door.seed_variables(
        SESSION,
        json!({"injected_review_lesson_ids": ["lesson-known"]}),
    )?;

    let answer = door.deliver("envelope-1")?;

    assert!(
        answer.context.contains(LESSON_FOR_FILES),
        "{:?}",
        answer.context
    );
    assert!(
        answer.context.contains(LESSON_BY_CLASS),
        "{:?}",
        answer.context
    );
    assert!(
        !answer.context.contains("Already shown"),
        "{:?}",
        answer.context
    );
    door.acknowledge(&answer)?;
    assert_eq!(
        door.variables(SESSION)?.get("injected_review_lesson_ids"),
        Some(&json!(["lesson-class", "lesson-files", "lesson-known"]))
    );
    Ok(())
}

/// Row 8 (FAIL at RED: text missing). Two calls in one hook do not show the same item twice.
#[test]
fn row_8_two_calls_in_one_hook_show_an_item_once() -> Result<()> {
    let door = Door::new()?;
    door.answers.set(MEMORY, SURFACE, two_memories());
    door.calling(
        "fixture-first",
        10,
        (MEMORY, SURFACE),
        json!({"note": "first"}),
        false,
    )?;
    door.calling(
        "fixture-second",
        20,
        (MEMORY, SURFACE),
        json!({"note": "second"}),
        false,
    )?;

    let answer = door.deliver("envelope-1")?;

    assert_eq!(
        occurrences(&answer.context, MEMORY_A),
        1,
        "{:?}",
        answer.context
    );
    assert_eq!(
        occurrences(&answer.context, MEMORY_B),
        1,
        "{:?}",
        answer.context
    );
    door.acknowledge(&answer)?;
    assert_eq!(
        door.variables(SESSION)?.get("_memory_surface_seq"),
        Some(&json!(2)),
        "each surfacing advances the sequence"
    );
    Ok(())
}

/// Row 9 (FAIL at RED: text missing). Nothing is recorded before the acknowledgment, so a
/// replay shows the item again.
#[test]
fn row_9_an_unacknowledged_delivery_records_nothing_and_its_replay_shows_again() -> Result<()> {
    let door = Door::new()?;
    door.answers
        .set(REVIEW, FOR_FILES, one_lesson("lesson-files"));
    door.calling("fixture-files", 10, (REVIEW, FOR_FILES), json!({}), false)?;

    let first = door.deliver("envelope-1")?;
    assert!(
        first.context.contains(LESSON_FOR_FILES),
        "{:?}",
        first.context
    );
    assert_eq!(
        door.variables(SESSION)?.get("injected_review_lesson_ids"),
        None
    );
    let replay = door.deliver("envelope-1")?;
    assert!(
        replay.context.contains(LESSON_FOR_FILES),
        "{:?}",
        replay.context
    );
    Ok(())
}

/// Row 10, C2 inline (FAIL at RED: text missing). The record is the bound session's: another
/// session's row is unchanged, even when the rule's arguments name that session.
#[test]
fn row_10_another_sessions_record_does_not_change() -> Result<()> {
    let door = Door::new()?;
    door.answers
        .set(REVIEW, FOR_FILES, one_lesson("lesson-files"));
    door.calling(
        "fixture-files",
        10,
        (REVIEW, FOR_FILES),
        json!({"session_id": OTHER}),
        false,
    )?;
    door.seed_variables(
        OTHER,
        json!({"injected_review_lesson_ids": ["lesson-other"]}),
    )?;

    let answer = door.deliver("envelope-1")?;
    assert!(
        answer.context.contains(LESSON_FOR_FILES),
        "{:?}",
        answer.context
    );
    door.acknowledge(&answer)?;

    assert_eq!(
        door.variables(SESSION)?.get("injected_review_lesson_ids"),
        Some(&json!(["lesson-files"]))
    );
    assert_eq!(
        door.variables(OTHER)?.get("injected_review_lesson_ids"),
        Some(&json!(["lesson-other"]))
    );
    Ok(())
}

/// Row 11 (FAIL at RED: text missing). A result that fills after its inline wait is injected
/// once, on the next allowed hook, and recorded with that hook's receipt.
#[test]
fn row_11_a_late_result_is_injected_once_on_the_next_hook_and_recorded_there() -> Result<()> {
    let door = Door::new()?;
    door.answers
        .set(REVIEW, FOR_FILES, one_lesson("lesson-late"));
    seed_rule(
        &door.hub,
        "fixture-late",
        10,
        json!({"event": "before_tool", "effects": [{
            "type": "mcp_call",
            "server": REVIEW,
            "tool": FOR_FILES,
            "arguments": {"delay_ms": 600},
            "inject_result": true,
            "timeout_seconds": 0.1,
        }]}),
    )?;

    let waited = door.deliver("envelope-1")?;
    assert!(
        !waited.context.contains("<review-guidance>"),
        "{:?}",
        waited.context
    );
    door.pause(2000);

    let next = door.deliver("envelope-2")?;
    assert_eq!(
        occurrences(&next.context, "Do: Check the lesson"),
        1,
        "{:?}",
        next.context
    );
    door.acknowledge(&next)?;
    assert_eq!(
        door.variables(SESSION)?.get("injected_review_lesson_ids"),
        Some(&json!(["lesson-late"]))
    );
    Ok(())
}

/// Row 12 (PASS at RED as a guard). A failed, falsy or empty result injects nothing.
#[test]
fn row_12_failed_falsy_and_empty_results_inject_nothing() -> Result<()> {
    for (case, result) in [
        ("failed", json!({"success": false, "error": PAYLOAD})),
        ("falsy", json!({})),
        ("empty", json!({"items": [], "note": PAYLOAD})),
    ] {
        let door = Door::new()?;
        door.answers.set(MCP_SERVER, LIST_TOOLS, result);
        door.calling(
            "fixture-discovery",
            10,
            (MCP_SERVER, LIST_TOOLS),
            json!({}),
            false,
        )?;
        let answer = door.deliver("envelope-1")?;
        assert_eq!(answer.decision, "allow", "{case}: {}", answer.reason);
        assert!(
            !answer.context.contains(PAYLOAD),
            "{case}: {:?}",
            answer.context
        );
        assert!(
            !answer.context.contains("```json"),
            "{case}: {:?}",
            answer.context
        );
    }
    Ok(())
}

/// Row 13 (FAIL at RED: no block). A malformed result blocks only with `block_on_failure`, and
/// neither the block nor the context quotes the payload.
#[test]
fn row_13_a_malformed_result_blocks_only_with_block_on_failure() -> Result<()> {
    for block_on_failure in [true, false] {
        let door = Door::new()?;
        door.answers
            .set(MCP_SERVER, LIST_TOOLS, json!({"tools": [PAYLOAD]}));
        door.calling(
            "fixture-discovery",
            10,
            (MCP_SERVER, LIST_TOOLS),
            json!({}),
            block_on_failure,
        )?;
        let answer = door.deliver("envelope-1")?;
        let expected = if block_on_failure { "deny" } else { "allow" };
        assert_eq!(
            answer.decision, expected,
            "{block_on_failure}: {}",
            answer.reason
        );
        if block_on_failure {
            assert!(
                answer.reason.contains(&format!(
                    "Auto-heal prerequisite failed: {MCP_SERVER}/{LIST_TOOLS}: "
                )),
                "{}",
                answer.reason
            );
        }
        assert!(!answer.reason.contains(PAYLOAD), "{}", answer.reason);
        assert!(!answer.context.contains(PAYLOAD), "{:?}", answer.context);
    }
    Ok(())
}

/// Row 21, S1 (FAIL at RED: text missing). A proxy block after an inline lesson drops the
/// lesson's record with its text, so the next allowed hook shows the lesson.
#[test]
fn row_21_a_proxy_block_drops_the_record_and_the_next_hook_shows_the_lesson() -> Result<()> {
    let door = Door::with_proxies(Some(Arc::new(Denies)))?;
    door.answers
        .set(REVIEW, FOR_FILES, one_lesson("lesson-files"));
    door.calling("fixture-files", 10, (REVIEW, FOR_FILES), json!({}), false)?;
    seed_rule(
        &door.hub,
        "fixture-proxy",
        20,
        json!({"event": "before_tool", "effects": [{"type": "proxy_hook", "handler": GATE}]}),
    )?;

    let blocked = door.deliver("envelope-1")?;
    assert_eq!(blocked.decision, "deny", "{}", blocked.reason);
    if blocked.receipt.is_some() {
        door.acknowledge(&blocked)?;
    }
    assert_eq!(
        door.variables(SESSION)?.get("injected_review_lesson_ids"),
        None,
        "the dropped text records nothing"
    );

    // Rules are served from a cache fenced by the `rules` revision (core.py:829-842
    // `_cached_rules`; revisions.py:119-132). A bare row delete moves no revision, so the cached
    // rules still deny: this control shows the fence is what changes the answer.
    let mut admin = connect_readwrite_without_grant(door.hub.database.url())?;
    admin.execute(
        "DELETE FROM rule_definitions WHERE name = 'fixture-proxy'",
        &[],
    )?;
    let cached = door.deliver("envelope-2")?;
    assert_eq!(cached.decision, "deny", "{}", cached.reason);
    if cached.receipt.is_some() {
        door.acknowledge(&cached)?;
    }

    // Bump the revision as a rule write does (gtpl sync/revisions.rs TOUCH_REVISION); the next
    // hook reads the fresh rules and is allowed.
    admin.execute(
        "WITH bumped AS (
             INSERT INTO definition_revisions (domain, revision) VALUES ('rules', 1)
             ON CONFLICT (domain) DO UPDATE
                 SET revision = definition_revisions.revision + 1, updated_at = NOW()
             RETURNING domain, revision
         )
         SELECT pg_notify('gobby_definition_revisions', domain || ':' || revision::text)
         FROM bumped",
        &[],
    )?;
    let next = door.deliver("envelope-3")?;
    assert_eq!(next.decision, "allow", "{}", next.reason);
    assert!(
        next.context.contains(LESSON_FOR_FILES),
        "{:?}",
        next.context
    );
    Ok(())
}

/// The skills case's line for `alpha`, the one skill both filters keep.
fn alpha_line() -> Result<String> {
    let recorded = case("discovery", "skills")?;
    recorded["text"]
        .as_str()
        .and_then(|text| text.lines().find(|line| line.starts_with("- **alpha**")))
        .map(str::to_owned)
        .context("the recorded alpha line")
}

/// Row 14 (FAIL at RED: processing error). A queued object result reaches the agent as Python
/// formats it.
#[test]
fn row_14_a_queued_object_result_reaches_the_agent() -> Result<()> {
    let door = Door::new()?;
    let recorded = case("discovery", "other-object")?;
    door.answers
        .set(MCP_SERVER, SYNTHETIC, recorded["result"].clone());
    door.queueing("fixture-queued", 10, &[(MCP_SERVER, SYNTHETIC, json!({}))])?;

    let answer = door.deliver("envelope-1")?;

    let expected = recorded["text"].as_str().context("recorded text")?;
    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    assert!(answer.context.contains(expected), "{:?}", answer.context);
    Ok(())
}

/// Row 15 (FAIL at RED: raw text). A queued string result is wrapped as Python wraps it.
#[test]
fn row_15_a_queued_string_result_is_wrapped_as_python_wraps_it() -> Result<()> {
    let door = Door::new()?;
    let recorded = case("discovery", "other-string")?;
    door.answers
        .set(MCP_SERVER, SYNTHETIC, recorded["result"].clone());
    door.queueing("fixture-queued", 10, &[(MCP_SERVER, SYNTHETIC, json!({}))])?;

    let answer = door.deliver("envelope-1")?;

    let expected = recorded["text"].as_str().context("recorded text")?;
    assert!(answer.context.contains(expected), "{:?}", answer.context);
    Ok(())
}

/// Row 16 (FAIL at RED: processing error). A queued skill search leaves out the skills already
/// suggested and those below the relevance floor, and records the new names on acknowledgment
/// (rule_evaluator.py `dedup_skill_results`).
#[test]
fn row_16_a_queued_skill_search_leaves_out_known_and_weak_skills_and_records_new_ones() -> Result<()>
{
    let door = Door::new()?;
    door.seed_variables(SESSION, json!({"suggested_skill_names": ["beta"]}))?;
    door.answers.set(
        MCP_SERVER,
        SEARCH_SKILLS,
        case("discovery", "skills")?["result"].clone(),
    );
    door.queueing(
        "fixture-skills",
        10,
        &[(MCP_SERVER, SEARCH_SKILLS, json!({}))],
    )?;

    let answer = door.deliver("envelope-1")?;
    assert!(
        answer.context.contains(&alpha_line()?),
        "{:?}",
        answer.context
    );
    for left_out in ["**beta**", "**unknown**", "**gamma**"] {
        assert!(
            !answer.context.contains(left_out),
            "{left_out}: {:?}",
            answer.context
        );
    }
    assert_eq!(
        door.variables(SESSION)?.get("suggested_skill_names"),
        Some(&json!(["beta"])),
        "nothing is recorded before the acknowledgment"
    );
    door.acknowledge(&answer)?;
    // The acknowledgment set-appends in sorted order: receipt_effects.py:227 calls
    // append_to_set_variable with preserve_order=False (state_manager.py:835), which stores
    // sorted(existing) (:869); receipt_settlement.rs merges through a BTreeSet.
    assert_eq!(
        door.variables(SESSION)?.get("suggested_skill_names"),
        Some(&json!(["alpha", "beta"]))
    );
    Ok(())
}

/// Row 17 (FAIL at RED: processing error). A queued memory-backed result takes the plain
/// formatter and records nothing.
#[test]
fn row_17_a_queued_memory_result_uses_the_plain_formatter_and_records_nothing() -> Result<()> {
    let door = Door::new()?;
    let recorded = case("discovery", "memory-tool-list")?;
    door.answers
        .set(MEMORY, SURFACE, recorded["result"].clone());
    door.queueing("fixture-memory", 10, &[(MEMORY, SURFACE, json!({}))])?;

    let answer = door.deliver("envelope-1")?;
    let expected = recorded["text"].as_str().context("recorded text")?;
    assert!(answer.context.contains(expected), "{:?}", answer.context);
    // A hook that stages nothing carries no receipt.
    if answer.receipt.is_some() {
        door.acknowledge(&answer)?;
    }

    let variables = door.variables(SESSION)?;
    assert_eq!(variables.get("surfaced_memory_ids"), None);
    assert_eq!(variables.get("_memory_surface_seq"), None);
    Ok(())
}

/// Row 10, C2 queued (FAIL at RED: processing error). A queued call that names another session
/// in its arguments still records on the bound session's row only.
#[test]
fn row_10_a_queued_call_naming_another_session_records_on_the_bound_row() -> Result<()> {
    let door = Door::new()?;
    door.answers.set(
        MCP_SERVER,
        SEARCH_SKILLS,
        case("discovery", "skills")?["result"].clone(),
    );
    door.queueing(
        "fixture-skills",
        10,
        &[(MCP_SERVER, SEARCH_SKILLS, json!({"session_id": OTHER}))],
    )?;
    door.seed_variables(OTHER, json!({"suggested_skill_names": ["other-skill"]}))?;

    let answer = door.deliver("envelope-1")?;
    assert!(
        answer.context.contains(&alpha_line()?),
        "{:?}",
        answer.context
    );
    door.acknowledge(&answer)?;

    assert_eq!(
        door.variables(SESSION)?.get("suggested_skill_names"),
        Some(&json!(["alpha", "beta"]))
    );
    assert_eq!(
        door.variables(OTHER)?.get("suggested_skill_names"),
        Some(&json!(["other-skill"]))
    );
    Ok(())
}

/// Row 20 (FAIL at RED: processing error on the next hook). A queued block replaces the answer: the shown-item record
/// of the dropped text is not kept, the rules' own staged variable is, and the next hook shows
/// the item.
#[test]
fn row_20_a_queued_block_drops_the_record_and_keeps_the_rules_variable() -> Result<()> {
    let door = Door::new()?;
    door.answers.set(
        MCP_SERVER,
        SEARCH_SKILLS,
        case("discovery", "skills")?["result"].clone(),
    );
    door.answers.set(
        MCP_SERVER,
        FAILING,
        json!({"success": false, "error": "the fixture tool refused its input"}),
    );
    seed_rule(
        &door.hub,
        "fixture-skills",
        10,
        json!({"event": "before_tool", "effects": [
            {"type": "set_variable", "variable": "fixture_marker", "value": true},
            {
                "type": "mcp_call",
                "server": MCP_SERVER,
                "tool": SEARCH_SKILLS,
                "arguments": {},
                "background": true,
                "inject_result": true,
            },
        ]}),
    )?;
    seed_rule(
        &door.hub,
        "fixture-required",
        20,
        json!({"event": "before_tool", "effects": [{
            "type": "mcp_call",
            "server": MCP_SERVER,
            "tool": FAILING,
            "arguments": {},
            "background": true,
            "block_on_failure": true,
        }]}),
    )?;

    let blocked = door.deliver("envelope-1")?;
    assert_eq!(blocked.decision, "deny", "{}", blocked.reason);
    if blocked.receipt.is_some() {
        door.acknowledge(&blocked)?;
    }
    let variables = door.variables(SESSION)?;
    assert_eq!(variables.get("fixture_marker"), Some(&json!(true)));
    assert_eq!(
        variables.get("suggested_skill_names"),
        None,
        "the dropped text records nothing"
    );

    door.answers
        .set(MCP_SERVER, FAILING, json!("fixture answer"));
    let next = door.deliver("envelope-2")?;
    assert_eq!(next.decision, "allow", "{}", next.reason);
    assert!(next.context.contains(&alpha_line()?), "{:?}", next.context);
    Ok(())
}

/// The `_proxy` text row (FAIL at RED: text missing; the proxy answers a fixed failure). A queued
/// `_proxy` tool list and schema reach the agent as Python formats them.
#[test]
fn a_queued_proxy_list_and_schema_reach_the_agent() -> Result<()> {
    let door = Door::new()?;
    door.queueing(
        "fixture-proxy-reads",
        10,
        &[
            (PROXY, LIST_TOOLS, json!({"server_name": MCP_SERVER})),
            (
                PROXY,
                "get_tool_schema",
                json!({"server_name": MCP_SERVER, "tool_name": SYNTHETIC}),
            ),
        ],
    )?;

    let answer = door.deliver("envelope-1")?;

    let heading = |id: &str, from: &str, to: &str| -> Result<String> {
        let recorded = case("discovery", id)?;
        let first = recorded["text"]
            .as_str()
            .and_then(|text| text.lines().next())
            .context("the recorded heading")?;
        Ok(first.replace(from, to))
    };
    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    for part in [
        heading("tools", "synthetic", MCP_SERVER)?,
        format!("- {SYNTHETIC}:"),
        heading("schema", "one", SYNTHETIC)?,
        "\"delay_ms\"".to_owned(),
    ] {
        assert!(
            answer.context.contains(&part),
            "{part}: {:?}",
            answer.context
        );
    }
    Ok(())
}

/// Lease row (a) (FAIL at RED: no lease). A queued `_proxy` schema read records the schema lease
/// for the hook's session, as the gateway's schema read does (mcp/discovery.rs).
#[test]
fn a_queued_schema_read_records_its_lease_for_the_hooks_session() -> Result<()> {
    let door = Door::new()?;
    door.queueing(
        "fixture-proxy-schema",
        10,
        &[(
            PROXY,
            "get_tool_schema",
            json!({"server_name": MCP_SERVER, "tool_name": SYNTHETIC}),
        )],
    )?;

    door.deliver("envelope-1")?;

    assert_eq!(
        door.leases()?,
        vec![(SESSION.to_owned(), format!("{MCP_SERVER}:{SYNTHETIC}"))]
    );
    Ok(())
}

/// Lease row (b) (FAIL at RED: nothing counted). Once the hook's write fence was refused, a
/// queued `_proxy` schema read records no lease and counts it as not recorded, as the gateway
/// does for a stale session (mcp/discovery.rs).
#[test]
fn a_queued_schema_read_after_a_refused_fence_records_no_lease() -> Result<()> {
    let door = Door::fenced()?;
    door.queueing(
        "fixture-refused-schema",
        10,
        &[
            (FENCE_SERVER, ENDS_AUTHORITY, json!({})),
            (
                PROXY,
                "get_tool_schema",
                json!({"server_name": MCP_SERVER, "tool_name": SYNTHETIC}),
            ),
        ],
    )?;

    // The hook's answer after its authority ended is not this row's concern.
    drop(door.deliver("envelope-1"));

    assert_eq!(door.leases()?, Vec::new());
    assert_eq!(door.lease_writer.unrecorded(), 1);
    Ok(())
}

/// Collects what the door logs.
#[derive(Clone, Default)]
struct LogOutput(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut log) = self.0.lock() {
            log.extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Row 22, S6 (FAIL at RED: nothing logged). A late result whose formatter fails is logged
/// without its payload, injects nothing and records nothing.
#[test]
fn row_22_a_late_result_that_fails_to_format_is_logged_without_payload() -> Result<()> {
    let door = Door::new()?;
    door.answers.set(
        REVIEW,
        FOR_FILES,
        json!({"lessons": [{"memory_id": "lesson-bad", "do": [PAYLOAD]}]}),
    );
    seed_rule(
        &door.hub,
        "fixture-late",
        10,
        json!({"event": "before_tool", "effects": [{
            "type": "mcp_call",
            "server": REVIEW,
            "tool": FOR_FILES,
            "arguments": {"delay_ms": 600},
            "inject_result": true,
            "timeout_seconds": 0.1,
        }]}),
    )?;
    door.deliver("envelope-1")?;
    door.pause(2000);

    let output = LogOutput::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer({
            let output = output.clone();
            move || output.clone()
        })
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let next = door.deliver("envelope-2")?;
    drop(guard);

    assert!(!next.context.contains(PAYLOAD), "{:?}", next.context);
    assert!(
        !next.context.contains("<review-guidance>"),
        "{:?}",
        next.context
    );
    // A hook that stages nothing carries no receipt.
    if next.receipt.is_some() {
        door.acknowledge(&next)?;
    }
    assert_eq!(
        door.variables(SESSION)?.get("injected_review_lesson_ids"),
        None
    );
    let logged = String::from_utf8(output.0.lock().map_err(|_| anyhow!("log"))?.clone())?;
    assert!(logged.contains(FOR_FILES), "{logged}");
    assert!(!logged.contains(PAYLOAD), "{logged}");
    Ok(())
}
