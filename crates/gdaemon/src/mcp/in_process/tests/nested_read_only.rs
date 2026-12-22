//! A nested in-process call, a tool calling a tool, reaches only a Native tool whose
//! registration declares it read-only (orders 5133/5134, #26988). Python checks no nested
//! call; refusing a writing one is a named difference with no production caller. A rule's
//! call (`call_for_hook_session`, tests/hook_session.rs) and a pipeline step's call
//! (`call_in_process`) are not nested entries and are unchanged.

use std::path::PathBuf;

use gobby_ai::AiState;
use gobby_ai::config::SecretSource;
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_core::mcp::ToolCaller;
use gobby_memory::MemoryFamily;
use gobby_memory::mcp::descriptors::descriptors;
use gobby_runtime::secrets::SecretError;
use gobby_terminals::WorkspaceMcp;
use gobby_workflows::engine::hub_enforcement::ToolRegistrations;
use tokio::sync::watch;

use super::*;
use crate::mcp::in_process::DecisionsFamily;
use crate::mcp::in_process::memory::MemoryWriteFamily;
use crate::mcp::registry_hook::NativeToolsSlot;

/// The two nested entries over `tools`: the bag's dispatcher and the slot.
fn nested_entries(tools: &Arc<NativeTools>) -> [(&'static str, Arc<dyn InProcessDispatch>); 2] {
    let slot = NativeToolsSlot::default();
    slot.fill(tools);
    [
        (
            "NativeDispatch",
            Arc::new(NativeDispatch::new(Arc::downgrade(tools))),
        ),
        ("NativeToolsSlot", Arc::new(slot)),
    ]
}

fn fixture_tools(fixture: &Fixture) -> &Arc<NativeTools> {
    fixture.tools.as_ref().expect("the fixture holds its tools")
}

/// Each answer with the entry and server name it came through.
type Answers = Vec<(
    &'static str,
    &'static str,
    Result<Value, InProcessDispatchError>,
)>;

/// Each nested entry's answer for `tool` under the canonical server and under its alias.
async fn through_both(fixture: &Fixture, tool: &str, authority: &DispatchAuthority) -> Answers {
    let mut answers = Vec::new();
    for (entry, dispatcher) in nested_entries(fixture_tools(fixture)) {
        for server in [INNER, INNER_ALIAS] {
            let answer = dispatcher.call(server, tool, Map::new(), authority).await;
            answers.push((entry, server, answer));
        }
    }
    answers
}

fn refused_everywhere() -> Answers {
    ["NativeDispatch", "NativeToolsSlot"]
        .into_iter()
        .flat_map(|entry| {
            [INNER, INNER_ALIAS]
                .map(|server| (entry, server, Err(InProcessDispatchError::Unauthorized)))
        })
        .collect()
}

/// A writing non-memory tool called nested under a live receipt is refused through both
/// entries, by its canonical name and through an alias, and its handler never runs. The alias
/// leg names a server whose own registration of `write` claims read-only (security C2): the
/// judgement is the routed target's.
#[tokio::test]
async fn a_nested_call_to_a_writing_tool_is_refused_through_both_entries_and_its_alias() {
    let fixture = Fixture::new().await;
    let bound = bound_for(&fixture, &session_bearer()).await;

    let answers = through_both(&fixture, "write", bound.authority()).await;

    assert_eq!(answers, refused_everywhere());
    let calls = seen(&fixture.seen);
    assert!(calls.is_empty(), "no handler ran: {calls:?}");
}

/// A read-only tool called nested runs through both entries, by name and through an alias,
/// as the receipt's caller.
#[tokio::test]
async fn a_nested_read_only_call_runs_as_the_receipts_caller() {
    let fixture = Fixture::new().await;
    let caller = session_bearer();
    let bound = bound_for(&fixture, &caller).await;

    let answers = through_both(&fixture, "record", bound.authority()).await;

    let failed: Vec<_> = answers
        .iter()
        .filter(|(_, _, answer)| answer.is_err())
        .collect();
    assert!(failed.is_empty(), "every read-only call runs: {failed:?}");
    let calls = seen(&fixture.seen);
    assert_eq!(calls.len(), 4, "one run per entry and name: {calls:?}");
    for call in &calls {
        assert_eq!(call.tool, "record");
        assert_eq!(call.caller, Some(expected_caller(&caller)));
        assert_eq!(call.session_id.as_deref(), Some(SESSION));
    }
}

/// A Native table entry for a tool no family registers has no read-only declaration, so the
/// nested call is refused (security C1).
#[tokio::test]
async fn a_nested_call_to_an_unregistered_native_tool_is_refused() {
    let fixture = Fixture::new().await;
    let bound = bound_for(&fixture, &session_bearer()).await;

    let answers = through_both(&fixture, "unregistered", bound.authority()).await;

    assert_eq!(answers, refused_everywhere());
}

/// An ended receipt is refused for a read-only tool as for a writing one, and the refusal
/// names nothing of the target (security C4).
#[tokio::test]
async fn an_ended_receipt_is_refused_for_every_nested_tool_without_naming_it() {
    let fixture = Fixture::new().await;
    let bound = bound_for(&fixture, &session_bearer()).await;
    let carrier = bound.authority().clone();
    drop(bound);

    for tool in ["record", "write"] {
        let answers = through_both(&fixture, tool, &carrier).await;
        assert_eq!(answers, refused_everywhere(), "{tool}");
        for (_, _, answer) in &answers {
            let text = format!("{answer:?}");
            for named in [tool, INNER, INNER_ALIAS] {
                assert!(!text.contains(named), "{tool}: the refusal names {named}");
            }
        }
    }
    let calls = seen(&fixture.seen);
    assert!(calls.is_empty(), "no handler ran: {calls:?}");
}

/// The seven memory writes stay refused when nested, through both entries.
#[tokio::test]
async fn the_seven_memory_writes_stay_refused_when_nested() {
    let writes: Vec<&str> = descriptors()
        .into_iter()
        .map(|descriptor| descriptor.name)
        .filter(|name| MemoryFamily::is_write_tool(name))
        .collect();
    assert_eq!(writes.len(), 7, "the write tools: {writes:?}");
    let registry = ToolRegistry::new(vec![Box::new(MemoryWriteFamily::new(Arc::new(
        MemoryFamily::record_fixture(),
    )))])
    .expect("the memory write registry");
    let table = BackendTable::new(
        writes.iter().map(|tool| {
            (
                ToolKey::new(MemoryWriteFamily::SERVER, *tool),
                Backend::Native,
            )
        }),
        Some(Arc::new(Counting::default()) as Arc<dyn PreDispatch>),
    )
    .expect("Native memory write entries");
    let tools = Arc::new(NativeTools::new(
        registry,
        table,
        Arc::new(CountingSessions::default()) as Arc<dyn CallerSessions>,
    ));
    let fixture = Fixture::new().await;
    let bound = bound_for(&fixture, &session_bearer()).await;

    let mut answers = Vec::new();
    for (entry, dispatcher) in nested_entries(&tools) {
        for tool in &writes {
            let answer = dispatcher
                .call(
                    MemoryWriteFamily::SERVER,
                    tool,
                    Map::new(),
                    bound.authority(),
                )
                .await;
            answers.push((entry, *tool, answer));
        }
    }

    let refused: Vec<_> = ["NativeDispatch", "NativeToolsSlot"]
        .into_iter()
        .flat_map(|entry| {
            writes
                .iter()
                .map(move |tool| (entry, *tool, Err(InProcessDispatchError::Unauthorized)))
        })
        .collect();
    assert_eq!(answers, refused);
}

const WORKSPACES: &str = "gobby-workspaces";
const GET_WORKSPACE: &str = "get_workspace";

/// The workspace read and the decision call: read-only, as Python declares them, with an
/// effect a nested caller must not trigger (the dead-pane sweep, a paid endpoint and a
/// caller-named file upload).
fn effectful_reads() -> [(&'static str, &'static str, Value); 2] {
    [
        (WORKSPACES, GET_WORKSPACE, json!({"workspace": "w"})),
        (
            DecisionsFamily::SERVER,
            DecisionsFamily::EVALUATE,
            json!({"state": {}, "questions": {}}),
        ),
    ]
}

/// A host the decision call must never reach.
struct Unreachable;

impl AiHost for Unreachable {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        panic!("a refused decision call must not reach its endpoint")
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("a decision call must not run a command")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

impl SecretSource for Unreachable {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("a refused decision call must not open a sealed value")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("a refused decision call must not resolve a secret")
    }
}

/// The real workspace and decision families, Native, over a workspace service that is not
/// composed, so no handler can sweep a pane.
fn effectful_tools() -> Arc<NativeTools> {
    let host = Arc::new(Unreachable);
    let (_, config) = watch::channel(None);
    let ai = AiState::new(config, Arc::clone(&host) as _, host as _);
    let registry = ToolRegistry::new(vec![
        Box::new(WorkspaceMcp::new(None)),
        Box::new(DecisionsFamily::new(ai)),
    ])
    .expect("the workspace and decision registry");
    let table = BackendTable::new(
        effectful_reads().map(|(server, tool, _)| (ToolKey::new(server, tool), Backend::Native)),
        Some(Arc::new(Counting::default()) as Arc<dyn PreDispatch>),
    )
    .expect("Native workspace and decision entries");
    Arc::new(NativeTools::new(
        registry,
        table,
        Arc::new(CountingSessions::default()) as Arc<dyn CallerSessions>,
    ))
}

/// The workspace read and the decision call stay read-only, but neither may be called
/// nested: each is refused through both entries before its handler runs.
#[tokio::test]
async fn a_read_only_tool_declared_not_nested_callable_is_refused_when_nested() {
    let tools = effectful_tools();
    let fixture = Fixture::new().await;
    let bound = bound_for(&fixture, &session_bearer()).await;

    let mut answers = Vec::new();
    for (entry, dispatcher) in nested_entries(&tools) {
        for (server, tool, arguments) in effectful_reads() {
            let Value::Object(arguments) = arguments else {
                unreachable!("the arguments are an object")
            };
            let answer = dispatcher
                .call(server, tool, arguments, bound.authority())
                .await;
            answers.push((entry, tool, answer));
        }
    }

    let refused: Vec<_> = ["NativeDispatch", "NativeToolsSlot"]
        .into_iter()
        .flat_map(|entry| {
            effectful_reads()
                .map(|(_, tool, _)| (entry, tool, Err(InProcessDispatchError::Unauthorized)))
        })
        .collect();
    assert_eq!(answers, refused);
}

/// The step gate admits what the slot calls read-only past a step's MCP list. A read-only tool
/// that declares an effect gets no such pass, so the step must list it; Python admits both
/// tools. An ordinary read keeps the pass.
#[tokio::test]
async fn the_step_gate_exempts_no_read_only_tool_that_declares_an_effect() {
    let tools = effectful_tools();
    let slot = NativeToolsSlot::default();
    slot.fill(&tools);

    let mut exempt = Vec::new();
    for (server, tool) in [
        (WORKSPACES, GET_WORKSPACE),
        (DecisionsFamily::SERVER, DecisionsFamily::EVALUATE),
        (WORKSPACES, "list_workspaces"),
    ] {
        exempt.push((tool, slot.is_read_only(server, tool).await));
    }
    assert_eq!(
        exempt,
        [
            (GET_WORKSPACE, Ok(false)),
            (DecisionsFamily::EVALUATE, Ok(false)),
            ("list_workspaces", Ok(true)),
        ]
    );
}

/// A declared effect limits who may start the tool, not the tool: both registrations stay
/// read-only, as Python declares them, and a top-level workspace read reaches its handler,
/// which answers for the uncomposed service.
#[tokio::test]
async fn a_tool_not_nested_callable_stays_read_only_and_runs_at_top_level() {
    let tools = effectful_tools();
    for (server, tool, _) in effectful_reads() {
        let registration = tools.registry().tool(server, tool).expect("registered");
        assert!(registration.read_only(), "{server}/{tool} is read-only");
    }
    let context = ToolContext {
        session_id: Some(SESSION.into()),
        caller: Some(ToolCaller::Browser {
            user_id: "user".into(),
        }),
        ..ToolContext::default()
    };
    let answer = tools
        .registry()
        .call(
            WORKSPACES,
            GET_WORKSPACE,
            context,
            json!({"workspace": "w"}),
        )
        .await
        .expect("the top-level workspace read runs");
    // The handler ran: with no workspace service bound it answers that ops are not configured.
    assert_eq!(
        answer,
        json!({
            "success": false,
            "code": "terminal_failed",
            "error": "Workspace ops are not configured",
        }),
        "the handler answered: {answer}"
    );
}
