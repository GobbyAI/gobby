//! Registration races use the real hook door and a separate migrated database per case.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, ensure};
use futures_util::FutureExt;
use gobby_core::admission::{PeerClaimant, ProcessStart, VerifiedSocketPeer};
use gobby_core::capability_signing_key::ensure_capability_signing_key;
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::process_identity::process_birth_identity;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_ingress::adapter_execution::{AdapterExecution, AdmittedDelivery};
use gobby_ingress::envelope::Envelope;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_test_support::signed_bash::{LaunchDir, launch_dir, link_signed_bash};
use gobby_workflows::engine::driver::AdmissionRelease;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::runtime::Runtime;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::*;
use crate::front_door::hook_execution::lanes::{Lanes, fixture_handles};
use crate::lifecycle::worker_channel::{WorkerLink, read_frame};
use crate::lifecycle::worker_exchange::ExchangeDriver;
use crate::lifecycle::worker_handshake::{WorkerChannel, WorkerSession};
use crate::lifecycle::worker_ops::tests::{Answer, FakeWorker};
use crate::lifecycle::worker_ops::{StopFlag, WorkerOpClient, WorkerOps};

const MACHINE: Uuid = Uuid::from_u128(101);
const PROJECT: Uuid = Uuid::from_u128(102);
const OWNER: Uuid = Uuid::from_u128(103);
pub(super) const DEPLOYMENT: &str = "processor-registration-fixture";
const DEADLINE: Duration = Duration::from_secs(15);

struct Admission;

impl AdmissionRelease for Admission {
    fn release(&mut self) {}
}

/// The snapshot reader pauses after capturing its rows. A delivery must complete
/// while those older rows remain held, before the reader can reconcile them.
#[derive(Default)]
pub(super) struct SnapshotGate {
    captured: Notify,
    resume: Notify,
}

impl SnapshotGate {
    pub(super) async fn hold(&self) {
        self.captured.notify_one();
        self.resume.notified().await;
    }

    async fn during(&self, action: impl std::future::Future<Output = Result<()>>) -> Result<()> {
        self.captured.notified().await;
        let result = action.await;
        self.resume.notify_one();
        result
    }
}

// Like the start-admission tests, prove a local CLI by its actual process birth.
struct Cli {
    pid: u32,
    born: f64,
}

impl Cli {
    fn of(pid: u32) -> Result<Self> {
        let birth = process_birth_identity(pid).context("live CLI")?;
        Ok(Self {
            pid,
            born: birth.created_at,
        })
    }

    fn context(&self) -> Value {
        json!({"parent_pid": self.pid, "parent_create_time": self.born})
    }

    fn peer(&self) -> VerifiedSocketPeer {
        let start = ProcessStart::from_unix_micros((self.born * 1e6).round() as i64);
        VerifiedSocketPeer::new(
            self.pid,
            start,
            Some(PeerClaimant::Cli {
                parent_pid: self.pid,
                cli_pid: self.pid,
                start,
            }),
        )
    }
}

struct FixtureCli {
    child: Child,
    _dir: LaunchDir,
}

impl FixtureCli {
    fn launch(project: &Path, name: &str) -> Result<Self> {
        let dir = launch_dir()?;
        let executable = dir.path().join(name);
        link_signed_bash(&executable)?;
        let child = Command::new(executable)
            .args(["-c", "read -r line"])
            .current_dir(project)
            .stdin(Stdio::piped())
            .spawn()?;
        Ok(Self { child, _dir: dir })
    }
}

