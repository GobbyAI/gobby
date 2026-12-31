//! The two Tasks reads production compiles Native, answered beside Python's own tools: one full
//! daemon runs both tools in Python, the other runs both Native, and every synthetic case must
//! answer the same status and the same JSON text on each.

use super::*;

const LIST_TASKS: &str = "list_tasks";
/// The agents' project's tasks, numbered in this order from `#1`.
const EPIC: &str = "7e000000-0000-4000-8000-000000000c01";
const BLOCKER: &str = "7e000000-0000-4000-8000-000000000c02";
const BLOCKED: &str = "7e000000-0000-4000-8000-000000000c03";
const CLOSED: &str = "7e000000-0000-4000-8000-000000000c04";
const ESCALATED: &str = "7e000000-0000-4000-8000-000000000c05";
/// The other project's `#1`.
const FOREIGN: &str = "7e000000-0000-4000-8000-000000000c06";
const MISSING: &str = "7e000000-0000-4000-8000-000000000cff";
const ATTESTATION: &str = "7e000000-0000-4000-8000-000000000ca1";
const AUTHOR: &str = "7e000000-0000-4000-8000-000000000ca2";
/// A project of 101 tasks, one more than a compact page may hold.
const BULK_PROJECT: &str = "7e000000-0000-4000-8000-000000000cb0";
/// Stands for the calling session, whose id differs between the two daemons.
const CALLER: &str = "<caller>";

/// A daemon with both reads Native, or both left to Python.
fn harness(native: bool) -> GatewayHarness {
    let keys = [GET_TASK, LIST_TASKS].map(|tool| format!("{TASKS}:{tool}"));
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(|context| {
                seed_project(context, OTHER_PROJECT, "fixture-other")?;
                seed_project(context, BULK_PROJECT, "fixture-bulk")
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: native,
            connect_fixture: false,
        },
        if native { &keys } else { &[] },
    )
}

/// An epic with a blocker, the task it blocks (claimed by `owner`), a closed task and an
/// escalated one, and a task of the other project. Every shown time is fixed.
fn seed(harness: &GatewayHarness, owner: &str) {
    harness.execute(
        "INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status,
                            category, review_fail_count, seq_num, path_cache, parent_task_id,
                            labels, claimed_by_session_id, closed_at, closed_reason, escalated_at,
                            escalation_reason, is_escalated, created_at, updated_at)
         SELECT id::uuid, project::uuid, title, 'Synthetic description', priority, kind, 'pending',
                'code', 0, seq, path, parent::uuid, labels::jsonb, owner::uuid,
                closed::timestamptz, CASE WHEN closed IS NOT NULL THEN 'done' END,
                escalated::timestamptz,
                CASE WHEN escalated IS NOT NULL THEN 'Synthetic escalation' END,
                escalated IS NOT NULL, created::timestamptz, created::timestamptz
         FROM (VALUES
            ($1, $7, 'Synthetic epic', 1, 'epic', 1, '1', NULL, '[]', NULL, NULL, NULL,
             '2026-01-01T00:00:00Z'),
            ($2, $7, 'Synthetic 100%_blocker', 3, 'task', 2, '1.2', $1, '[\"alpha\"]', NULL, NULL,
             NULL, '2026-01-02T00:00:00Z'),
            ($3, $7, 'Synthetic blocked', 2, 'bug', 3, '1.3', $1, '[\"alpha\", \"beta\"]', $9, NULL,
             NULL, '2026-01-03T00:00:00Z'),
            ($4, $7, 'Synthetic closed', 2, 'task', 4, '1.4', $1, '[]', NULL,
             '2026-01-05T00:00:00Z', NULL, '2026-01-04T00:00:00Z'),
            ($5, $7, 'Synthetic escalated', 0, 'task', 5, '5', NULL, '[]', NULL, NULL,
             '2026-01-06T00:00:00Z', '2026-01-05T00:00:00Z'),
            ($6, $8, 'Synthetic foreign', 2, 'task', 1, '1', NULL, '[]', NULL, NULL, NULL,
             '2026-01-06T00:00:00Z')
         ) AS seeded(id, project, title, priority, kind, seq, path, parent, labels, owner, closed,
                     escalated, created)",
        &[
            &EPIC,
            &BLOCKER,
            &BLOCKED,
            &CLOSED,
            &ESCALATED,
            &FOREIGN,
            &SEED_PROJECT_ID,
            &OTHER_PROJECT,
            &owner,
        ],
    );
    harness.execute(
        "INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category,
                            review_fail_count, seq_num, path_cache, labels, is_escalated,
                            created_at, updated_at)
         SELECT ('7e000000-0000-4000-8000-000000000' || lpad(n::text, 3, '0'))::uuid,
                $1::text::uuid, 'b', 2, 'bug', 'pending', 'code', 0, n, n::text, '[]',
                false, at, at
         FROM generate_series(1, 101) AS n,
              LATERAL (SELECT '2026-02-01T00:00:00Z'::timestamptz + n * interval '1 minute' AS at)",
        &[&BULK_PROJECT],
    );
    harness.execute(
        "INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
         VALUES ($1::text::uuid, $2::text::uuid, 'blocks', '2026-01-03T00:00:00Z')",
        &[&BLOCKED, &BLOCKER],
    );
    let attestation = json!({
        "id": ATTESTATION, "task_id": BLOCKED, "sequence": 1, "session_id": AUTHOR,
        "agent_definition": "synthetic-plain", "agent_definition_hash": "5e".repeat(32),
        "agent_capabilities": [], "kind": "synthetic-implementation", "result": "approved",
        "summary": "Synthetic implementation recorded.", "evidence": {}, "reference": null,
        "supersedes_id": null, "idempotency_key": null, "created_at": "2026-01-01T00:00:00+00:00",
    })
    .to_string();
    harness.execute(
        "INSERT INTO task_comments (id, task_id, author, author_type, body, created_at, updated_at)
         VALUES ($1::text::uuid, $2::text::uuid, $3, 'task_attestation', $4,
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        &[&ATTESTATION, &BLOCKED, &AUTHOR, &attestation],
    );
}

