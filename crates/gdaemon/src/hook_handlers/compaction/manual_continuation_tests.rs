use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use gobby_agents::{
    messaging::{
        mailbox::{Mailbox, Message, WakeDispatcher, WakeOutcome},
        wake::{LiveWake, LiveWakeDispatcher, WAKE_PROMPT, WakeRequest},
    },
    turn::{TurnDisposition, TurnEvidence, begin_turn, end_turn::end_turn},
};
use gobby_core::{
    domain_error::DomainError,
    hook_ledger::EpochScope,
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    route_family::BoxFut,
    schema::{SchemaRunner, schema_identity},
};
use gobby_ingress::sessions::lookup::{BindingOrigin, BindingRow, bind_lookup_row};
use gobby_sessions::{
    compact_continuation::{SameTerminal, confirmed_compact_wait},
    hook_rows::{HookRegistration, HookRows, RegistrationParent},
    model::SessionRow,
    mutate::StatusSink,
    transcripts::paths::TranscriptFolders,
};
use gobby_terminals::{
    composer_ledger::{ComposerLedger, ComposerRead},
    leases::Registry,
    repository::{self, Backend, Ownership, State, Terminal},
    write::{
        Coordinator, Delivery as WriteDelivery, Kind, Origin, Runtime, Runtimes, Step,
        WriteFailure,
        verified_submit::{ComposerProbe, ComposerState},
    },
};
use gobby_test_support::{
    database::start_migrated_run_database,
    hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
};
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::json;
use tokio::sync::{Mutex as AsyncMutex, watch};

use super::*;
use crate::{
    front_door::hook_execution::lanes::CompactionDelivery,
    hook_handlers::{
        compact_continuation::{
            BoundaryWaiter, ContinuationJob, Delivery, Effect, Owner, Scheduled, Scheduler, Target,
            TypedDelivery,
        },
        composer::{
            compaction_ports::{CompactTaskContext, NativeCompactionSessions},
            provider_recovery::WakeBinding,
        },
        continuation_delivery::{
            ContinuationDelivery, NativeContinuationHost, PromptReceipt, PromptReceipts,
            VerifiedLocalPane,
        },
        session_start::{
            admission::{StartRow, StartRowKind},
            materialize::{
                CompactWitness, LifecycleScope, SessionStartWrite, StartWrite,
                native::NativeStartRows,
            },
        },
        test_support::event,
    },
    wake_host::{NativeAttentionHost, NativeWebChatWake},
};

const USER: Uuid = Uuid::from_u128(271_931);
const SESSION: Uuid = Uuid::from_u128(271_932);
const HOOK_SESSION: Uuid = Uuid::from_u128(271_933);
const TERMINAL: Uuid = Uuid::from_u128(271_934);
const HANDOFF: Uuid = Uuid::from_u128(271_935);
const SCOPE: HookMutationScope = HookMutationScope {
    machine_id: Uuid::from_u128(271_936),
    project_id: Uuid::from_u128(271_937),
};
const SOURCE: &str = "claude";
const EXTERNAL: &str = "compact-fixture-session";
const HOOK_EXTERNAL: &str = "compact-fixture-hook";
const EPOCH: &str = "compact-fixture-host";
const ATTEMPT: &str = "27193000000040008000000000000001";
const SUPERSEDED: &str = "27193000000040008000000000000002";
const PROMPT: &str = "Read your compact handoff and continue.";
const DRAFT: &str = "Leave this operator draft intact.";

fn sink() -> StatusSink {
    Arc::new(|_| {})
}

fn turn_evidence(key: &str) -> TurnEvidence {
    TurnEvidence {
        source: SOURCE.into(),
        generation: None,
        provider_turn_key: Some(key.into()),
        request_id: None,
        cursor: None,
        event_time: Utc::now(),
    }
}

fn target(session_id: Uuid, external_id: &str) -> Target {
    Target {
        session_id,
        scope: SCOPE,
        source: SessionSource::Claude,
        external_id: external_id.into(),
        compact: true,
    }
}