impl Drop for FixtureCli {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

struct Fixture {
    runtime: Runtime,
    database: RunDatabase,
    home: tempfile::TempDir,
    project: tempfile::TempDir,
    claude_transcripts: PathBuf,
    parts: ContextParts,
    served: ServedDoor,
    processor: Arc<Processor>,
    mirror: MirrorWorker,
}

struct MirrorWorker {
    driver: ExchangeDriver,
    replies: JoinHandle<Result<()>>,
}

impl MirrorWorker {
    fn start() -> Result<(Self, WorkerOps)> {
        let (link, mut peer) = WorkerLink::test_pair()?;
        let (retire, _retires) = mpsc::unbounded_channel();
        let session = WorkerSession::new(1).expect("the fixture worker generation is nonzero");
        let (driver, client) = ExchangeDriver::spawn(link, session, retire.clone());
        let ops = WorkerOpClient::new(client, driver.generation(), StopFlag::new(), retire);
        let replies = tokio::spawn(async move {
            while let Ok(request) = read_frame(&mut peer, 64 * 1024).await {
                let frame: Value = serde_json::from_slice(&request)?;
                let value = match frame["body"]["op"].as_str() {
                    Some("composer.record_submit") => json!(true),
                    Some("communications.transcript_mirror_start_offset") => json!(0),
                    Some("communications.get_transcript_delivery") => json!(false),
                    Some(
                        "communications.retry_transcript_deliveries"
                        | "communications.mirror_session_message"
                        | "communications.hold_transcript_message",
                    ) => Value::Null,
                    op => anyhow::bail!("unexpected processor worker request: {op:?}"),
                };
                let response = FakeWorker::answering([Answer::Reply(value)])
                    .exchange(&request, 64 * 1024)
                    .await
                    .map_err(|_| anyhow!("encode processor worker reply"))?;
                peer.write_u32(u32::try_from(response.len())?).await?;
                peer.write_all(&response).await?;
            }
            Ok(())
        });
        Ok((
            Self { driver, replies },
            WorkerOps::new(watch::channel(Some(ops)).1),
        ))
    }

    async fn close(self) -> Result<()> {
        drop(self.driver);
        tokio::time::timeout(DEADLINE, self.replies).await??
    }
}

pub(super) fn registration_database() -> Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    ensure!(guard.mode == GuardMode::TestHub, "use an isolated test hub");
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
    connect_readwrite_without_grant(database.url())?.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'fixture')",
        &[&DEPLOYMENT],
    )?;
    Ok(database)
}

