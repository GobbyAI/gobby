//! Native ingress witnesses using installed synthetic rules and an isolated hub.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    FrontDoor, HUB_MACHINE_ID, Home, PEER, PROJECT_ID, checkout, claude_payload,
    compose_with_environment, connect_readwrite_without_grant, delivery, door_over, hook_post,
    observe, run_pool, seed_rule_hub, unkeyed_resolver,
};

const RULE: &str = "synthetic-hook-command";
const SKILL: &str = "synthetic-hook-fixture";
const SCRIPT: &str = "observe.sh";
const REPLY: &str = "context from the installed synthetic script";
/// The allowance of a row that asserts an outcome other than `timeout`: the hook's whole
/// blocking budget (`BLOCKING_BUDGET_SECONDS`). Skill materialization and execution share the
/// 5 s default, which rows running in parallel can use up before the command finishes.
const OUTCOME_ALLOWANCE: f64 = 20.0;

/// How an audited command spent its allowance, without its output or environment.
fn spent(row: &Value) -> String {
    format!(
        "result {} allowance {} duration_ms {}",
        row["result"], row["context"]["timeout_seconds"], row["context"]["duration_ms"]
    )
}

/// [`spent`] for every audited command of a row.
async fn spending(url: &str) -> String {
    let rows = audits(url).await;
    rows.iter().map(spent).collect::<Vec<_>>().join("; ")
}

fn init_checkout(root: &str) {
    let status = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(root)
        .status()
        .expect("initialize the temporary Git checkout");
    assert!(status.success(), "the fixture checkout must be a Git root");
}

fn command_effect(overrides: Value) -> Value {
    let mut effect = json!({
        "type": "run_command",
        "command": ["/bin/sh"],
        "skill": SKILL,
        "script": SCRIPT,
        "inject_result": true,
    });
    super::merge(&mut effect, overrides);
    effect
}

fn seed(url: &str, root: &str, script: &str, overrides: Value) {
    seed_rule_hub(url);
    let mut client = connect_readwrite_without_grant(url).expect("connect to isolated command hub");
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'command-fixture')",
            &[&PROJECT_ID],
        )
        .expect("seed the command fixture project");
    client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) \
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&HUB_MACHINE_ID, &PROJECT_ID, &root],
        )
        .expect("register the fixture checkout on the hub machine");
    let skill = client
        .query_one(
            "INSERT INTO skills (id, name, description, content, version, source_type, enabled, \
             always_apply, injection_format, project_id, source, created_at, updated_at) VALUES \
             (gen_random_uuid(), $1, 'Hook command fixture', '# Hook command fixture', '1.0.0', \
              'local', true, false, 'summary', $2::text::uuid, 'project', now(), now()) \
             RETURNING id::text",
            &[&SKILL, &PROJECT_ID],
        )
        .expect("install the fixture skill")
        .get::<_, String>(0);
    let hash = format!("{:x}", Sha256::digest(script.as_bytes()));
    let size = i32::try_from(script.len()).expect("script fits the fixture size column");
    let path = format!("scripts/{SCRIPT}");
    client
        .execute(
            "INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, \
              size_bytes, created_at, updated_at) VALUES \
             (gen_random_uuid(), $1::text::uuid, $2, 'script', $3, $4, $5, now(), now())",
            &[&skill, &path, &script, &hash, &size],
        )
        .expect("install the synthetic script bytes");
    let effects = match overrides {
        Value::Array(overrides) => overrides.into_iter().map(command_effect).collect(),
        overrides => vec![command_effect(overrides)],
    };
    let definition = json!({"event": "before_agent", "effects": effects});
    client
        .execute(
            "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags) \
             VALUES (gen_random_uuid(), $1, 10, $2::text::jsonb, true, '[\"default\"]'::jsonb)",
            &[&RULE, &definition.to_string()],
        )
        .expect("install the command rule");
}

