use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicUsize, Ordering},
};

use super::{
    APPROVAL, Admission, Body, Caller, Method, PROJECT, StatusCode, Surface, execution_id,
};
use gobby_core::mcp::LauncherScope;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_pipelines::executor::{
    BoxFuture, ExecError, ToolCall, ToolCallFailure, ToolHost, ToolReply,
};
use gobby_pipelines::runs::{ResumeRequest, RunRequest};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const LAUNCHER: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0081);

fn surface() -> Option<Surface> {
    fixture(None)
}

fn fixture(probe: Option<Arc<dyn ToolHost>>) -> Option<Surface> {
    let with_probe = probe.is_some();
    let surface = Surface::with_tools(probe)?;
    let mut case =
        surface.oracle["approvals"]["http_approve"]["waiting_database"]["execution"].clone();
    if with_probe {
        let mut definition = super::json_text(&case["definition_json"]);
        definition["steps"]
            .as_array_mut()
            .expect("pipeline steps")
            .push(json!({
                "id": "verify-launcher",
                "mcp": {"server": "fixture", "tool": "read_launcher"},
            }));
        case["definition_json"] = Value::String(definition.to_string());
    }
    surface.seed_definition(&case);
    surface.fx.sql(&format!(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ('{LAUNCHER}', 'launcher@example.invalid', 'Test launcher', 'unused')"
    ));
    Some(surface)
}

#[derive(Default)]
struct ScopeProbe(Mutex<Vec<LauncherScope>>);

impl ToolHost for ScopeProbe {
    fn call(&self, call: ToolCall) -> BoxFuture<'_, Result<ToolReply, ToolCallFailure>> {
        Box::pin(async move {
            self.0.lock().expect("scope probe").push(call.launcher);
            Ok(ToolReply::Value(json!({"success": true})))
        })
    }
}

#[derive(Default)]
struct ForeignParentProbe {
    pool: OnceLock<Arc<Pool>>,
    dispatched_children: AtomicUsize,
}

impl ToolHost for ForeignParentProbe {
    fn call(&self, call: ToolCall) -> BoxFuture<'_, Result<ToolReply, ToolCallFailure>> {
        Box::pin(async move {
            if call.tool == "replace_parent_scope" {
                let foreign = super::FOREIGN.to_string();
                let updated = self
                    .pool
                    .get()
                    .expect("isolated test pool")
                    .transaction(None, async |tx| {
                        let count = tx
                            .execute(
                                "UPDATE pipeline_executions SET launch_scope =
                                 launch_scope || jsonb_build_object('project_id', $2::text)
                             WHERE id = $1 AND launch_scope IS NOT NULL",
                                &[&call.execution_id, &foreign],
                            )
                            .await?;
                        Ok::<_, TransactionError>(count)
                    })
                    .await
                    .expect("replace the parent's stored project scope");
                assert_eq!(updated, 1, "native launch records the scope");
            } else {
                assert_eq!(call.tool, "read_launcher");
                self.dispatched_children.fetch_add(1, Ordering::SeqCst);
            }
            Ok(ToolReply::Value(json!({"success": true})))
        })
    }
}

fn launch(surface: &Surface, caller: Caller) -> (Uuid, String) {
    let (status, body) = surface.fx.run(surface.send(
        Method::POST,
        "/run",
        Admission::Admitted(caller),
        Body::from(json!({"name": APPROVAL, "project_id": PROJECT}).to_string()),
    ));
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(body.get("launch_scope").is_none());
    (
        execution_id(&body),
        body["token"].as_str().expect("approval token").to_owned(),
    )
}

fn pause_run(
    surface: &Surface,
    session_id: Option<Uuid>,
    launcher: LauncherScope,
) -> (Uuid, String) {
    let paused = surface
        .fx
        .run(surface.control.run_foreground(RunRequest {
            name: APPROVAL.to_owned(),
            inputs: Map::new(),
            project_id: PROJECT,
            session_id,
            continuation_prompt: None,
            launcher,
        }))
        .expect("launch accepted");
    let Err(ExecError::ApprovalRequired(gate)) = paused else {
        panic!("expected an approval gate, got {paused:?}");
    };
    (gate.execution_id, gate.token)
}

fn stored_scope(surface: &Surface, id: Uuid) -> Option<Value> {
    surface
        .fx
        .query_one(
            "SELECT launch_scope FROM pipeline_executions WHERE id = $1",
            &[&id],
        )
        .get(0)
}

