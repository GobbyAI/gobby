//! Witnesses for the native termination authority against
//! `src/gobby/agents/termination_authority.py`, over synthetic definitions.

#[allow(
    dead_code,
    reason = "shared with tests/mailbox.rs; this binary uses Fixture::open only"
)]
mod mailbox_support;

use anyhow::Result;
use gobby_agents::messaging::admission::{DefinitionFacts, DefinitionSource};
use gobby_agents::messaging::{Message, WakeDispatcher, WakeOutcome};
use gobby_agents::termination_authority::{
    caller_may_terminate, helpers_not_owned_refusal, not_owned_refusal,
};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::route_family::BoxFut;
use mailbox_support::Fixture;
use serde_json::json;
use tokio_postgres::Client;
use uuid::Uuid;

const PLAIN: &str = "synthetic-plain";
const STOPPER: &str = "synthetic-stopper";
const WILDCARD: &str = "synthetic-wildcard";
const OTHER: &str = "synthetic-other";
const DISABLED: &str = "synthetic-disabled";
const BROKEN: &str = "synthetic-broken";

/// Enabled definitions by role. `BROKEN` is a storage failure; any other role is
/// unresolved or disabled.
struct FixtureDefinitions;

impl DefinitionSource for FixtureDefinitions {
    fn enabled<'a>(
        &'a self,
        role: &'a str,
        _project_id: Uuid,
    ) -> BoxFut<'a, Result<Option<DefinitionFacts>, DomainError>> {
        Box::pin(async move {
            let capabilities: &[&str] = match role {
                "default" | PLAIN => &[],
                STOPPER => &["stop_any_seat"],
                WILDCARD => &["*"],
                OTHER => &["merge_base_commits"],
                BROKEN => {
                    return Err(DomainError::new(
                        DomainErrorClass::Internal,
                        "definition store is down",
                    ));
                }
                _ => return Ok(None),
            };
            Ok(Some(DefinitionFacts {
                capabilities: capabilities.iter().map(ToString::to_string).collect(),
                message_sender_capabilities: Vec::new(),
            }))
        })
    }
}

/// One machine and project to hold a test's sessions.
struct Tree {
    fixture: Fixture,
    machine: Uuid,
    project: Uuid,
}

impl Tree {
    async fn open() -> Result<Self> {
        let fixture = Fixture::open().await?;
        let user = Uuid::new_v4();
        let machine = Uuid::new_v4();
        let project = Uuid::new_v4();
        let client = &fixture.client;
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, 'authority@example.invalid', 'fixture', 'fixture')",
                &[&user],
            )
            .await?;
        client
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&machine, &user],
            )
            .await?;
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'authority-fixture')",
                &[&project],
            )
            .await?;
        Ok(Self {
            fixture,
            machine,
            project,
        })
    }

    fn client(&self) -> &Client {
        &self.fixture.client
    }

    /// A session with `depth` and `role`, spawned by `parent`.
    async fn session(&self, parent: Option<Uuid>, depth: i32, role: Option<&str>) -> Result<Uuid> {
        let id = Uuid::new_v4();
        self.client()
            .execute(
                "INSERT INTO sessions
                    (id, external_id, machine_id, source, project_id, status, agent_depth,
                     parent_session_id)
                 VALUES ($1, $2, $3, 'codex', $4, 'idle', $5, $6)",
                &[
                    &id,
                    &id.to_string(),
                    &self.machine,
                    &self.project,
                    &depth,
                    &parent,
                ],
            )
            .await?;
        if let Some(role) = role {
            self.client()
                .execute(
                    "INSERT INTO session_variables (session_id, variables)
                     VALUES ($1, jsonb_build_object('_agent_type', $2::text))",
                    &[&id, &role],
                )
                .await?;
        }
        Ok(id)
    }

    /// A spawned seat whose definition declares no capability.
    async fn seat(&self, parent: Option<Uuid>) -> Result<Uuid> {
        self.session(parent, 1, Some(PLAIN)).await
    }

    /// The decision, or the failure's message.
    async fn decide(
        &self,
        caller: Option<Uuid>,
        spawner: Uuid,
        run_session: Option<Uuid>,
    ) -> Result<bool, String> {
        caller_may_terminate(
            &self.fixture.pool,
            &FixtureDefinitions,
            caller,
            spawner,
            run_session,
        )
        .await
        .map_err(|error| error.message().to_owned())
    }
}