fn terminal_context() -> Value {
    json!({"gobby_terminal_id": TERMINAL, "parent_pid": 27193})
}

fn terminal(now: DateTime<Utc>) -> Terminal {
    Terminal {
        id: TERMINAL,
        backend: Backend::Native,
        ownership: Ownership::Gobby,
        state: State::Live,
        spawn_key: Some("manual-compact-fixture".into()),
        machine_id: SCOPE.machine_id,
        project_id: SCOPE.project_id,
        session_id: Some(SESSION),
        agent_run_id: None,
        locator: Some(json!({"host_terminal_id": TERMINAL})),
        locator_key: Some(format!("native:{EPOCH}:{TERMINAL}")),
        title: None,
        host_epoch: Some(EPOCH.into()),
        rows: None,
        cols: None,
        attempt_generation: 1,
        attempt_started_at: now,
        process: None,
        unresolved_writes: json!({}),
        automatic_write_quarantined_at: None,
        automatic_write_quarantine_action_key: None,
        created_at: now,
        updated_at: now,
        liveness_at: Some(now),
    }
}

struct NoTaskContext;

impl CompactTaskContext for NoTaskContext {
    fn current_context<'a>(&'a self, _: &'a SessionRow) -> CompactionEffect<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}

struct ProviderFixture {
    pool: Arc<Pool>,
    ledger: AsyncMutex<ComposerLedger>,
    screen: Mutex<Option<String>>,
    writes: Mutex<Vec<Kind>>,
    receipt: Mutex<ProviderReceiptState>,
}

#[derive(Default)]
struct ProviderReceiptState {
    armed: bool,
    generation: Option<i64>,
}

struct ProviderReceipt<'a>(&'a Mutex<ProviderReceiptState>);

impl PromptReceipt for ProviderReceipt<'_> {
    fn arm(&self) {
        self.0.lock().unwrap().armed = true;
    }

    fn confirmed_generation(&self) -> Option<i64> {
        self.0.lock().unwrap().generation
    }
}

impl Drop for ProviderReceipt<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap() = ProviderReceiptState::default();
    }
}

impl PromptReceipts for ProviderFixture {
    fn watch<'a>(
        &'a self,
        target: &'a Target,
        terminal: &'a Terminal,
        prompt: &'a str,
    ) -> BoxFut<'a, Effect<Box<dyn PromptReceipt + 'a>>> {
        Box::pin(async move {
            assert_eq!(
                (target.session_id, terminal.id, prompt),
                (SESSION, TERMINAL, PROMPT)
            );
            let receipt: Box<dyn PromptReceipt> = Box::new(ProviderReceipt(&self.receipt));
            Ok(receipt)
        })
    }
}

impl Runtime for ProviderFixture {
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFut<'a, Result<WriteDelivery, WriteFailure>> {
        Box::pin(async move {
            assert_eq!(terminal.id, TERMINAL);
            self.writes.lock().unwrap().push(step.kind);
            assert!(
                self.ledger
                    .lock()
                    .await
                    .observe_write(&TERMINAL.to_string(), Origin::Daemon, step, true, 0.0)
                    .is_none()
            );
            match step.kind {
                Kind::Text => {
                    assert_eq!(step.payload, PROMPT);
                    *self.screen.lock().unwrap() = Some(step.payload.clone());
                }
                Kind::Key => {
                    assert_eq!(step.payload, "enter");
                    assert_eq!(self.screen.lock().unwrap().take().as_deref(), Some(PROMPT));
                    self.ledger
                        .lock()
                        .await
                        .record_submit(&TERMINAL.to_string(), true);
                    let turn =
                        begin_turn(&self.pool, SESSION, turn_evidence("continuation"), sink())
                            .await
                            .expect("record the fake provider's accepted continuation turn");
                    let mut receipt = self.receipt.lock().unwrap();
                    assert!(receipt.armed);
                    receipt.generation = Some(turn.generation);
                }
                other => panic!("unexpected continuation write {other:?}"),
            }
            Ok(WriteDelivery::Delivered)
        })
    }
}

