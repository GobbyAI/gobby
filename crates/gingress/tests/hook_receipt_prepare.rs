//! Hub receipt preparation through HOOK-1's `ReceiptPreparation` port.
//!
//! Each case pins Python's receipt storage: `src/gobby/storage/hook_receipts.py:83-146`
//! (prepare), `:238-287` (carry-forward), `:334-364` (force-continue budget), and its caller
//! `src/gobby/hooks/receipt_redelivery.py:35-154` (session identity, carry-forward merge,
//! skip-empty). The 15 s redelivery grace is read from the store's explicit clock only.

use std::cell::Cell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::http::{Request, request::Parts};
use chrono::{DateTime, Utc};
use gobby_core::admission::{Admission, AgentClaims, Caller, SignedOperation};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, Transaction};
use gobby_ingress::adapter_execution::AdmittedDelivery;
use gobby_ingress::envelope::Envelope;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::receipt::{
    AgyTurnBudget, PreparedReceipt, ReceiptPreparation, ReceiptRequest,
};
use gobby_ingress::receipt_delivery::VerifiedReceiptDelivery;
use gobby_ingress::receipt_store::HubReceiptPreparation;
use gobby_ingress::sessions::verified_identity::VerifiedSession;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::engine::{driver::AdmissionRelease, receipt_effects::StagedEffects};
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

const NOW: &str = "2026-02-01T00:00:00Z";
const SESSION: &str = "00000000-0000-4000-8000-0000000000a1";
const OTHER_SESSION: &str = "00000000-0000-4000-8000-0000000000a2";
const RECEIPT_HUB: Uuid = Uuid::from_u128(0x8f694154_ff34_4a95_b42e_4d9130226b20);
const RECEIPT_PROJECT: Uuid = Uuid::from_u128(0x752ec477_1cca_4460_92fb_32dbec1b06de);

#[test]
fn a_non_local_mailbox_prepare_is_refused() -> Result<()> {
    let fixture = fixture(SESSION_OWNERSHIP_SEED)?;
    let effects = StagedEffects::default();
    let (receipt, shown) = fixture.runtime.block_on(fixture.port.prepare_mailbox(
        ReceiptRequest {
            scope: EpochScope::Remote(RECEIPT_HUB),
            session_id: SESSION,
            envelope_id: "non-local-mailbox",
            agy_turn_budget: None,
            staged_effects: &effects,
            skip_empty_receipt: false,
            finished_start: None,
        },
        (
            Uuid::parse_str(SESSION)?,
            HookMutationScope {
                machine_id: RECEIPT_HUB,
                project_id: RECEIPT_PROJECT,
            },
        ),
        &|| true,
    ))?;
    assert!(receipt.is_none());
    assert!(!shown);
    assert!(fixture.receipts()?.is_empty());
    Ok(())
}

// Minimal session ownership projection for the same isolated run database as the receipt tests.
const SESSION_OWNERSHIP_SEED: &str = "
    CREATE TABLE sessions (
        id uuid PRIMARY KEY, machine_id uuid NOT NULL, project_id uuid NOT NULL,
        source text NOT NULL, external_id text NOT NULL
    );
    GRANT SELECT, UPDATE ON sessions TO gobby_daemon_runtime;
    INSERT INTO sessions (id, machine_id, project_id, source, external_id) VALUES
        ('00000000-0000-4000-8000-0000000000a1', '8f694154-ff34-4a95-b42e-4d9130226b20',
         '752ec477-1cca-4460-92fb-32dbec1b06de', 'codex', 'receipt-cli'),
        ('00000000-0000-4000-8000-0000000000a2', '8f694154-ff34-4a95-b42e-4d9130226b20',
         '752ec477-1cca-4460-92fb-32dbec1b06de', 'codex', 'other-cli');
";
const RELEASED_RECEIPT_SEED: &str = r#"
    INSERT INTO hook_receipt_effects
        (receipt_id, original_envelope_id, current_envelope_id, session_id,
         delivery_generation, state, staged_payload)
    VALUES ('e545ba0c-13c9-482a-9bd0-f2939dd7ef4e', 'n-1767225600000-earlier',
            'n-1767225600000-earlier', '00000000-0000-4000-8000-0000000000a1', 1,
            'released', '{"session_variables":{"mode":"plan"}}');
    INSERT INTO hook_force_continue_budgets (session_id, execution_num, count)
    VALUES ('00000000-0000-4000-8000-0000000000a1', 3, 1);
"#;

/// The two tables as `crates/gcore/assets/schema/baseline.sql:2594-2613` declares them.
const SCHEMA: &str = "
    CREATE TABLE hook_force_continue_budgets (
        session_id uuid NOT NULL,
        execution_num integer NOT NULL,
        count integer DEFAULT 0 NOT NULL,
        updated_at timestamp with time zone DEFAULT now() NOT NULL,
        CONSTRAINT hook_force_continue_budgets_count_nonnegative CHECK ((count >= 0)),
        PRIMARY KEY (session_id, execution_num)
    );
    CREATE TABLE hook_receipt_effects (
        receipt_id uuid PRIMARY KEY,
        original_envelope_id text NOT NULL,
        current_envelope_id text NOT NULL,
        session_id uuid NOT NULL,
        delivery_generation integer DEFAULT 1 NOT NULL,
        state text NOT NULL,
        staged_payload jsonb DEFAULT '{}'::jsonb NOT NULL,
        transition_at timestamp with time zone DEFAULT now() NOT NULL,
        created_at timestamp with time zone DEFAULT now() NOT NULL,
        CONSTRAINT hook_receipt_effects_delivery_generation_positive
            CHECK ((delivery_generation >= 1)),
        CONSTRAINT hook_receipt_effects_state_valid CHECK ((state = ANY (ARRAY[
            'prepared'::text, 'acknowledged'::text, 'released'::text,
            'terminal-undelivered'::text])))
    );
    GRANT SELECT, INSERT, UPDATE ON hook_receipt_effects, hook_force_continue_budgets
        TO gobby_daemon_runtime;
";

/// One `hook_receipt_effects` row; timestamps are Unix seconds.
#[derive(Debug, PartialEq)]
struct Receipt {
    receipt_id: String,
    original_envelope_id: String,
    current_envelope_id: String,
    session_id: String,
    delivery_generation: i32,
    state: String,
    staged_payload: Value,
    transition_at: i64,
    created_at: i64,
}