async fn send(
    door: &FrontDoor,
    hook: &str,
    event: &str,
    id: &str,
    root: &str,
    fields: Value,
) -> Value {
    let response = tokio::time::timeout(
        Duration::from_secs(25),
        door.handle(
            hook_post(
                &format!("n-1767225600000-hook-command-{id}"),
                &delivery("claude", hook, claude_payload(root, event, fields)),
                None,
            ),
            PEER.parse().expect("the fixture peer address"),
            false,
        ),
    )
    .await
    .expect("fixture: command hook request returned within 25 seconds");
    let result = observe(response).await;
    assert_eq!(result["status"], 200, "fixture hook rejected: {result}");
    result["body"].clone()
}

async fn start(door: &FrontDoor, root: &str) {
    send(
        door,
        "session-start",
        "SessionStart",
        "start",
        root,
        json!({"source": "startup"}),
    )
    .await;
}

async fn prompt(door: &FrontDoor, root: &str, id: &str, text: &str) -> Value {
    send(
        door,
        "user-prompt-submit",
        "UserPromptSubmit",
        id,
        root,
        json!({"prompt": text}),
    )
    .await
}

async fn audits(url: &str) -> Vec<Value> {
    let url = url.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut client =
            connect_readwrite_without_grant(&url).expect("read isolated command audit");
        client
            .query(
                "SELECT session_id::text, rule_id::text, result, context::text, reason \
                 FROM workflow_audit_log WHERE step = $1 AND event_type = 'effect' ORDER BY id",
                &[&RULE],
            )
            .expect("query command effect audits")
            .into_iter()
            .map(|row| {
                let context: String = row.get(3);
                json!({
                    "session_id": row.get::<_, String>(0),
                    "rule_id": row.get::<_, String>(1),
                    "result": row.get::<_, String>(2),
                    "context": serde_json::from_str::<Value>(&context).expect("effect audit JSON"),
                    "reason": row.get::<_, Option<String>>(4),
                })
            })
            .collect()
    })
    .await
    .expect("isolated audit query finishes")
}

fn run_case<F>(script: &str, overrides: Value, verify: F)
where
    F: AsyncFnOnce(&FrontDoor, &str, &str, &Path),
{
    std::env::var("DATABASE_URL").expect("set DATABASE_URL to the isolated test hub");
    let run = crate::fixture_database::ready_database().expect("isolated command fixture database");
    let (_checkout, root) = checkout();
    init_checkout(&root);
    let home = Home::new(Some(HUB_MACHINE_ID));
    seed(run.url(), &root, script, overrides);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("command fixture runtime")
        .block_on(async {
            let (hook_door, context) = compose_with_environment(
                &home.path,
                run_pool(run.url()),
                vec![
                    ("HOOK_COMMAND_FIXTURE".into(), "isolated-startup".into()),
                    ("CLAUDECODE".into(), "fixture-provider-marker".into()),
                ],
            )
            .await;
            hook_door.bind(&context);
            let door = door_over(&home.path, unkeyed_resolver(), context);
            start(&door, &root).await;
            verify(&door, &root, run.url(), &home.path).await;
        });
}

#[test]
fn stored_command_runs_through_the_hook_door() {
    run_case(
        r#"/bin/cat > command-stdin.json
printf '%s\n' '{"additionalContext":"unused top level","hookSpecificOutput":{"additionalContext":"context from the installed synthetic script"}}'
"#,
        json!({"timeout_seconds": OUTCOME_ALLOWANCE}),
        async |door, root, url, _| {
            let reply = prompt(door, root, "stdin", "synthetic command stdin").await;
            if !reply.to_string().contains(REPLY) {
                panic!(
                    "stored-command-context: native reply omitted the command result; {}",
                    spending(url).await
                );
            }
            assert!(!reply.to_string().contains("unused top level"));
            let input = std::fs::read(Path::new(root).join("command-stdin.json"))
                .expect("synthetic script read stdin to EOF in its registered checkout");
            let input: Value = serde_json::from_slice(&input).expect("hook command JSON stdin");
            assert_eq!(input["prompt"], "synthetic command stdin");
            assert_eq!(input["hook_event_name"], "UserPromptSubmit");
            assert_eq!(input["cwd"], root);
        },
    );
}