impl Fixture {
    fn new() -> Result<Self> {
        // Keep the synchronous migration, seed queries and teardown outside Tokio.
        let runtime = Runtime::new()?;
        let database = registration_database()?;
        let home = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        let project_path = project.path().to_str().context("project path")?;
        // Claude names the transcript directory after the working directory in the hook.
        let claude_project = project_path.replace(|ch: char| !ch.is_ascii_alphanumeric(), "-");
        let claude_transcripts = home.path().join(".claude/projects").join(claude_project);
        std::fs::write(home.path().join("machine_id"), MACHINE.to_string())?;
        ensure_capability_signing_key(home.path())?;
        std::fs::create_dir_all(&claude_transcripts)?;
        std::fs::create_dir_all(project.path().join(".gobby"))?;
        std::fs::write(
            project.path().join(".gobby/project.json"),
            json!({"id": PROJECT, "name": "fixture"}).to_string(),
        )?;
        let mut client = connect_readwrite_without_grant(database.url())?;
        client.batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ('{OWNER}', 'processor@example.test', 'Fixture', 'unused');
             INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{OWNER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture');"
        ))?;
        client.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&MACHINE, &PROJECT, &project_path],
        )?;
        drop(client);
        let pool = Arc::new(
            Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-processor-registration".into(),
                    acquire_timeout: DEADLINE,
                },
            )?
            .with_fence(WriteFence::new(DEPLOYMENT, 1)),
        );
        let ctx = FamilyContext::unconfigured();
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let mut parts = ContextParts {
            publisher: ctx.publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions: Extensions::default(),
        };
        let coordinator = Arc::new(SessionCoordinator::default());
        let tools = NativeToolsSlot::default();
        let transcripts = Arc::new(TranscriptHost::new(Arc::clone(&pool), parts.home.clone()));
        let inputs = HookExtensionInputs {
            pool: Arc::clone(&pool),
            hub: MACHINE,
            home: parts.home.clone(),
            user_home: Some(parts.home.clone()),
            environment: Vec::new(),
            observer: ObserverHost {
                user_home: parts.home.clone(),
                archive_dir: parts.home.join("archive"),
                transcript_permits: Arc::clone(transcripts.permits()),
                config: parts.config.clone(),
                native_failures: Default::default(),
            },
            tools: tools.clone(),
            coordinator: Arc::clone(&coordinator),
        };
        parts
            .extensions
            .insert(gateway_slot::GatewaySlot::default());
        let door = runtime.block_on(hook_extensions_with_backend(
            inputs,
            &mut parts.extensions,
            RouteBackend::Native,
        ));
        let served = bind_drain_consumers(&ctx, &mut parts, door, |_, _, _| {});
        parts.extensions.insert_shared(Arc::clone(&transcripts));
        let (mirror, worker_ops) = {
            let _entered = runtime.enter();
            MirrorWorker::start()?
        };
        let handles = LaneHandles {
            home: parts.home.clone(),
            user_home: parts.home.clone(),
            hub: MACHINE,
            config: parts.config.clone(),
            coordinator,
            tools: Arc::new(tools),
            transcripts,
            worker_ops: Arc::new(worker_ops),
            ..fixture_handles(pool, Arc::clone(&parts.publisher))
        };
        let lanes = Lanes::build(handles, None);
        let processor = lanes.processor().context("processor lane")?.clone();
        parts.extensions.insert(lanes);
        // The door and snapshot share these exact lanes. Bind before the snapshot so
        // a committed delivery can reach the same processor while the read is held.
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::clone(&parts.publisher),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: parts.serve_pool.clone(),
            config: parts.config.clone(),
            home: parts.home.clone(),
            degraded: Default::default(),
            config_publisher: Arc::clone(&parts.config_publisher),
            startup: None,
            extensions: parts.extensions.clone(),
        });
        served
            .door
            .as_ref()
            .context("native hook door")?
            .bind(&context);
        Ok(Self {
            runtime,
            database,
            home,
            project,
            claude_transcripts,
            parts,
            served,
            processor,
            mirror,
        })
    }

    fn transcript(&self, name: &str) -> PathBuf {
        self.claude_transcripts.join(format!("{name}.jsonl"))
    }

    fn seed(&self, id: Uuid, path: &Path) -> Result<()> {
        self.seed_sessions([(id, path)])
    }

    fn seed_sessions<'a>(
        &self,
        sessions: impl IntoIterator<Item = (Uuid, &'a Path)>,
    ) -> Result<()> {
        let mut client = connect_readwrite_without_grant(self.database.url())?;
        let mut transaction = client.transaction()?;
        for (id, path) in sessions {
            transaction.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, transcript_path, session_type)
                 VALUES ($1, $2, $3, 'claude', $4, 'active', $5, 'terminal')",
                &[&id, &id.to_string(), &MACHINE, &PROJECT, &path.to_str().context("transcript")?],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    fn seat(&self, id: Uuid, cli: &Cli, source: &str) -> Result<()> {
        let mut client = connect_readwrite_without_grant(self.database.url())?;
        let changed = client.execute(
            "UPDATE sessions SET terminal_context = $2::text::jsonb, source = $3 WHERE id = $1",
            &[&id, &cli.context().to_string(), &source],
        )?;
        ensure!(changed == 1, "missing seat");
        Ok(())
    }

    fn row(&self, external: Uuid) -> Result<(Uuid, String, String)> {
        let row = connect_readwrite_without_grant(self.database.url())?.query_one(
            "SELECT id, status, transcript_path FROM sessions WHERE machine_id = $1 AND external_id = $2",
            &[&MACHINE, &external.to_string()],
        )?;
        Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
    }

    fn delivery(&self, session: Uuid, hook: &str, input: Value) -> Result<AdmittedDelivery> {
        let mut data = input.as_object().context("hook input")?.clone();
        data.insert("session_id".into(), json!(session.to_string()));
        data.insert("project_id".into(), json!(PROJECT.to_string()));
        data.insert("machine_id".into(), json!(MACHINE.to_string()));
        data.insert("cwd".into(), json!(self.project.path()));
        Ok(AdmittedDelivery {
            envelope: Envelope {
                hook_type: hook.to_owned(),
                source: "claude".into(),
                input_data: Value::Object(data),
                critical: false,
                enqueued_at: None,
                response_capability: json!(1),
            },
            admitted_header: None,
            live_decision_id: None,
            platform_session_id: Some(session.to_string()),
            verified_agent: None,
            key_machine: Some(MACHINE.to_string()),
            agent_run: false,
            replayed: false,
            interaction_authority: None,
            peer: None,
            scope: EpochScope::Local,
            hub: Some(MACHINE),
            deadline: Instant::now() + DEADLINE,
            admission: Box::new(Admission),
        })
    }

    fn start(&self, id: Uuid, mode: &str, path: &Path, cli: &Cli) -> Result<AdmittedDelivery> {
        let mut delivery = self.delivery(
            id,
            "session-start",
            json!({
                "hook_event_name": "SessionStart",
                "source": mode,
                "transcript_path": path,
                "terminal_context": cli.context(),
            }),
        )?;
        delivery.peer = Some(cli.peer());
        delivery.platform_session_id = None;
        if mode == "clear" {
            delivery.envelope.hook_type = "SessionStart".into();
            delivery.envelope.source = "codex".into();
        }
        Ok(delivery)
    }

    fn hook_door(&self) -> Result<Arc<dyn AdapterExecution>> {
        Ok(self
            .served
            .door
            .as_ref()
            .context("bound hook door")?
            .lifecycle_execution())
    }

    fn during_snapshot(
        &mut self,
        deliveries: impl IntoIterator<Item = AdmittedDelivery>,
        path: &Path,
    ) -> Result<()> {
        let door = self.hook_door()?;
        self.with_snapshot(async {
            for delivery in deliveries {
                execute_hook(door.as_ref(), delivery).await?;
            }
            // A second registration after the live delivery would move the mirror
            // floor past this append. Keep the captured rows stale until then.
            append_message(path, "new")?;
            Ok(())
        })
    }

    fn with_snapshot(
        &mut self,
        action: impl std::future::Future<Output = Result<()>>,
    ) -> Result<()> {
        let gate = Arc::new(SnapshotGate::default());
        self.parts.extensions.insert_shared(Arc::clone(&gate));
        let processor = Arc::clone(&self.processor);
        let install = install_processor(&mut self.served, &mut self.parts);
        let live = gate.during(async {
            ensure!(!processor.is_running(), "poller ran during snapshot");
            action.await
        });
        self.runtime.block_on(async {
            tokio::time::timeout(DEADLINE, async {
                tokio::pin!(install, live);
                tokio::select! {
                    biased;
                    delivered = &mut live => {
                        delivered?;
                        install.await.map_err(|reason| anyhow!(reason))
                    }
                    installed = &mut install => {
                        installed.map_err(|reason| anyhow!(reason))?;
                        anyhow::bail!("processor opened without a captured registration snapshot")
                    }
                }
            })
            .await?
        })
    }

    fn install(&mut self) -> Result<()> {
        self.runtime
            .block_on(install_processor(&mut self.served, &mut self.parts))
            .map_err(|reason| anyhow!(reason))
    }

    fn restart(&mut self) -> Result<()> {
        let old = self
            .served
            .processor
            .take()
            .context("installed processor")?;
        self.runtime.block_on(old.stop());
        let lanes = self.parts.extensions.get::<Lanes>().context("lanes")?;
        let fresh = Lanes::build(LaneHandles::clone(lanes.handles()), None);
        self.processor = Arc::clone(fresh.processor().context("fresh processor")?);
        self.parts.extensions.insert(fresh);
        self.install()
    }

    fn flush(&self, id: Uuid) -> Result<()> {
        let result = self.runtime.block_on(self.processor.flush(id))?;
        ensure!(
            result.flushed,
            "processor refused flush: {:?}",
            result.error
        );
        Ok(())
    }

    fn token_events(&self, id: Uuid) -> Result<i64> {
        let row = connect_readwrite_without_grant(self.database.url())?.query_one(
            "SELECT count(*) FROM token_events WHERE session_id = $1",
            &[&id],
        )?;
        Ok(row.try_get(0)?)
    }

    fn close(self) -> Result<()> {
        self.runtime.block_on(shutdown(Some(self.served)));
        drop(self.processor);
        drop(self.parts);
        self.runtime.block_on(self.mirror.close())?;
        self.database.teardown()?;
        Ok(())
    }
}