/// One ref more than a call may name.
fn too_many_refs() -> Value {
    json!({"refs": vec!["#1"; 101]})
}

/// One task more than a compact page may hold, asked of the project that has them.
fn past_the_compact_limit() -> Value {
    json!({"project": BULK_PROJECT, "view": "compact", "limit": 101})
}

/// The arguments of each compared call.
fn cases() -> Vec<(&'static str, Value)> {
    let mut cases = Vec::new();
    for reference in [
        "#1",
        "1",
        "1.3",
        BLOCKER,
        BLOCKED,
        CLOSED,
        ESCALATED,
        // Another project's task, by id and by number, and references that name none.
        FOREIGN,
        "fixture-other#1",
        "#999",
        MISSING,
        "no-such-task",
        "",
    ] {
        for brief in [true, false] {
            cases.push((GET_TASK, json!({"task_id": reference, "brief": brief})));
        }
    }
    cases.extend([(GET_TASK, json!({"task_id": "#3"})), (GET_TASK, json!({}))]);
    cases.extend(
        [
            json!({}),
            json!({"limit": 1}),
            json!({"limit": 2, "offset": 1}),
            json!({"offset": 99}),
            json!({"limit": 0}),
            json!({"offset": -1}),
            json!({"limit": "many"}),
            json!({"view": "wide"}),
            json!({"view": "compact"}),
            json!({"view": "compact", "limit": 2}),
            json!({"priority": 2}),
            json!({"task_type": "epic"}),
            json!({"task_type": "no-such-type"}),
            json!({"label": "beta"}),
            json!({"labels": ["alpha", "gamma"]}),
            json!({"labels": []}),
            json!({"closed": true}),
            json!({"closed": false}),
            json!({"claimed": true}),
            json!({"claimed": false}),
            json!({"escalated": true}),
            json!({"candidate": false}),
            json!({"state": "blocked"}),
            json!({"state": "closed"}),
            json!({"state": "no-such-state"}),
            json!({"parent_task_id": "#1"}),
            json!({"parent_task_id": EPIC, "closed": true, "view": "compact"}),
            json!({"parent_task_id": "#999"}),
            json!({"title_like": "%_b"}),
            json!({"sort_by": "hierarchy"}),
            json!({"sort_by": "priority"}),
            json!({"sort_by": "created_at"}),
            json!({"sort_by": "updated_at"}),
            json!({"sort_by": "no-such-sort"}),
            json!({"updated_since": "2026-01-04T00:00:00Z"}),
            json!({"updated_since": "2026-01-04T00:00:00"}),
            json!({"updated_since": "yesterday"}),
            json!({"all_projects": true, "title_like": "Synthetic"}),
            json!({"project": "fixture-other"}),
            json!({"project": OTHER_PROJECT}),
            json!({"project": "no-such-project"}),
            json!({"refs": ["#3", "#999", BLOCKER, FOREIGN, "#3"]}),
            json!({"refs": ["#3", "#999", BLOCKER], "view": "compact", "limit": 2}),
            json!({"refs": []}),
            too_many_refs(),
            past_the_compact_limit(),
        ]
        .map(|arguments| (LIST_TASKS, arguments)),
    );
    cases
}