struct Fixture {
    _database: RunDatabase,
    pool: Arc<Pool>,
    port: HubReceiptPreparation,
    runtime: tokio::runtime::Runtime,
}

fn fixed_now() -> Result<DateTime<Utc>> {
    NOW.parse().context("parse fixed receipt clock")
}

/// Unix seconds `seconds` before `NOW`.
fn before_now(seconds: i64) -> Result<i64> {
    Ok(fixed_now()?.timestamp() - seconds)
}

fn fixture(seed: &str) -> Result<Fixture> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let database = start_run_database(&guard)?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    admin.batch_execute(SCHEMA)?;
    admin.batch_execute(seed)?;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-ingress-receipt-prepare-test".to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let now = fixed_now()?;
    let port = HubReceiptPreparation::new(Arc::clone(&pool), Arc::new(move || now));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(Fixture {
        _database: database,
        pool,
        port,
        runtime,
    })
}

fn effects(value: Value) -> Result<StagedEffects> {
    Ok(serde_json::from_value(value)?)
}

impl Fixture {
    fn prepare(
        &self,
        envelope_id: &str,
        session_id: &str,
        agy_turn_budget: Option<AgyTurnBudget>,
        staged_effects: &StagedEffects,
        skip_empty_receipt: bool,
    ) -> Result<Option<PreparedReceipt>, DispatchError> {
        self.runtime.block_on(self.port.prepare(ReceiptRequest {
            scope: EpochScope::Local,
            session_id,
            envelope_id,
            agy_turn_budget,
            staged_effects,
            skip_empty_receipt,
            finished_start: None,
        }))
    }

    fn receipts(&self) -> Result<Vec<Receipt>> {
        let rows =
            self.runtime
                .block_on(self.pool.transaction(None, async |txn: &Transaction<'_>| {
                    txn.query(
                        "SELECT receipt_id::text, original_envelope_id, current_envelope_id,
                            session_id::text, delivery_generation, state, staged_payload::text,
                            extract(epoch FROM transition_at)::bigint,
                            extract(epoch FROM created_at)::bigint
                     FROM hook_receipt_effects ORDER BY session_id, created_at, receipt_id",
                        &[],
                    )
                    .await
                }))?;
        rows.into_iter()
            .map(|row| {
                Ok(Receipt {
                    receipt_id: row.get(0),
                    original_envelope_id: row.get(1),
                    current_envelope_id: row.get(2),
                    session_id: row.get(3),
                    delivery_generation: row.get(4),
                    state: row.get(5),
                    staged_payload: serde_json::from_str(row.get::<_, &str>(6))?,
                    transition_at: row.get(7),
                    created_at: row.get(8),
                })
            })
            .collect()
    }

    /// `(session_id, execution_num, count)` in key order.
    fn budgets(&self) -> Result<Vec<(String, i32, i32)>> {
        let rows =
            self.runtime
                .block_on(self.pool.transaction(None, async |txn: &Transaction<'_>| {
                    txn.query(
                        "SELECT session_id::text, execution_num, count
                     FROM hook_force_continue_budgets ORDER BY session_id, execution_num",
                        &[],
                    )
                    .await
                }))?;
        Ok(rows
            .into_iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect())
    }
}

/// The identity a caller sees: `(original_envelope_id, delivery_generation, count)`.
fn shape(
    outcome: &Result<Option<PreparedReceipt>, DispatchError>,
) -> Result<Option<(String, u64, Option<u32>)>, DispatchError> {
    outcome.clone().map(|receipt| {
        receipt.map(|receipt| {
            (
                receipt.original_envelope_id,
                receipt.delivery_generation,
                receipt.force_continue_count,
            )
        })
    })
}

fn receipt_id(outcome: &Result<Option<PreparedReceipt>, DispatchError>) -> Result<String> {
    match outcome {
        Ok(Some(receipt)) => Ok(receipt.receipt_id.clone()),
        other => anyhow::bail!("no prepared receipt: {other:?}"),
    }
}