async fn execute_hook(door: &dyn AdapterExecution, delivery: AdmittedDelivery) -> Result<()> {
    door.execute(delivery)
        .await
        .map_err(|error| anyhow!("hook delivery failed: {error:?}"))?;
    Ok(())
}

fn append_message(path: &Path, id: &str) -> Result<u64> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let message = json!({
        "type": "user",
        "uuid": id,
        "timestamp": "2026-01-02T03:04:05Z",
        "message": {"id": id, "role": "user", "content": "fixture"},
    });
    writeln!(file, "{message}")?;
    Ok(file.metadata()?.len())
}

fn assert_registered(fixture: &Fixture, external: Uuid, path: &Path, floor: u64) -> Result<()> {
    let (id, status, stored) = fixture.row(external)?;
    assert_eq!(status, "active");
    assert_eq!(Path::new(&stored), path);
    let state = fixture
        .processor
        .state(id)
        .context("committed session is registered")?;
    assert_eq!(state.transcript_path, path);
    assert_eq!(state.mirror_start_offset, floor);
    Ok(())
}

#[test]
fn startup_registration_precedes_every_pass() -> Result<()> {
    let prepare = Instant::now();
    let mut fixture = Fixture::new()?;
    let fixture_time = prepare.elapsed();
    let seed = Instant::now();
    let first = Uuid::from_u128(201);
    let transcript = fixture.transcript("initial");
    append_message(&transcript, "initial")?;
    let assistant = json!({
        "type": "assistant", "uuid": "answer", "timestamp": chrono::Utc::now().to_rfc3339(),
        "message": {"id": "answer", "role": "assistant", "model": "claude-sonnet-4-5",
            "content": [{"type": "text", "text": "answer"}],
            "usage": {"input_tokens": 10, "output_tokens": 5}},
    });
    writeln!(
        std::fs::OpenOptions::new().append(true).open(&transcript)?,
        "{assistant}"
    )?;
    let size = std::fs::metadata(&transcript)?.len();
    let mut sessions = Vec::with_capacity(1_001);
    sessions.push((first, transcript.clone()));
    for n in 202..=1201 {
        let path = fixture.transcript(&n.to_string());
        std::fs::write(&path, b"")?;
        sessions.push((Uuid::from_u128(n), path));
    }
    fixture.seed_sessions(sessions.iter().map(|(id, path)| (*id, path.as_path())))?;
    let seed_time = seed.elapsed();
    let install = Instant::now();
    fixture.install()?;
    eprintln!(
        "processor startup phases: fixture {fixture_time:?}, seed {seed_time:?}, registration {:?}",
        install.elapsed(),
    );
    assert_registered(&fixture, first, &transcript, size)?;
    for n in 202..=1201 {
        let state = fixture
            .processor
            .state(Uuid::from_u128(n))
            .context("live row")?;
        assert_eq!(state.mirror_start_offset, 0);
        assert_eq!(state.transcript_path, fixture.transcript(&n.to_string()));
    }
    fixture.flush(first)?;
    assert_eq!(fixture.token_events(first)?, 1);
    let next_floor = append_message(&transcript, "between-generations")?;
    fixture.restart()?;
    assert_registered(&fixture, first, &transcript, next_floor)?;
    fixture.flush(first)?;
    assert_eq!(
        fixture
            .processor
            .state(first)
            .context("after restart")?
            .byte_offset,
        Some(next_floor)
    );
    assert_eq!(fixture.token_events(first)?, 1);
    fixture.close()
}