#[test]
fn command_output_limits_and_failed_effect_audits() {
    run_case(
        r#"payload=$(/bin/cat)
case "$payload" in
  *stdout-over*) /usr/bin/head -c 262145 /dev/zero ;;
  *stderr-over*) /usr/bin/head -c 65537 /dev/zero >&2 ;;
  *invalid-json*) printf '%s' 'private invalid command output' ;;
  *exit-seven*) printf '%s' 'private command diagnostic' >&2; exit 7 ;;
  *) /usr/bin/head -c 262144 /dev/zero | /usr/bin/tr '\000' ' '
     /usr/bin/head -c 65536 /dev/zero >&2 ;;
esac
"#,
        json!({"timeout_seconds": OUTCOME_ALLOWANCE}),
        async |door, root, url, _| {
            for mode in [
                "exact",
                "stdout-over",
                "stderr-over",
                "invalid-json",
                "exit-seven",
            ] {
                let reply = prompt(door, root, mode, mode).await;
                assert!(!reply.to_string().contains("private command"));
            }
            let rows = audits(url).await;
            assert_eq!(
                rows.len(),
                5,
                "command-output-audits: one effect audit per delivery"
            );
            for (row, status) in rows.iter().zip([
                "success",
                "output_limit",
                "output_limit",
                "invalid_output",
                "nonzero_exit",
            ]) {
                assert_eq!(row["result"], status, "{}", spent(row));
                assert_eq!(row["context"]["phase"], "execution");
                assert_eq!(row["context"]["skill"], SKILL);
                assert_eq!(row["context"]["script"], SCRIPT);
                assert_eq!(row["context"]["background"], false);
                assert!(row["context"]["duration_ms"].is_number());
                assert!(row["context"]["timeout_seconds"].is_number());
                assert_eq!(row["context"].as_object().expect("audit object").len(), 10);
                assert!(row["reason"].is_null());
                assert!(row["session_id"].as_str().is_some());
                assert!(row["rule_id"].as_str().is_some());
            }
            assert_eq!(rows[0]["context"]["stdout_bytes"], 262144);
            assert_eq!(rows[0]["context"]["stderr_bytes"], 65536);
            assert_eq!(rows[0]["context"]["exit_code"], 0);
            assert_eq!(rows[1]["context"]["overflow_stream"], "stdout");
            assert_eq!(rows[1]["context"]["stdout_bytes"], 262145);
            assert_eq!(rows[2]["context"]["overflow_stream"], "stderr");
            assert_eq!(rows[2]["context"]["stderr_bytes"], 65537);
            assert_eq!(rows[4]["context"]["exit_code"], 7);
            let recorded = json!(rows).to_string();
            for secret in [
                "/bin/sh",
                "private invalid command output",
                "private command diagnostic",
            ] {
                assert!(!recorded.contains(secret));
            }
        },
    );
    run_case(
        "exit 0\n",
        json!({
            "command": ["/nonexistent-hook-fixture-command"],
            "timeout_seconds": OUTCOME_ALLOWANCE,
        }),
        async |door, root, url, _| {
            prompt(door, root, "spawn-refused", "spawn-refused").await;
            let rows = audits(url).await;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["result"], "spawn_error", "{}", spent(&rows[0]));
            assert!(rows[0]["context"]["exit_code"].is_null());
            assert!(
                !rows[0]
                    .to_string()
                    .contains("/nonexistent-hook-fixture-command")
            );
        },
    );
    run_case(
        "printf '%s' '{\"additionalContext\":\"no visible result\"}'\n",
        json!({"inject_result": false, "timeout_seconds": OUTCOME_ALLOWANCE}),
        async |door, root, url, _| {
            let reply = prompt(door, root, "no-injection", "no-injection").await;
            assert!(!reply.to_string().contains("no visible result"));
            let rows = audits(url).await;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["result"], "success", "{}", spent(&rows[0]));
        },
    );
}