fn receipt_token(session_id: &str, project_id: Uuid, machine_id: Uuid) -> Parts {
    let (mut parts, ()) = Request::new(()).into_parts();
    parts
        .extensions
        .insert(Admission::Admitted(Caller::Agent(AgentClaims {
            kind: "session".to_owned(),
            session_id: session_id.to_owned(),
            project_id: project_id.to_string(),
            machine_id: machine_id.to_string(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: 100,
            exp: 200,
        })));
    parts
}

fn verify_token(
    store: &Fixture,
    parts: &Parts,
    source: SessionSource,
    external_id: &str,
) -> Result<Option<VerifiedSession>> {
    store.runtime.block_on(VerifiedSession::from_agent_token(
        parts,
        &store.pool,
        RECEIPT_HUB,
        source,
        external_id,
    ))
}

struct ReceiptAdmission;

impl AdmissionRelease for ReceiptAdmission {
    fn release(&mut self) {}
}

fn admitted_receipt_delivery(
    parts: &Parts,
    spool: Option<&str>,
    live: Option<&str>,
) -> Result<AdmittedDelivery> {
    let envelope = Envelope::parse(&json!({
        "schema_version": 1,
        "source": "codex",
        "hook_type": "Stop",
        "response_capability": "hook-response.v1",
        "input_data": {"session_id": "receipt-cli", "source_event_id": "payload-carrier"}
    }))?;
    let verified_agent = match parts.extensions.get::<Admission>() {
        Some(Admission::Admitted(Caller::Agent(claims))) => Some(claims.clone()),
        _ => None,
    };
    Ok(AdmittedDelivery {
        envelope,
        admitted_header: spool.map(str::to_owned),
        live_decision_id: live.map(str::to_owned),
        platform_session_id: None,
        verified_agent,
        key_machine: None,
        agent_run: false,
        replayed: false,
        interaction_authority: None,
        peer: None,
        scope: EpochScope::Local,
        hub: Some(RECEIPT_HUB),
        deadline: Instant::now(),
        admission: Box::new(ReceiptAdmission),
    })
}

fn receipt_delivery_event() -> HookEvent {
    HookEvent {
        event_type: HookEventType::Stop,
        session_id: "receipt-cli".to_owned(),
        source: SessionSource::Codex,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: Map::new(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

async fn unexpected_cli_witness(
    _delivery: &AdmittedDelivery,
    _event: &HookEvent,
) -> Result<Option<VerifiedSession>> {
    anyhow::bail!("this delivery must not invoke the CLI witness producer")
}

fn verified_receipt_delivery_carrier(
    spool: Option<&str>,
    live: Option<&str>,
    expected: &str,
) -> Result<String> {
    let store = fixture(SESSION_OWNERSHIP_SEED)?;
    let parts = receipt_token(SESSION, RECEIPT_PROJECT, RECEIPT_HUB);
    let delivery = admitted_receipt_delivery(&parts, spool, live)?;
    let event = receipt_delivery_event();
    let binding = store.runtime.block_on(VerifiedReceiptDelivery::bind(
        &parts,
        &store.pool,
        RECEIPT_HUB,
        &delivery,
        &event,
        unexpected_cli_witness,
    ))?;
    assert!(
        binding.is_some(),
        "the agent witness binds the admitted carrier"
    );
    let binding = binding.context("verified delivery binding")?;
    let effects = StagedEffects::default();
    let prepared = store.runtime.block_on(binding.prepare(
        &store.port,
        &effects,
        Some(AgyTurnBudget::Continue),
        false,
    ));
    assert_eq!(
        shape(&prepared),
        Ok(Some((expected.to_owned(), 1, Some(1))))
    );
    let rows = store.receipts()?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_id, SESSION);
    assert_eq!(store.budgets()?, vec![(SESSION.to_owned(), 0, 1)]);
    Ok(rows[0].current_envelope_id.clone())
}

#[test]
fn a_verified_receipt_delivery_uses_the_admitted_spool_carrier() -> Result<()> {
    let expected = "n-1767225600000-spool";
    let carrier =
        verified_receipt_delivery_carrier(Some(" n-1767225600000-spool "), None, expected)?;
    assert_eq!(carrier, expected);
    Ok(())
}

#[test]
fn a_verified_receipt_delivery_uses_the_admitted_live_carrier() -> Result<()> {
    let expected = "live-decision-42";
    let carrier = verified_receipt_delivery_carrier(None, Some("decision-42"), expected)?;
    assert_eq!(carrier, expected);
    Ok(())
}

#[test]
fn receipt_delivery_rejects_unadmitted_carriers_and_mismatched_identity() -> Result<()> {
    let store = fixture(SESSION_OWNERSHIP_SEED)?;
    let parts = receipt_token(SESSION, RECEIPT_PROJECT, RECEIPT_HUB);
    let wrong_parts = receipt_token(OTHER_SESSION, RECEIPT_PROJECT, RECEIPT_HUB);
    let event = receipt_delivery_event();
    let missing_carrier = admitted_receipt_delivery(&parts, None, None)?;
    let own_delivery = admitted_receipt_delivery(&parts, Some("n-1767225600000-good"), None)?;
    let mut other_provider_session =
        admitted_receipt_delivery(&parts, Some("n-1767225600000-other-session"), None)?;
    other_provider_session.envelope.input_data["session_id"] = json!("other-cli");
    let mut remote = admitted_receipt_delivery(&parts, Some("n-1767225600000-remote"), None)?;
    remote.scope = EpochScope::Remote(Uuid::nil());
    let wrong_provider = HookEvent {
        source: SessionSource::Claude,
        ..event.clone()
    };
    let wrong_external = HookEvent {
        session_id: "other-cli".to_owned(),
        ..event.clone()
    };
    for (delivery, supplied_parts, observed_event) in [
        (&missing_carrier, &parts, &event),
        (&remote, &parts, &event),
        (&other_provider_session, &parts, &event),
        (&own_delivery, &wrong_parts, &event),
        (&own_delivery, &parts, &wrong_provider),
        (&own_delivery, &parts, &wrong_external),
    ] {
        let bound = store.runtime.block_on(VerifiedReceiptDelivery::bind(
            supplied_parts,
            &store.pool,
            RECEIPT_HUB,
            delivery,
            observed_event,
            unexpected_cli_witness,
        ))?;
        assert!(bound.is_none());
    }
    assert!(store.receipts()?.is_empty());
    assert!(store.budgets()?.is_empty());
    Ok(())
}

#[test]
fn receipt_delivery_asks_the_cli_producer_about_this_delivery() -> Result<()> {
    let store = fixture(SESSION_OWNERSHIP_SEED)?;
    let (parts, ()) = Request::new(()).into_parts();
    let delivery = admitted_receipt_delivery(&parts, Some("n-1767225600000-cli"), None)?;
    let event = receipt_delivery_event();
    let agent_parts = receipt_token(SESSION, RECEIPT_PROJECT, RECEIPT_HUB);
    let wrong_witness = verify_token(&store, &agent_parts, SessionSource::Codex, "receipt-cli")?
        .context("fixture agent authority")?;
    let calls = Cell::new(0);
    let bound = store.runtime.block_on(VerifiedReceiptDelivery::bind(
        &parts,
        &store.pool,
        RECEIPT_HUB,
        &delivery,
        &event,
        async |same_delivery, same_event| {
            assert!(std::ptr::eq(same_delivery, &delivery));
            assert!(std::ptr::eq(same_event, &event));
            calls.set(calls.get() + 1);
            Ok(Some(wrong_witness))
        },
    ))?;
    assert_eq!(calls.get(), 1, "verify the CLI claim on the same delivery");
    assert!(
        bound.is_none(),
        "an agent witness cannot stand in for the CLI proof"
    );
    assert!(store.receipts()?.is_empty());
    assert!(store.budgets()?.is_empty());
    Ok(())
}

#[test]
fn an_unbound_delivery_with_verified_session_authority_prepares_a_receipt() -> Result<()> {
    let store = fixture(SESSION_OWNERSHIP_SEED)?;
    let admission = receipt_token(SESSION, RECEIPT_PROJECT, RECEIPT_HUB);
    let identity = verify_token(&store, &admission, SessionSource::Codex, "receipt-cli")?
        .context("the admitted token identifies the hub session")?;
    let staged = effects(json!({"session_variables": {"mode": "plan"}}))?;
    let request = ReceiptRequest {
        scope: EpochScope::Local,
        session_id: SESSION,
        envelope_id: "n-1767225600000-authorized-unbound",
        agy_turn_budget: Some(AgyTurnBudget::Continue),
        staged_effects: &staged,
        skip_empty_receipt: false,
        finished_start: None,
    };
    let prepared = store
        .runtime
        .block_on(store.port.prepare_unbound(request, Some(&identity)));
    assert_eq!(
        shape(&prepared),
        Ok(Some((request.envelope_id.to_owned(), 1, Some(1)))),
        "verified authority prepares generation one with its first budget slot"
    );
    let rows = store.receipts()?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_id, SESSION);
    assert_eq!(
        rows[0].staged_payload,
        json!({"session_variables": {"mode": "plan"}})
    );
    assert_eq!(store.budgets()?, vec![(SESSION.to_owned(), 0, 1)]);
    Ok(())
}

#[test]
fn unbound_receipt_refusals_leave_existing_receipt_and_budget_intact() -> Result<()> {
    let store = fixture(&[SESSION_OWNERSHIP_SEED, RELEASED_RECEIPT_SEED].concat())?;
    let staged = StagedEffects::default();
    let receipts_before = store.receipts()?;
    let budgets_before = store.budgets()?;
    let valid = receipt_token(SESSION, RECEIPT_PROJECT, RECEIPT_HUB);
    let other = receipt_token(OTHER_SESSION, RECEIPT_PROJECT, RECEIPT_HUB);
    let wrong_project = receipt_token(SESSION, Uuid::nil(), RECEIPT_HUB);
    let wrong_machine = receipt_token(SESSION, RECEIPT_PROJECT, Uuid::nil());
    let (absent, ()) = Request::new(()).into_parts();
    let mut signed = receipt_token(SESSION, RECEIPT_PROJECT, RECEIPT_HUB);
    signed
        .extensions
        .insert(SignedOperation("synthetic-operation"));

    let request = ReceiptRequest {
        scope: EpochScope::Local,
        session_id: SESSION,
        envelope_id: "n-1767225600000-refused-unbound",
        agy_turn_budget: Some(AgyTurnBudget::Continue),
        staged_effects: &staged,
        skip_empty_receipt: false,
        finished_start: None,
    };
    let cases = [
        (
            "absent witness",
            &absent,
            EpochScope::Local,
            SessionSource::Codex,
            "receipt-cli",
            false,
        ),
        (
            "another session",
            &other,
            EpochScope::Local,
            SessionSource::Codex,
            "other-cli",
            true,
        ),
        (
            "another machine",
            &wrong_machine,
            EpochScope::Local,
            SessionSource::Codex,
            "receipt-cli",
            false,
        ),
        (
            "another project",
            &wrong_project,
            EpochScope::Local,
            SessionSource::Codex,
            "receipt-cli",
            false,
        ),
        (
            "another source",
            &valid,
            EpochScope::Local,
            SessionSource::Claude,
            "receipt-cli",
            false,
        ),
        (
            "another provider ID",
            &valid,
            EpochScope::Local,
            SessionSource::Codex,
            "other-cli",
            false,
        ),
        (
            "route-specific signature",
            &signed,
            EpochScope::Local,
            SessionSource::Codex,
            "receipt-cli",
            false,
        ),
        (
            "remote origin",
            &valid,
            EpochScope::Remote(Uuid::nil()),
            SessionSource::Codex,
            "receipt-cli",
            true,
        ),
    ];
    for (reason, parts, scope, source, external_id, mints) in cases {
        let identity = verify_token(&store, parts, source, external_id)?;
        assert_eq!(identity.is_some(), mints, "{reason}");
        let outcome = store.runtime.block_on(
            store
                .port
                .prepare_unbound(ReceiptRequest { scope, ..request }, identity.as_ref()),
        );
        assert_eq!(shape(&outcome), Ok(None), "{reason}");
        assert_eq!(store.receipts()?, receipts_before, "{reason}");
        assert_eq!(store.budgets()?, budgets_before, "{reason}");
    }
    Ok(())
}

#[test]
fn a_verified_unbound_delivery_can_carry_its_sessions_released_receipt() -> Result<()> {
    let store = fixture(&[SESSION_OWNERSHIP_SEED, RELEASED_RECEIPT_SEED].concat())?;
    let valid = receipt_token(SESSION, RECEIPT_PROJECT, RECEIPT_HUB);
    let identity = verify_token(&store, &valid, SessionSource::Codex, "receipt-cli")?
        .context("the admitted token identifies the hub session")?;
    let staged = StagedEffects::default();
    let request = ReceiptRequest {
        scope: EpochScope::Local,
        session_id: SESSION,
        envelope_id: "n-1767225600000-verified-carrier",
        agy_turn_budget: Some(AgyTurnBudget::Continue),
        staged_effects: &staged,
        skip_empty_receipt: true,
        finished_start: None,
    };
    let prepared = store
        .runtime
        .block_on(store.port.prepare_unbound(request, Some(&identity)));
    assert_eq!(
        shape(&prepared),
        Ok(Some(("n-1767225600000-earlier".to_owned(), 2, Some(2)))),
        "the verified carrier retains the original receipt and spends one new slot"
    );
    assert_eq!(
        receipt_id(&prepared)?,
        "e545ba0c-13c9-482a-9bd0-f2939dd7ef4e"
    );
    let rows = store.receipts()?;
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .any(|row| row.current_envelope_id == request.envelope_id)
    );
    assert!(rows.iter().any(|row| {
        row.original_envelope_id == request.envelope_id
            && row.current_envelope_id.is_empty()
            && row.state == "acknowledged"
    }));
    assert_eq!(
        store.budgets()?,
        vec![(SESSION.to_owned(), 0, 1), (SESSION.to_owned(), 3, 1)]
    );
    Ok(())
}

#[test]
fn an_unbound_receipt_rechecks_session_ownership_after_verification() -> Result<()> {
    let store = fixture(&[SESSION_OWNERSHIP_SEED, RELEASED_RECEIPT_SEED].concat())?;
    let valid = receipt_token(SESSION, RECEIPT_PROJECT, RECEIPT_HUB);
    let identity = verify_token(&store, &valid, SessionSource::Codex, "receipt-cli")?
        .context("the admitted token identifies the hub session before reassignment")?;
    let receipts_before = store.receipts()?;
    let budgets_before = store.budgets()?;
    store
        .runtime
        .block_on(store.pool.transaction(None, async |txn: &Transaction<'_>| {
            txn.execute(
                "UPDATE sessions SET project_id = $1 WHERE id = $2::text::uuid",
                &[&Uuid::nil(), &SESSION],
            )
            .await
        }))?;
    let staged = StagedEffects::default();
    let outcome = store.runtime.block_on(store.port.prepare_unbound(
        ReceiptRequest {
            scope: EpochScope::Local,
            session_id: SESSION,
            envelope_id: "n-1767225600000-stale-authority",
            agy_turn_budget: Some(AgyTurnBudget::Continue),
            staged_effects: &staged,
            skip_empty_receipt: false,
            finished_start: None,
        },
        Some(&identity),
    ));
    assert_eq!(shape(&outcome), Ok(None));
    assert_eq!(store.receipts()?, receipts_before);
    assert_eq!(store.budgets()?, budgets_before);
    Ok(())
}