#[tokio::test]
async fn a_request_without_a_caller_session_is_admitted() -> Result<()> {
    let tree = Tree::open().await?;
    let spawner = tree.seat(None).await?;
    let run = tree.seat(Some(spawner)).await?;
    assert_eq!(tree.decide(None, spawner, Some(run)).await, Ok(true));
    Ok(())
}

#[tokio::test]
async fn a_run_may_terminate_itself_but_not_its_parent() -> Result<()> {
    let tree = Tree::open().await?;
    let root = tree.seat(None).await?;
    let parent = tree.seat(Some(root)).await?;
    let child = tree.seat(Some(parent)).await?;
    assert_eq!(
        [
            tree.decide(Some(child), parent, Some(child)).await,
            tree.decide(Some(child), root, Some(parent)).await,
        ],
        [Ok(true), Ok(false)]
    );
    Ok(())
}

#[tokio::test]
async fn the_spawner_chain_is_admitted_up_to_five_hops() -> Result<()> {
    let tree = Tree::open().await?;
    let mut chain = vec![tree.seat(None).await?];
    for _ in 0..5 {
        chain.push(tree.seat(chain.last().copied()).await?);
    }
    chain.reverse();
    let spawner = chain[0];
    let run = tree.seat(Some(spawner)).await?;
    let mut decisions = Vec::new();
    for caller in chain {
        decisions.push(tree.decide(Some(caller), spawner, Some(run)).await);
    }
    assert_eq!(
        decisions,
        [Ok(true), Ok(true), Ok(true), Ok(true), Ok(true), Ok(false)],
        "the spawner and four ancestors are admitted; the fifth ancestor is refused"
    );
    Ok(())
}

#[tokio::test]
async fn a_sibling_and_an_unrelated_seat_are_refused() -> Result<()> {
    let tree = Tree::open().await?;
    let spawner = tree.seat(None).await?;
    let run = tree.seat(Some(spawner)).await?;
    let sibling = tree.seat(Some(spawner)).await?;
    let unrelated = tree.seat(None).await?;
    assert_eq!(
        [
            tree.decide(Some(sibling), spawner, Some(run)).await,
            tree.decide(Some(unrelated), spawner, Some(run)).await,
        ],
        [Ok(false), Ok(false)]
    );
    Ok(())
}

#[tokio::test]
async fn an_unknown_caller_session_is_refused() -> Result<()> {
    let tree = Tree::open().await?;
    let spawner = tree.seat(None).await?;
    let run = tree.seat(Some(spawner)).await?;
    assert_eq!(
        tree.decide(Some(Uuid::new_v4()), spawner, Some(run)).await,
        Ok(false)
    );
    Ok(())
}

#[tokio::test]
async fn a_pending_run_without_a_session_belongs_to_its_spawner() -> Result<()> {
    let tree = Tree::open().await?;
    let spawner = tree.seat(None).await?;
    let sibling = tree.seat(Some(spawner)).await?;
    assert_eq!(
        [
            tree.decide(Some(spawner), spawner, None).await,
            tree.decide(Some(sibling), spawner, None).await,
        ],
        [Ok(true), Ok(false)]
    );
    Ok(())
}

#[tokio::test]
async fn a_spawner_without_a_row_is_matched_but_ends_the_walk() -> Result<()> {
    let tree = Tree::open().await?;
    let missing = Uuid::new_v4();
    let other = tree.seat(None).await?;
    assert_eq!(
        [
            tree.decide(Some(missing), missing, None).await,
            tree.decide(Some(other), missing, None).await,
        ],
        [Ok(true), Ok(false)]
    );
    Ok(())
}

#[tokio::test]
async fn a_lineage_cycle_ends_and_refuses_an_unrelated_caller() -> Result<()> {
    let tree = Tree::open().await?;
    let first = tree.seat(None).await?;
    let second = tree.seat(Some(first)).await?;
    tree.client()
        .execute(
            "UPDATE sessions SET parent_session_id = $1 WHERE id = $2",
            &[&second, &first],
        )
        .await?;
    let unrelated = tree.seat(None).await?;
    assert_eq!(
        [
            tree.decide(Some(first), second, None).await,
            tree.decide(Some(unrelated), second, None).await,
        ],
        [Ok(true), Ok(false)]
    );
    Ok(())
}