#[test]
fn start_during_snapshot_registers_once() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let external = Uuid::new_v4();
    let path = fixture.transcript(&external.to_string());
    let floor = append_message(&path, "initial")?;
    let child = FixtureCli::launch(fixture.project.path(), "claude")?;
    let cli = Cli::of(child.child.id())?;
    let start = fixture.start(external, "startup", &path, &cli)?;
    let mut prompt = fixture.delivery(
        external,
        "user-prompt-submit",
        json!({
            "hook_event_name": "UserPromptSubmit", "prompt": "Summarise the open tasks.",
            "transcript_path": path, "terminal_context": cli.context(),
        }),
    )?;
    // There is no platform binding until the first work prompt materializes the row.
    prompt.platform_session_id = None;
    prompt.peer = Some(cli.peer());
    fixture.during_snapshot([start, prompt], &path)?;
    assert_registered(&fixture, external, &path, floor)?;
    fixture.close()
}

#[test]
fn resume_during_snapshot_replaces_stale_registration() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let id = Uuid::new_v4();
    let old = fixture.transcript("old");
    append_message(&old, "old")?;
    fixture.seed(id, &old)?;
    let mut previous = Command::new("/bin/cat").stdin(Stdio::piped()).spawn()?;
    let old_cli = Cli::of(previous.id())?;
    drop(previous.stdin.take());
    previous.wait()?;
    fixture.seat(id, &old_cli, "claude")?;
    let path = fixture.transcript(&id.to_string());
    let floor = append_message(&path, "resumed")?;
    let child = FixtureCli::launch(fixture.project.path(), "claude")?;
    let cli = Cli::of(child.child.id())?;
    let delivery = fixture.start(id, "resume", &path, &cli)?;
    let door = fixture.hook_door()?;
    let pool = fixture.parts.serve_pool.clone().context("serve pool")?;
    fixture.with_snapshot(async {
        // The captured row was live, but Resume can rebind it only after its old seat expires.
        let changed = pool
            .transaction(None, async |tx| {
                tx.execute(
                    "UPDATE sessions SET status = 'expired' WHERE id = $1 AND status = 'active'",
                    &[&id],
                )
                .await
            })
            .await?;
        ensure!(changed == 1, "missing active resume predecessor");
        execute_hook(door.as_ref(), delivery).await?;
        append_message(&path, "new")?;
        Ok(())
    })?;
    assert_eq!(fixture.row(id)?.0, id);
    assert_registered(&fixture, id, &path, floor)?;
    fixture.close()
}

