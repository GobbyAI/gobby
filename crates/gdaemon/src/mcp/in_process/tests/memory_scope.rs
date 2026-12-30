//! HOOK-3 #26979: the gateway the hook door composes answers the installed tool scope of a
//! native memory write. Every row binds through the production gateway (`gateway()` over the
//! hooks-Native routes, filled by `hook_extensions`), never a fixture policy, against a hub
//! seeded with a definition binding and `set_tool_scope` rules on the Memory write tools.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gobby_core::admission::{
    Admission, AgentClaims, Caller, InProcessDispatchError, LauncherScope, verify_run_fact,
};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{ConfigEpoch, Extensions};
use gobby_core::mcp::{
    ToolContext, ToolDefinition, ToolError, ToolFamily, ToolRegistry, ToolServer,
};
use gobby_core::postgres_pool::Pool;
use gobby_ingress::family::HOOKS_FAMILY;
use gobby_memory::MemoryWritePolicy;
use gobby_workflows::engine::driver::SessionBinding;
use serde_json::{Value, json};
use tokio::sync::{Semaphore, watch};
use uuid::Uuid;

use super::{
    Counting, CountingSessions, Hub, execution, failing_pool, hub_pool, owned_authority, step,
};
use crate::front_door::hook_runtime::gateway_slot::gateway;
use crate::front_door::hook_runtime::hook_extensions::{
    HookDoor, HookExtensionInputs, hook_extensions,
};
use crate::front_door::hook_runtime::observer_host::ObserverHost;
use crate::front_door::internal_call::VerifiedCredential;
use crate::mcp::authority::{AuthorizedScope, EffectAuthority};
use crate::mcp::dispatch::{CallContext, CanonicalCall, InstalledScope, PolicyError, PreDispatch};
use crate::mcp::in_process::{
    BoundDispatch, bind_daemon_owned_step, bind_native_dispatch, call_for_hook_session,
    memory_write_policy,
};
use crate::mcp::intercept::NativeTools;
use crate::mcp::preflight::{Preflight, WorkerHandle};
use crate::mcp::registry_hook::NativeToolsSlot;
use crate::mcp::routing::{Backend, BackendTable, ToolKey};

const MEMORY: &str = "gobby-memory";
const DEFINITION_NAME: &str = "fixture-memory-scope-definition";
const RESTRICT_RULE: &str = "fixture-memory-scope-restrict";
const GLOBAL_RULE: &str = "fixture-memory-scope-global";
const AUDIENCE: &str = "fixture-memory-scope-audience";
/// The policy budget of an ordinary row.
const BUDGET: Duration = Duration::from_secs(10);
/// The policy budget of a row whose evaluation is held past it.
const SHORT: Duration = Duration::from_millis(300);

/// A hub with one bound session, one unbound session and the door's gateway over it.
struct Scoped {
    hub: Hub,
    pool: Arc<Pool>,
    user: Uuid,
    machine: Uuid,
    bound: Uuid,
    unbound: Uuid,
    definition: Uuid,
    gateway: Arc<dyn PreDispatch>,
    _door: HookDoor,
    home: tempfile::TempDir,
}