#[test]
fn door_uses_the_shared_foreground_budget_and_floor() {
    for (options, min, cap) in [
        (json!({}), 1.0, 5.0),
        (json!({"timeout_seconds": 300}), 1.0, 20.0),
        (json!({"timeout_seconds": 0.4}), 0.4, 0.4),
    ] {
        run_case("exit 0\n", options, async |door, root, url, _| {
            prompt(door, root, "budget", "check the allowance").await;
            let rows = audits(url).await;
            assert_eq!(
                rows.len(),
                1,
                "command-budget-audit: no foreground allowance recorded"
            );
            let allowance = rows[0]["context"]["timeout_seconds"]
                .as_f64()
                .expect("numeric allowance");
            assert!(
                (min..=cap).contains(&allowance),
                "allowance {allowance} outside {min}..={cap}"
            );
        });
    }
    run_case(
        r#"payload=$(/bin/cat)
case "$payload" in
  *hold-first*) printf '%s' admitted > first-admitted
                while [ ! -e release-first ]; do /bin/sleep 0.02; done ;;
esac
"#,
        json!({"timeout_seconds": 300}),
        async |door, root, url, _| {
            let mut first = Box::pin(prompt(door, root, "fifo-first", "hold-first"));
            let marker = Path::new(root).join("first-admitted");
            tokio::select! {
                witness = wait_for_fixture_file(&marker, "fixture", Duration::from_secs(30)) => assert_eq!(witness, "admitted"),
                _ = &mut first => panic!("fixture: the first FIFO command returned before it was released"),
            }
            let mut next = Box::pin(prompt(
                door,
                root,
                "fifo-second",
                "second foreground command",
            ));
            let premature = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::select! {
                    _ = &mut first => "first",
                    _ = &mut next => "second",
                }
            })
            .await;
            assert!(
                premature.is_err(),
                "command returned before FIFO release: {premature:?}"
            );
            std::fs::write(Path::new(root).join("release-first"), "release")
                .expect("release the first FIFO command");
            tokio::join!(first, next);
            let rows = audits(url).await;
            assert_eq!(rows.len(), 2);
            let second = rows[1]["context"]["timeout_seconds"]
                .as_f64()
                .expect("second command allowance");
            assert!(
                (18.5..=20.0).contains(&second),
                "FIFO wait spent the second command's allowance: {second}"
            );
        },
    );
}

async fn wait_for_file(path: &Path) -> String {
    wait_for_fixture_file(path, "fixture", Duration::from_secs(5)).await
}

