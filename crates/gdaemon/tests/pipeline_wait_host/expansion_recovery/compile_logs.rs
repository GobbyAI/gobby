//! The run log lines of a whole native compile, as Python writes them
//! (tests/contracts/catalog/catalog_plans/expansion.json).

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_agents::completion_wait::CompletionWaiter;
use gobby_plans::document::decode_plan;
use gobby_plans::expansion::{ContractManifest, prepare_contract_manifest};
use serde_json::{Value, json};

use super::{
    CompletionReads, FIRST, Fixture, ORIGINAL, PLAN_PATH, fixture, pool, runtime, seed_checkout,
    start_request,
};

const MARKER: &str = "zzmarker";

struct Settled {
    fixture: Fixture,
    checkout: tempfile::TempDir,
    status: String,
    logs: Vec<Value>,
}

impl Settled {
    fn plan_file(&self) -> Result<Value> {
        Ok(json!(self.checkout.path().canonicalize()?.join(PLAN_PATH)))
    }

    /// The lines without their timestamps.
    fn lines(&self) -> Vec<Value> {
        self.logs
            .iter()
            .map(|log| json!([log["level"], log["message"], log["extra"]]))
            .collect()
    }
}

/// Compiles `plan` through the runtime, without applying it, and returns the settled run.
fn compile(plan: &str, prepare: &str) -> Result<Settled> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    let (registry_id, _) = seed_checkout(&fixture, checkout.path())?;
    fs::write(checkout.path().join(PLAN_PATH), plan)?;
    let hash = decode_plan(plan.as_bytes())?.source_hash;
    fixture.query(
        "UPDATE plans SET plan_hash = $2 WHERE id = $1",
        &[&registry_id, &hash],
    );
    fixture.sql(prepare);
    let pool = pool(&fixture);
    let waiter = Arc::new(CompletionWaiter::default());
    let (runtime, _) = runtime(&pool, &waiter);
    let reads = CompletionReads::native(pool);
    let id = fixture.run(async {
        let accepted = runtime
            .start(FIRST, start_request(Some(PLAN_PATH), false))
            .await
            .expect("the session can start a contract expansion");
        waiter
            .wait(accepted.id, Some(Duration::from_secs(10)), &reads)
            .await
            .expect("the accepted expansion must settle");
        Ok::<_, anyhow::Error>(accepted.id)
    })?;
    let rows = fixture.query(
        "SELECT status, COALESCE(logs_json, '[]'::jsonb) FROM expansion_runs WHERE id = $1",
        &[&id],
    );
    let status = rows[0].get(0);
    let logs: Value = rows[0].get(1);
    Ok(Settled {
        fixture,
        checkout,
        status,
        logs: logs.as_array().context("run logs must be a list")?.clone(),
    })
}

fn with_manifest() -> Result<String> {
    let ContractManifest::Synthesized(plan) =
        prepare_contract_manifest(Path::new(PLAN_PATH), ORIGINAL.as_bytes(), None)
            .map_err(anyhow::Error::msg)?
    else {
        anyhow::bail!("the fixture plan has no manifest");
    };
    Ok(String::from_utf8(plan)?)
}

fn starting() -> Value {
    json!(["info", "Starting expansion compile", {}])
}

fn detected(plan_file: &Value) -> Value {
    json!([
        "info",
        "Detected Plan-Coverage Contract plan; compiling deterministically",
        {"plan_file": plan_file},
    ])
}

fn completed() -> Value {
    json!(["info", "Expansion compile completed", {"task_count": 1, "phase_count": 1}])
}

#[test]
fn synthesized_plan_logs_every_step_in_order() -> Result<()> {
    let settled = compile(ORIGINAL, "")?;
    let plan_file = settled.plan_file()?;
    assert_eq!(settled.status, "compiled");
    assert_eq!(
        settled.lines(),
        [
            starting(),
            json!([
                "info",
                "Synthesized missing Plan-Coverage Contract manifest",
                {"plan_file": plan_file, "outcome": "fresh"},
            ]),
            detected(&plan_file),
            completed(),
        ]
    );
    Ok(())
}