/// Everything the two reads can see, as one text.
fn task_state(harness: &GatewayHarness) -> String {
    harness.query(
        "SELECT concat(
            (SELECT jsonb_agg(to_jsonb(t) ORDER BY t.id) FROM tasks t),
            (SELECT jsonb_agg(to_jsonb(d) ORDER BY d.id) FROM task_dependencies d),
            (SELECT jsonb_agg(to_jsonb(c) ORDER BY c.id) FROM task_comments c),
            (SELECT jsonb_agg(to_jsonb(p) ORDER BY p.id) FROM projects p))",
        &[],
    )[0]
    .get(0)
}

/// How often Python's own registry ran either read.
fn python_reads(harness: &GatewayHarness) -> usize {
    harness
        .backend_log()
        .iter()
        .filter(|record| {
            record["event"] == "internal_call"
                && record["server_name"] == TASKS
                && (record["tool_name"] == GET_TASK || record["tool_name"] == LIST_TASKS)
        })
        .count()
}

#[test]
fn unbound_operator_runs_native_task_reads_and_writes_without_python() {
    const UPDATE_TASK: &str = "update_task";
    const TITLE: &str = "Updated by the unbound operator through native MCP";
    let harness = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(|context| {
                seed_project(context, OTHER_PROJECT, "fixture-other")
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            connect_fixture: false,
        },
        &["gobby-tasks:get_task", "gobby-tasks:update_task"],
    );
    seed_tasks(&harness);
    let transport = harness.mcp_session();
    let read = harness.mcp_tool(
        &transport,
        "call_tool",
        json!({"server_name": TASKS, "tool_name": GET_TASK,
               "arguments": {"task_id": TASK, "brief": true}}),
    );
    let write = harness.mcp_tool(
        &transport,
        "call_tool",
        json!({"server_name": TASKS, "tool_name": UPDATE_TASK,
               "arguments": {"task_id": TASK, "title": TITLE}}),
    );
    let backend_log = harness.backend_log();
    let python_tools: Vec<_> = backend_log
        .iter()
        .filter(|entry| entry["event"] == "internal_call" && entry["server_name"] == TASKS)
        .filter_map(|entry| entry["tool_name"].as_str())
        .filter(|tool| [GET_TASK, UPDATE_TASK].contains(tool))
        .collect();
    assert!(python_tools.is_empty(), "Python handled {python_tools:?}");
    assert_eq!(read["isError"], false, "{read}");
    let text = read["content"][0]["text"]
        .as_str()
        .expect("the task reply contains tool text");
    let task: Value = serde_json::from_str(text).expect("the task reply is JSON");
    assert_eq!(task["id"], TASK);
    assert_eq!(write["isError"], false, "{write}");
    let rows = harness.query(
        "SELECT title FROM tasks WHERE id = $1::text::uuid",
        &[&TASK],
    );
    assert_eq!(rows[0].get::<_, String>(0), TITLE);
    harness.teardown();
}