impl ComposerProbe for ProviderFixture {
    fn read<'a>(&'a self, _: &'a Terminal) -> BoxFut<'a, ComposerState> {
        Box::pin(async {
            self.screen
                .lock()
                .unwrap()
                .clone()
                .map_or(ComposerState::Empty, ComposerState::Draft)
        })
    }
}

impl VerifiedLocalPane for ProviderFixture {
    fn terminal_id(&self) -> Uuid {
        TERMINAL
    }

    fn still_current<'a>(&'a self, terminal: &'a Terminal) -> BoxFut<'a, bool> {
        Box::pin(async { terminal.host_epoch.as_deref() == Some(EPOCH) })
    }
}

impl SameTerminal for ProviderFixture {
    fn pid(&self) -> u32 {
        27193
    }

    fn verifies<'a>(&'a self, stored: &'a Value) -> BoxFut<'a, bool> {
        Box::pin(async move { stored == &terminal_context() })
    }
}

struct NoWake;

impl WakeDispatcher for NoWake {
    fn dispatch<'a>(
        &'a self,
        _: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async { panic!("the durable fallback must not dispatch a separate wake") })
    }
}

#[derive(Default)]
struct Jobs(Mutex<Vec<ContinuationJob>>);

impl Scheduler for Jobs {
    fn enqueue(&self, job: ContinuationJob) -> Effect<()> {
        self.0.lock().unwrap().push(job);
        Ok(())
    }
}

impl BoundaryWaiter for Jobs {
    fn notify<'a>(
        &'a self,
        _: &'a Target,
        _: Option<&'a dyn SameTerminal>,
    ) -> BoxFut<'a, Effect<()>> {
        Box::pin(async { panic!("an exact-attempt schedule must not replay its boundary") })
    }
}

struct Rig {
    pool: Arc<Pool>,
    writer: Coordinator,
    provider: Arc<ProviderFixture>,
}

struct FixtureDelivery<'a>(CompactionPorts<'a>);

impl CompactionDelivery for FixtureDelivery<'_> {
    fn ports(&self) -> CompactionPorts<'_> {
        self.0
    }
}

impl Delivery for Rig {
    fn acknowledge_command<'a>(
        &'a self,
        target: &'a Target,
        command: &'static str,
    ) -> BoxFut<'a, Effect<bool>> {
        Box::pin(async move { self.delivery().acknowledge_command(target, command).await })
    }

    fn submit<'a>(
        &'a self,
        target: &'a Target,
        prompt: &'a str,
    ) -> BoxFut<'a, Effect<TypedDelivery>> {
        Box::pin(async move { self.delivery().submit(target, prompt).await })
    }
}

