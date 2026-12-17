//! Who may create, and from which checkout: each verified MCP caller class gets the answer
//! `ag4_checkouts_mcp_callers` gives the other handled tools (#26507), and a create forks
//! only from this machine's registered checkout.

use anyhow::{Context, Result};
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext};
use serde_json::{Value, json};
use uuid::Uuid;

use super::world::{
    CALLER_TIP, CHILD, Fixture, OWNER, PARENT, PROJECT, RUN, STRANGER, Setup, machine_not_owned,
    repository_state,
};

/// A completed run, and its child session.
const ENDED_RUN: Uuid = uuid::uuid!("aafdb44d-3b57-4685-94e5-9b2f91529e93");
const ENDED_CHILD: Uuid = uuid::uuid!("aafdb44d-3b57-4685-94e5-9b2f91529e94");
/// A session no lineage ties to the caller.
const UNRELATED: Uuid = uuid::uuid!("aafdb44d-3b57-4685-94e5-9b2f91529e95");

/// What a caller class must get.
enum Expect {
    /// A created worktree.
    Created,
    /// Python's hub-guard refusal: no user, or not this machine's owner.
    NotOwned,
    /// The refusal of a session the caller does not speak for.
    NotCallerSession(Uuid),
}

fn context(caller: Option<ToolCaller>, session: Option<Uuid>) -> ToolContext {
    ToolContext {
        session_id: session.map(|id| id.to_string()),
        project_id: Some(PROJECT.to_string()),
        caller,
        ..ToolContext::default()
    }
}

fn session_caller(user: Option<Uuid>) -> ToolCaller {
    ToolCaller::Session {
        session_id: PARENT.to_string(),
        user_id: user.map(|id| id.to_string()),
        project_id: PROJECT.to_string(),
    }
}

fn agent_caller(user: Option<Uuid>, run: Uuid) -> ToolCaller {
    ToolCaller::Agent {
        session_id: PARENT.to_string(),
        user_id: user.map(|id| id.to_string()),
        project_id: PROJECT.to_string(),
        agent_run_id: Some(run.to_string()),
    }
}

fn table() -> Vec<(&'static str, ToolContext, Expect)> {
    let api_key = |user: Uuid| {
        Some(ToolCaller::ApiKey {
            user_id: user.to_string(),
        })
    };
    let daemon = |launcher| Some(ToolCaller::DaemonOwned { launcher });
    vec![
        (
            "api key, owner",
            context(api_key(OWNER), Some(PARENT)),
            Expect::Created,
        ),
        (
            "api key, stranger",
            context(api_key(STRANGER), Some(PARENT)),
            Expect::NotOwned,
        ),
        (
            "browser, owner, no session",
            context(
                Some(ToolCaller::Browser {
                    user_id: OWNER.to_string(),
                }),
                None,
            ),
            Expect::Created,
        ),
        (
            "session, own session",
            context(Some(session_caller(Some(OWNER))), Some(PARENT)),
            Expect::Created,
        ),
        (
            "session, a run's successor",
            context(Some(session_caller(Some(OWNER))), Some(CHILD)),
            Expect::NotCallerSession(CHILD),
        ),
        (
            "session, no user",
            context(Some(session_caller(None)), Some(PARENT)),
            Expect::NotOwned,
        ),
        (
            "agent, own session",
            context(Some(agent_caller(Some(OWNER), RUN)), Some(PARENT)),
            Expect::Created,
        ),
        (
            "agent, live successor",
            context(Some(agent_caller(Some(OWNER), RUN)), Some(CHILD)),
            Expect::Created,
        ),
        (
            "agent, ended run's child",
            context(
                Some(agent_caller(Some(OWNER), ENDED_RUN)),
                Some(ENDED_CHILD),
            ),
            Expect::NotCallerSession(ENDED_CHILD),
        ),
        (
            "agent, unrelated session",
            context(Some(agent_caller(Some(OWNER), RUN)), Some(UNRELATED)),
            Expect::NotCallerSession(UNRELATED),
        ),
        (
            "agent, no user",
            context(Some(agent_caller(None, RUN)), Some(PARENT)),
            Expect::NotOwned,
        ),
        (
            "daemon-owned, bound to the owner",
            context(
                daemon(LauncherScope::bound(Some(OWNER.to_string()))),
                Some(PARENT),
            ),
            Expect::Created,
        ),
        (
            "daemon-owned, bound with no user",
            context(daemon(LauncherScope::bound(None)), Some(PARENT)),
            Expect::NotOwned,
        ),
        (
            "daemon-owned, unbound",
            context(daemon(LauncherScope::unbound()), Some(PARENT)),
            Expect::Created,
        ),
        ("no caller", context(None, Some(PARENT)), Expect::NotOwned),
    ]
}