#[test]
fn ordinary_browser_runs_native_task_reads_without_a_logical_session() -> anyhow::Result<()> {
    use anyhow::Context as _;
    use gobby_daemon::front_door::admission::cookie::{SESSION_COOKIE, token_hash};
    use std::time::Duration;

    let harness = harness(true);
    seed_tasks(&harness);
    let users = harness.query(
        "SELECT user_id::text FROM api_keys ORDER BY created_at LIMIT 1",
        &[],
    );
    let user: String = users
        .first()
        .context("the fixture has an operator key")?
        .get(0);
    let cookie = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    harness.execute(
        "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
         VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + interval '1 hour')",
        &[&user, &token_hash(&cookie)],
    );

    let mut headers = vec![("cookie", format!("{SESSION_COOKIE}={cookie}"))];
    let initialize = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "browser-fixture", "version": "1"},
        },
    });
    let wait = Duration::from_secs(30);
    let (status, response_headers, body) = harness
        .mcp_exchange("POST", &headers, Some(&initialize), wait)
        .context("browser initialize timed out")?;
    assert_eq!(status, 200, "browser initialize answered {body}");
    let transport = response_headers
        .into_iter()
        .find_map(|(name, value)| (name == "mcp-session-id").then_some(value))
        .context("browser initialize omitted the transport session")?;
    headers.push(("mcp-session-id", transport));

    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let (status, _, body) = harness
        .mcp_exchange("POST", &headers, Some(&initialized), wait)
        .context("browser initialized notification timed out")?;
    assert_eq!(
        status, 202,
        "browser initialized notification answered {body}"
    );

    let read = json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "call_tool", "arguments": {
            "server_name": TASKS, "tool_name": GET_TASK,
            "arguments": {"task_id": TASK, "brief": true},
        }},
    });
    let (status, _, body) = harness
        .mcp_exchange("POST", &headers, Some(&read), wait)
        .context("browser task read timed out")?;
    assert_eq!(status, 200, "browser task read answered {body}");
    assert_eq!(
        python_reads(&harness),
        0,
        "Python handled the browser task read"
    );
    let reply: Value = serde_json::from_str(
        body.lines()
            .find_map(|line| line.strip_prefix("data:").map(str::trim))
            .unwrap_or(body.trim()),
    )
    .context("browser task read must return JSON-RPC")?;
    let result = &reply["result"];
    assert_eq!(
        result["isError"], false,
        "browser task read returned {reply}"
    );
    let task: Value = serde_json::from_str(
        result["content"][0]["text"]
            .as_str()
            .context("browser task read omitted the task text")?,
    )?;
    assert_eq!(task["id"], TASK);

    // `#1` resolves only inside a project. Python takes one from the project header, and its
    // lookup by the session header never runs: nothing sets `app.state.session_manager`.
    let session = harness.agent_session(SEED_PROJECT_ID).session_id;
    let numbered = json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "call_tool", "arguments": {
            "server_name": TASKS, "tool_name": GET_TASK,
            "arguments": {"task_id": TASK_REF, "brief": true},
        }},
    });
    for (python_calls, header, value, refused) in [
        (1, "x-gobby-project-id", SEED_PROJECT_ID.to_owned(), false),
        (2, "x-gobby-session-id", session, true),
    ] {
        let mut scoped = headers.clone();
        scoped.push((header, value));
        let (status, _, body) = harness
            .mcp_exchange("POST", &scoped, Some(&numbered), wait)
            .with_context(|| format!("browser task read with {header} timed out"))?;
        let reply: Value = serde_json::from_str(
            body.lines()
                .find_map(|line| line.strip_prefix("data:").map(str::trim))
                .unwrap_or(body.trim()),
        )
        .with_context(|| format!("browser task read with {header} must return JSON-RPC"))?;
        assert_eq!(
            (status, &reply["result"]["isError"]),
            (200, &json!(refused)),
            "browser task read with {header} returned {reply}"
        );
        if refused {
            assert_eq!(
                reply["result"]["content"][0]["text"],
                "Error: Task #1 requires project_id for seq_num lookup"
            );
        }
        assert_eq!(
            python_reads(&harness),
            python_calls,
            "Python must run a browser call that carries {header}"
        );
    }
    harness.teardown();
    Ok(())
}

