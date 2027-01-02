//! A run's recorded successor for the gateway's hook gates: a cleared pane's token still names
//! the run's first session, while the run's child, and so the stored row of the call, is
//! [`SESSION`]. Each [`Break`] negates one term of the lineage, so a gate must skip its effect.

use anyhow::Result;
use gobby_core::admission::AgentClaims;
use gobby_core::postgres::connect_readwrite_without_grant;
use serde_json::json;

use crate::hook_execution::{HUB, Hub, NODE, PROJECT, SESSION};

/// The run's first session, which the cleared pane's token still names.
const PREDECESSOR: &str = "27171000-0000-4000-8000-000000000001";
/// Another live run in the project, whose child is [`FOREIGN_CHILD`].
pub(super) const FOREIGN_RUN: &str = "27171000-0000-4000-8000-000000000002";
const FOREIGN_CHILD: &str = "27171000-0000-4000-8000-000000000003";
/// A run id no row carries.
const UNKNOWN_RUN: &str = "27171000-0000-4000-8000-000000000004";
/// The definition that [`SESSION`]'s run is named after.
const DEFINITION: &str = "fixture-successor-seat";

/// One term of the lineage negated, or none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Break {
    /// The live run's recorded successor: every term holds.
    None,
    /// The token names another live run, whose child is not the stored row.
    ForeignPair,
    /// The run is recorded on a machine other than the token's and the row's.
    OtherMachine,
    /// The run has finished.
    NotLive,
    /// The token names a run that the stored row does not name back.
    OtherRunId,
}

impl Break {
    /// Every case, the holding one first.
    pub(super) const ALL: [Break; 5] = [
        Break::None,
        Break::ForeignPair,
        Break::OtherMachine,
        Break::NotLive,
        Break::OtherRunId,
    ];

    /// Applies the break to the lineage [`seed`] recorded as `run`, and returns the run the
    /// token names.
    pub(super) fn apply(self, hub: &Hub, run: &str) -> Result<String> {
        let mut admin = connect_readwrite_without_grant(hub.database.url())?;
        Ok(match self {
            Break::None => run.to_owned(),
            Break::ForeignPair => FOREIGN_RUN.to_owned(),
            Break::OtherMachine => {
                admin.execute(
                    "UPDATE agent_runs SET machine_id = $2::text::uuid WHERE id = $1::text::uuid",
                    &[&run, &NODE],
                )?;
                run.to_owned()
            }
            Break::NotLive => {
                admin.execute(
                    "UPDATE agent_runs SET status = 'completed' WHERE id = $1::text::uuid",
                    &[&run],
                )?;
                run.to_owned()
            }
            Break::OtherRunId => UNKNOWN_RUN.to_owned(),
        })
    }
}

/// Records [`PREDECESSOR`] and, unless [`SESSION`] already names a run, a live run on the hub
/// whose child is [`SESSION`] and which [`SESSION`] names back; then a foreign live pair. The
/// recorded run is named after an enabled definition, so its session can be activated.
/// Returns the id of [`SESSION`]'s run.
pub(super) fn seed(hub: &Hub) -> Result<String> {
    hub.session(
        PREDECESSOR,
        "fixture-run-predecessor",
        HUB,
        "claude",
        PROJECT,
    )?;
    hub.session(
        FOREIGN_CHILD,
        "fixture-foreign-child",
        HUB,
        "claude",
        PROJECT,
    )?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let existing: Option<String> = admin
        .query_one(
            "SELECT agent_run_id::text FROM sessions WHERE id = $1::text::uuid",
            &[&SESSION],
        )?
        .get(0);
    let run = match existing {
        Some(run) => run,
        None => {
            admin.execute(
                "INSERT INTO agent_definitions (id, name, enabled, source, tags, definition_json)
                 VALUES (gen_random_uuid(), $1, true, 'installed', '[]'::jsonb, $2)",
                &[
                    &DEFINITION,
                    &json!({
                        "name": DEFINITION,
                        "prompts": {"agent": "Synthetic successor seat."},
                        "workflows": {"rule_selectors": {"include": ["tag:default"]}},
                    }),
                ],
            )?;
            let run: String = admin
                .query_one(
                    "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                             agent_name, provider, prompt, status)
                     VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid,
                             $3::text::uuid, $4, 'claude', 'fixture', 'running')
                     RETURNING id::text",
                    &[&HUB, &PREDECESSOR, &SESSION, &DEFINITION],
                )?
                .get(0);
            admin.execute(
                "UPDATE sessions SET agent_run_id = $2::text::uuid WHERE id = $1::text::uuid",
                &[&SESSION, &run],
            )?;
            run
        }
    };
    admin.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                 provider, prompt, status)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4::text::uuid,
                 'claude', 'fixture', 'running')",
        &[&FOREIGN_RUN, &HUB, &PREDECESSOR, &FOREIGN_CHILD],
    )?;
    admin.execute(
        "UPDATE sessions SET agent_run_id = $2::text::uuid WHERE id = $1::text::uuid",
        &[&FOREIGN_CHILD, &FOREIGN_RUN],
    )?;
    Ok(run)
}

/// The claims of a run token minted for [`PREDECESSOR`] on the hub in the project, naming
/// `run`.
pub(super) fn run_claims(run: &str) -> AgentClaims {
    AgentClaims {
        kind: "agent".to_owned(),
        session_id: PREDECESSOR.to_owned(),
        project_id: PROJECT.to_owned(),
        machine_id: HUB.to_owned(),
        agent_run_id: Some(run.to_owned()),
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    }
}