impl Scoped {
    /// The seeded hub. Always `Some`: a missing hub panics.
    async fn open() -> Option<Self> {
        let hub = Hub::open().await?;
        let pool = Arc::new(hub_pool(hub.url()));
        let (user, machine, bound, unbound, definition) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let db = &hub.client;
        db.execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'memory-scope@example.test', 'Fixture', 'fixture')",
            &[&user],
        )
        .await
        .expect("user row");
        db.execute(
            "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, 'memory-scope', $2)",
            &[&machine, &user],
        )
        .await
        .expect("machine row");
        for (id, external) in [
            (bound, "memory-scope-bound"),
            (unbound, "memory-scope-unbound"),
        ] {
            session_row(db, id, external, machine, hub.project).await;
        }
        let body = json!({
            "name": DEFINITION_NAME,
            "prompts": {"agent": "Fixture prompt"},
            "workflows": {
                "rules": [RESTRICT_RULE, GLOBAL_RULE],
                "rule_selectors": {},
                "variables": {"_audience": AUDIENCE}
            }
        });
        db.execute(
            "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled, source)
             VALUES ($1, $2, $3, $4, true, 'installed')",
            &[&definition, &hub.project, &DEFINITION_NAME, &body],
        )
        .await
        .expect("definition row");
        for (name, scope, tools, intent) in [
            (RESTRICT_RULE, "restrict", vec!["create_memory"], "restrict"),
            (
                GLOBAL_RULE,
                "visible_global",
                vec!["create_memory", "update_memory"],
                "global",
            ),
        ] {
            let rule = json!({
                "event": "before_tool",
                "audience": AUDIENCE,
                "effects": [{
                    "type": "set_tool_scope",
                    "scope": scope,
                    "mcp_tools": tools
                        .iter()
                        .map(|tool| format!("{MEMORY}:{tool}"))
                        .collect::<Vec<_>>(),
                    "when": format!("tool_input.get('intent') == '{intent}'")
                }]
            });
            db.execute(
                "INSERT INTO rule_definitions
                     (id, project_id, name, priority, definition_json, enabled, source)
                 VALUES ($1, $2, $3, 10, $4, true, 'project')",
                &[&Uuid::new_v4(), &hub.project, &name, &rule],
            )
            .await
            .expect("rule row");
        }
        bind_definition(db, bound, hub.project, definition).await;
        let home = tempfile::tempdir().expect("a door home");
        let (gateway, door) = door_gateway(Arc::clone(&pool), machine, home.path()).await;
        Some(Self {
            hub,
            pool,
            user,
            machine,
            bound,
            unbound,
            definition,
            gateway,
            _door: door,
            home,
        })
    }

    fn project(&self) -> String {
        self.hub.project.to_string()
    }

    /// The verified request and call context of `session`'s bearer, with run `run`. The caller
    /// arms the one policy deadline.
    async fn admitted(
        &self,
        session: Uuid,
        run: Option<Uuid>,
    ) -> (axum::http::request::Parts, CallContext) {
        self.admitted_for(session, session, run).await
    }

    /// The verified request of `claimed`'s bearer, with run `run`, and the context of its call
    /// admitted for `session`.
    async fn admitted_for(
        &self,
        claimed: Uuid,
        session: Uuid,
        run: Option<Uuid>,
    ) -> (axum::http::request::Parts, CallContext) {
        let (session, project) = (session.to_string(), self.project());
        let mut parts = axum::http::Request::new(()).into_parts().0;
        parts
            .extensions
            .insert(Admission::Admitted(Caller::Agent(AgentClaims {
                kind: if run.is_some() { "agent" } else { "session" }.into(),
                session_id: claimed.to_string(),
                project_id: project.clone(),
                machine_id: self.machine.to_string(),
                agent_run_id: run.map(|run| run.to_string()),
                managed_execution_id: None,
                iat: 0,
                exp: 0,
            })));
        parts.extensions.insert(VerifiedCredential::Bearer {
            authorization: axum::http::HeaderValue::from_static("Bearer fixture"),
            bound: axum::http::HeaderMap::new(),
        });
        let authority = EffectAuthority::from_verified(&parts, &self.pool)
            .await
            .expect("the fixture bearer has an effect authority");
        let context =
            CallContext::new(&session, Some(project.clone())).with_authority(authority.clone());
        context
            .authorized_scope
            .set(AuthorizedScope::new(
                authority,
                Some(session),
                Some(project.clone()),
                Some(project),
            ))
            .expect("set scope once");
        (parts, context)
    }

    /// Binds `session`'s native call of `call` under `policy`.
    async fn bind(
        &self,
        policy: &dyn PreDispatch,
        session: Uuid,
        run: Option<Uuid>,
        call: &CanonicalCall,
    ) -> (CallContext, Result<Option<BoundDispatch>, PolicyError>) {
        self.bind_for(policy, session, session, run, call).await
    }

    /// Binds the native call of `call` that `claimed`'s bearer makes for `session`.
    async fn bind_for(
        &self,
        policy: &dyn PreDispatch,
        claimed: Uuid,
        session: Uuid,
        run: Option<Uuid>,
        call: &CanonicalCall,
    ) -> (CallContext, Result<Option<BoundDispatch>, PolicyError>) {
        let (parts, context) = self.admitted_for(claimed, session, run).await;
        context
            .policy_not_after
            .set(tokio::time::Instant::now() + BUDGET)
            .expect("set deadline once");
        let bound =
            bind_native_dispatch(&parts, &context, call, Some(policy), Some(&self.pool)).await;
        (context, bound)
    }

    /// The memory write policy the handler of the bound `call` reads, as a word.
    fn policy_of(
        &self,
        context: &CallContext,
        bound: &BoundDispatch,
        call: &CanonicalCall,
    ) -> String {
        kind(memory_write_policy(&tool_context(context, bound), call))
    }

    /// What the door's gateway admits for `session`'s native call of `call`, as a word.
    async fn admitted_policy(&self, session: Uuid, call: &CanonicalCall) -> String {
        match self.bind(&*self.gateway, session, None, call).await {
            (context, Ok(Some(bound))) => self.policy_of(&context, &bound, call),
            (_, Ok(None)) => "unbound".to_owned(),
            (_, Err(error)) => format!("{error:?}"),
        }
    }
}