impl Rig {
    fn delivery(&self) -> ContinuationDelivery<NativeContinuationHost<'_>> {
        ContinuationDelivery::new(NativeContinuationHost {
            pool: &self.pool,
            writer: &self.writer,
            action_hold: None,
            ledger: &self.provider.ledger,
            probe: self.provider.as_ref(),
            pane: self.provider.as_ref(),
            receipts: self.provider.as_ref(),
        })
    }

    fn owner(self: &Arc<Self>, jobs: &Arc<Jobs>) -> Owner {
        Owner::new(
            self.pool.clone(),
            Arc::new(Mailbox::new(self.pool.clone(), Arc::new(NoWake))),
            jobs.clone(),
            self.clone(),
            jobs.clone(),
        )
    }

    async fn status(&self, id: Uuid) -> Result<String> {
        let status = self
            .pool
            .get()
            .await?
            .query_one("SELECT status FROM sessions WHERE id = $1", &[&id])
            .await?
            .try_get(0)?;
        Ok(status)
    }

    async fn hook_pair(&self, id: Uuid, external: &str) -> Result<[String; 2]> {
        self.hook_pair_with_proof(id, external, Some(self.provider.as_ref()))
            .await
    }

    async fn hook_pair_with_proof(
        &self,
        id: Uuid,
        external: &str,
        proof: Option<&dyn SameTerminal>,
    ) -> Result<[String; 2]> {
        let status_sink = sink();
        let rows = HookRows::new(&self.pool, &status_sink, None, SCOPE.machine_id);
        let sessions = NativeCompactionSessions {
            pool: &self.pool,
            rows: &rows,
            binding: WakeBinding {
                session: id,
                scope: SCOPE,
                source: SOURCE,
                external_id: external,
            },
            tasks: &NoTaskContext,
        };
        let mut pre = event(HookEventType::PreCompact);
        pre.session_id = external.into();
        pre.data.insert("trigger".into(), json!("manual"));
        let bound = bind_lookup_row(
            &mut pre,
            EpochScope::Local,
            &SCOPE.machine_id.to_string(),
            Some(BindingRow {
                id: id.to_string(),
                machine_id: Some(SCOPE.machine_id.to_string()),
                project_id: SCOPE.project_id.to_string(),
                source: SOURCE.into(),
                external_id: external.into(),
                session_type: "terminal".into(),
                terminal_context: Some(terminal_context()),
            }),
            BindingOrigin::Ordinary,
        )
        .expect("admit the provider's compact hook row");
        let ports = CompactionPorts {
            bound: Some(&bound),
            scope: SCOPE,
            shutting_down: false,
            now: Utc::now(),
            attention: None,
            sessions: Some(&sessions),
            terminal: None,
            summaries: None,
        };
        FixtureDelivery(ports)
            .pre_compact(&mut pre, proof)
            .await
            .expect("native pre-compact");
        let after_pre = self.status(id).await?;
        let mut post = event(HookEventType::PostCompact);
        post.session_id = external.into();
        post_compact(&mut post, &ports)
            .await
            .expect("native post-compact");
        Ok([after_pre, self.status(id).await?])
    }

    async fn lifecycle(&self) -> Result<[(&'static str, String); 4]> {
        begin_turn(&self.pool, SESSION, turn_evidence("before-compact"), sink()).await?;
        assert_eq!(
            self.provider
                .ledger
                .lock()
                .await
                .read(&TERMINAL.to_string()),
            ComposerRead::Empty
        );
        let [pre, post] = self.hook_pair(SESSION, EXTERNAL).await?;
        let status_sink = sink();
        let rows = HookRows::new(&self.pool, &status_sink, None, SCOPE.machine_id);
        let home = tempfile::tempdir()?;
        let folders = TranscriptFolders::new(home.path(), None);
        let start_rows = NativeStartRows {
            pool: &self.pool,
            rows: &rows,
            transcript_folders: &folders,
        };
        let mut start = event(HookEventType::SessionStart);
        start.machine_id = Some(SCOPE.machine_id.to_string());
        start.session_id = EXTERNAL.into();
        start.data.insert("source".into(), json!("compact"));
        let row = StartRow {
            id: SESSION,
            external_id: EXTERNAL.into(),
            machine_id: SCOPE.machine_id,
            project_id: SCOPE.project_id,
            source: SessionSource::Claude,
            kind: StartRowKind::Terminal,
            status: Some(post.clone()),
        };
        let settled = start_rows
            .start_write(
                &start,
                &LifecycleScope {
                    machine: SCOPE.machine_id,
                    project: SCOPE.project_id,
                    verified_precreated: None,
                    verified_resume: None,
                    verified_compact: Some(CompactWitness {
                        session_id: SESSION,
                        previous_external_id: EXTERNAL.into(),
                        rotated_external_id: None,
                    }),
                },
                SessionStartWrite::Compact {
                    row: &row,
                    rotated_external_id: None,
                },
                None,
                HookRegistration {
                    external_id: EXTERNAL,
                    source: SOURCE,
                    project_id: Some(SCOPE.project_id),
                    machine_id: Some(SCOPE.machine_id),
                    parent: RegistrationParent::Explicit(None),
                    transcript_path: None,
                    git_branch: None,
                    project_path: None,
                    terminal_context: None,
                    workflow_name: None,
                    agent_depth: 0,
                    sandbox_enabled: None,
                },
            )
            .await
            .expect("native compact SessionStart");
        assert_eq!(
            settled,
            StartWrite::Row(SESSION),
            "compact SessionStart must settle"
        );
        let start = self.status(SESSION).await?;
        end_turn(
            &self.pool,
            SESSION,
            TurnDisposition::UserInterrupted,
            turn_evidence("before-compact"),
            None,
            status_sink,
        )
        .await?;
        Ok([
            ("NativeCompactionSessions::set_awaiting_handoff", pre),
            ("post_compact", post),
            ("HookRows::refresh_compact_start", start),
            (
                "turn::end_turn(UserInterrupted)",
                self.status(SESSION).await?,
            ),
        ])
    }

    async fn marker(&self, id: Uuid, confirmed: bool) -> Result<()> {
        let client = self.pool.get().await?;
        client.execute(
            "INSERT INTO session_variables(session_id, variables) VALUES ($1, $2)
             ON CONFLICT(session_id) DO UPDATE SET variables = EXCLUDED.variables",
            &[&id, &json!({
                "handoff_compact_continue_pending": {
                    "created_at": Utc::now(), "attempt_id": ATTEMPT, "prompt": PROMPT,
                },
                "set_handoff_pending": {
                    "clear_session": false, "attempt_id": ATTEMPT, "handoff_record_id": HANDOFF,
                },
            })],
        ).await?;
        if confirmed {
            client.execute(
                "INSERT INTO session_handoffs (id, session_id, current_state, next_steps_json,
                     rendered_markdown, content_sha256, authored_at)
                 VALUES ($1, $2, 'fixture', '[\"next\"]'::jsonb, 'fixture', repeat('0', 64), now())",
                &[&HANDOFF, &id],
            ).await?;
            client
                .execute(
                    "INSERT INTO session_handoff_deliveries (handoff_id, attempt_id, boundary_kind,
                     continuation_session_id) VALUES ($1, $2, 'compact', $3)",
                    &[&HANDOFF, &ATTEMPT, &SESSION],
                )
                .await?;
        }
        Ok(())
    }

    async fn wake(&self) -> Result<LiveWake> {
        let host = NativeAttentionHost::new(self.pool.clone(), SCOPE.machine_id, None, sink());
        Ok(LiveWakeDispatcher::default()
            .dispatch(
                &host,
                &NativeWebChatWake,
                WakeRequest {
                    session: SESSION,
                    prompt: WAKE_PROMPT,
                    require_unread: false,
                    bypass_debounce: false,
                    expected_terminal: None,
                },
            )
            .await?)
    }

    fn writes(&self) -> Vec<Kind> {
        self.provider.writes.lock().unwrap().clone()
    }
}