/// hook_receipts.py:118-146 and :334-349: a first delivery inserts generation 1 on its own
/// envelope and counts the (session, execution) budget in the same transaction.
#[test]
fn a_first_delivery_prepares_generation_one_and_counts_its_budget() -> Result<()> {
    let store = fixture("")?;
    let envelope = "n-1767225600000-receipt-first";
    let staged = effects(json!({"session_variables": {"mode": "plan"}}))?;

    let prepared = store.prepare(
        envelope,
        SESSION,
        Some(AgyTurnBudget::Continue),
        &staged,
        false,
    );
    assert_eq!(
        shape(&prepared),
        Ok(Some((envelope.to_owned(), 1, Some(1)))),
        "a first delivery is generation 1 with one budget slot"
    );

    let id = receipt_id(&prepared)?;
    let now = before_now(0)?;
    assert_eq!(
        (store.receipts()?, store.budgets()?),
        (
            vec![Receipt {
                receipt_id: id,
                original_envelope_id: envelope.to_owned(),
                current_envelope_id: envelope.to_owned(),
                session_id: SESSION.to_owned(),
                delivery_generation: 1,
                state: "prepared".to_owned(),
                staged_payload: json!({"session_variables": {"mode": "plan"}}),
                transition_at: now,
                created_at: now,
            }],
            vec![(SESSION.to_owned(), 0, 1)],
        ),
        "one prepared row at the store's clock and one budget slot"
    );
    Ok(())
}