/// Every caller class through the registry: an admitted class creates its own branch,
/// and a refused one gets Python's answer with nothing fetched, written or recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_answers_each_caller_class() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    fixture.start_run("running").await?;
    for (session, external) in [
        (ENDED_CHILD, "synthetic-ended-child"),
        (UNRELATED, "synthetic-unrelated"),
    ] {
        fixture
            .execute(
                "INSERT INTO sessions(id, external_id, machine_id, source, project_id, status) VALUES ($1, $2, $3, 'claude', $4, 'active')",
                &[&session, &external, &super::world::MACHINE, &PROJECT],
            )
            .await?;
    }
    fixture
        .execute(
            "INSERT INTO agent_runs(id, machine_id, parent_session_id, child_session_id, provider, prompt, status) VALUES ($1, $2, $3, $4, 'claude', 'fixture', 'completed')",
            &[&ENDED_RUN, &super::world::MACHINE, &PARENT, &ENDED_CHILD],
        )
        .await?;
    fixture
        .execute(
            "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
            &[&ENDED_RUN, &ENDED_CHILD],
        )
        .await?;
    tokio::task::block_in_place(|| fixture.seed_remote_only_branch())?;
    let mut failures = Vec::new();
    for (index, (label, context, expect)) in table().into_iter().enumerate() {
        let branch = format!("caller-class-{index}");
        let arguments = json!({"branch_name": branch, "base_branch": "origin/remote-only"});
        // An earlier admitted row fetched the tracking ref; drop it so a refused row that
        // fetched would show up in the snapshot.
        tokio::task::block_in_place(|| {
            super::world::git(
                &fixture.repo,
                &["update-ref", "-d", "refs/remotes/origin/remote-only"],
            )
        })?;
        let before = fixture.snapshot().await?;
        let calls_before = fixture.calls().len();
        let answer = fixture.registry_create(context, &arguments).await?;
        let checkout = fixture.default_path(&branch);
        match expect {
            Expect::Created => {
                let path = json!(checkout.to_str().context("checkout path")?);
                let created = answer.as_ref().is_ok_and(|value| {
                    value["worktree_path"] == path && value["worktree_id"].is_string()
                });
                if !created || fixture.branch_tip(&branch)?.as_deref() != Some(CALLER_TIP) {
                    failures.push(format!(
                        "{label}: expected a create at {path}, got {answer:?}"
                    ));
                }
            }
            refused => {
                let expected = match refused {
                    Expect::NotOwned => Ok(machine_not_owned()),
                    Expect::NotCallerSession(session) => Err((
                        "forbidden".to_owned(),
                        format!(
                            "session_id '{session}' is not the authenticated caller's session. \
                             Pass your own session; call_tool takes a target session in \
                             arguments.session_id."
                        ),
                    )),
                    Expect::Created => unreachable!(),
                };
                if answer != expected {
                    failures.push(format!("{label}: expected {expected:?}, got {answer:?}"));
                }
                if fixture.snapshot().await? != before
                    || fixture.calls().len() != calls_before
                    || checkout.exists()
                {
                    failures.push(format!("{label}: a refused create changed state"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

/// The project's checkout on another machine, registered first, is never the fork
/// source: the create forks from this machine's root and leaves the other repo as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_forks_only_from_this_machines_checkout() -> Result<()> {
    let fixture = Fixture::open(Setup {
        foreign_checkout: true,
        ..Setup::default()
    })
    .await?;
    let foreign = fixture.root.join("foreign");
    let foreign_state = |fixture: &Fixture| -> Result<Value> {
        let state = repository_state(&foreign, &fixture.root)?;
        let tracked = std::fs::read(foreign.join("tracked.txt"))?;
        Ok(json!({"state": state, "tracked": tracked}))
    };
    let before = tokio::task::block_in_place(|| foreign_state(&fixture))?;
    let answer = fixture.create(&json!({"branch_name": "seat"})).await;
    let checkout = fixture.default_path("seat");
    assert_eq!(
        answer["result"]["worktree_path"],
        json!(checkout.to_str()),
        "{answer}"
    );
    assert_eq!(fixture.branch_tip("seat")?.as_deref(), Some(CALLER_TIP));
    let registered = tokio::task::block_in_place(|| {
        super::world::git(&fixture.repo, &["worktree", "list", "--porcelain"])
    })?;
    assert!(
        registered.contains(&format!("worktree {}", checkout.display())),
        "{registered}"
    );
    assert_eq!(
        tokio::task::block_in_place(|| foreign_state(&fixture))?,
        before
    );
    Ok(())
}