fn with_rig(test: impl AsyncFnOnce(Arc<Rig>) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let pool = Arc::new(Pool::build(database.url(), PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-manual-compact-fixture".into(),
            acquire_timeout: Duration::from_secs(5),
        })?);
        pool.transaction(None, async |tx| {
            tx.execute(
                "INSERT INTO users(id,email,name,password_hash) VALUES ($1,'manual@example.invalid','Fixture','unused')",
                &[&USER],
            ).await?;
            tx.execute("INSERT INTO machines(id,owner_user_id) VALUES ($1,$2)", &[&SCOPE.machine_id, &USER]).await?;
            tx.execute("INSERT INTO projects(id,name) VALUES ($1,'fixture')", &[&SCOPE.project_id]).await?;
            for (id, external) in [(SESSION, EXTERNAL), (HOOK_SESSION, HOOK_EXTERNAL)] {
                tx.execute(
                    "INSERT INTO sessions(id,external_id,machine_id,project_id,source,session_type,status,terminal_context)
                     VALUES ($1,$2,$3,$4,$5,'terminal','idle',$6)",
                    &[&id, &external, &SCOPE.machine_id, &SCOPE.project_id, &SOURCE, &terminal_context()],
                ).await?;
            }
            repository::insert(tx, &terminal(Utc::now())).await
        }).await?;
        let mut ledger = ComposerLedger::default();
        ledger.record_spawn(&TERMINAL.to_string(), EPOCH);
        let provider = Arc::new(ProviderFixture {
            pool: pool.clone(), ledger: AsyncMutex::new(ledger),
            screen: Mutex::default(), writes: Mutex::default(), receipt: Mutex::default(),
        });
        let (leases, _events) = Registry::new(16);
        let writer = Coordinator::new(pool.clone(), Arc::new(leases), Runtimes {
            native: Some(provider.clone()),
        });
        test(Arc::new(Rig { pool, writer, provider })).await
    })
}