/// hook_receipts.py:95-117 and :352-364: the same envelope again keeps its receipt, reads the
/// budget unchanged, replaces the staged payload while prepared, and confirms no new slot.
#[test]
fn a_redelivered_envelope_keeps_its_receipt_without_a_new_budget_slot() -> Result<()> {
    let store = fixture("")?;
    let envelope = "n-1767225600000-receipt-again";
    let first = store.prepare(
        envelope,
        SESSION,
        Some(AgyTurnBudget::Continue),
        &effects(json!({"session_variables": {"mode": "plan"}}))?,
        false,
    );
    let again = store.prepare(
        envelope,
        SESSION,
        Some(AgyTurnBudget::Continue),
        &effects(json!({"session_variables": {"mode": "act"}}))?,
        false,
    );
    let uncounted = store.prepare(
        envelope,
        SESSION,
        None,
        &effects(json!({"session_variables": {"mode": "done"}}))?,
        false,
    );
    assert_eq!(
        [shape(&first), shape(&again), shape(&uncounted)],
        [
            Ok(Some((envelope.to_owned(), 1, Some(1)))),
            Ok(Some((envelope.to_owned(), 1, None))),
            Ok(Some((envelope.to_owned(), 1, None))),
        ],
        "only the first delivery confirms a budget slot"
    );

    let id = receipt_id(&first)?;
    let now = before_now(0)?;
    assert_eq!(
        (
            [receipt_id(&again)?, receipt_id(&uncounted)?],
            store.receipts()?,
            store.budgets()?,
        ),
        (
            [id.clone(), id.clone()],
            vec![Receipt {
                receipt_id: id,
                original_envelope_id: envelope.to_owned(),
                current_envelope_id: envelope.to_owned(),
                session_id: SESSION.to_owned(),
                delivery_generation: 1,
                state: "prepared".to_owned(),
                staged_payload: json!({"session_variables": {"mode": "done"}}),
                transition_at: now,
                created_at: now,
            }],
            vec![(SESSION.to_owned(), 0, 1)],
        ),
        "one receipt whose payload is the last delivery's, and one budget slot"
    );
    Ok(())
}

#[test]
fn a_live_receipt_generation_tracks_the_rendered_step_notices() -> Result<()> {
    let store = fixture("")?;
    let envelope = "live-00000000-0000-4000-8000-0000000000aa";
    let staged = |id| {
        let mut staged = StagedEffects {
            session_id: Some(json!(SESSION)),
            session_variables: Some(json!({"fixture": true})),
            step_transition_notice_ids: vec![id],
            ..Default::default()
        };
        staged.retain_rendered_step_notices(&[id]);
        staged
    };
    let first_id = uuid::Uuid::from_u128(40);
    let later_id = uuid::Uuid::from_u128(41);
    let first = store.prepare(envelope, SESSION, None, &staged(first_id), false);
    let same = store.prepare(envelope, SESSION, None, &staged(first_id), false);
    let changed = store.prepare(envelope, SESSION, None, &staged(later_id), false);
    assert_eq!(
        store.receipts()?[0].staged_payload["step_transition_notice_ids"],
        json!([later_id])
    );
    let omitted = store.prepare(envelope, SESSION, None, &StagedEffects::default(), false);

    let receipt = receipt_id(&first)?;
    for (outcome, generation) in [(&first, 1), (&same, 1), (&changed, 2), (&omitted, 3)] {
        assert_eq!(receipt_id(outcome)?, receipt);
        assert_eq!(
            shape(outcome)?,
            Some((envelope.to_owned(), generation, None))
        );
    }
    let rows = store.receipts()?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].delivery_generation, 3);
    assert_eq!(
        rows[0].staged_payload,
        json!({
            "session_id": SESSION,
            "session_variables": {"fixture": true},
        })
    );
    Ok(())
}

