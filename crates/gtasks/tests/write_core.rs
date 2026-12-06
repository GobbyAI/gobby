use anyhow::Result;
use axum::http::Request;
use gobby_core::route_family::RouteFamily;
use gobby_tasks::family::TasksFamily;
use serde_json::{Value, json};

macro_rules! recording {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../tests/contracts/v3/",
            $name,
            ".json"
        )))?
    };
}

fn native_claims(method: &str, path: &str) -> Result<bool> {
    let (parts, ()) = Request::builder()
        .method(method)
        .uri(path)
        .body(())?
        .into_parts();
    Ok(RouteFamily::<()>::claims(&TasksFamily::new(), &parts))
}

fn task_recording_has_no_changes(case: &Value) {
    assert_eq!(case["db_delta"][0]["table"], "tasks");
    assert_eq!(
        case["db_delta"][0]["recorded"],
        json!({"added": [], "removed": [], "changed": []}),
        "{}",
        case["name"]
    );
}

#[test]
fn create_preserves_allocation_and_atomic_authority() -> Result<()> {
    let created = recording!("tasks_http_create_with_parent");
    let request = &created["request"]["body"];
    let body = &created["response"]["body"];
    let added = &created["db_delta"][0]["recorded"]["added"];
    assert_eq!(created["response"]["status"], 201);
    assert_eq!(body["seq_num"], 2);
    assert_eq!(body["path_cache"], "1.2");
    assert_eq!(body["state"]["name"], "open");
    assert_eq!(body["priority"], 2);
    assert_eq!(body["task_type"], "task");
    assert_eq!(added.as_array().map(Vec::len), Some(1));
    for key in ["parent_task_id", "project_id", "title"] {
        assert_eq!(body[key], request[key]);
        assert_eq!(added[0][key], request[key]);
    }

    let refused = recording!("tasks_http_create_code_without_domain");
    assert_eq!(refused["response"]["status"], 400);
    assert_eq!(
        refused["response"]["body"]["detail"],
        "Code tasks require implementation_domain."
    );
    task_recording_has_no_changes(&refused);

    assert!(
        native_claims("POST", "/api/tasks")?,
        "POST /api/tasks fell through to the proxy"
    );
    Ok(())
}

#[test]
fn patch_and_delete_keep_tree_and_postcommit_intent() -> Result<()> {
    assert_empty_patch_recording()?;
    assert_branch_move_recording()?;

    let omitted = recording!("tasks_http_update_title");
    assert_eq!(omitted["response"]["status"], 200);
    let changed = &omitted["db_delta"][0]["recorded"]["changed"];
    assert_eq!(changed.as_array().map(Vec::len), Some(1));
    assert_eq!(changed[0]["column"], "title");

    let explicit_null = recording!("tasks_http_update_null_description");
    assert_eq!(explicit_null["response"]["status"], 200);
    assert_eq!(
        explicit_null["response"]["body"]["description"],
        Value::Null
    );
    let changed = &explicit_null["db_delta"][0]["recorded"]["changed"];
    assert_eq!(changed[0]["column"], "description");
    assert!(changed[0]["before"].is_string());
    assert_eq!(changed[0]["after"], Value::Null);

    let invalid = recording!("tasks_http_update_unknown_field");
    assert_eq!(invalid["response"]["status"], 400);
    assert_eq!(
        invalid["response"]["body"]["detail"],
        "Unsupported task field(s): status."
    );
    task_recording_has_no_changes(&invalid);

    let detached = recording!("tasks_http_update_null_parent_task_id");
    assert_eq!(detached["response"]["status"], 200);
    let changed = &detached["db_delta"][0]["recorded"]["changed"];
    assert_eq!(changed[0]["column"], "parent_task_id");
    assert!(changed[0]["before"].is_string());
    assert_eq!(changed[0]["after"], Value::Null);
    assert_eq!(changed[1]["column"], "path_cache");
    assert_eq!(changed[1]["before"], "1.2");
    assert_eq!(changed[1]["after"], "2");

    let deleted = recording!("tasks_http_delete_vacated_parent");
    assert_eq!(deleted["response"]["status"], 200);
    let delta = &deleted["db_delta"][0]["recorded"];
    assert_eq!(delta["removed"][0]["id"], deleted["response"]["body"]["id"]);
    assert_eq!(
        delta["changed"][1]["key"]["id"],
        delta["removed"][0]["parent_task_id"]
    );
    assert_eq!(delta["changed"][1]["column"], "state_bucket");
    assert_eq!(delta["changed"][1]["before"], "open");
    assert_eq!(delta["changed"][1]["after"], "closed");

    let path = deleted["request"]["path"]
        .as_str()
        .expect("recorded task path");
    assert!(
        !native_claims("PATCH", path)?,
        "PATCH requires the shared field-presence contract"
    );
    assert!(
        native_claims("DELETE", path)?,
        "DELETE {path} fell through to the proxy"
    );
    Ok(())
}