#[test]
fn clear_during_snapshot_registers_only_the_successor() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let seat = FixtureCli::launch(fixture.project.path(), "codex")?;
    let cli = Cli::of(seat.child.id())?;
    let old = Uuid::new_v4();
    let directory = fixture.home.path().join(".codex/sessions/2026/12/19");
    std::fs::create_dir_all(&directory)?;
    let previous = directory.join(format!("rollout-2026-12-19T00-00-00-{old}.jsonl"));
    std::fs::write(&previous, "")?;
    fixture.seed(old, &previous)?;
    fixture.seat(old, &cli, "codex")?;
    let minted = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis();
    let external = Uuid::from_u128((minted << 80) | (0x7 << 76) | (0x2 << 62) | 0x27298);
    let path = directory.join(format!("rollout-2026-12-19T00-00-00-{external}.jsonl"));
    let header =
        json!({"type": "session_meta", "payload": {"id": external, "originator": "codex-tui"}});
    std::fs::write(&path, format!("{header}\n"))?;
    let floor = std::fs::metadata(&path)?.len();
    let delivery = fixture.start(external, "clear", &path, &cli)?;
    fixture.during_snapshot([delivery], &path)?;
    assert_eq!(fixture.row(old)?.1, "expired");
    assert!(fixture.processor.state(old).is_none());
    assert!(
        !fixture
            .runtime
            .block_on(fixture.processor.flush(old))?
            .flushed
    );
    assert_ne!(fixture.row(external)?.0, old);
    assert_registered(&fixture, external, &path, floor)?;
    fixture.close()
}

#[test]
fn end_during_snapshot_is_not_reregistered() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let id = Uuid::new_v4();
    let path = fixture.transcript(&id.to_string());
    append_message(&path, "initial")?;
    fixture.seed(id, &path)?;
    let child = FixtureCli::launch(fixture.project.path(), "claude")?;
    let cli = Cli::of(child.child.id())?;
    fixture.seat(id, &cli, "claude")?;
    fixture
        .runtime
        .block_on(fixture.processor.register(id, &path, "claude"))?;
    let mut db = connect_readwrite_without_grant(fixture.database.url())?;
    db.execute(
        "INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
         VALUES (gen_random_uuid(), $1, 'end-fixture', '{}')",
        &[&id],
    )?;
    let mut end = fixture.delivery(
        id,
        "session-end",
        json!({
            "hook_event_name": "SessionEnd", "reason": "exit",
        }),
    )?;
    end.peer = Some(cli.peer());
    fixture.during_snapshot([end], &path)?;
    assert_eq!(fixture.row(id)?.1, "expired");
    assert!(fixture.processor.state(id).is_none());
    let steps: i64 = db
        .query_one(
            "SELECT count(*) FROM agent_step_instances WHERE session_id = $1",
            &[&id],
        )?
        .get(0);
    assert_eq!(steps, 0);
    drop(db);
    fixture.close()
}