async fn session_row(
    db: &tokio_postgres::Client,
    id: Uuid,
    external: &str,
    machine: Uuid,
    project: Uuid,
) {
    db.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
         VALUES ($1, $2, $3, 'claude', $4, 'active')",
        &[&id, &external, &machine, &project],
    )
    .await
    .expect("session row");
}

async fn bind_definition(
    db: &tokio_postgres::Client,
    session: Uuid,
    project: Uuid,
    definition: Uuid,
) {
    db.execute(
        "INSERT INTO session_agent_definition_bindings
             (session_id, session_project_id, definition_id)
         VALUES ($1, $2, $3)",
        &[&session, &project, &definition],
    )
    .await
    .expect("binding row");
}

/// The gateway serve resolves with hooks Native, filled by the hook door composed over `pool`.
async fn door_gateway(pool: Arc<Pool>, hub: Uuid, home: &Path) -> (Arc<dyn PreDispatch>, HookDoor) {
    let routes = BTreeMap::from([(HOOKS_FAMILY.to_owned(), RouteBackend::Native)]);
    let mut extensions = Extensions::new();
    let chosen =
        gateway(&routes, None, &mut extensions).expect("hooks Native publishes the door's gateway");
    let (_epoch, config) = watch::channel(ConfigEpoch::unpublished());
    let door = hook_extensions(
        HookExtensionInputs {
            coordinator: Arc::new(
                gobby_ingress::sessions::coordinator::SessionCoordinator::default(),
            ),
            pool,
            hub,
            home: home.to_owned(),
            user_home: Some(home.to_owned()),
            environment: Vec::new(),
            observer: ObserverHost {
                user_home: home.to_owned(),
                archive_dir: home.join("fixture-transcript-archive"),
                transcript_permits: Arc::new(Semaphore::new(1)),
                config,
                native_failures: Default::default(),
            },
            tools: NativeToolsSlot::default(),
        },
        &mut extensions,
    )
    .await;
    (chosen, door)
}

fn tool_context(context: &CallContext, bound: &BoundDispatch) -> ToolContext {
    ToolContext {
        session_id: Some(context.session_id.clone()),
        project_id: context.project_id.clone(),
        caller: Some(bound.receipt.caller.clone()),
        dispatch_authority: Some(bound.authority().clone()),
        ..ToolContext::default()
    }
}