async fn wait_for_fixture_file(path: &Path, case: &str, bound: Duration) -> String {
    tokio::time::timeout(bound, async {
        loop {
            match tokio::fs::read_to_string(path).await {
                Ok(text) if !text.is_empty() => return text,
                Ok(_) => (),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => panic!("{case}: could not read {}: {error}", path.display()),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{case}: marker {} did not arrive within {bound:?}",
            path.display()
        )
    })
}

fn process_groups(pid: u32) -> Option<i32> {
    let result = std::process::Command::new("/bin/ps")
        .args(["-o", "pgid=", "-p", &pid.to_string()])
        .output()
        .expect("fixture process-group probe");
    if result.status.success() {
        Some(
            String::from_utf8_lossy(&result.stdout)
                .trim()
                .parse()
                .expect("numeric process group"),
        )
    } else {
        None
    }
}

#[test]
fn owned_command_cleanup_reaps_only_its_group() {
    let waiting_leader = r#"/bin/sleep 60 &
child=$!
printf '%s\n' "$child" > command-descendant
wait "$child"
"#;
    let release_gate = r#"attempts=0
while [ ! -f command-release ] && [ "$attempts" -lt 200 ]; do
    /bin/sleep 0.02
    attempts=$((attempts + 1))
done
[ -f command-release ] || exit 1
"#;
    let overflowing_child = format!(
        r#"/bin/sh -c '{release_gate}
/usr/bin/head -c 262145 /dev/zero
exec /bin/sleep 60' &
child=$!
printf '%s\n' "$child" > command-descendant
wait "$child"
"#,
    );
    let exiting_leader = format!(
        r#"/bin/sleep 60 &
printf '%s\n' "$!" > command-descendant
{release_gate}
exit 0
"#,
    );
    let mut failed = Vec::new();
    for (case, script, timeout, status, release) in [
        // 15 s: two cases run to expiry, and `send` gives the whole request 25 s.
        ("timeout", waiting_leader, 15, Some("timeout"), false),
        (
            "overflow",
            overflowing_child.as_str(),
            15,
            Some("output_limit"),
            true,
        ),
        ("cancellation", waiting_leader, 15, None, false),
        (
            "natural exit",
            exiting_leader.as_str(),
            15,
            Some("success"),
            true,
        ),
    ] {
        if std::panic::catch_unwind(|| {
            run_case(
                script,
                json!({"timeout_seconds": timeout}),
                async move |door, root, url, _| {
                    let mut control = tokio::process::Command::new("/bin/sleep")
                        .arg("60")
                        .kill_on_drop(true)
                        .spawn()
                        .unwrap_or_else(|error| panic!("{case}: start unrelated control: {error}"));
                    let own_group = process_groups(std::process::id())
                        .unwrap_or_else(|| panic!("{case}: read the test process group"));
                    let marker = Path::new(root).join("command-descendant");
                    let command_cap = Duration::from_secs(timeout);
                    // Longer than `send` allows the request, so the hook's own end bounds this wait
                    // however long the command takes to start.
                    let marker_bound = Duration::from_secs(30);
                    let mut call = Box::pin(prompt(
                        door,
                        root,
                        "descendant",
                        "start synthetic command tree",
                    ));
                    let witness = tokio::select! {
                        biased;
                        witness = wait_for_fixture_file(&marker, case, marker_bound) => witness,
                        _ = &mut call => panic!(
                            "{case}: hook completed before the live group was observed; {}",
                            spending(url).await
                        ),
                    };
                    let command_live = tokio::time::Instant::now();
                    let pid = witness
                        .trim()
                        .parse::<u32>()
                        .unwrap_or_else(|error| panic!("{case}: invalid descendant PID: {error}"));
                    let group = process_groups(pid)
                        .unwrap_or_else(|| panic!("{case}: descendant exited before its trigger"));
                    assert!(
                        group > 0 && group != own_group,
                        "{case}: descendant group {group} must differ from test group {own_group}"
                    );
                    if release {
                        std::fs::write(Path::new(root).join("command-release"), b"")
                            .unwrap_or_else(|error| panic!("{case}: release the fixture: {error}"));
                    }
                    let reap_deadline = if let Some(status) = status {
                        tokio::time::timeout(command_cap + Duration::from_secs(2), &mut call)
                            .await
                            .unwrap_or_else(|_| {
                                panic!("{case}: hook did not complete by the cap plus 2 s")
                            });
                        let rows = audits(url).await;
                        assert_eq!(
                            rows.len(),
                            1,
                            "{case}: command-owned-group-audit: command cleanup audit missing"
                        );
                        assert_eq!(rows[0]["result"], status, "{case}: audited result");
                        tokio::time::Instant::now() + Duration::from_secs(5)
                    } else {
                        drop(call);
                        // The ingress worker retains a disconnected delivery to finish its receipt.
                        // The live command's allowance ends within the cap from here; use two extra
                        // seconds for group cleanup and async audit persistence.
                        command_live + command_cap + Duration::from_secs(2)
                    };
                    tokio::time::timeout_at(reap_deadline, async {
                        let mut probes = tokio::time::interval(Duration::from_millis(20));
                        while process_groups(pid).is_some() {
                            probes.tick().await;
                        }
                    })
                    .await
                    .unwrap_or_else(|_| {
                        panic!("{case}: owned descendant still present at the reap deadline")
                    });
                    if status.is_none() {
                        let rows = tokio::time::timeout_at(reap_deadline, async {
                            let period = Duration::from_millis(20);
                            let mut probes = tokio::time::interval_at(
                                tokio::time::Instant::now() + period,
                                period,
                            );
                            loop {
                                let rows = audits(url).await;
                                if !rows.is_empty() {
                                    break rows;
                                }
                                probes.tick().await;
                            }
                        })
                        .await
                        .unwrap_or_else(|_| {
                            panic!("{case}: detached worker did not audit by the cap plus 2 s")
                        });
                        assert_eq!(rows.len(), 1, "{case}: expected exactly one audit");
                        assert_eq!(rows[0]["result"], "timeout", "{case}: audited result");
                        assert_eq!(
                            rows[0]["context"]["phase"], "execution",
                            "{case}: audited phase"
                        );
                        let allowance = rows[0]["context"]["timeout_seconds"]
                            .as_f64()
                            .unwrap_or_else(|| panic!("{case}: missing audited command allowance"));
                        assert!(
                            allowance > 0.0 && allowance <= command_cap.as_secs_f64(),
                            "{case}: audited allowance {allowance} s exceeds cap {command_cap:?}"
                        );
                    }
                    assert_eq!(
                        process_groups(std::process::id()),
                        Some(own_group),
                        "{case}: test process group changed"
                    );
                    let control_exit = control
                        .try_wait()
                        .unwrap_or_else(|error| panic!("{case}: probe unrelated control: {error}"));
                    assert!(control_exit.is_none(), "{case}: unrelated control exited");
                    control
                        .kill()
                        .await
                        .unwrap_or_else(|error| panic!("{case}: stop unrelated control: {error}"));
                },
            )
        })
        .is_err()
        {
            failed.push(case);
        }
    }
    assert!(
        failed.is_empty(),
        "command cleanup subcases failed: {failed:?}"
    );
}

#[test]
#[cfg(unix)]
fn command_uses_the_admitted_checkout_and_guarded_skill() {
    run_case(
        r#"/bin/cat > command-environment-input.json
printf '%s\n%s\n%s\n%s\n' "$HOOK_COMMAND_FIXTURE" "$PUPPETEER_CACHE_DIR" "$PWD" "${CLAUDECODE-unset}" > command-environment
printf '%s' "$0" > command-script-path
printf '%s\n' started >> command-script-runs
printf '%s' '{"additionalContext":"context from the installed synthetic script"}'
"#,
        json!([
            {"timeout_seconds": OUTCOME_ALLOWANCE},
            {"script": "inward.sh"},
            {"script": "outward/observe.sh"},
        ]),
        async |door, root, url, home| {
            let reply = send(
                door,
                "user-prompt-submit",
                "UserPromptSubmit",
                "environment",
                root,
                json!({
                    "prompt": "report the synthetic environment",
                    "environment": {"HOOK_COMMAND_FIXTURE": "provider-controlled"},
                }),
            )
            .await;
            if !reply.to_string().contains(REPLY) {
                panic!(
                    "guarded-command-context: installed script did not run; {}",
                    spending(url).await
                );
            }
            let witness = Path::new(root).join("command-environment");
            let observed = wait_for_file(&witness).await;
            let cache = home
                .canonicalize()
                .expect("canonical fixture home")
                .join("cache/puppeteer");
            assert_eq!(
                observed,
                format!("isolated-startup\n{}\n{root}\nunset\n", cache.display())
            );
            let script = wait_for_file(&Path::new(root).join("command-script-path")).await;
            let scripts = Path::new(&script)
                .parent()
                .expect("the published scripts directory");
            let outside = tempfile::tempdir().expect("fixture directory outside the generation");
            std::fs::write(
                outside.path().join(SCRIPT),
                "touch command-outside-witness\n",
            )
            .expect("write benign command witness outside the generation");
            std::os::unix::fs::symlink(SCRIPT, scripts.join("inward.sh"))
                .expect("the in-generation symlink fixture");
            std::os::unix::fs::symlink(outside.path(), scripts.join("outward"))
                .expect("the outward directory symlink fixture");
            let reply = prompt(
                door,
                root,
                "symlinks",
                "run the registered regular file only",
            )
            .await;
            if !reply.to_string().contains(REPLY) {
                panic!(
                    "guarded-command-symlinks: the registered script did not run; {}",
                    spending(url).await
                );
            }
            assert_eq!(
                wait_for_file(&Path::new(root).join("command-script-runs")).await,
                "started\nstarted\n"
            );
            assert!(!Path::new(root).join("command-outside-witness").exists());
            std::fs::remove_file(&witness).expect("clear the local command witness");
            let (_other_tree, other) = checkout();
            init_checkout(&other);
            let reply = prompt(
                door,
                &other,
                "unregistered-checkout",
                "must have a registered checkout",
            )
            .await;
            assert!(!reply.to_string().contains(REPLY));
            assert!(!Path::new(&other).join("command-environment").exists());
            assert!(!witness.exists());
        },
    );
}

async fn command_messages(url: &str) -> Vec<(String, String, String, bool, bool)> {
    let url = url.to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .expect("connect for the isolated command mailbox")
            .query(
                "SELECT from_session::text, to_session::text, content, delivered_at IS NULL, \
                 COALESCE((metadata_json->>'wake_requested')::boolean, false) \
                 FROM inter_session_messages WHERE message_type = 'command_result' ORDER BY sent_at",
                &[],
            )
            .expect("read the test command mailbox")
            .into_iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
            .collect()
    })
    .await
    .expect("isolated command mailbox query finishes")
}