fn assert_refused_without_consuming(surface: &Surface, id: Uuid, token: &str) {
    let store = surface.fx.store_for(Some(PROJECT));
    let before = (
        surface.fx.run(store.get_execution(id)).expect("run row"),
        surface
            .fx
            .run(store.get_steps_for_execution(id))
            .expect("step rows"),
    );
    let before_scope = stored_scope(surface, id);
    let (status, body) = surface.request(Method::POST, &format!("/approve/{token}"), Body::empty());
    assert_eq!(status, StatusCode::CONFLICT, "scope refusal: {body}");
    assert_eq!(body["code"], "launch_scope_unavailable");
    assert!(body.get("launch_scope").is_none());
    assert_eq!(
        (
            surface.fx.run(store.get_execution(id)).expect("run row"),
            surface
                .fx
                .run(store.get_steps_for_execution(id))
                .expect("step rows"),
        ),
        before
    );
    assert_eq!(stored_scope(surface, id), before_scope);
    assert!(
        surface
            .fx
            .run(store.get_step_by_approval_token(token))
            .expect("token read")
            .is_some()
    );
}

#[test]
fn launch_scope_approval_preserves_the_original_browser_user() {
    let probe = Arc::new(ScopeProbe::default());
    let Some(surface) = fixture(Some(probe.clone())) else {
        return;
    };
    let (id, token) = launch(
        &surface,
        Caller::Browser {
            user_id: LAUNCHER.to_string(),
        },
    );
    let scope = stored_scope(&surface, id).expect("native launch records the scope");
    assert_eq!(scope["user_id"], LAUNCHER.to_string());
    let (status, reply) =
        surface.request(Method::POST, &format!("/approve/{token}"), Body::empty());
    assert_eq!(status, StatusCode::OK);
    assert!(reply.get("launch_scope").is_none());
    let (status, detail) = surface.request(Method::GET, &format!("/{id}"), Body::empty());
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["id"], id.to_string());
    assert!(detail.get("launch_scope").is_none());
    let (status, list) = surface.request(
        Method::GET,
        &format!("/executions?project_id={PROJECT}&pipeline_name={APPROVAL}"),
        Body::empty(),
    );
    assert_eq!(status, StatusCode::OK);
    let item = &list["executions"][0];
    assert_eq!(item["id"], id.to_string());
    assert!(item.get("launch_scope").is_none());
    assert_eq!(stored_scope(&surface, id), Some(scope));
    assert_eq!(
        *probe.0.lock().expect("scope probe"),
        vec![LauncherScope::bound(Some(LAUNCHER.to_string()))]
    );
}

#[test]
fn launch_scope_missing_or_foreign_refuses_with_the_token_unspent() {
    let probe = Arc::new(ScopeProbe::default());
    let Some(surface) = fixture(Some(probe.clone())) else {
        return;
    };
    for invalid in [
        "NULL".to_owned(),
        "'{}'::jsonb".to_owned(),
        "launch_scope - 'kind'".to_owned(),
        "launch_scope - 'user_id'".to_owned(),
        "launch_scope || jsonb_build_object('kind', 'unknown')".to_owned(),
        "launch_scope || jsonb_build_object('user_id', 'invalid')".to_owned(),
        "launch_scope || jsonb_build_object('session_id', '77310000-0000-4000-8000-000000000098')"
            .to_owned(),
        "launch_scope || jsonb_build_object('machine_id', '77310000-0000-4000-8000-000000000099')"
            .to_owned(),
        format!(
            "launch_scope || jsonb_build_object('project_id', '{}')",
            super::FOREIGN
        ),
    ] {
        let (id, token) = launch(
            &surface,
            Caller::Browser {
                user_id: LAUNCHER.to_string(),
            },
        );
        assert!(stored_scope(&surface, id).is_some());
        surface.fx.sql(&format!(
            "UPDATE pipeline_executions SET launch_scope = {invalid} WHERE id = '{id}'"
        ));
        assert_refused_without_consuming(&surface, id, &token);
    }
    assert!(probe.0.lock().expect("scope probe").is_empty());
}

#[test]
fn launch_scope_deleted_user_refuses_with_the_token_unspent() {
    let Some(surface) = surface() else { return };
    let (id, token) = launch(
        &surface,
        Caller::Browser {
            user_id: LAUNCHER.to_string(),
        },
    );
    let scope = stored_scope(&surface, id).expect("native launch records the scope");
    assert_eq!(scope["kind"], "bound");
    assert_eq!(scope["user_id"], LAUNCHER.to_string());
    surface
        .fx
        .sql(&format!("DELETE FROM users WHERE id = '{LAUNCHER}'"));
    assert_refused_without_consuming(&surface, id, &token);
}