fn kind(policy: Result<MemoryWritePolicy, PolicyError>) -> String {
    match policy {
        Ok(MemoryWritePolicy::Compiled) => "compiled".to_owned(),
        Ok(MemoryWritePolicy::Restrict) => "restrict".to_owned(),
        Ok(MemoryWritePolicy::VisibleGlobal) => "visible_global".to_owned(),
        Err(error) => format!("{error:?}"),
    }
}

fn memory_call(tool: &str, arguments: Value) -> CanonicalCall {
    CanonicalCall {
        server: MEMORY.to_owned(),
        tool: tool.to_owned(),
        arguments: arguments.as_object().cloned().unwrap_or_default(),
    }
}

/// Rows 1, 2 and 7: the installed rule decides the write. A matched `restrict` narrows it, no
/// match keeps the compiled policy, and `visible_global` admits only a tool with a
/// visible-global form.
#[tokio::test]
async fn the_door_gateway_answers_the_installed_scope_of_a_memory_write() {
    let Some(scoped) = Scoped::open().await else {
        return;
    };
    for (case, call, expected) in [
        (
            "row 1: a matched restrict rule",
            memory_call(
                "create_memory",
                json!({"content": "fixture", "intent": "restrict"}),
            ),
            "restrict",
        ),
        (
            "row 2: no matching rule",
            memory_call("create_memory", json!({"content": "fixture"})),
            "compiled",
        ),
        (
            "row 7: visible_global on a tool with a visible-global form",
            memory_call(
                "update_memory",
                json!({"memory_id": "fixture", "intent": "global"}),
            ),
            "visible_global",
        ),
        (
            "row 7: visible_global on a tool without one",
            memory_call(
                "create_memory",
                json!({"content": "fixture", "intent": "global"}),
            ),
            "Refused",
        ),
    ] {
        assert_eq!(
            scoped.admitted_policy(scoped.bound, &call).await,
            expected,
            "{case}"
        );
    }
}

#[tokio::test]
async fn an_operator_with_a_session_uses_its_installed_memory_write_scope() {
    let Some(scoped) = Scoped::open().await else {
        return;
    };
    let parts = super::admitted(&Caller::ApiKey {
        user_id: scoped.user.to_string(),
        machine_id: scoped.machine.to_string(),
        key_id: "memory-scope-fixture".into(),
    });
    let authority = EffectAuthority::from_verified(&parts, &scoped.pool)
        .await
        .expect("the verified operator authority");
    let session = scoped.bound.to_string();
    let project = scoped.project();
    let context =
        CallContext::new(&session, Some(project.clone())).with_authority(authority.clone());
    context
        .authorized_scope
        .set(AuthorizedScope::new(
            authority,
            Some(session),
            Some(project.clone()),
            Some(project),
        ))
        .expect("set scope once");
    context
        .policy_not_after
        .set(tokio::time::Instant::now() + BUDGET)
        .expect("set deadline once");
    let restricted = memory_call(
        "create_memory",
        json!({"content": "fixture", "intent": "restrict"}),
    );
    let bound = bind_native_dispatch(
        &parts,
        &context,
        &restricted,
        Some(&*scoped.gateway),
        Some(&scoped.pool),
    )
    .await
    .expect("a verified operator gets the session's policy")
    .expect("the tool receives its invocation receipt");
    let tool_context = tool_context(&context, &bound);
    assert_eq!(
        kind(memory_write_policy(&tool_context, &restricted)),
        "restrict"
    );
    let changed = memory_call("create_memory", json!({"content": "changed"}));
    assert_eq!(
        kind(memory_write_policy(&tool_context, &changed)),
        "Refused"
    );
    drop(bound);
    assert_eq!(
        kind(memory_write_policy(&tool_context, &restricted)),
        "Refused"
    );
}

