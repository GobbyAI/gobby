//! The B0 task-read activation profile and its isolated proof, after the A1 runbook
//! (`docs/guides/configuration.md`, "First activation: the runtime family").
//!
//! The profile is data the cut reads: the `tasks` family, its backend, and the owned HTTP and
//! MCP read keys. No production code reads it: the compiled `tasks` family serves its HTTP reads
//! on Native, and the MCP reads compose on Proxy. These tests select backends in the parent
//! module's isolated harness only: a seeded run database, a fake Python and in-process front
//! doors.

use std::collections::BTreeSet;

use gobby_core::mcp::ToolRegistry;

use super::*;

/// The family the profile flips.
const PROFILE_FAMILY: &str = "tasks";
/// The owned MCP read whose native leg is replayed in-process against its recorded seed.
const MCP_FLIP_KEY: &str = "MCP gobby-tasks:suggest_next_task";

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn b0_fixtures() -> PathBuf {
    repo_root().join("tests/contracts/fixtures/b0_read")
}

/// The owned rows under `#### Owned rows` of the B0-READ record section.
fn owned_rows() -> BTreeSet<String> {
    let record = std::fs::read_to_string(repo_root().join("docs/port/record.md"))
        .expect("read docs/port/record.md");
    let section = record
        .split_once("### B0-READ:")
        .expect("the B0-READ record section")
        .1;
    let owned = section
        .split_once("#### Owned rows")
        .expect("the B0-READ owned rows")
        .1;
    let owned = owned.split_once("\n#### ").map_or(owned, |(rows, _)| rows);
    owned
        .lines()
        .filter_map(|line| line.strip_prefix("- `")?.strip_suffix('`'))
        .map(str::to_owned)
        .collect()
}

/// The replayed case of each owned key.
fn matrix() -> BTreeMap<String, String> {
    let text = std::fs::read_to_string(b0_fixtures().join("matrix.json"))
        .expect("read the B0-READ replay matrix");
    serde_json::from_str(&text).expect("the B0-READ replay matrix is a key-to-case map")
}

fn http_cases() -> Vec<(String, String)> {
    matrix()
        .into_iter()
        .filter(|(key, _)| key.starts_with("HTTP "))
        .collect()
}

fn mcp_keys() -> Vec<ToolKey> {
    matrix()
        .keys()
        .filter_map(|key| key.strip_prefix("MCP "))
        .map(|key| {
            let (server, tool) = key.split_once(':').expect("an MCP key names server:tool");
            ToolKey::new(server, tool)
        })
        .collect()
}

/// The dormant activation profile.
struct Profile {
    family: String,
    backend: String,
    http: BTreeSet<String>,
    mcp: BTreeSet<String>,
}

impl Profile {
    fn keys(&self) -> BTreeSet<String> {
        self.http.union(&self.mcp).cloned().collect()
    }
}

fn profile() -> Result<Profile, String> {
    let path = b0_fixtures().join("activation.json");
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("the B0 read activation profile {}: {error}", path.display()))?;
    let document: Value = serde_json::from_str(&text)
        .map_err(|error| format!("the B0 read activation profile is not JSON: {error}"))?;
    let text_of = |name: &str| {
        document[name]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("the profile has no `{name}` string"))
    };
    let keys_of = |name: &str| -> Result<BTreeSet<String>, String> {
        let keys = document[name]
            .as_array()
            .ok_or_else(|| format!("the profile has no `{name}` list"))?;
        keys.iter()
            .map(|key| {
                key.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("a `{name}` entry is not a string: {key}"))
            })
            .collect()
    };
    Ok(Profile {
        family: text_of("family")?,
        backend: text_of("backend")?,
        http: keys_of("http")?,
        mcp: keys_of("mcp")?,
    })
}