#[test]
fn launch_scope_break_glass_refuses_with_the_token_unspent() {
    let Some(surface) = surface() else { return };
    let (id, token) = launch(&surface, Caller::BreakGlass);
    let scope = stored_scope(&surface, id).expect("native launch records the scope");
    assert_eq!(scope["kind"], "break_glass");
    assert_refused_without_consuming(&surface, id, &token);
}

#[test]
fn launch_scope_cron_internal_and_bound_without_user_keep_their_distinct_scopes() {
    let probe = Arc::new(ScopeProbe::default());
    let Some(surface) = fixture(Some(probe.clone())) else {
        return;
    };
    let internal = Caller::Internal {
        family: "pipeline-fixture",
        on_behalf: None,
    };
    let Caller::DaemonOwned {
        launcher: internal_scope,
        ..
    } = Caller::daemon_owned(Some(&internal), None, None)
    else {
        panic!("expected daemon-owned caller");
    };
    for (launcher, kind) in [
        (LauncherScope::unbound(), "no_request"),
        (internal_scope, "internal"),
        (LauncherScope::bound(None), "bound"),
    ] {
        let (id, token) = pause_run(&surface, None, launcher.clone());
        let scope = stored_scope(&surface, id).expect("native launch records the scope");
        assert_eq!(scope["kind"], kind);
        if kind == "bound" {
            assert_eq!(scope.get("user_id"), Some(&Value::Null));
        }
        let (status, _) =
            surface.request(Method::POST, &format!("/approve/{token}"), Body::empty());
        assert_eq!(status, StatusCode::OK, "{kind}");
        assert_eq!(stored_scope(&surface, id), Some(scope));
        assert_eq!(
            std::mem::take(&mut *probe.0.lock().expect("scope probe")),
            vec![launcher],
            "{kind}"
        );
    }
}

#[test]
fn launch_scope_retained_ended_session_preserves_the_original_user() {
    use super::executor_support::CALLER;

    let probe = Arc::new(ScopeProbe::default());
    let Some(surface) = fixture(Some(probe.clone())) else {
        return;
    };
    let launcher = LauncherScope::bound(Some(LAUNCHER.to_string()));
    let (id, token) = pause_run(&surface, Some(CALLER), launcher.clone());
    let scope = stored_scope(&surface, id).expect("native launch records the scope");
    assert_eq!(scope["session_id"], CALLER.to_string());
    assert_eq!(scope["user_id"], LAUNCHER.to_string());
    surface.fx.sql(&format!(
        "UPDATE sessions SET status = 'deleted' WHERE id = '{CALLER}'"
    ));
    let (status, reply) =
        surface.request(Method::POST, &format!("/approve/{token}"), Body::empty());
    assert_eq!(status, StatusCode::OK, "retained session: {reply}");
    assert_eq!(stored_scope(&surface, id), Some(scope));
    assert_eq!(*probe.0.lock().expect("scope probe"), vec![launcher]);
}

#[test]
fn launch_scope_nested_run_copies_its_same_project_parent() {
    const PARENT: &str = "synthetic-scope-parent";
    const CHILD: &str = "synthetic-scope-child";

    let probe = Arc::new(ScopeProbe::default());
    let Some(surface) = fixture(Some(probe.clone())) else {
        return;
    };
    for definition in [
        json!({"name": PARENT, "steps": [{"id": "child", "invoke_pipeline": CHILD}]}),
        json!({"name": CHILD, "steps": [{
            "id": "verify-launcher",
            "mcp": {"server": "fixture", "tool": "read_launcher"}
        }]}),
    ] {
        surface.seed_definition(&json!({"definition_json": definition.to_string()}));
    }
    let launcher = LauncherScope::bound(Some(LAUNCHER.to_string()));
    let parent = surface
        .fx
        .run(surface.control.run_foreground(RunRequest {
            name: PARENT.to_owned(),
            inputs: Map::new(),
            project_id: PROJECT,
            session_id: None,
            continuation_prompt: None,
            launcher: launcher.clone(),
        }))
        .expect("launch accepted")
        .expect("parent completed");
    let scope = stored_scope(&surface, parent.id).expect("native launch records the scope");
    assert_eq!(scope["kind"], "bound");
    assert_eq!(scope["user_id"], LAUNCHER.to_string());
    let child = surface
        .fx
        .executions()
        .into_iter()
        .find(|row| row.pipeline_name == CHILD)
        .expect("child execution");
    assert_eq!(child.project_id, PROJECT);
    assert_eq!(child.parent_execution_id, Some(parent.id));
    assert_eq!(stored_scope(&surface, child.id), Some(scope));
    assert_eq!(*probe.0.lock().expect("scope probe"), vec![launcher]);
}

