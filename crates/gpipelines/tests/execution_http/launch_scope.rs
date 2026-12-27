use std::sync::{Arc, Mutex};

use super::{
    APPROVAL, Admission, Body, Caller, Method, PROJECT, StatusCode, Surface, execution_id,
};
use gobby_core::mcp::LauncherScope;
use gobby_pipelines::executor::{
    BoxFuture, ExecError, ToolCall, ToolCallFailure, ToolHost, ToolReply,
};
use gobby_pipelines::runs::RunRequest;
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
    assert!(
        status.is_client_error(),
        "approval unexpectedly answered {status}"
    );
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
        "launch_scope || jsonb_build_object('kind', 'unknown')".to_owned(),
        "launch_scope || jsonb_build_object('user_id', 'invalid')".to_owned(),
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
    surface
        .fx
        .sql(&format!("DELETE FROM users WHERE id = '{LAUNCHER}'"));
    assert_refused_without_consuming(&surface, id, &token);
}

#[test]
fn launch_scope_break_glass_refuses_with_the_token_unspent() {
    let Some(surface) = surface() else { return };
    let (id, token) = launch(&surface, Caller::BreakGlass);
    assert_refused_without_consuming(&surface, id, &token);
}

#[test]
fn launch_scope_cron_and_bound_without_user_keep_their_distinct_scopes() {
    let Some(surface) = surface() else { return };
    for (launcher, kind) in [
        (LauncherScope::unbound(), "no_request"),
        (LauncherScope::bound(None), "bound"),
    ] {
        let paused = surface
            .fx
            .run(surface.control.run_foreground(RunRequest {
                name: APPROVAL.to_owned(),
                inputs: Map::new(),
                project_id: PROJECT,
                session_id: None,
                continuation_prompt: None,
                launcher,
            }))
            .expect("launch accepted");
        let Err(ExecError::ApprovalRequired(gate)) = paused else {
            panic!("expected an approval gate, got {paused:?}");
        };
        let scope = stored_scope(&surface, gate.execution_id).expect("stored launch scope");
        assert_eq!(scope["kind"], kind);
        assert!(scope["user_id"].is_null());
        let (status, _) = surface.request(
            Method::POST,
            &format!("/approve/{}", gate.token),
            Body::empty(),
        );
        assert_eq!(status, StatusCode::OK, "{kind}");
        assert_eq!(stored_scope(&surface, gate.execution_id), Some(scope));
    }
}