#[test]
fn native_get_task_returns_a_large_record_inline_and_offloaded() {
    let harness = harness(true);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let description = format!(
        "{}End of synthetic description.",
        "Synthetic line.\n".repeat(42_000)
    );
    let commits = json!((1..=240).map(|n| format!("{n:040x}")).collect::<Vec<_>>());
    harness.execute(
        "INSERT INTO tasks (id, project_id, title, description, commits, priority, task_type,
                            review_status, category, review_fail_count, seq_num, path_cache)
         VALUES ($1::text::uuid, $2::text::uuid, 'Synthetic large task', $3, $4::text::jsonb,
                 2, 'task', 'pending', 'code', 0, 1, '1')",
        &[&EPIC, &SEED_PROJECT_ID, &description, &commits.to_string()],
    );

    let call = |body: &Value| {
        let headers = with(agent.headers(), "x-gobby-mcp-wrapper-protocol-version", "1");
        let call_id = uuid::Uuid::new_v4().to_string();
        let headers = with(headers, "x-gobby-call-id", &call_id);
        let (status, text) = harness.post_with_deadline(
            CALL_PATH,
            &headers,
            body,
            Some(Instant::now() + Duration::from_secs(30)),
        );
        let answer: Value = serde_json::from_str(&text).expect("the wrapper reply is JSON");
        (status, answer)
    };
    let read = |reference, brief, offload| {
        let body = json!({
            "server_name": TASKS, "tool_name": GET_TASK, "offload": offload,
            "arguments": {"task_id": reference, "brief": brief},
        });
        let (status, answer) = call(&body);
        assert_eq!(status, 200, "brief={brief} offload={offload}");
        assert_eq!(
            answer["success"], true,
            "brief={brief} offload={offload} error_code={}",
            answer["error_code"]
        );
        answer["result"].clone()
    };

    let full = read(EPIC, false, false);
    assert_eq!(full["id"], EPIC);
    assert!(full["description"].as_str() == Some(description.as_str()));
    assert!(
        full["commits"] == commits,
        "full record lost linked commits"
    );

    for brief in [true, false] {
        let envelope = read("#1", brief, true);
        assert_eq!(envelope["offloaded"], true, "brief={brief}");
        let id = envelope["result_id"].as_str().expect("stored result id");
        let rows = harness.query(
            "SELECT content, total_chars, stored_chars FROM tool_results
             WHERE id::text = $1 AND project_id::text = $2 AND session_id::text = $3",
            &[&id, &SEED_PROJECT_ID, &agent.session_id],
        );
        assert_eq!(rows.len(), 1);
        let content: String = rows[0].get(0);
        let total: i64 = rows[0].get(1);
        let stored: i32 = rows[0].get(2);
        assert!((700_256..750_000).contains(&content.len()));
        assert_eq!(total, i64::from(stored));
        let page_request = json!({
            "server_name": "gobby-results", "tool_name": "get_tool_result",
            "arguments": {"result_id": id, "offset": 700_000, "limit": 256},
        });
        let (status, page) = call(&page_request);
        assert_eq!((status, &page["success"]), (200, &json!(true)));
        let expected_page = content.get(700_000..700_256).expect("ASCII fixture page");
        assert!(
            page["result"]["content"].as_str() == Some(expected_page),
            "the retrieved page differs from the stored result"
        );
        let task: Value = serde_json::from_str(&content).expect("complete JSON task");
        assert_eq!(task["id"], EPIC);
        assert!(task["description"].as_str() == Some(description.as_str()));
        if brief {
            assert!(task.get("commits").is_none());
        } else {
            assert!(task == full, "stored and inline full records differ");
        }
    }
    assert_eq!(python_reads(&harness), 0, "Python ran a Native read");
    harness.teardown();
}