/// The same session budget applies across execution numbers and receipt redeliveries.
#[test]
fn the_force_continue_budget_counts_deliveries_per_session() -> Result<()> {
    let store = fixture("")?;
    let empty = StagedEffects::default();
    let charge = Some(AgyTurnBudget::Continue);
    let counts = [
        ("n-1767225600000-budget-a", SESSION, charge),
        ("n-1767225600000-budget-b", SESSION, charge),
        ("n-1767225600000-budget-c", SESSION, charge),
        ("n-1767225600000-budget-c", SESSION, charge),
        ("n-1767225600000-budget-d", OTHER_SESSION, charge),
        ("n-1767225600000-budget-e", SESSION, None),
    ]
    .map(|(envelope, session, budget)| {
        shape(&store.prepare(envelope, session, budget, &empty, false))
            .map(|receipt| receipt.and_then(|(_, _, count)| count))
    });
    assert_eq!(
        counts,
        [
            Ok(Some(1)),
            Ok(Some(2)),
            Ok(Some(3)),
            Ok(None),
            Ok(Some(1)),
            Ok(None)
        ],
        "only a new continuation delivery charges its session budget"
    );
    assert_eq!(
        store.budgets()?,
        vec![(SESSION.to_owned(), 0, 3), (OTHER_SESSION.to_owned(), 0, 1)],
        "the duplicate delivery leaves three accepted charges"
    );

    for slot in 4_u32..=11 {
        let envelope = format!("n-1767225600000-budget-slot-{slot}");
        let count = shape(&store.prepare(
            &envelope,
            SESSION,
            Some(AgyTurnBudget::Continue),
            &empty,
            false,
        ))?
        .and_then(|(_, _, count)| count);
        assert_eq!(count, Some(slot), "slot {slot}");
    }
    let budgets = store.budgets()?;
    assert_eq!(
        (
            store.receipts()?.len(),
            budgets
                .into_iter()
                .map(|(session, _, count)| (session, count))
                .collect::<Vec<_>>(),
        ),
        (
            13,
            vec![(SESSION.to_owned(), 10), (OTHER_SESSION.to_owned(), 1)],
        ),
        "the attempted eleventh charge leaves the stored session budget at ten"
    );
    Ok(())
}

/// hook_receipts.py:238-287 with receipt_redelivery.py:63-99 and receipt_effects.py:63-95:
/// the newest released receipt, or a prepared one older than the 15 s grace, moves onto a new
/// spool envelope with its generation incremented; its staged payload merges under the new
/// delivery's without pending-message keys, and the budget is read, never counted. Exactly 15 s
/// and younger stay put, and live- envelopes neither carry nor are carried.
#[test]
fn a_lost_receipt_carries_forward_onto_the_next_spool_envelope() -> Result<()> {
    let seed = "
        INSERT INTO hook_receipt_effects VALUES
          ('00000000-0000-4000-8000-000000000011', 'n-1767225600000-lost-old',
           'n-1767225600000-lost-old', '00000000-0000-4000-8000-0000000000a1', 1, 'released',
           '{\"session_variables\": {\"a\": \"1\"}}',
           '2026-01-31 23:50:00+00', '2026-01-31 23:50:00+00'),
          ('00000000-0000-4000-8000-000000000012', 'n-1767225600000-lost-new',
           'n-1767225600000-lost-carrier', '00000000-0000-4000-8000-0000000000a1', 2, 'released',
           '{\"session_variables\": {\"b\": \"2\"}, \"append_set_variables\": {\"tags\": [\"t1\"]},
             \"pending_message_ids\": [\"m2\"], \"pending_message_session_id\": \"s\"}',
           '2026-01-31 23:55:00+00', '2026-01-31 23:55:00+00'),
          ('00000000-0000-4000-8000-000000000021', 'n-1767225600000-stale',
           'n-1767225600000-stale', '00000000-0000-4000-8000-0000000000b1', 1, 'prepared',
           '{}', '2026-01-31 23:59:44+00', '2026-01-31 23:59:44+00'),
          ('00000000-0000-4000-8000-000000000031', 'n-1767225600000-at-grace',
           'n-1767225600000-at-grace', '00000000-0000-4000-8000-0000000000b2', 1, 'prepared',
           '{}', '2026-01-31 23:59:45+00', '2026-01-31 23:59:45+00'),
          ('00000000-0000-4000-8000-000000000041', 'live-0f0f',
           'live-0f0f', '00000000-0000-4000-8000-0000000000b3', 1, 'released',
           '{}', '2026-01-31 23:50:00+00', '2026-01-31 23:50:00+00'),
          ('00000000-0000-4000-8000-000000000051', 'n-1767225600000-spool-lost',
           'n-1767225600000-spool-lost', '00000000-0000-4000-8000-0000000000b4', 1, 'released',
           '{}', '2026-01-31 23:50:00+00', '2026-01-31 23:50:00+00');
        INSERT INTO hook_force_continue_budgets VALUES
          ('00000000-0000-4000-8000-0000000000a1', 3, 2, '2026-01-31 23:55:00+00');
    ";
    let store = fixture(seed)?;
    let empty = StagedEffects::default();
    // Each independent delivery has its own envelope: Python finds an existing receipt by
    // current_envelope_id alone (hook_receipts.py:96-101).
    let next_a1 = "n-1767225600000-next-a1";
    let next_b1 = "n-1767225600000-next-b1";
    let next_b2 = "n-1767225600000-next-b2";
    let next_b3 = "n-1767225600000-next-b3";
    let carried = store.prepare(
        next_a1,
        SESSION,
        Some(AgyTurnBudget::Continue),
        &effects(json!({
            "session_variables": {"c": "3"},
            "append_set_variables": {"tags": ["t1", "t2"]},
        }))?,
        false,
    );
    let stale = store.prepare(
        next_b1,
        "00000000-0000-4000-8000-0000000000b1",
        None,
        &empty,
        false,
    );
    let at_grace = store.prepare(
        next_b2,
        "00000000-0000-4000-8000-0000000000b2",
        None,
        &empty,
        false,
    );
    let live_original = store.prepare(
        next_b3,
        "00000000-0000-4000-8000-0000000000b3",
        None,
        &empty,
        false,
    );
    let live_envelope = store.prepare(
        "live-1e1e",
        "00000000-0000-4000-8000-0000000000b4",
        None,
        &empty,
        false,
    );
    assert_eq!(
        [&carried, &stale, &at_grace, &live_original, &live_envelope].map(shape),
        [
            Ok(Some(("n-1767225600000-lost-new".to_owned(), 3, Some(3)))),
            Ok(Some(("n-1767225600000-stale".to_owned(), 2, None))),
            Ok(Some((next_b2.to_owned(), 1, None))),
            Ok(Some((next_b3.to_owned(), 1, None))),
            Ok(Some(("live-1e1e".to_owned(), 1, None))),
        ],
        "only the newest released and the over-grace prepared receipts carry forward"
    );

    let now = before_now(0)?;
    let row = |receipt_id: String,
               original: &str,
               current: &str,
               session: &str,
               generation: i32,
               state: &str,
               payload: Value,
               transition_at: i64,
               created_at: i64| Receipt {
        receipt_id,
        original_envelope_id: original.to_owned(),
        current_envelope_id: current.to_owned(),
        session_id: session.to_owned(),
        delivery_generation: generation,
        state: state.to_owned(),
        staged_payload: payload,
        transition_at,
        created_at,
    };
    let old = before_now(600)?;
    let newest = before_now(300)?;
    let rows = store.receipts()?;
    let marker = rows
        .iter()
        .find(|row| row.current_envelope_id.is_empty())
        .context("carried charge marker")?;
    let marker_id = marker.receipt_id.clone();
    assert_eq!(
        (
            [receipt_id(&carried)?, receipt_id(&stale)?],
            rows,
            store.budgets()?,
        ),
        (
            [
                "00000000-0000-4000-8000-000000000012".to_owned(),
                "00000000-0000-4000-8000-000000000021".to_owned(),
            ],
            vec![
                row(
                    "00000000-0000-4000-8000-000000000011".to_owned(),
                    "n-1767225600000-lost-old",
                    "n-1767225600000-lost-old",
                    SESSION,
                    1,
                    "released",
                    json!({"session_variables": {"a": "1"}}),
                    old,
                    old,
                ),
                row(
                    "00000000-0000-4000-8000-000000000012".to_owned(),
                    "n-1767225600000-lost-new",
                    next_a1,
                    SESSION,
                    3,
                    "prepared",
                    json!({
                        "session_variables": {"b": "2", "c": "3"},
                        "append_set_variables": {"tags": ["t1", "t2"]},
                    }),
                    now,
                    newest,
                ),
                row(
                    marker_id,
                    next_a1,
                    "",
                    SESSION,
                    1,
                    "acknowledged",
                    json!({}),
                    now,
                    now
                ),
                row(
                    "00000000-0000-4000-8000-000000000021".to_owned(),
                    "n-1767225600000-stale",
                    next_b1,
                    "00000000-0000-4000-8000-0000000000b1",
                    2,
                    "prepared",
                    json!({}),
                    now,
                    before_now(16)?,
                ),
                row(
                    "00000000-0000-4000-8000-000000000031".to_owned(),
                    "n-1767225600000-at-grace",
                    "n-1767225600000-at-grace",
                    "00000000-0000-4000-8000-0000000000b2",
                    1,
                    "prepared",
                    json!({}),
                    before_now(15)?,
                    before_now(15)?,
                ),
                row(
                    receipt_id(&at_grace)?,
                    next_b2,
                    next_b2,
                    "00000000-0000-4000-8000-0000000000b2",
                    1,
                    "prepared",
                    json!({}),
                    now,
                    now,
                ),
                row(
                    "00000000-0000-4000-8000-000000000041".to_owned(),
                    "live-0f0f",
                    "live-0f0f",
                    "00000000-0000-4000-8000-0000000000b3",
                    1,
                    "released",
                    json!({}),
                    old,
                    old,
                ),
                row(
                    receipt_id(&live_original)?,
                    next_b3,
                    next_b3,
                    "00000000-0000-4000-8000-0000000000b3",
                    1,
                    "prepared",
                    json!({}),
                    now,
                    now,
                ),
                row(
                    "00000000-0000-4000-8000-000000000051".to_owned(),
                    "n-1767225600000-spool-lost",
                    "n-1767225600000-spool-lost",
                    "00000000-0000-4000-8000-0000000000b4",
                    1,
                    "released",
                    json!({}),
                    old,
                    old,
                ),
                row(
                    receipt_id(&live_envelope)?,
                    "live-1e1e",
                    "live-1e1e",
                    "00000000-0000-4000-8000-0000000000b4",
                    1,
                    "prepared",
                    json!({}),
                    now,
                    now,
                ),
            ],
            vec![(SESSION.to_owned(), 0, 1), (SESSION.to_owned(), 3, 2)],
        ),
        "carried rows move to the new envelope at the clock; the rest stay as seeded"
    );
    Ok(())
}