#[test]
fn plan_with_a_manifest_logs_no_synthesis() -> Result<()> {
    let settled = compile(&with_manifest()?, "")?;
    assert_eq!(settled.status, "compiled");
    assert_eq!(
        settled.lines(),
        [starting(), detected(&settled.plan_file()?), completed()]
    );
    Ok(())
}

/// The earlier lines have their own commits, so a later failure keeps them.
#[test]
fn failed_store_keeps_the_earlier_lines() -> Result<()> {
    let settled = compile(
        &with_manifest()?,
        "CREATE FUNCTION reject_compiled() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'fixture rejected the compiled run'; END $$;
         CREATE TRIGGER reject_compiled BEFORE UPDATE ON expansion_runs
         FOR EACH ROW WHEN (NEW.status = 'compiled') EXECUTE FUNCTION reject_compiled();",
    )?;
    assert_eq!(settled.status, "failed");
    assert_eq!(
        settled.lines(),
        [starting(), detected(&settled.plan_file()?)]
    );
    Ok(())
}

/// Native publishes a synthesized manifest last, so a refused plan is unchanged and is not logged
/// as synthesized. Python has already written it by then (named difference).
#[test]
fn refused_synthesized_plan_logs_only_its_start() -> Result<()> {
    let plan = ORIGINAL.replace("Target: `docs/synthetic.md`\n\n", "");
    assert_ne!(plan, ORIGINAL);
    assert!(matches!(
        prepare_contract_manifest(Path::new(PLAN_PATH), plan.as_bytes(), None),
        Ok(ContractManifest::Synthesized(_))
    ));
    let settled = compile(&plan, "")?;
    assert_eq!(settled.status, "failed");
    assert_eq!(settled.lines(), [starting()]);
    assert_eq!(
        fs::read_to_string(settled.checkout.path().join(PLAN_PATH))?,
        plan
    );
    Ok(())
}

fn assert_parse_failure(settled: &Settled, error: &str) -> Result<()> {
    assert_eq!(settled.status, "failed");
    assert_eq!(
        settled.lines(),
        [
            starting(),
            json!([
                "error",
                "Plan file did not parse as Plan-Coverage Contract",
                {"plan_file": settled.plan_file()?, "error": error},
            ]),
        ]
    );
    Ok(())
}

/// The log names the line, but quotes nothing from the plan.
#[test]
fn unparsed_plan_logs_its_lines_without_its_text() -> Result<()> {
    let plan = ORIGINAL.replace(
        "file: `docs/synthetic.md`\n",
        &format!("test: `tests/{MARKER}.py`\n"),
    );
    let line = 1 + plan
        .lines()
        .position(|line| line.contains(MARKER))
        .context("the broken acceptance item")?;
    let settled = compile(&plan, "")?;
    assert_parse_failure(
        &settled,
        &format!(
            "Plan file is not contract-conforming: line {line}; \
             run validate_plan_file for the details"
        ),
    )?;
    let stored = settled
        .fixture
        .query("SELECT logs_json::text FROM expansion_runs", &[]);
    assert!(!stored[0].get::<_, String>(0).contains(MARKER));
    Ok(())
}

#[test]
fn unparsed_plan_without_a_known_line_logs_the_short_text() -> Result<()> {
    // The marker stands outside a deliverable heading, so the plan has no deliverable section.
    let plan = "> **Plan ID:** task-1-synthetic\n\n\
        ## P1 Phase\n`kind: framing`\n\nBody.\n\n`kind: deliverable`\n";
    let settled = compile(plan, "")?;
    assert_parse_failure(
        &settled,
        "Plan file is not contract-conforming; run validate_plan_file for the details",
    )
}