#[test]
fn unreadable_transcript_does_not_block_other_sessions() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let bad = Uuid::new_v4();
    let good = Uuid::new_v4();
    let missing = fixture.transcript("private-missing-transcript");
    let path = fixture.transcript("valid");
    let size = append_message(&path, "valid")?;
    fixture.seed(bad, &missing)?;
    fixture.seed(good, &path)?;

    let output = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Mutex::new(output.reopen()?))
        .finish();
    tracing::subscriber::with_default(subscriber, || fixture.install())?;
    assert!(fixture.processor.state(bad).is_none());
    assert!(
        !fixture
            .runtime
            .block_on(fixture.processor.flush(bad))?
            .flushed
    );
    assert_registered(&fixture, good, &path, size)?;
    fixture.flush(good)?;
    assert_eq!(
        fixture.processor.state(good).context("valid")?.byte_offset,
        Some(size)
    );
    fixture.close()?;
    let log = std::fs::read_to_string(output.path())?;
    assert_eq!(log.matches("processor transcript refused").count(), 1);
    assert!(!log.contains("private-missing-transcript"));
    assert!(!log.contains(&bad.to_string()));
    Ok(())
}

#[test]
fn snapshot_excludes_foreign_machine_sessions() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let local = Uuid::new_v4();
    let foreign = Uuid::new_v4();
    let foreign_machine = Uuid::new_v4();
    let local_path = fixture.transcript("local");
    let foreign_path = fixture.transcript("foreign");
    let size = append_message(&local_path, "local")?;
    append_message(&foreign_path, "foreign")?;
    fixture.seed(local, &local_path)?;
    fixture.seed(foreign, &foreign_path)?;
    let mut db = connect_readwrite_without_grant(fixture.database.url())?;
    db.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
        &[&foreign_machine, &OWNER],
    )?;
    db.execute(
        "UPDATE sessions SET machine_id = $1 WHERE id = $2",
        &[&foreign_machine, &foreign],
    )?;
    drop(db);

    fixture.install()?;
    assert_registered(&fixture, local, &local_path, size)?;
    assert!(fixture.processor.state(foreign).is_none());
    assert!(
        !fixture
            .runtime
            .block_on(fixture.processor.flush(foreign))?
            .flushed
    );
    fixture.close()
}

#[test]
fn snapshot_refuses_transcripts_outside_provider_roots() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let valid = Uuid::new_v4();
    let outside = Uuid::new_v4();
    let symlink = Uuid::new_v4();
    let valid_path = fixture.transcript("allowed");
    let outside_path = fixture.project.path().join("outside.jsonl");
    let symlink_path = fixture.transcript("provider-link");
    let size = append_message(&valid_path, "allowed")?;
    append_message(&outside_path, "outside")?;
    std::os::unix::fs::symlink(&outside_path, &symlink_path)?;
    fixture.seed(valid, &valid_path)?;
    fixture.seed(outside, &outside_path)?;
    fixture.seed(symlink, &symlink_path)?;

    fixture.install()?;
    assert_registered(&fixture, valid, &valid_path, size)?;
    for refused in [outside, symlink] {
        assert!(
            fixture.processor.state(refused).is_none(),
            "registered {refused}"
        );
        assert!(
            !fixture
                .runtime
                .block_on(fixture.processor.flush(refused))?
                .flushed
        );
        assert_eq!(fixture.token_events(refused)?, 0);
    }
    fixture.close()
}