/// hook_receipts.py:96-117: an acknowledged receipt on this envelope is returned as stored;
/// its payload stays and the budget is read, not counted.
#[test]
fn an_acknowledged_envelope_returns_its_receipt_unchanged() -> Result<()> {
    let seed = "
        INSERT INTO hook_receipt_effects VALUES
          ('00000000-0000-4000-8000-000000000061', 'n-1767225600000-acked-original',
           'n-1767225600000-acked', '00000000-0000-4000-8000-0000000000a1', 2, 'acknowledged',
           '{\"session_variables\": {\"kept\": \"yes\"}}',
           '2026-01-31 23:59:00+00', '2026-01-31 23:58:00+00');
        INSERT INTO hook_force_continue_budgets VALUES
          ('00000000-0000-4000-8000-0000000000a1', 3, 4, '2026-01-31 23:59:00+00');
    ";
    let store = fixture(seed)?;
    let acknowledged = store.prepare(
        "n-1767225600000-acked",
        SESSION,
        Some(AgyTurnBudget::Continue),
        &effects(json!({"session_variables": {"kept": "no"}}))?,
        false,
    );
    assert_eq!(
        acknowledged,
        Ok(Some(PreparedReceipt {
            receipt_id: "00000000-0000-4000-8000-000000000061".to_owned(),
            original_envelope_id: "n-1767225600000-acked-original".to_owned(),
            delivery_generation: 2,
            force_continue_count: None,
        })),
        "the acknowledged receipt confirms no new budget slot"
    );

    assert_eq!(
        (store.receipts()?, store.budgets()?),
        (
            vec![Receipt {
                receipt_id: "00000000-0000-4000-8000-000000000061".to_owned(),
                original_envelope_id: "n-1767225600000-acked-original".to_owned(),
                current_envelope_id: "n-1767225600000-acked".to_owned(),
                session_id: SESSION.to_owned(),
                delivery_generation: 2,
                state: "acknowledged".to_owned(),
                staged_payload: json!({"session_variables": {"kept": "yes"}}),
                transition_at: before_now(60)?,
                created_at: before_now(120)?,
            }],
            vec![(SESSION.to_owned(), 3, 4)],
        ),
        "nothing is written"
    );
    Ok(())
}