#[test]
fn manual_compact_reaches_and_keeps_awaiting_handoff() -> Result<()> {
    with_rig(async |rig| {
        rig.marker(SESSION, true).await?;
        let transitions = rig.lifecycle().await?;
        for (writer, status) in &transitions {
            assert_eq!(
                status, "awaiting_handoff",
                "{writer} left session {SESSION} in {status} on compact attempt {ATTEMPT}; {transitions:?}",
            );
        }
        Ok(())
    })
}

#[test]
fn awaiting_handoff_seat_gets_one_continuation_not_session_active() -> Result<()> {
    with_rig(async |rig| {
        rig.marker(SESSION, true).await?;
        let transitions = rig.lifecycle().await?;
        let wake = rig.wake().await?;
        let jobs = Arc::new(Jobs::default());
        let owner = rig.owner(&jobs);
        let target = target(SESSION, EXTERNAL);
        let now = Utc::now();
        let scheduled = owner
            .schedule_for_attempt(&target, None, now, ATTEMPT)
            .await?;
        let job = jobs
            .0
            .lock()
            .unwrap()
            .pop()
            .expect("queue the confirmed attempt");
        let (_stop, shutdown) = watch::channel(false);
        job.run(shutdown).await?;
        assert_eq!(
            owner
                .schedule_for_attempt(&target, None, now, ATTEMPT)
                .await?,
            Scheduled::NoMarker
        );
        let writes = rig.writes();
        assert!(
            scheduled == Scheduled::Accepted
                && writes == [Kind::Text, Kind::Key]
                && !matches!(
                    wake,
                    LiveWake::Deferred(_, "session_active" | "session_interrupted")
                ),
            "attempt {ATTEMPT} for {SESSION}: schedule={scheduled:?}, wake={wake:?}, writes={writes:?}, statuses={transitions:?}",
        );
        Ok(())
    })
}

#[test]
fn provider_hook_row_and_mcp_row_resolve_to_one_session() -> Result<()> {
    with_rig(async |rig| {
        rig.marker(SESSION, true).await?;
        let hook_statuses = rig.hook_pair(HOOK_SESSION, HOOK_EXTERNAL).await?;
        let mcp_status = rig.status(SESSION).await?;
        let jobs = Arc::new(Jobs::default());
        let outcome = rig
            .owner(&jobs)
            .schedule_for_attempt(
                &target(HOOK_SESSION, HOOK_EXTERNAL),
                Some(rig.provider.as_ref()),
                Utc::now(),
                ATTEMPT,
            )
            .await?;
        let job = jobs.0.lock().unwrap().pop();
        if let Some(job) = job {
            let (_stop, shutdown) = watch::channel(false);
            job.run(shutdown).await?;
        }
        assert!(
            mcp_status == "awaiting_handoff"
                && outcome == Scheduled::Accepted
                && rig.writes() == [Kind::Text, Kind::Key],
            "attempt {ATTEMPT}: NativeCompactionSessions wrote {hook_statuses:?} on hook row {HOOK_SESSION}; verified terminal row {SESSION} stayed {mcp_status}; continuation={outcome:?}, writes={:?}",
            rig.writes(),
        );
        Ok(())
    })
}