/// Row 3: a credential whose run is not the session's stored owner is refused. (Owner drift
/// during the evaluation is the unit row `installed_scope_refuses_owner_drift_after_evaluation`.)
#[tokio::test]
async fn a_credential_for_another_owner_is_refused_its_memory_write() {
    let Some(scoped) = Scoped::open().await else {
        return;
    };
    let call = memory_call("create_memory", json!({"content": "fixture"}));
    let (_, bound) = scoped
        .bind(&*scoped.gateway, scoped.bound, Some(Uuid::new_v4()), &call)
        .await;
    assert!(
        matches!(bound, Err(PolicyError::Refused)),
        "a run the session does not own is refused, got {:?}",
        bound.err()
    );
}

/// Seeds a run of `scoped` whose child is `child`, in `status`. `linked` names the run on the
/// child, as a rebind does.
async fn seed_run(scoped: &Scoped, child: Uuid, status: &str, linked: bool) -> Uuid {
    let run = Uuid::new_v4();
    let db = &scoped.hub.client;
    db.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                 agent_name, provider, prompt, status, started_at)
         VALUES ($1, $2, $3, $4, $5, 'claude', 'Fixture prompt', $6, now())",
        &[
            &run,
            &scoped.machine,
            &scoped.unbound,
            &child,
            &DEFINITION_NAME,
            &status,
        ],
    )
    .await
    .expect("run row");
    if linked {
        db.execute(
            "UPDATE sessions SET agent_run_id = $1, agent_depth = 1 WHERE id = $2",
            &[&run, &child],
        )
        .await
        .expect("link the run's child");
    }
    run
}

/// After a rebind the run's bearer still names the replaced session. Its memory write is the
/// successor's, under the successor's installed scope.
#[tokio::test]
async fn a_rebound_runs_memory_write_is_its_successors() {
    let Some(scoped) = Scoped::open().await else {
        return;
    };
    let run = seed_run(&scoped, scoped.bound, "running", true).await;
    for (arguments, expected) in [
        (json!({"content": "fixture"}), "compiled"),
        (
            json!({"content": "fixture", "intent": "restrict"}),
            "restrict",
        ),
    ] {
        let call = memory_call("create_memory", arguments);
        let (context, bound) = scoped
            .bind_for(
                &*scoped.gateway,
                scoped.unbound,
                scoped.bound,
                Some(run),
                &call,
            )
            .await;
        let bound = match bound {
            Ok(Some(bound)) => bound,
            other => panic!(
                "the successor's {expected} write binds, got {:?}",
                other.err()
            ),
        };
        assert_eq!(scoped.policy_of(&context, &bound, &call), expected);
    }
}

/// Only the live run's own child is its successor. A write for any other session is refused.
#[tokio::test]
async fn a_memory_write_for_a_session_the_run_does_not_own_is_refused() {
    for (case, status, linked, names_run) in [
        ("an ended run", "completed", true, true),
        ("a child that does not name the run", "running", false, true),
        ("a session token", "running", true, false),
    ] {
        let Some(scoped) = Scoped::open().await else {
            return;
        };
        let run = seed_run(&scoped, scoped.bound, status, linked).await;
        assert_refused_for(&scoped, scoped.bound, names_run.then_some(run), case).await;
    }
    let Some(scoped) = Scoped::open().await else {
        return;
    };
    let run = seed_run(&scoped, scoped.bound, "running", true).await;
    let unrelated = Uuid::new_v4();
    let (db, project) = (&scoped.hub.client, scoped.hub.project);
    session_row(
        db,
        unrelated,
        "memory-scope-unrelated",
        scoped.machine,
        project,
    )
    .await;
    bind_definition(db, unrelated, project, scoped.definition).await;
    assert_refused_for(&scoped, unrelated, Some(run), "an unrelated session").await;
}

async fn assert_refused_for(scoped: &Scoped, session: Uuid, run: Option<Uuid>, case: &str) {
    let call = memory_call("create_memory", json!({"content": "fixture"}));
    let (_, bound) = scoped
        .bind_for(&*scoped.gateway, scoped.unbound, session, run, &call)
        .await;
    assert!(
        matches!(bound, Err(PolicyError::Refused)),
        "{case} is refused, got {:?}",
        bound.err()
    );
}