/// The status and text of the tool list, both schemas and every case, asked by one agent.
fn answers(harness: &GatewayHarness) -> Vec<(String, u16, String)> {
    let agent = harness.agent_session(SEED_PROJECT_ID);
    seed(harness, &agent.session_id);
    let before = task_state(harness);
    let mut answers = Vec::new();
    let mut note = |asked: String, (status, answer): (u16, Value)| {
        let text = answer.to_string().replace(&agent.session_id, CALLER);
        answers.push((asked, status, text));
    };
    note(
        "the tool list".to_owned(),
        harness.get(&format!("/api/mcp/{TASKS}/tools")),
    );
    for tool in [GET_TASK, LIST_TASKS] {
        let body = json!({"server_name": TASKS, "tool_name": tool});
        note(
            format!("the schema of {tool}"),
            post(harness, "/api/mcp/tools/schema", &agent.headers(), &body),
        );
    }
    for (tool, arguments) in cases() {
        let body = json!({"server_name": TASKS, "tool_name": tool, "arguments": arguments});
        note(
            format!("{tool} {arguments}"),
            post(harness, CALL_PATH, &agent.headers(), &body),
        );
    }
    assert_eq!(task_state(harness), before, "a read changed task state");
    answers
}

#[test]
fn both_native_task_reads_answer_every_synthetic_case_as_python_does() {
    let proxy = harness(false);
    let python = answers(&proxy);
    assert!(
        python_reads(&proxy) > cases().len() / 2,
        "Python ran the reads it is the oracle for"
    );
    proxy.teardown();

    let harness = harness(true);
    let native = answers(&harness);
    assert_eq!(python_reads(&harness), 0, "Python ran a Native read");
    assert_eq!(native.len(), python.len());
    let differing: Vec<String> = native
        .iter()
        .zip(&python)
        .filter(|(native, python)| native != python)
        .map(|(native, python)| format!("native {native:?}\npython {python:?}"))
        .collect();
    assert!(differing.is_empty(), "{}", differing.join("\n\n"));
    // Equal refusals also compare equal, so the plain reads are first successes that name tasks.
    for (asked, named) in [
        (format!("{GET_TASK} {}", json!({"task_id": "#3"})), BLOCKER),
        (format!("{LIST_TASKS} {}", json!({})), ESCALATED),
    ] {
        let (_, status, text) = native
            .iter()
            .find(|(case, _, _)| *case == asked)
            .expect("a compared case");
        assert_eq!(*status, 200, "{asked}");
        assert!(
            text.contains(r#""success":true"#) && text.contains(named),
            "{asked}: {text}"
        );
    }

    let answered = |arguments: Value| -> Value {
        let asked = format!("{LIST_TASKS} {arguments}");
        let (_, _, text) = native
            .iter()
            .find(|(case, _, _)| *case == asked)
            .expect("a compared case");
        serde_json::from_str(text).expect("an answer is JSON")
    };
    let refused = answered(too_many_refs()).to_string();
    assert!(
        refused.contains("Resolve at most 100 refs per call"),
        "{refused}"
    );
    // Even the shortest rows fill the page's byte budget first, so no page can reach the limit
    // of 100 tasks: this case compares where the budget cuts.
    let page = &answered(past_the_compact_limit())["result"];
    assert_eq!(
        (&page["count"], &page["next_offset"], &page["total"]),
        (&json!(38), &json!(38), &json!(101)),
    );

    // A rule that names each tool blocks it before its handler runs.
    const RULE: &str = "fixture-refuse-task-reads";
    create_rule(
        &harness,
        RULE,
        json!({
            "event": "before_tool",
            "when": format!(
                "tool_input.get('server_name') == '{TASKS}' and \
                 tool_input.get('tool_name') in ['{GET_TASK}', '{LIST_TASKS}']"
            ),
            "effects": [{"type": "block", "reason": "Refused by the reads rule"}],
        }),
    );
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let runs = || -> i64 {
        harness.query(
            "SELECT count(*) FROM metrics_events WHERE event_type = 'tool_call'
             AND session_id = $1::text::uuid",
            &[&agent.session_id],
        )[0]
        .get(0)
    };
    for (tool, arguments) in [
        (GET_TASK, json!({"task_id": "#1"})),
        (LIST_TASKS, json!({})),
    ] {
        let body = json!({"server_name": TASKS, "tool_name": tool, "arguments": arguments});
        assert_blocked(&post(&harness, CALL_PATH, &agent.headers(), &body), RULE);
    }
    assert_eq!(runs(), 0, "a blocked read reached its handler");
    harness.teardown();
}