fn assert_empty_patch_recording() -> Result<()> {
    let recorded = recording!("tasks_http_update_empty_body");
    assert_eq!(recorded["request"]["body"], json!({}));
    assert_eq!(recorded["response"]["status"], 200);
    let task = &recorded["response"]["body"];
    assert_eq!(task["id"], "a42f0522-f299-5fa1-86aa-62b271360001");
    assert_eq!(task["title"], "Synthetic original task");
    assert_eq!(task["ref"], "#1");
    assert_eq!(task["state"]["name"], "open");
    assert_eq!(task.get("owner_session_ref"), Some(&Value::Null));
    task_recording_has_no_changes(&recorded);
    Ok(())
}

fn assert_branch_move_recording() -> Result<()> {
    let recorded = recording!("tasks_http_update_branch_parent");
    assert_eq!(recorded["response"]["status"], 200);
    let branch = "f3988fec-8b81-576d-a6a2-9489a14a0002";
    let descendant = "f3988fec-8b81-576d-a6a2-9489a14a0003";
    let old_parent = "f3988fec-8b81-576d-a6a2-9489a14a0001";
    let new_parent = "f3988fec-8b81-576d-a6a2-9489a14a0004";
    let task = &recorded["response"]["body"];
    assert_eq!(task["id"], branch);
    assert_eq!(task["parent_task_id"], new_parent);
    assert_eq!(task["path_cache"], "4.2");
    assert_eq!(recorded["db_delta"][0]["table"], "tasks");
    assert_eq!(
        recorded["db_delta"][0]["recorded"],
        json!({
            "added": [],
            "removed": [],
            "changed": [
                {"key": {"id": branch}, "column": "parent_task_id", "before": old_parent, "after": new_parent},
                {"key": {"id": branch}, "column": "path_cache", "before": "1.2", "after": "4.2"},
                {"key": {"id": descendant}, "column": "path_cache", "before": "1.2.3", "after": "4.2.3"}
            ]
        })
    );
    Ok(())
}

#[test]
fn blocking_edges_serialize_with_python() -> Result<()> {
    let repeat = recording!("tasks_http_dependency_add_repeat");
    let body = &repeat["response"]["body"];
    assert_eq!(repeat["response"]["status"], 201);
    assert_eq!(body["id"], 901201);
    assert_eq!(body["depends_on"], repeat["request"]["body"]["depends_on"]);
    assert_eq!(
        repeat["db_delta"][0]["recorded"]["changed"][0]["column"],
        "updated_at"
    );
    assert_eq!(
        repeat["db_delta"][1]["recorded"],
        json!({"added": [], "removed": [], "changed": []})
    );

    let partial = recording!("tasks_mcp_create_task_dependency_cycle");
    let result = &partial["response"]["result"];
    assert_eq!(partial["response"]["success"], true);
    assert_eq!(
        result["dependency_errors"],
        json!(["Cycle detected for '#1'"])
    );
    assert_eq!(
        partial["db_delta"][0]["recorded"]["added"][0]["id"],
        result["id"]
    );
    let edge = &partial["db_delta"][1]["recorded"]["added"][0];
    assert_ne!(edge["task_id"], result["id"]);
    assert_eq!(edge["depends_on"], result["id"]);
    assert_eq!(edge["dep_type"], "blocks");

    let self_edge = recording!("tasks_mcp_add_dependency_self");
    assert_eq!(
        self_edge["response"]["error"],
        "Task cannot depend on itself"
    );
    let cycle = recording!("tasks_mcp_add_dependency_real_cycle");
    assert_eq!(cycle["response"]["success"], false);
    assert!(
        cycle["response"]["error"]
            .as_str()
            .is_some_and(|error| error.ends_with("would create a cycle"))
    );
    for refused in [self_edge, cycle] {
        assert_eq!(refused["db_delta"][0]["table"], "task_dependencies");
        assert_eq!(
            refused["db_delta"][0]["recorded"],
            json!({"added": [], "removed": [], "changed": []})
        );
    }

    let path = repeat["request"]["path"]
        .as_str()
        .expect("recorded dependency path");
    let claims_add = native_claims("POST", path)?;
    let claims_remove = native_claims(
        "DELETE",
        &format!(
            "{path}/{}",
            body["depends_on"].as_str().expect("recorded blocker")
        ),
    )?;
    assert!(
        claims_add && claims_remove,
        "dependency dispatch fell through to the proxy: HTTP add={claims_add}, remove={claims_remove}"
    );
    Ok(())
}