#[tokio::test]
async fn only_the_stop_capability_or_the_wildcard_admits_an_unrelated_seat() -> Result<()> {
    let tree = Tree::open().await?;
    let spawner = tree.seat(None).await?;
    let mut decisions = Vec::new();
    for role in [STOPPER, WILDCARD, OTHER, DISABLED] {
        let caller = tree.session(None, 1, Some(role)).await?;
        decisions.push((role, tree.decide(Some(caller), spawner, None).await));
    }
    assert_eq!(
        decisions,
        [
            (STOPPER, Ok(true)),
            (WILDCARD, Ok(true)),
            (OTHER, Ok(false)),
            (DISABLED, Ok(false)),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn only_an_unspawned_unseated_terminal_keeps_operator_authority() -> Result<()> {
    let tree = Tree::open().await?;
    let spawner = tree.seat(None).await?;
    let mut decisions = Vec::new();
    for (depth, role) in [
        (0, None),
        (0, Some("default")),
        (0, Some(PLAIN)),
        (1, None),
        (1, Some("default")),
    ] {
        let caller = tree.session(None, depth, role).await?;
        decisions.push((depth, role, tree.decide(Some(caller), spawner, None).await));
    }
    assert_eq!(
        decisions,
        [
            (0, None, Ok(true)),
            (0, Some("default"), Ok(true)),
            (0, Some(PLAIN), Ok(false)),
            (1, None, Ok(false)),
            (1, Some("default"), Ok(false)),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn a_definition_failure_admits_nobody_and_never_blocks_an_owner() -> Result<()> {
    let tree = Tree::open().await?;
    let owner = tree.session(None, 1, Some(BROKEN)).await?;
    let unrelated = tree.session(None, 1, Some(BROKEN)).await?;
    assert_eq!(
        [
            tree.decide(Some(owner), owner, None).await,
            tree.decide(Some(unrelated), owner, None).await,
        ],
        [Ok(true), Err("definition store is down".to_owned())]
    );
    Ok(())
}

#[test]
fn the_run_refusal_names_the_run_and_the_typed_code() {
    assert_eq!(
        not_owned_refusal("run-1"),
        json!({
            "success": false,
            "error_code": "agent_stop_not_owned",
            "run_id": "run-1",
            "error": "Agent run run-1 can only be stopped by its spawner chain \
                      or a seat whose definition declares stop_any_seat.",
        })
    );
}

#[test]
fn the_helper_refusal_names_the_parent_session() {
    assert_eq!(
        helpers_not_owned_refusal("parent-1"),
        json!({
            "success": false,
            "error_code": "agent_stop_not_owned",
            "parent_session_id": "parent-1",
            "error": "Helper runs of parent session parent-1 can only be stopped by its \
                      spawner chain or a seat whose definition declares stop_any_seat.",
        })
    );
}

/// A definition store that is down for every role.
struct BrokenDefinitions;

impl DefinitionSource for BrokenDefinitions {
    fn enabled<'a>(
        &'a self,
        _role: &'a str,
        _project_id: Uuid,
    ) -> BoxFut<'a, Result<Option<DefinitionFacts>, DomainError>> {
        Box::pin(async {
            Err(DomainError::new(
                DomainErrorClass::Internal,
                "definition store is down",
            ))
        })
    }
}

#[tokio::test]
async fn an_operator_terminal_is_admitted_while_every_definition_lookup_fails() -> Result<()> {
    let tree = Tree::open().await?;
    let spawner = tree.seat(None).await?;
    let mut decisions = Vec::new();
    for (depth, role) in [(0, None), (0, Some("default")), (1, Some("default"))] {
        let caller = tree.session(None, depth, role).await?;
        let decision = caller_may_terminate(
            &tree.fixture.pool,
            &BrokenDefinitions,
            Some(caller),
            spawner,
            None,
        )
        .await
        .map_err(|error| error.message().to_owned());
        decisions.push((depth, role, decision));
    }
    assert_eq!(
        decisions,
        [
            (0, None, Ok(true)),
            (0, Some("default"), Ok(true)),
            (
                1,
                Some("default"),
                Err("definition store is down".to_owned())
            ),
        ],
        "the operator needs no definition; a spawned seat does"
    );
    Ok(())
}