/// receipt_redelivery.py:121-128: a decision with no staged effects, nothing carried and no
/// execution number writes no receipt; any one of the three still prepares one.
#[test]
fn an_empty_decision_skips_its_receipt() -> Result<()> {
    let seed = "
        INSERT INTO hook_receipt_effects VALUES
          ('00000000-0000-4000-8000-000000000071', 'n-1767225600000-skip-lost',
           'n-1767225600000-skip-lost', '00000000-0000-4000-8000-0000000000c3', 1, 'released',
           '{}', '2026-01-31 23:50:00+00', '2026-01-31 23:50:00+00');
    ";
    let store = fixture(seed)?;
    let empty = StagedEffects::default();
    let skipped = store.prepare(
        "n-1767225600000-skip-empty",
        "00000000-0000-4000-8000-0000000000c1",
        None,
        &empty,
        true,
    );
    let counted = store.prepare(
        "n-1767225600000-skip-counted",
        "00000000-0000-4000-8000-0000000000c2",
        Some(AgyTurnBudget::Continue),
        &empty,
        true,
    );
    let carried = store.prepare(
        "n-1767225600000-skip-carrier",
        "00000000-0000-4000-8000-0000000000c3",
        None,
        &empty,
        true,
    );
    let staged = store.prepare(
        "n-1767225600000-skip-staged",
        "00000000-0000-4000-8000-0000000000c4",
        None,
        &effects(json!({"session_variables": {"mode": "plan"}}))?,
        true,
    );
    assert_eq!(
        [&skipped, &counted, &carried, &staged].map(shape),
        [
            Ok(None),
            Ok(Some((
                "n-1767225600000-skip-counted".to_owned(),
                1,
                Some(1)
            ))),
            Ok(Some(("n-1767225600000-skip-lost".to_owned(), 2, None))),
            Ok(Some(("n-1767225600000-skip-staged".to_owned(), 1, None))),
        ],
        "only the empty, uncarried, uncounted decision skips"
    );

    let sessions: Vec<String> = store
        .receipts()?
        .into_iter()
        .map(|receipt| receipt.session_id)
        .collect();
    assert_eq!(
        (sessions, store.budgets()?),
        (
            vec![
                "00000000-0000-4000-8000-0000000000c2".to_owned(),
                "00000000-0000-4000-8000-0000000000c3".to_owned(),
                "00000000-0000-4000-8000-0000000000c4".to_owned(),
            ],
            vec![("00000000-0000-4000-8000-0000000000c2".to_owned(), 0, 1)],
        ),
        "the skipped decision wrote no receipt and no budget"
    );
    Ok(())
}

/// receipt_redelivery.py:35-60: a receipt's session is a UUID; a provider label never becomes
/// one, so it prepares nothing.
#[test]
fn a_session_that_is_not_a_uuid_prepares_nothing() -> Result<()> {
    let store = fixture("")?;
    let outcome = store.prepare(
        "n-1767225600000-labelled",
        "claude-session-label",
        Some(AgyTurnBudget::Continue),
        &effects(json!({"session_variables": {"mode": "plan"}}))?,
        false,
    );
    assert_eq!(outcome, Ok(None), "no receipt for a session label");

    assert_eq!(
        (store.receipts()?, store.budgets()?),
        (Vec::new(), Vec::new()),
        "no receipt and no budget written"
    );
    Ok(())
}

/// hook_receipts.py:56-80 (`_payload_dict`) under receipt_redelivery.py:63-99: a carried payload
/// stored as a jsonb string holding an object merges as that object; a jsonb scalar and a jsonb
/// string that is not an object merge as `{}`. Born passing: the storage green normalizes them.
#[test]
fn a_string_or_scalar_stored_payload_carries_as_empty_or_parsed_effects_born_passing() -> Result<()>
{
    let seed = "
        INSERT INTO hook_receipt_effects VALUES
          ('00000000-0000-4000-8000-000000000081', 'n-1767225600000-held-object',
           'n-1767225600000-held-object', '00000000-0000-4000-8000-0000000000d1', 1, 'released',
           to_jsonb('{\"session_variables\": {\"a\": \"1\"}}'::text),
           '2026-01-31 23:50:00+00', '2026-01-31 23:50:00+00'),
          ('00000000-0000-4000-8000-000000000082', 'n-1767225600000-held-scalar',
           'n-1767225600000-held-scalar', '00000000-0000-4000-8000-0000000000d2', 1, 'released',
           '7', '2026-01-31 23:50:00+00', '2026-01-31 23:50:00+00'),
          ('00000000-0000-4000-8000-000000000083', 'n-1767225600000-held-text',
           'n-1767225600000-held-text', '00000000-0000-4000-8000-0000000000d3', 1, 'released',
           to_jsonb('not an object'::text),
           '2026-01-31 23:50:00+00', '2026-01-31 23:50:00+00');
    ";
    let store = fixture(seed)?;
    let incoming = effects(json!({"session_variables": {"b": "2"}}))?;
    let outcomes = [
        (
            "n-1767225600000-next-d1",
            "00000000-0000-4000-8000-0000000000d1",
        ),
        (
            "n-1767225600000-next-d2",
            "00000000-0000-4000-8000-0000000000d2",
        ),
        (
            "n-1767225600000-next-d3",
            "00000000-0000-4000-8000-0000000000d3",
        ),
    ]
    .map(|(envelope, session)| store.prepare(envelope, session, None, &incoming, false));
    let rows: Vec<(String, i32, Value)> = store
        .receipts()?
        .into_iter()
        .map(|receipt| {
            (
                receipt.current_envelope_id,
                receipt.delivery_generation,
                receipt.staged_payload,
            )
        })
        .collect();
    assert_eq!(
        (outcomes.each_ref().map(shape), rows),
        (
            [
                Ok(Some(("n-1767225600000-held-object".to_owned(), 2, None))),
                Ok(Some(("n-1767225600000-held-scalar".to_owned(), 2, None))),
                Ok(Some(("n-1767225600000-held-text".to_owned(), 2, None))),
            ],
            vec![
                (
                    "n-1767225600000-next-d1".to_owned(),
                    2,
                    json!({"session_variables": {"a": "1", "b": "2"}}),
                ),
                (
                    "n-1767225600000-next-d2".to_owned(),
                    2,
                    json!({"session_variables": {"b": "2"}}),
                ),
                (
                    "n-1767225600000-next-d3".to_owned(),
                    2,
                    json!({"session_variables": {"b": "2"}}),
                ),
            ],
        ),
        "each held payload carries forward as its parsed object or as empty effects"
    );
    Ok(())
}