#[test]
fn mutation_scope_policy_and_fence_fail_closed() -> Result<()> {
    assert_allowed_python_update_recordings()?;
    assert_foreign_claim_refusal_recording()?;

    let protected = recording!("tasks_mcp_authority_protected_update");
    assert_eq!(protected["response"]["success"], false);
    assert_eq!(
        protected["response"]["error"],
        "Task mutation refused: task #1 is a protected subtree root."
    );
    task_recording_has_no_changes(&protected);

    let unconfined = recording!("tasks_mcp_authority_foreign_project_update");
    assert_eq!(unconfined["response"]["success"], true);
    let changed = &unconfined["db_delta"][0]["recorded"]["changed"];
    assert_eq!(changed.as_array().map(Vec::len), Some(1));
    assert_eq!(changed[0]["column"], "title");
    assert_ne!(changed[0]["before"], changed[0]["after"]);
    Ok(())
}

fn assert_allowed_python_update_recordings() -> Result<()> {
    let allowed = [
        // Dormant on S1. Python skips mutation checks without a caller.
        // src/gobby/mcp_proxy/tools/tasks/_authorization.py:141-143.
        recording!("tasks_mcp_update_context_absent"),
        // Dormant on S1 and ruling 7. Python skips checks for the unspawned operator.
        // src/gobby/mcp_proxy/tools/tasks/_authorization.py:147-149.
        recording!("tasks_mcp_update_context_default"),
        // Dormant on S1. Python allows the holder to update their own claimed task.
        // src/gobby/tasks/lifecycle_access.py:84-86.
        recording!("tasks_mcp_update_context_holder"),
        // Dormant on S1. Python skips checks for a definition that opts out.
        // src/gobby/mcp_proxy/tools/tasks/_authorization.py:150-154.
        recording!("tasks_mcp_update_context_opted_out"),
    ];
    for case in allowed {
        let name = &case["name"];
        let args = &case["invocation"]["arguments"];
        assert_eq!(case["response"]["success"], true, "{name}");
        assert_eq!(case["db_delta"][0]["table"], "tasks", "{name}");
        assert_eq!(
            case["db_delta"][0]["recorded"],
            json!({
                "added": [],
                "removed": [],
                "changed": [{
                    "key": {"id": args["task_id"]},
                    "column": "title",
                    "before": "Synthetic original task",
                    "after": "Synthetic renamed task"
                }]
            }),
            "{name}"
        );
    }
    Ok(())
}

fn assert_foreign_claim_refusal_recording() -> Result<()> {
    // Dormant on S1. Python applies the spawned caller's definition and checks the claim.
    // src/gobby/mcp_proxy/tools/tasks/_authorization.py:150-159 and
    // src/gobby/tasks/lifecycle_access.py:84-86.
    let case = recording!("tasks_mcp_update_context_spawned");
    assert_eq!(case["response"]["success"], false);
    assert_eq!(
        case["response"]["error"],
        "Task mutation refused: task #1 is claimed by session 'badb532f-6283-50ed-aa5e-4b3ddb74fc63'."
    );
    task_recording_has_no_changes(&case);
    Ok(())
}