/// The profile is dormant and keyed only by the owned reads: the `tasks` family on `proxy`, the
/// owned HTTP GETs and the owned MCP reads, nineteen keys in all.
fn profile_names_the_owned_reads() -> Result<Profile, String> {
    let profile = profile()?;
    let owned = owned_rows();
    if owned.len() != 19 {
        return Err(format!("{} owned rows where B0-READ owns 19", owned.len()));
    }
    if profile.family != PROFILE_FAMILY || profile.backend != "proxy" {
        return Err(format!(
            "the profile names family {:?} on {:?} where it is dormant: \
             {PROFILE_FAMILY:?} on \"proxy\"",
            profile.family, profile.backend
        ));
    }
    if !profile.http.iter().all(|key| key.starts_with("HTTP GET "))
        || !profile.mcp.iter().all(|key| key.starts_with("MCP "))
    {
        return Err("the profile lists a key outside the owned GET and MCP reads".into());
    }
    if profile.keys() != owned {
        return Err(format!(
            "profile keys differ from the owned rows: missing {:?}, extra {:?}",
            owned.difference(&profile.keys()).collect::<Vec<_>>(),
            profile.keys().difference(&owned).collect::<Vec<_>>()
        ));
    }
    Ok(profile)
}

fn production_registry_over(pool: &Arc<Pool>) -> ToolRegistry {
    let mut services = ContextExtensions::new();
    production_registry(&mut ServeDeps {
        composer_release: None,
        pool: Arc::clone(pool),
        services: &mut services,
        #[cfg(unix)]
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    })
    .expect("the production registry composes")
}

/// The compiled `tasks` family defaults to Native. A door with `tasks` explicitly Proxy relays
/// each owned GET with no native read, and the production registry composes each owned MCP read
/// on Proxy. The profile names exactly the owned rows and stays on `proxy`.
#[test]
fn task_reads_default_to_native_and_an_explicit_proxy_route_relays() {
    let mut failures = Vec::new();
    check(
        &mut failures,
        "activation_profile",
        profile_names_the_owned_reads().map(drop),
    );

    let defaults: Vec<RouteBackend> = FAMILIES
        .iter()
        .filter(|family| family.name() == PROFILE_FAMILY)
        .map(|family| family.default_backend())
        .collect();
    if defaults != [RouteBackend::Native] {
        failures.push(format!(
            "the compiled tasks family defaults to {defaults:?} where it is Native once"
        ));
    }

    for (key, case) in http_cases() {
        let run = seeded(&[case.as_str()]);
        runtime().block_on(async {
            let harness = Harness::new(&run).await;
            let exchange = Exchange::recorded(&case);
            harness.python.answer_exchange(&exchange);
            let door = harness
                .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
                .await;
            proxy_leg(&harness, &door, &exchange, &harness.operator()).await;
            if door.native_reads() != 0 || !door.records().is_empty() {
                failures.push(format!("{key}: a Proxy door ran a native read"));
            }
        });
        run.teardown().expect("drop the run database");
    }

    let run = run_database();
    runtime().block_on(async {
        let harness = Harness::new(&run).await;
        let door = harness.door(None, GatewayMount::Proxy).await;
        let registry = production_registry_over(&door.pool);
        let compiled = BackendTable::compiled_default(&registry);
        for key in mcp_keys() {
            let composed = registry.tool(&key.server, &key.tool).is_some();
            let backend = compiled.backend(&key.server, &key.tool);
            if !composed || backend != Backend::Proxy {
                failures.push(format!(
                    "{}:{}: composed {composed}, compiled {backend:?} where it composes on Proxy",
                    key.server, key.tool
                ));
            }
        }
    });
    run.teardown().expect("drop the run database");

    report(
        &failures,
        "task reads default to Native and an explicit Proxy route relays",
    );
}

/// Stops the fake Python and waits until its listener is gone, so a fresh door's connect fails.
async fn kill_python(harness: &mut Harness) {
    harness.python.task.abort();
    let stopped = (&mut harness.python.task).await;
    assert!(
        stopped.is_err_and(|error| error.is_cancelled()),
        "the fake Python stopped"
    );
}