#[test]
fn operator_draft_blocks_continuation_without_being_changed() -> Result<()> {
    with_rig(async |rig| {
        rig.hook_pair(SESSION, EXTERNAL).await?;
        assert!(
            rig.provider
                .ledger
                .lock()
                .await
                .observe_write(
                    &TERMINAL.to_string(),
                    Origin::Operator,
                    &Step {
                        kind: Kind::Text,
                        payload: DRAFT.into(),
                        submit: false
                    },
                    true,
                    0.0,
                )
                .is_none()
        );
        *rig.provider.screen.lock().unwrap() = Some(DRAFT.into());
        let outcome = rig.submit(&target(SESSION, EXTERNAL), PROMPT).await?;
        assert!(matches!(outcome, TypedDelivery::NotSent));
        assert!(rig.writes().is_empty());
        assert_eq!(rig.provider.screen.lock().unwrap().as_deref(), Some(DRAFT));
        Ok(())
    })
}

#[test]
fn unconfirmed_boundary_blocks_continuation() -> Result<()> {
    with_rig(async |rig| {
        rig.hook_pair(SESSION, EXTERNAL).await?;
        rig.marker(SESSION, false).await?;
        assert_eq!(
            rig.wake().await?,
            LiveWake::Deferred(None, "session_awaiting_handoff")
        );
        let jobs = Arc::new(Jobs::default());
        let unconfirmed = Target {
            compact: false,
            ..target(SESSION, EXTERNAL)
        };
        assert_eq!(
            rig.owner(&jobs)
                .schedule_for_attempt(&unconfirmed, None, Utc::now(), ATTEMPT)
                .await?,
            Scheduled::NoMarker,
        );
        assert!(jobs.0.lock().unwrap().is_empty());
        assert!(rig.writes().is_empty());
        Ok(())
    })
}

#[test]
fn superseded_attempt_does_not_consume_the_current_continuation() -> Result<()> {
    with_rig(async |rig| {
        rig.hook_pair(SESSION, EXTERNAL).await?;
        rig.marker(SESSION, true).await?;
        let jobs = Arc::new(Jobs::default());
        let owner = rig.owner(&jobs);
        let current = target(SESSION, EXTERNAL);
        assert_eq!(
            owner
                .schedule_for_attempt(&current, None, Utc::now(), SUPERSEDED)
                .await?,
            Scheduled::NoMarker,
        );
        assert!(jobs.0.lock().unwrap().is_empty());
        assert!(rig.writes().is_empty());
        assert_eq!(
            owner
                .schedule_for_attempt(&current, None, Utc::now(), ATTEMPT)
                .await?,
            Scheduled::Accepted,
        );
        let job = jobs
            .0
            .lock()
            .unwrap()
            .pop()
            .expect("queue the current attempt");
        let (_stop, shutdown) = watch::channel(false);
        job.run(shutdown).await?;
        assert_eq!(rig.writes(), [Kind::Text, Kind::Key]);
        Ok(())
    })
}

#[test]
fn genuinely_active_turn_refuses_the_continuation_wake() -> Result<()> {
    with_rig(async |rig| {
        rig.marker(SESSION, true).await?;
        begin_turn(&rig.pool, SESSION, turn_evidence("operator-turn"), sink()).await?;
        assert!(matches!(
            rig.wake().await?,
            LiveWake::Deferred(_, "session_active")
        ));
        assert!(rig.writes().is_empty());
        Ok(())
    })
}