#[test]
fn launch_scope_nested_run_refuses_a_parent_scope_from_another_project() {
    const PARENT: &str = "synthetic-foreign-scope-parent";
    const CHILD: &str = "synthetic-foreign-scope-child";

    let probe = Arc::new(ForeignParentProbe::default());
    let Some(surface) = fixture(Some(probe.clone())) else {
        return;
    };
    assert!(probe.pool.set(surface.fx.pool()).is_ok());
    for definition in [
        json!({"name": PARENT, "steps": [
            {"id": "replace-scope", "mcp": {"server": "fixture", "tool": "replace_parent_scope"}},
            {"id": "child", "invoke_pipeline": CHILD}
        ]}),
        json!({"name": CHILD, "steps": [{
            "id": "verify-launcher", "mcp": {"server": "fixture", "tool": "read_launcher"}
        }]}),
    ] {
        surface.seed_definition(&json!({"definition_json": definition.to_string()}));
    }
    let result = surface
        .fx
        .run(surface.control.run_foreground(RunRequest {
            name: PARENT.to_owned(),
            inputs: Map::new(),
            project_id: PROJECT,
            session_id: None,
            continuation_prompt: None,
            launcher: LauncherScope::bound(Some(LAUNCHER.to_string())),
        }))
        .expect("parent launch accepted");
    assert!(result.is_err(), "foreign parent scope was accepted");
    let runs = surface.fx.executions();
    assert_eq!(runs.len(), 1, "foreign scope must create no child row");
    assert_eq!(runs[0].pipeline_name, PARENT);
    assert_eq!(runs[0].project_id, PROJECT);
    assert_eq!(
        stored_scope(&surface, runs[0].id).expect("parent scope")["project_id"],
        super::FOREIGN.to_string()
    );
    assert_eq!(probe.dispatched_children.load(Ordering::SeqCst), 0);
}

#[test]
fn launch_scope_resume_without_the_original_record_changes_no_run_rows() {
    let probe = Arc::new(ScopeProbe::default());
    let Some(surface) = fixture(Some(probe.clone())) else {
        return;
    };
    let launcher = LauncherScope::bound(Some(LAUNCHER.to_string()));
    let (id, _) = pause_run(&surface, None, launcher);
    assert!(stored_scope(&surface, id).is_some());
    surface.fx.sql(&format!(
        "UPDATE pipeline_executions SET status = 'failed', launch_scope = NULL WHERE id = '{id}';
         UPDATE step_executions SET status = 'failed', approval_token = NULL
         WHERE execution_id = '{id}' AND status = 'waiting_approval'"
    ));
    let before = (surface.fx.execution(id), surface.fx.steps(id));
    let refused = surface
        .fx
        .run(surface.control.resume(ResumeRequest {
            execution_id: id,
            project_id: PROJECT,
            session_id: None,
            from_step: None,
            launcher: LauncherScope::bound(Some(super::OPERATOR.to_string())),
        }))
        .expect("resume refusal answer");
    assert_eq!(refused["error_code"], "launch_scope_unavailable");
    assert_eq!(refused["success"], false);
    assert_eq!((surface.fx.execution(id), surface.fx.steps(id)), before);
    assert!(stored_scope(&surface, id).is_none());
    assert!(probe.0.lock().expect("scope probe").is_empty());
}

#[test]
fn launch_scope_rejection_can_settle_a_run_with_no_scope() {
    let probe = Arc::new(ScopeProbe::default());
    let Some(surface) = fixture(Some(probe.clone())) else {
        return;
    };
    let (id, token) = launch(&surface, Caller::BreakGlass);
    assert!(stored_scope(&surface, id).is_some());
    surface.fx.sql(&format!(
        "UPDATE pipeline_executions SET launch_scope = NULL WHERE id = '{id}'"
    ));
    assert_refused_without_consuming(&surface, id, &token);
    let (status, body) = surface.request(Method::POST, &format!("/reject/{token}"), Body::empty());
    assert_eq!(status, StatusCode::OK, "reject response: {body}");
    let store = surface.fx.store_for(Some(PROJECT));
    assert!(
        surface
            .fx
            .run(store.get_step_by_approval_token(&token))
            .expect("token read")
            .is_none()
    );
    let execution = surface
        .fx
        .run(store.get_execution(id))
        .expect("run read")
        .expect("rejected run");
    assert_eq!(
        execution.status,
        gobby_pipelines::executions::ExecutionStatus::Cancelled
    );
    assert!(probe.0.lock().expect("scope probe").is_empty());
}