/// Row 4: with the hub unavailable the door's gateway answers unavailable and binds nothing.
#[tokio::test]
async fn an_unavailable_hub_leaves_the_memory_write_unavailable() {
    let Some(scoped) = Scoped::open().await else {
        return;
    };
    let (dead, _door) =
        door_gateway(Arc::new(failing_pool()), scoped.machine, scoped.home.path()).await;
    let call = memory_call(
        "create_memory",
        json!({"content": "fixture", "intent": "restrict"}),
    );
    let (_, bound) = scoped.bind(&*dead, scoped.bound, None, &call).await;
    assert!(
        matches!(bound, Err(PolicyError::Unavailable)),
        "an unreadable hub is unavailable, got {:?}",
        bound.err()
    );
}

/// Row 5: a session with no definition binding keeps its other native tools; only its memory
/// writes are refused. A bound session's non-memory call is bound with no classification.
#[tokio::test]
async fn a_session_without_a_binding_keeps_its_other_native_tools() {
    let Some(scoped) = Scoped::open().await else {
        return;
    };
    let read = memory_call(
        "search_memories",
        json!({"query": "fixture", "intent": "restrict"}),
    );
    for session in [scoped.unbound, scoped.bound] {
        let (_, bound) = scoped.bind(&*scoped.gateway, session, None, &read).await;
        assert!(
            matches!(bound, Ok(Some(_))),
            "a non-memory native call still binds, got {:?}",
            bound.err()
        );
    }
    let write = memory_call("create_memory", json!({"content": "fixture"}));
    let (_, bound) = scoped
        .bind(&*scoped.gateway, scoped.unbound, None, &write)
        .await;
    assert!(
        bound.is_err(),
        "an unbound session's memory write is refused"
    );
}

/// Row 6: the scope is evaluated on the call as finally dispatched. The rewritten arguments
/// match the restrict rule; the classification does not authorize the original call.
#[tokio::test]
async fn the_scope_is_evaluated_on_the_final_call() {
    let Some(scoped) = Scoped::open().await else {
        return;
    };
    let original = memory_call("create_memory", json!({"content": "fixture"}));
    let rewritten = memory_call(
        "create_memory",
        json!({"content": "fixture", "intent": "restrict"}),
    );
    let (context, bound) = scoped
        .bind(&*scoped.gateway, scoped.bound, None, &rewritten)
        .await;
    let bound = match bound {
        Ok(Some(bound)) => bound,
        other => panic!("the rewritten write binds, got {:?}", other.err()),
    };
    assert_eq!(scoped.policy_of(&context, &bound, &rewritten), "restrict");
    assert_eq!(
        scoped.policy_of(&context, &bound, &original),
        "Refused",
        "the classification is for the final call only"
    );
}