#[test]
fn retiring_a_queued_compact_attempt_releases_status_protection() -> Result<()> {
    with_rig(async |rig| {
        rig.marker(SESSION, true).await?;
        rig.hook_pair(SESSION, EXTERNAL).await?;
        let jobs = Arc::new(Jobs::default());
        assert_eq!(
            rig.owner(&jobs)
                .schedule_for_attempt(&target(SESSION, EXTERNAL), None, Utc::now(), ATTEMPT)
                .await?,
            Scheduled::Accepted,
        );
        let job = jobs
            .0
            .lock()
            .unwrap()
            .pop()
            .expect("queue the confirmed attempt");
        rig.pool
            .get()
            .await?
            .execute(
                "UPDATE session_variables SET variables = variables - 'set_handoff_pending'
                 WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        let (_stop, shutdown) = watch::channel(false);
        job.run(shutdown).await?;
        assert!(rig.writes().is_empty());
        end_turn(
            &rig.pool,
            SESSION,
            TurnDisposition::UserInterrupted,
            turn_evidence("retired-compact"),
            None,
            sink(),
        )
        .await?;
        assert_eq!(rig.status(SESSION).await?, "interrupted");
        Ok(())
    })
}

#[test]
fn a_new_turn_after_compact_continuation_delivery_becomes_active() -> Result<()> {
    with_rig(async |rig| {
        rig.marker(SESSION, true).await?;
        rig.hook_pair(SESSION, EXTERNAL).await?;
        let jobs = Arc::new(Jobs::default());
        assert_eq!(
            rig.owner(&jobs)
                .schedule_for_attempt(&target(SESSION, EXTERNAL), None, Utc::now(), ATTEMPT)
                .await?,
            Scheduled::Accepted,
        );
        let job = jobs
            .0
            .lock()
            .unwrap()
            .pop()
            .expect("queue the current attempt");
        let (_stop, shutdown) = watch::channel(false);
        job.run(shutdown).await?;
        assert_eq!(rig.writes(), [Kind::Text, Kind::Key]);
        assert!(
            rig.pool
                .read_snapshot(async |tx| confirmed_compact_wait(tx, SESSION).await)
                .await?
                .is_none()
        );
        end_turn(
            &rig.pool,
            SESSION,
            TurnDisposition::Completed,
            turn_evidence("continuation"),
            None,
            sink(),
        )
        .await?;
        assert_eq!(rig.status(SESSION).await?, "idle");
        let next = begin_turn(&rig.pool, SESSION, turn_evidence("new-turn"), sink()).await?;
        assert!(next.applied);
        assert_eq!(rig.status(SESSION).await?, "active");
        Ok(())
    })
}

#[test]
fn split_hook_row_without_pane_proof_cannot_move_or_continue_the_owner() -> Result<()> {
    with_rig(async |rig| {
        rig.marker(SESSION, true).await?;
        rig.hook_pair_with_proof(HOOK_SESSION, HOOK_EXTERNAL, None)
            .await?;
        assert_eq!(rig.status(SESSION).await?, "idle");
        let jobs = Arc::new(Jobs::default());
        assert_eq!(
            rig.owner(&jobs)
                .schedule_for_attempt(
                    &target(HOOK_SESSION, HOOK_EXTERNAL),
                    None,
                    Utc::now(),
                    ATTEMPT,
                )
                .await?,
            Scheduled::NoMarker,
        );
        assert!(jobs.0.lock().unwrap().is_empty());
        assert!(rig.writes().is_empty());
        Ok(())
    })
}

#[test]
fn native_compact_continuation_defers_if_the_seat_begins_a_real_turn() -> Result<()> {
    with_rig(async |rig| {
        rig.marker(SESSION, true).await?;
        rig.hook_pair(SESSION, EXTERNAL).await?;
        begin_turn(&rig.pool, SESSION, turn_evidence("operator-turn"), sink()).await?;
        let jobs = Arc::new(Jobs::default());
        assert_eq!(
            rig.owner(&jobs)
                .schedule_for_attempt(&target(SESSION, EXTERNAL), None, Utc::now(), ATTEMPT)
                .await?,
            Scheduled::NoMarker,
        );
        assert!(jobs.0.lock().unwrap().is_empty());
        assert!(rig.writes().is_empty());
        Ok(())
    })
}