#[test]
fn background_command_has_one_live_job_per_verified_key() {
    run_case(
        r#"/bin/cat > /dev/null
printf '%s\n' started >> command-jobs
while [ ! -e command-release ]; do /bin/sleep 0.02; done
printf '%s' '{"additionalContext":"context from the installed synthetic script"}'
"#,
        json!({"background": true}),
        async |door, root, url, _| {
            let jobs = Path::new(root).join("command-jobs");
            let release = Path::new(root).join("command-release");
            let reply = prompt(door, root, "first-job", "start the background command").await;
            assert!(!reply.to_string().contains(REPLY));
            // The second delivery waits behind no foreground effect. The first job itself waits
            // for the release marker, so both deliveries see the same live dedupe claim.
            prompt(door, root, "duplicate-job", "duplicate background command").await;
            let other_session = uuid::Uuid::new_v4().to_string();
            let other_transcript = format!("{root}/.provider/{other_session}.jsonl");
            send(door, "session-start", "SessionStart", "other-start", root, json!({
                "source": "startup", "session_id": other_session, "transcript_path": other_transcript,
            })).await;
            send(door, "user-prompt-submit", "UserPromptSubmit", "other-job", root, json!({
                "prompt": "different verified session", "session_id": other_session, "transcript_path": other_transcript,
            })).await;
            std::fs::write(&release, "release").expect("release the background fixture");
            let wait = wait_for_messages(url, 2).await;
            assert!(
                jobs.exists(),
                "background-command-spawn: no live job reached the checkout"
            );
            let messages = wait.expect("fixture: background job did not publish within 30 s");
            assert_eq!(messages.len(), 2);
            assert_ne!(messages[0].0, messages[1].0);
            for (from, to, result, queued, wake) in &messages {
                assert_eq!(from, to);
                assert!(result.contains(REPLY));
                assert!(result.len() <= 256 * 1024);
                assert!(*queued && !wake);
            }
            assert_eq!(wait_for_file(&jobs).await, "started\nstarted\n");
            let rows = audits(url).await;
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["result"], "success");
            assert_eq!(rows[0]["context"]["background"], true);
            let allowance = rows[0]["context"]["timeout_seconds"]
                .as_f64()
                .expect("background allowance");
            assert!((20.0..=30.0).contains(&allowance));
            prompt(
                door,
                root,
                "reclaimed-job",
                "run again after releasing the key",
            )
            .await;
            let messages = wait_for_messages(url, 3)
                .await
                .expect("fixture: released key did not publish again");
            assert_eq!(messages.len(), 3);
            assert_eq!(wait_for_file(&jobs).await, "started\nstarted\nstarted\n");
        },
    );
}

async fn wait_for_messages(
    url: &str,
    count: usize,
) -> Result<Vec<(String, String, String, bool, bool)>, tokio::time::error::Elapsed> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let messages = command_messages(url).await;
            if messages.len() >= count {
                return messages;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
}