/// The Compare smoke and backend-kill steps of the runbook on the owned GETs. While Python is
/// up, Compare serves Python's answer and records the native read leg. Once Python is killed,
/// a fresh Compare door answers exactly as a fresh Proxy door does, the typed backend-down 503,
/// and records the read `skipped` with `backend_unavailable` (`unanswered` in
/// `front_door/routes/compare_leg.rs`). MCP Compare writes no skipped record, so each owned MCP
/// read only answers under Compare as under Proxy with Python down.
#[test]
fn task_read_compare_smoke_and_backend_kill_follow_runbook() {
    let mut failures = Vec::new();
    check(
        &mut failures,
        "activation_profile",
        profile_names_the_owned_reads().and_then(|profile| {
            let http: BTreeSet<String> = http_cases().into_iter().map(|(key, _)| key).collect();
            (profile.http == http)
                .then_some(())
                .ok_or_else(|| "the profile's HTTP keys are not the replayed GETs".to_owned())
        }),
    );

    for (key, case) in http_cases() {
        let run = seeded(&[case.as_str()]);
        runtime().block_on(async {
            let mut harness = Harness::new(&run).await;
            let exchange = Exchange::recorded(&case);
            harness.python.answer_exchange(&exchange);
            let operator = harness.operator();

            let compare = harness
                .door(Some(RouteBackend::Compare), GatewayMount::Proxy)
                .await;
            proxy_leg(&harness, &compare, &exchange, &operator).await;
            let leg: Vec<_> = compare
                .records()
                .into_iter()
                .filter(|record| record.family == TASKS)
                .map(|record| (record.native_status, record.proxied_status))
                .collect();
            if leg != [(Some(exchange.status), Some(exchange.status))] {
                failures.push(format!(
                    "{key}: Compare with Python up recorded {leg:?}, not one native read leg"
                ));
            }

            kill_python(&mut harness).await;
            let proxy = harness
                .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
                .await;
            let proxied = proxy.exchange(&exchange, &operator).await;
            let compare = harness
                .door(Some(RouteBackend::Compare), GatewayMount::Proxy)
                .await;
            let compared = compare.exchange(&exchange, &operator).await;
            if proxied.status != 503
                || (compared.status, &compared.body) != (proxied.status, &proxied.body)
            {
                failures.push(format!(
                    "{key}: with Python killed Compare answered {} where Proxy answered {}",
                    compared.describe(),
                    proxied.describe()
                ));
            }
            let skipped: Vec<_> = compare
                .records()
                .into_iter()
                .filter(|record| record.family == TASKS)
                .map(|record| (record.outcome, record.detail))
                .collect();
            if skipped != [(Outcome::Skipped, Some("backend_unavailable".to_owned()))] {
                failures.push(format!(
                    "{key}: with Python killed Compare recorded {skipped:?}, not one skipped \
                     backend_unavailable"
                ));
            }
        });
        run.teardown().expect("drop the run database");
    }

    let run = run_database();
    runtime().block_on(async {
        let mut harness = Harness::new(&run).await;
        kill_python(&mut harness).await;
        let operator = harness.operator();
        for key in mcp_keys() {
            let request = json!({
                "server_name": key.server,
                "tool_name": key.tool,
                "arguments": {},
            });
            // Proxy is the compiled default mount, which production serves today. A Proxy
            // entry on the native mount answers a structured BACKEND_UNAVAILABLE instead
            // (`mcp/proxy_backend.rs` `error_answer` against `mcp/rest.rs` `resolve_context`);
            // B0-READ.json records that difference for the gateway to settle.
            let mut answers = Vec::new();
            for backend in [None, Some(Backend::Compare)] {
                let door = match backend {
                    None => harness.door(None, GatewayMount::Proxy).await,
                    Some(backend) => {
                        harness
                            .build(
                                None,
                                GatewayMount::Native,
                                None,
                                Some((key.clone(), backend)),
                            )
                            .await
                    }
                };
                let answer = door
                    .send(&Method::POST, CALL_PATH, &operator, Some(&request))
                    .await;
                answers.push((answer.status, answer.body, door.native_reads()));
            }
            if answers[0] != answers[1] {
                failures.push(format!(
                    "{}:{}: with Python down Compare answered {:?} where Proxy answered {:?}",
                    key.server, key.tool, answers[1], answers[0]
                ));
            }
        }
    });
    run.teardown().expect("drop the run database");

    report(
        &failures,
        "the task read Compare smoke and backend kill follow the runbook",
    );
}