#[test]
fn snapshot_blocks_direct_passes_and_temporary_codex_registration() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let id = Uuid::new_v4();
    let path = fixture.transcript("direct");
    let size = append_message(&path, "direct")?;
    fixture.seed(id, &path)?;
    let processor = Arc::clone(&fixture.processor);
    fixture
        .runtime
        .block_on(processor.register(id, &path, "claude"))?;
    let codex = Uuid::new_v4();
    let root = fixture.home.path().join(".codex/sessions");
    std::fs::create_dir_all(&root)?;
    let rollout = root.join("rollout.jsonl");
    std::fs::write(&rollout, "")?;
    fixture.seed(codex, &rollout)?;
    fixture.seat(codex, &Cli::of(std::process::id())?, "codex")?;
    fixture.with_snapshot(async {
        let direct = processor.process(id, true).now_or_never();
        ensure!(
            !matches!(direct, Some(Ok(true))),
            "direct pass crossed the barrier"
        );
        let flush = processor.flush(id).now_or_never();
        ensure!(
            !matches!(flush, Some(Ok(result)) if result.flushed),
            "flush crossed the barrier"
        );
        let reconcile = processor.reconcile_codex_transcript(codex).now_or_never();
        ensure!(
            !matches!(reconcile, Some(Ok(result)) if result.flushed),
            "reconcile crossed the barrier"
        );
        ensure!(
            processor.state(codex).is_none(),
            "temporary registration crossed the barrier"
        );
        ensure!(
            processor.state(id).context("direct")?.byte_offset.is_none(),
            "early read"
        );
        Ok(())
    })?;
    fixture.flush(id)?;
    assert_eq!(
        processor.state(id).context("direct")?.byte_offset,
        Some(size)
    );
    assert_eq!(
        processor.state(codex).context("codex")?.transcript_path,
        rollout
    );
    fixture.close()
}

#[test]
fn snapshot_failure_never_publishes_a_pump() -> Result<()> {
    let (owner_unavailable, door_available, running) =
        snapshot_failure_state(RouteBackend::Native, true)?;
    assert!(owner_unavailable);
    assert!(!door_available);
    assert!(!running);
    Ok(())
}

#[test]
fn unavailable_snapshot_keeps_dormant_and_proxy_owners() -> Result<()> {
    for (backend, requested) in [(RouteBackend::Native, false), (RouteBackend::Proxy, true)] {
        let (owner_unavailable, door_available, running) =
            snapshot_failure_state(backend, requested)?;
        assert!(!owner_unavailable);
        assert!(door_available);
        assert!(!running);
    }
    Ok(())
}

fn snapshot_failure_state(backend: RouteBackend, requested: bool) -> Result<(bool, bool, bool)> {
    let Fixture {
        runtime,
        database,
        home: _home,
        project: _project,
        mut parts,
        served,
        processor,
        mirror,
        ..
    } = Fixture::new()?;
    connect_readwrite_without_grant(database.url())?
        .batch_execute("ALTER TABLE sessions RENAME TO unavailable_sessions")?;
    let native = processor_requested(&parts, backend, requested);
    runtime.block_on(publish_door(served, &mut parts, native));
    let owner_unavailable = matches!(
        parts.extensions.get::<ProcessorOwner>().as_deref(),
        Some(ProcessorOwner::Unavailable(_))
    );
    let ctx = FamilyContext::new(parts);
    let served = bind(&ctx);
    let running = processor.is_running();
    let door_available = served.is_some();
    runtime.block_on(shutdown(served));
    drop(ctx);
    drop(processor);
    runtime.block_on(mirror.close())?;
    database.teardown()?;
    Ok((owner_unavailable, door_available, running))
}

#[test]
fn revoked_fence_refuses_passes_before_they_read() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let id = Uuid::new_v4();
    let path = fixture.transcript("revoked");
    append_message(&path, "old")?;
    fixture.seed(id, &path)?;
    fixture.install()?;
    fixture.flush(id)?;
    let size = append_message(&path, "before-revocation")?;
    fixture.flush(id)?;
    assert_eq!(
        fixture
            .processor
            .state(id)
            .context("live fence")?
            .byte_offset,
        Some(size)
    );
    fixture
        .parts
        .serve_pool
        .as_ref()
        .context("pool")?
        .revoke_fence();
    append_message(&path, "after-revocation")?;
    let flush = fixture.runtime.block_on(fixture.processor.flush(id))?;
    assert!(!flush.flushed);
    assert!(
        fixture
            .processor
            .state(id)
            .is_none_or(|state| state.byte_offset == Some(size))
    );
    let late = Uuid::new_v4();
    let late_path = fixture.transcript("late");
    append_message(&late_path, "late")?;
    fixture.seed(late, &late_path)?;
    assert!(
        fixture
            .runtime
            .block_on(fixture.processor.register(late, &late_path, "claude"))
            .is_err()
    );
    assert!(fixture.processor.state(late).is_none());
    fixture.close()
}