/// Row 8: the evaluation shares the one policy deadline. While the hub's session table is
/// locked, the evaluation cannot answer, and the write is unavailable once the deadline passes.
#[tokio::test]
async fn an_evaluation_past_the_policy_deadline_is_unavailable() {
    let Some(scoped) = Scoped::open().await else {
        return;
    };
    let call = memory_call(
        "create_memory",
        json!({"content": "fixture", "intent": "restrict"}),
    );
    let (parts, context) = scoped.admitted(scoped.bound, None).await;
    let locker = hub_client(scoped.hub.url()).await;
    locker
        .batch_execute("BEGIN; LOCK TABLE sessions IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("lock the session table");
    // Admission and authority are settled and the lock is held: only now arm the one deadline.
    let deadline = tokio::time::Instant::now() + SHORT;
    context
        .policy_not_after
        .set(deadline)
        .expect("set deadline once");
    let bound = tokio::time::timeout(
        BUDGET,
        bind_native_dispatch(
            &parts,
            &context,
            &call,
            Some(&*scoped.gateway),
            Some(&scoped.pool),
        ),
    )
    .await
    .expect("the bind answers by its deadline");
    let answered = tokio::time::Instant::now();
    locker
        .batch_execute("ROLLBACK")
        .await
        .expect("release the lock");
    assert!(
        matches!(bound, Err(PolicyError::Unavailable)),
        "an evaluation held past the deadline is unavailable, got {:?}",
        bound.err()
    );
    assert!(
        answered >= deadline,
        "the bind waited for the evaluation until the policy deadline"
    );
}

/// A synthetic family served as `gobby-memory`, whose write handler counts its calls.
struct CountedMemory(Arc<AtomicUsize>);

impl ToolFamily for CountedMemory {
    fn server(&self) -> ToolServer {
        let calls = Arc::clone(&self.0);
        let write = ToolDefinition::from_input_schema(
            "create_memory",
            "Counts its calls",
            json!({"type": "object", "properties": {
                "content": {"type": "string"},
                "intent": {"type": "string"},
                "session_id": {"type": "string"},
                "project_id": {"type": "string"},
            }}),
            move |_: ToolContext, _: Value| {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok::<Value, ToolError>(json!({"fixture": "memory result"}))
                }
            },
        );
        ToolServer::new(MEMORY, "Synthetic memory tools", vec![write])
    }
}