fn census_rows<'a>(census: &'a BTreeMap<String, Value>, table: &str) -> &'a [Value] {
    census
        .get(table)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// The native suggestion dispatch records itself as Python's does (`mcp/metrics.rs`): one step
/// on the project's `tool_metrics` aggregate and one `tool_call` row in `metrics_events`.
/// Nothing else in the census moves.
fn native_metrics_only(
    before: &BTreeMap<String, Value>,
    after: &BTreeMap<String, Value>,
    project: &str,
) -> Result<(), String> {
    let (server, tool) = (TASK_SERVERS[0], "suggest_next_task");
    let moved: BTreeSet<&str> = after
        .keys()
        .filter(|table| before.get(*table) != after.get(*table))
        .map(String::as_str)
        .collect();
    let expected = BTreeSet::from(["metrics_events", "tool_metrics"]);
    if moved != expected {
        return Err(format!(
            "the Native leg changed {moved:?} where it records {expected:?}"
        ));
    }

    let aggregate = |row: &&Value| {
        row["project_id"] == project && row["server_name"] == server && row["tool_name"] == tool
    };
    let (old, old_rest): (Vec<&Value>, Vec<&Value>) = census_rows(before, "tool_metrics")
        .iter()
        .partition(aggregate);
    let (new, new_rest): (Vec<&Value>, Vec<&Value>) = census_rows(after, "tool_metrics")
        .iter()
        .partition(aggregate);
    if old_rest != new_rest || old.len() > 1 || new.len() != 1 {
        return Err("tool_metrics moved outside the one suggestion aggregate".to_owned());
    }
    let count =
        |rows: &[&Value], field: &str| rows.first().map_or(Some(0), |row| row[field].as_i64());
    for (field, step) in [
        ("call_count", 1),
        ("success_count", 1),
        ("failure_count", 0),
    ] {
        let (was, is) = (count(&old, field), count(&new, field));
        if was.map(|was| was + step) != is {
            return Err(format!(
                "tool_metrics {field} went {was:?} to {is:?}, not up {step}"
            ));
        }
    }

    let old_events = census_rows(before, "metrics_events");
    let new_events = census_rows(after, "metrics_events");
    let added: Vec<&Value> = new_events
        .iter()
        .filter(|event| !old_events.contains(event))
        .collect();
    let recorded = |event: &Value| {
        event["event_type"] == "tool_call"
            && event["project_id"] == project
            && event["session_id"] == AGENT_SESSION
            && event["server_name"] == server
            && event["name"] == tool
            && event["success"] == true
    };
    match added.as_slice() {
        [event] if new_events.len() == old_events.len() + 1 && recorded(event) => Ok(()),
        _ => Err(format!(
            "metrics_events gained {added:?} where the Native leg records one tool_call"
        )),
    }
}

