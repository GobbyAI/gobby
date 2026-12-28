//! Replay the recorded create rows: the reply, the Git delta, the row delta and the
//! effects each made.

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::world::{
    BASE, CALLER_TIP, Call, Fixture, PROJECT, admitted_caller, api_key, recorded_git,
};

async fn replay(shard: &str) -> Result<()> {
    let shard: Value = serde_json::from_str(shard)?;
    let identity = shard["identity"].as_str().context("create identity")?;
    let cases = shard["cases"].as_array().context("create cases")?;
    let mut failures = Vec::new();
    let mut count = 0;
    for case in cases {
        let variant = case["variant"].as_str().context("variant")?;
        let caller_name = case["caller"].as_str();
        let caller = match caller_name {
            Some(name) => match admitted_caller(name) {
                Some(caller) => caller,
                // Front-door refusals: `ag4_checkouts_admission` replays them per row.
                None => continue,
            },
            None => api_key(),
        };
        let label = format!("{identity} {variant} {}", caller_name.unwrap_or("mcp"));
        let fixture = Fixture::open_default().await?;
        let git_before = tokio::task::block_in_place(|| fixture.git_state())?;
        assert_eq!(
            git_before,
            fixture.materialize(&recorded_git(&case["git"]["before"]), None)?,
            "{label}: fixture Git does not match the recorded starting state"
        );
        let rows_before = fixture.rows().await?;
        assert_eq!(
            crate::ag4_checkouts_sync::python_recorded_checkout_rows(rows_before),
            fixture.materialize(
                &json!({
                    "worktrees": case["db"]["before"]["worktrees"],
                    "clones": case["db"]["before"]["clones"],
                    "artifacts": [],
                }),
                None
            )?,
            "{label}: fixture rows do not match the recorded starting rows"
        );

        let http = identity.starts_with("HTTP ");
        let actual = if http {
            let body = fixture.materialize(&case["arguments"]["json"], None)?;
            let mut answer = fixture.http(caller, &body).await?;
            if answer["claimed"] != true {
                failures.push(format!(
                    "{label}: the checkout family does not claim POST /api/source-control/worktrees"
                ));
            }
            json!({"status": answer["status"].take(), "body": answer["body"].take()})
        } else {
            let arguments = fixture.materialize(&case["arguments"], None)?;
            fixture.create(&arguments).await
        };
        count += 1;
        let created = fixture.created_id().await?;
        let recorded_created = case["db"]["after"]["worktrees"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["id"] == "@uuid:1@"));
        if recorded_created && created.is_none() {
            failures.push(format!("{label}: no worktree row was created"));
        }
        let expected = fixture.materialize(&case["envelope"], created)?;
        if actual != expected {
            failures.push(format!("{label}: expected {expected}, got {actual}"));
        }

        let git_after = tokio::task::block_in_place(|| fixture.git_state())?;
        let expected_git = fixture.materialize(&recorded_git(&case["git"]["after"]), None)?;
        if git_after != expected_git {
            failures.push(format!(
                "{label}: Git expected {expected_git}, got {git_after}"
            ));
        }
        let rows_after =
            crate::ag4_checkouts_sync::python_recorded_checkout_rows(fixture.rows().await?);
        let expected_rows = fixture.materialize(
            &json!({
                "worktrees": case["db"]["after"]["worktrees"],
                "clones": case["db"]["after"]["clones"],
                "artifacts": [],
            }),
            created,
        )?;
        if rows_after != expected_rows {
            failures.push(format!(
                "{label}: rows expected {expected_rows}, got {rows_after}"
            ));
        }

        // A created checkout gets the marker at its fork commit and, over MCP only, a pin.
        let expected_calls = match (recorded_created, created_path(&expected_rows)) {
            (true, Some(checkout)) => {
                let fork = if variant == "explicit" {
                    BASE
                } else {
                    CALLER_TIP
                };
                let mut calls = vec![Call::Marker {
                    project: PROJECT,
                    source: fixture.repo.clone(),
                    checkout: checkout.clone().into(),
                    base_commit: fork.to_owned(),
                }];
                if !http {
                    calls.push(Call::Pin {
                        checkout: checkout.into(),
                    });
                }
                calls
            }
            _ => Vec::new(),
        };
        let calls = fixture.calls();
        if calls != expected_calls {
            failures.push(format!(
                "{label}: effects expected {expected_calls:?}, got {calls:?}"
            ));
        }
    }
    assert!(count > 0, "{identity}: fixture must contain replayed cases");
    assert!(
        failures.is_empty(),
        "{identity}: recorded create differs:\n{}",
        failures.join("\n")
    );
    Ok(())
}

/// The created row's path in the expected rows.
fn created_path(rows: &Value) -> Option<String> {
    rows["worktrees"]
        .as_array()?
        .iter()
        .find(|row| row["branch_name"] != "existing-worktree")?["worktree_path"]
        .as_str()
        .map(str::to_owned)
}

/// The four recorded MCP rows: the caller-HEAD default with a task, an explicit local
/// base, a null base refused by the schema, and a missing base.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recorded_mcp_create_worktree() -> Result<()> {
    replay(include_str!(
        "../../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-worktrees-create-worktree.json"
    ))
    .await
}

/// The seven recorded HTTP rows: three admitted callers create a client worktree, and an
/// invalid body is 422. The three refused callers are front-door rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recorded_http_create_worktree() -> Result<()> {
    replay(include_str!(
        "../../../../tests/fixtures/port/ag4-checkouts/cases/http-post-api-source-control-worktrees.json"
    ))
    .await
}

/// The fixture must reproduce the recorded commit ids, or every SHA comparison is moot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fixture_reproduces_recorded_create_commits() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    assert_eq!(fixture.branch_tip("caller")?.as_deref(), Some(CALLER_TIP));
    assert_eq!(fixture.branch_tip("main")?.as_deref(), Some(BASE));
    let state = tokio::task::block_in_place(|| fixture.git_state())?;
    assert_eq!(state["source"]["head"]["ref"], "refs/heads/caller");
    Ok(())
}