/// Row 10e, the inline edge: a hook rule's inline memory write through
/// `call_for_hook_session` whose installed-scope evaluation outlives the call's deadline is
/// unavailable, and its handler never runs. The lock is on `agent_runs`, which the scope owner
/// read joins and the hook session's own authority read does not, so only the evaluation waits.
#[tokio::test]
async fn an_inline_evaluation_past_the_call_deadline_makes_no_call() {
    let Some(scoped) = Scoped::open().await else {
        return;
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let registry = ToolRegistry::new(vec![Box::new(CountedMemory(Arc::clone(&calls)))])
        .expect("fixture registry");
    // A Native entry needs a table policy; the inline path dispatches through the registry and
    // never asks it, which the last assert pins.
    let policy = Arc::new(Counting::default());
    let table = BackendTable::new(
        [(ToolKey::new(MEMORY, "create_memory"), Backend::Native)],
        Some(Arc::clone(&policy) as Arc<dyn PreDispatch>),
    )
    .expect("fixture table");
    let tools = Arc::new(NativeTools::new(
        registry,
        table,
        Arc::new(CountingSessions::default()),
    ));
    let slot = NativeToolsSlot::default();
    slot.fill(&tools);
    let session = SessionBinding {
        session_id: scoped.bound,
        machine_id: scoped.machine,
        project_id: scoped.hub.project,
        source: "claude".to_owned(),
        external_id: "memory-scope-bound".to_owned(),
        agent_matches: true,
    };
    let installed = InstalledScope::fixture(Arc::clone(&scoped.pool));
    let arguments = || {
        memory_call(
            "create_memory",
            json!({"content": "fixture", "intent": "restrict"}),
        )
        .arguments
    };

    // Control: unlocked, the same call is classified and reaches the handler once.
    let control = call_for_hook_session(
        &scoped.pool,
        &slot,
        &session,
        (MEMORY, "create_memory"),
        arguments(),
        (&installed, tokio::time::Instant::now() + BUDGET, None, None),
    )
    .await;
    assert!(
        control.is_ok(),
        "control: the unlocked write runs: {control:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "control: one handler call");

    let locker = hub_client(scoped.hub.url()).await;
    locker
        .batch_execute("BEGIN; LOCK TABLE agent_runs IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("lock the agent run table");
    let deadline = tokio::time::Instant::now() + SHORT;
    let late = tokio::time::timeout(
        BUDGET,
        call_for_hook_session(
            &scoped.pool,
            &slot,
            &session,
            (MEMORY, "create_memory"),
            arguments(),
            (&installed, deadline, None, None),
        ),
    )
    .await
    .expect("the call answers by its deadline");
    let answered = tokio::time::Instant::now();
    locker
        .batch_execute("ROLLBACK")
        .await
        .expect("release the lock");
    assert_eq!(
        late,
        Err(InProcessDispatchError::SeamUnavailable),
        "an evaluation held past the call's deadline is unavailable"
    );
    assert!(
        answered >= deadline,
        "the call waited for the evaluation until its deadline"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the late write stamped no lease and reached no handler"
    );
    assert_eq!(
        policy.runs(),
        0,
        "the inline path never asks the table policy"
    );
}

/// Row 9: a pipeline step's memory write gets the installed answer for its run session and the
/// run's project, through the same gateway.
#[tokio::test]
async fn a_pipeline_steps_memory_write_gets_the_installed_answer() {
    let Some(scoped) = Scoped::open().await else {
        return;
    };
    let db = &scoped.hub.client;
    let local: Uuid = gobby_core::machine::read_local_machine_id()
        .expect("this host's machine id")
        .parse()
        .expect("a UUID machine id");
    let user = Uuid::new_v4();
    db.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'memory-scope-local@example.test', 'Fixture', 'fixture')",
        &[&user],
    )
    .await
    .expect("user row");
    db.execute(
        "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, 'memory-scope-local', $2)",
        &[&local, &user],
    )
    .await
    .expect("local machine row");
    let (session, run) = (Uuid::new_v4(), Uuid::new_v4());
    session_row(db, session, "memory-scope-step", local, scoped.hub.project).await;
    bind_definition(db, session, scoped.hub.project, scoped.definition).await;
    execution(db, run, None, scoped.hub.project).await;
    let row = step(db, run, "write-memory", "running").await;
    let fact = verify_run_fact(&scoped.pool, &run.to_string(), row, &scoped.project())
        .await
        .expect("the hub read succeeds")
        .expect("a running step verifies");
    let launcher = LauncherScope::unbound().with_run_fact(fact);
    let authority = EffectAuthority::daemon_owned(owned_authority(&run.to_string(), launcher));
    let (session, project) = (session.to_string(), scoped.project());
    let context =
        CallContext::new(&session, Some(project.clone())).with_authority(authority.clone());
    context
        .authorized_scope
        .set(AuthorizedScope::new(
            authority,
            Some(session),
            Some(project.clone()),
            Some(project),
        ))
        .expect("set scope once");
    context
        .policy_not_after
        .set(tokio::time::Instant::now() + BUDGET)
        .expect("set deadline once");
    let call = memory_call(
        "create_memory",
        json!({"content": "fixture", "intent": "restrict"}),
    );
    let answer = match bind_daemon_owned_step(&context, &call, &*scoped.gateway).await {
        Ok(bound) => scoped.policy_of(&context, &bound, &call),
        Err(error) => format!("{error:?}"),
    };
    assert_eq!(
        answer, "restrict",
        "the step's write is narrowed by the run session's rule"
    );
}

/// Row P: the preflight keeps no installed answer, so under it a native memory write is
/// refused before any handler runs.
#[tokio::test]
async fn under_the_preflight_a_native_memory_write_is_refused() {
    let Some(scoped) = Scoped::open().await else {
        return;
    };
    let preflight: Preflight = Preflight::new(WorkerHandle::new(watch::channel(None).1));
    let call = memory_call(
        "create_memory",
        json!({"content": "fixture", "intent": "restrict"}),
    );
    let (_, bound) = scoped.bind(&preflight, scoped.bound, None, &call).await;
    assert!(
        matches!(bound, Err(PolicyError::Refused)),
        "the preflight's memory write is refused, got {:?}",
        bound.err()
    );
}

async fn hub_client(url: &str) -> tokio_postgres::Client {
    let (client, io) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .expect("a hub connection");
    tokio::spawn(async move {
        let _ = io.await;
    });
    client
}