/// The reviewed profile transition on one seed per owned GET: Proxy, then Native, which reads
/// natively without reaching Python, then explicitly back to Proxy, which answers as the first
/// leg did over the same database census. The suggestion read walks the same transition on the
/// native mount. The other owned MCP reads are replayed per backend by
/// `test_b0_read_replay_preserves_database_and_proxy_authority`.
#[test]
fn task_read_isolated_flip_and_return_to_proxy() {
    let mut failures = Vec::new();
    let cases = matrix();
    let walked: BTreeSet<String> = cases.keys().cloned().collect();
    check(
        &mut failures,
        "activation_profile",
        profile_names_the_owned_reads().and_then(|profile| {
            (profile.keys() == walked)
                .then_some(())
                .ok_or_else(|| "the profile's keys are not the replayed owned reads".to_owned())
        }),
    );

    // The census reads the run database through the synchronous client, so it is taken
    // between the runtime's blocks, never inside one.
    for key in walked.iter().filter(|key| key.starts_with("HTTP ")) {
        let case = cases[key].as_str();
        let run = seeded(&[case]);
        let rt = runtime();
        let harness = rt.block_on(Harness::new(&run));
        let exchange = Exchange::recorded(case);
        harness.python.answer_exchange(&exchange);
        let operator = harness.operator();

        rt.block_on(async {
            let first = harness
                .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
                .await;
            proxy_leg(&harness, &first, &exchange, &operator).await;
        });
        let census = database_contents(run.url());

        rt.block_on(async {
            let native = harness
                .door(Some(RouteBackend::Native), GatewayMount::Proxy)
                .await;
            check(
                &mut failures,
                key,
                native_leg(&harness, &native, &exchange, &operator)
                    .await
                    .and_then(|_| match native.native_reads() {
                        0 => Err("the Native leg ran no native read".to_owned()),
                        _ => Ok(()),
                    }),
            );
        });

        let back_reads = rt.block_on(async {
            let back = harness
                .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
                .await;
            proxy_leg(&harness, &back, &exchange, &operator).await;
            back.native_reads()
        });
        if back_reads != 0 || database_contents(run.url()) != census {
            failures.push(format!(
                "{key}: the return to Proxy ran a native read or changed the census"
            ));
        }
        drop(harness);
        drop(rt);
        run.teardown().expect("drop the run database");
    }

    if walked.contains(MCP_FLIP_KEY) {
        let run = seeded(&[SUGGEST_CASE]);
        let rt = runtime();
        let harness = rt.block_on(Harness::new(&run));
        let (project, _) = case_projects(SUGGEST_CASE);
        let operator = harness.operator();
        harness
            .python
            .answer(&Method::POST, "/mcp", relayed_mcp_answer());
        let call = suggest_call(json!({}));

        rt.block_on(async {
            let first = harness
                .mcp_door_for(project, "suggest_next_task", Backend::Proxy)
                .await;
            check(
                &mut failures,
                "suggest_first_proxy",
                relays_whole(&harness, &first, &operator, &call).await,
            );
        });
        let census = database_contents(run.url());

        rt.block_on(async {
            let native = harness
                .mcp_door_for(project, "suggest_next_task", Backend::Native)
                .await;
            let before = harness.python.count();
            let answer = native
                .send(
                    &Method::POST,
                    "/mcp",
                    &in_mcp_session(&operator),
                    Some(&call),
                )
                .await;
            let recorded = recording(SUGGEST_CASE)["response"]["result"].clone();
            let served = if harness.python.count() != before || native.dispatches() != 1 {
                Err(format!(
                    "{} relays and {} dispatches where the Native leg dispatches once",
                    harness.python.count() - before,
                    native.dispatches()
                ))
            } else {
                native_tool_result(&answer).and_then(|result| {
                    (result == recorded)
                        .then_some(())
                        .ok_or_else(|| format!("result {result} where Python answered {recorded}"))
                })
            };
            check(&mut failures, "suggest_native", served);
        });
        let after_native = database_contents(run.url());
        check(
            &mut failures,
            "suggest_native_metrics",
            native_metrics_only(&census, &after_native, project),
        );

        let back = rt.block_on(async {
            let back = harness
                .mcp_door_for(project, "suggest_next_task", Backend::Proxy)
                .await;
            relays_whole(&harness, &back, &operator, &call).await
        });
        check(
            &mut failures,
            "suggest_back_to_proxy",
            back.and_then(|()| {
                (database_contents(run.url()) == after_native)
                    .then_some(())
                    .ok_or_else(|| "the return to Proxy changed the census".to_owned())
            }),
        );
        drop(harness);
        drop(rt);
        run.teardown().expect("drop the run database");
    }

    report(
        &failures,
        "the isolated task read flip goes through Native and back to Proxy",
    );
}
