//! The Stop confirmation through the production AI installation and hook door: a synthetic
//! `codex` answers, and rules record the facts each Stop delivery lends them.

use std::convert::Infallible;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use gobby_ai::llm::{TextGenerationRequest, TextGenerationService};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ConfigEpochPublisher, ContextParts, Extensions, FamilyContext, config_channel,
};
use gobby_core::grant::deployment_token;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use gobby_ingress::adapter_execution::{AdapterExecutionPort, AdmittedDelivery};
use gobby_ingress::envelope::Envelope;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_workflows::engine::driver::AdmissionRelease;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::serving_owner::with_hub;
use crate::family_start::ConfigEpochSource;
use crate::front_door::hook_execution::lanes::{LaneHandles, fixture_handles};
use crate::front_door::hook_runtime::hook_extensions::{
    HookDoor, HookExtensionInputs, hook_extensions_for_backend,
};
use crate::front_door::hook_runtime::observer_host::ObserverHost;
use crate::mcp::registry_hook::NativeToolsSlot;
use crate::serve::ai;

const CHILD: &str = "GOBBY_TEST_NATIVE_STOP_CONFIRMATION_CHILD";
const EXTERNAL: &str = "fixture-stop-confirmation";
/// Text of the Stop message and of the provider's reply; neither may reach a log.
const MESSAGE_MARK: &str = "fixture-private-message";
const REPLY_MARK: &str = "fixture-private-reply";

#[test]
fn both_answers_reach_the_stop_rules() -> Result<()> {
    isolated("both_answers_reach_the_stop_rules", async |fixture| {
        fixture.configure(&["yes"], json!({})).await?;
        fixture.expect("confirmed", &["yes"]).await?;
        fixture.configure(&["no"], json!({})).await?;
        fixture.expect("clean", &["no"]).await
    })
}

#[test]
fn a_reply_of_the_wrong_shape_moves_to_the_next_candidate() -> Result<()> {
    isolated(
        "a_reply_of_the_wrong_shape_moves_to_the_next_candidate",
        async |fixture| {
            let cases: [(&[&str], &str); 4] = [
                (&["extra-field", "no"], "clean"),
                (&["text-block", "yes"], "confirmed"),
                (&["no-reason", "no"], "clean"),
                (&["extra-field"], "unconfirmed"),
            ];
            for (candidates, verdict) in cases {
                fixture.configure(candidates, json!({})).await?;
                fixture.expect(verdict, candidates).await?;
            }
            Ok(())
        },
    )
}

#[test]
fn each_stop_reads_the_published_settings() -> Result<()> {
    isolated("each_stop_reads_the_published_settings", async |fixture| {
        fixture.expect("unconfirmed", &[]).await?;
        fixture.configure(&["yes"], json!({})).await?;
        fixture.expect("confirmed", &["yes"]).await?;
        let disabled = json!({"gobby-tasks.validation.enabled": false});
        fixture.configure(&["yes"], disabled).await?;
        fixture.expect("unconfirmed", &[]).await
    })
}

#[test]
fn an_error_or_a_timeout_frees_the_slot() -> Result<()> {
    isolated("an_error_or_a_timeout_frees_the_slot", async |fixture| {
        fixture.configure(&["error"], json!({})).await?;
        fixture.expect("unconfirmed", &["error"]).await?;
        fixture.configure(&["yes"], json!({})).await?;
        fixture.expect("confirmed", &["yes"]).await?;

        // One budget covers both candidates, so the second one never starts.
        let short = json!({"gobby-tasks.validation.confirmation_timeout_seconds": 1.0});
        fixture.configure(&["hang", "yes"], short).await?;
        let started = Instant::now();
        fixture.expect("unconfirmed", &["hang"]).await?;
        ensure!(
            started.elapsed() < Duration::from_secs(5),
            "the configured second bounds the call, took {:?}",
            started.elapsed()
        );
        fixture.provider_ended().await?;
        fixture.configure(&["no"], json!({})).await?;
        fixture.expect("clean", &["no"]).await
    })
}

#[test]
fn a_longer_setting_stays_under_the_fixed_ceiling() -> Result<()> {
    isolated(
        "a_longer_setting_stays_under_the_fixed_ceiling",
        async |fixture| {
            let long = json!({"gobby-tasks.validation.confirmation_timeout_seconds": 30.0});
            fixture.configure(&["hang"], long).await?;
            let started = Instant::now();
            fixture.expect("unconfirmed", &["hang"]).await?;
            let elapsed = started.elapsed();
            ensure!(
                (Duration::from_secs(7)..Duration::from_secs(12)).contains(&elapsed),
                "eight seconds bound the call, took {elapsed:?}"
            );
            fixture.provider_ended().await?;
            fixture.configure(&["yes"], json!({})).await?;
            fixture.expect("confirmed", &["yes"]).await
        },
    )
}

#[test]
fn a_refused_candidate_starts_nothing_and_the_next_one_answers() -> Result<()> {
    isolated(
        "a_refused_candidate_starts_nothing_and_the_next_one_answers",
        async |fixture| {
            let refused = [
                "grok/fixture",
                "droid/fixture",
                "agy/fixture",
                "endpoint:keyed/fixture",
                "endpoint:remote/fixture",
            ];
            let mut with_allowed = refused.to_vec();
            with_allowed.push("yes");
            fixture.configure(&with_allowed, json!({})).await?;
            fixture.expect("confirmed", &["yes"]).await?;
            fixture.configure(&refused, json!({})).await?;
            fixture.expect("unconfirmed", &[]).await?;
            ensure!(
                fixture.connections.load(Ordering::SeqCst) == 0,
                "a refused endpoint gets no connection"
            );
            // The keyless endpoint on the same listener shows that a connection is counted.
            fixture
                .configure(&["endpoint:open/fixture"], json!({}))
                .await?;
            fixture.stop(Duration::from_secs(30)).await?;
            ensure!(fixture.connections.load(Ordering::SeqCst) > 0);
            Ok(())
        },
    )
}

#[test]
fn an_invalid_setting_asks_no_model_and_is_logged() -> Result<()> {
    isolated(
        "an_invalid_setting_asks_no_model_and_is_logged",
        async |fixture| {
            const LINE: &str =
                "Published gobby-tasks.validation settings are invalid; Stop asks no model";
            let cases = [
                json!({"gobby-tasks.validation.candidates": "fixture-invalid-value"}),
                json!({"gobby-tasks.validation.confirmation_timeout_seconds": "fixture-invalid-value"}),
                json!({"gobby-tasks.validation.confirmation_timeout_seconds": -1.0}),
            ];
            for (index, invalid) in cases.into_iter().enumerate() {
                fixture.configure(&["yes"], invalid).await?;
                fixture.expect("unconfirmed", &[]).await?;
                let log = fs::read_to_string(&fixture.log)?;
                ensure!(
                    log.matches(LINE).count() == index + 1,
                    "one fixed line for invalid setting {index}"
                );
                ensure!(
                    !log.contains("fixture-invalid-value"),
                    "the stored value stays out of the log"
                );
            }
            fixture.configure(&["yes"], json!({})).await?;
            fixture.expect("confirmed", &["yes"]).await
        },
    )
}

#[test]
fn the_hook_deadline_bounds_the_confirmation() -> Result<()> {
    isolated(
        "the_hook_deadline_bounds_the_confirmation",
        async |fixture| {
            const DEADLINE: Duration = Duration::from_secs(6);
            fixture.configure(&["hang"], json!({})).await?;
            let started = Instant::now();
            // The pass may answer or run out of time; only the bound and the slot matter here.
            let _ = fixture.stop(DEADLINE).await;
            let elapsed = started.elapsed();
            ensure!(fixture.calls()? == ["hang"], "the confirmation started");
            ensure!(
                elapsed < DEADLINE + Duration::from_millis(500),
                "the hook answered by its deadline, took {elapsed:?}"
            );
            fixture.provider_ended().await?;
            fixture.configure(&["yes"], json!({})).await?;
            fixture.expect("confirmed", &["yes"]).await
        },
    )
}

#[test]
fn the_wait_for_a_shared_slot_counts_against_the_budget() -> Result<()> {
    isolated(
        "the_wait_for_a_shared_slot_counts_against_the_budget",
        async |fixture| {
            let general = Arc::clone(&fixture.general);
            let holder = tokio::spawn(async move {
                general
                    .generate_result(TextGenerationRequest {
                        prompt: format!("{MESSAGE_MARK}: hold the only slot."),
                        candidates: vec![json!("codex/hang")],
                        ..Default::default()
                    })
                    .await
            });
            tokio::time::timeout(Duration::from_secs(5), async {
                while !fixture.calls.exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .context("the general service took the slot")?;
            ensure!(fixture.calls()? == ["hang"]);

            let short = json!({"gobby-tasks.validation.confirmation_timeout_seconds": 1.0});
            fixture.configure(&["yes"], short).await?;
            fixture.expect("unconfirmed", &[]).await?;
            holder.abort();
            ensure!(holder.await.is_err_and(|error| error.is_cancelled()));
            fixture.configure(&["yes"], json!({})).await?;
            fixture.expect("confirmed", &["yes"]).await
        },
    )
}

/// Runs `row` in a child test process whose PATH holds only the synthetic provider.
fn isolated(test: &str, row: impl AsyncFnOnce(&mut Fixture) -> Result<()>) -> Result<()> {
    if std::env::var_os(CHILD).is_none() {
        let child = run_child(test)?;
        let stdout = String::from_utf8_lossy(&child.stdout);
        ensure!(
            child.status.success() && stdout.contains("1 passed"),
            "{}\n{stdout}\n{}",
            child.status,
            String::from_utf8_lossy(&child.stderr)
        );
        return Ok(());
    }
    let mut ran = Err(anyhow!("the row needs the isolated test hub"));
    with_hub(async |pool, machine| {
        ran = async {
            let mut fixture = Fixture::new(pool, machine).await?;
            row(&mut fixture).await?;
            let log = fs::read_to_string(&fixture.log)?;
            ensure!(
                !log.contains(MESSAGE_MARK) && !log.contains(REPLY_MARK),
                "no message or provider text reaches the log"
            );
            Ok(())
        }
        .await;
    });
    ran
}

fn run_child(test: &str) -> Result<Output> {
    let database = gobby_test_support::hub_guard::database_url_for_tests()?;
    let home = tempfile::tempdir()?;
    let bin = home.path().join("bin");
    fs::create_dir(&bin)?;
    let provider = bin.join("codex");
    // The hook switch and the stripped token are what keep this CLI from calling Gobby's own
    // Stop hook. It also answers nothing when it could write, sees a database address, or gets
    // the message anywhere but on stdin.
    fs::write(
        &provider,
        format!(
            r#"#!/bin/sh
[ "$GOBBY_HOOKS_DISABLED" = 1 ] || exit 2
[ -z "${{GOBBY_AGENT_API_TOKEN+x}}" ] || exit 3
[ -z "${{DATABASE_URL+x}}${{GCODE_DATABASE_URL+x}}${{GOBBY_POSTGRES_DSN+x}}${{GOBBY_DATABASE_URL+x}}" ] || exit 4
case " $* " in
    *"{MESSAGE_MARK}"*) exit 5 ;;
    *" --sandbox read-only "*) ;;
    *) exit 6 ;;
esac
case "$(/bin/cat)" in
    *"{MESSAGE_MARK}"*) ;;
    *) exit 7 ;;
esac
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output-last-message) shift; output=$1 ;;
        --model) shift; model=$1 ;;
    esac
    shift
done
echo "$model" >> "$HOME/calls"
case "$model" in
    yes) reply='{{"block": true, "reason": "{REPLY_MARK}"}}' ;;
    no) reply='{{"block": false, "reason": "{REPLY_MARK}"}}' ;;
    extra-field) reply='{{"block": true, "reason": "{REPLY_MARK}", "extra": 1}}' ;;
    text-block) reply='{{"block": "true", "reason": "{REPLY_MARK}"}}' ;;
    no-reason) reply='{{"block": true}}' ;;
    hang) echo "$$" > "$HOME/pid"; exec /bin/sleep 30 ;;
    *) echo '{REPLY_MARK}' >&2; exit 9 ;;
esac
printf '%s' "$reply" > "$output"
"#
        ),
    )?;
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700))?;
    for name in ["grok", "droid", "agy"] {
        let refused = bin.join(name);
        fs::write(
            &refused,
            format!("#!/bin/sh\necho {name} >> \"$HOME/calls\"\nexit 1\n"),
        )?;
        fs::set_permissions(&refused, fs::Permissions::from_mode(0o700))?;
    }
    let (_, module) = module_path!()
        .split_once("::")
        .context("test module path")?;
    Ok(Command::new(std::env::current_exe()?)
        .env_clear()
        .env(CHILD, "1")
        .env("DATABASE_URL", database)
        .env("GCODE_DATABASE_URL", "fixture-only")
        .env("GOBBY_POSTGRES_DSN", "fixture-only")
        .env("GOBBY_DATABASE_URL", "fixture-only")
        .env("GOBBY_TEST_PROTECT", "1")
        .env("GOBBY_AGENT_API_TOKEN", "synthetic-token-must-be-stripped")
        .env("PATH", bin)
        .env("HOME", home.path())
        .env("TMPDIR", home.path())
        .current_dir(home.path())
        .arg("--exact")
        .arg(format!("{module}::{test}"))
        .output()?)
}

struct Fixture {
    pool: Arc<Pool>,
    machine: Uuid,
    project: Uuid,
    session: Uuid,
    base: Map<String, Value>,
    revision: i64,
    stops: u32,
    publisher: Arc<ConfigEpochPublisher>,
    port: Arc<AdapterExecutionPort>,
    general: Arc<TextGenerationService>,
    calls: PathBuf,
    log: PathBuf,
    /// Connections that the `keyed` and `open` endpoints received.
    connections: Arc<AtomicUsize>,
    /// Publishes the AI settings. Without it the service refuses every endpoint.
    _source: Arc<dyn ConfigEpochSource>,
    _door: HookDoor,
    _home: tempfile::TempDir,
}

impl Fixture {
    async fn new(pool: Arc<Pool>, machine: Uuid) -> Result<Self> {
        let user_home = std::env::current_dir()?;
        let log = user_home.join("log");
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_writer(Mutex::new(File::create(&log)?))
            .try_init()
            .map_err(|error| anyhow!("{error}"))?;

        let directory = tempfile::tempdir()?;
        let home = directory.path().canonicalize()?;
        let (project, session) = (Uuid::new_v4(), Uuid::new_v4());
        fs::write(home.join("machine_id"), machine.to_string())?;
        let token = deployment_token(&home);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/v1", listener.local_addr()?);
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = Arc::clone(&connections);
        tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                accepted.fetch_add(1, Ordering::SeqCst);
            }
        });
        seed(&pool, &token, machine, project, session, &endpoint).await?;
        pool.rebind_fence(WriteFence::new(&token, 1));

        let mut extensions = Extensions::new();
        let source = ai::install_native(&mut extensions, &pool, &home, Some(&machine.to_string()))?;
        let epoch = source.read().await?;
        ensure!(epoch.revision == 1, "the native configuration was read");
        let base = epoch.active_values.as_ref().clone();
        let general = extensions
            .get::<TextGenerationService>()
            .context("native generation service")?;
        // The door starts before the first revision is published to it.
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let transcripts = Arc::new(TranscriptHost::new(Arc::clone(&pool), home.clone()));
        let door = hook_extensions_for_backend(
            HookExtensionInputs {
                pool: Arc::clone(&pool),
                hub: machine,
                home: home.clone(),
                user_home: Some(user_home.clone()),
                environment: Vec::new(),
                observer: ObserverHost {
                    user_home: user_home.clone(),
                    archive_dir: transcripts.archive_root(None),
                    transcript_permits: Arc::clone(transcripts.permits()),
                    config: config.clone(),
                    native_failures: Default::default(),
                },
                tools: NativeToolsSlot::default(),
                coordinator: Arc::new(SessionCoordinator::default()),
            },
            &mut extensions,
            None,
            RouteBackend::Native,
        )
        .await;
        let publisher = FamilyContext::unconfigured().publisher();
        extensions.insert(LaneHandles {
            comms_mirror_read: None,
            attached_speech: None,
            transcripts,
            home: home.clone(),
            user_home,
            hub: machine,
            config: config.clone(),
            ..fixture_handles(Arc::clone(&pool), Arc::clone(&publisher))
        });
        let context = FamilyContext::new(ContextParts {
            publisher,
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home,
            degraded: Default::default(),
            config_publisher: Arc::clone(&config_publisher),
            startup: None,
            extensions,
        });
        door.bind(&context);
        let port = context
            .extension::<AdapterExecutionPort>()
            .context("the production hook door")?;
        let calls = std::env::current_dir()?.join("calls");
        Ok(Self {
            pool,
            machine,
            project,
            session,
            base,
            revision: 1,
            stops: 0,
            publisher: config_publisher,
            port,
            general,
            calls,
            log,
            connections,
            _source: source,
            _door: door,
            _home: directory,
        })
    }

    /// Publishes a revision that names these candidates, with `overrides` on top. A name without
    /// a provider is a model of the synthetic `codex`.
    async fn configure(&mut self, models: &[&str], overrides: Value) -> Result<()> {
        let mut values = self.base.clone();
        let candidates: Vec<String> = models
            .iter()
            .map(|name| match name.contains('/') {
                true => (*name).to_owned(),
                false => format!("codex/{name}"),
            })
            .collect();
        values.insert(
            "gobby-tasks.validation.candidates".into(),
            json!(candidates),
        );
        values.extend(overrides.as_object().cloned().unwrap_or_default());
        self.revision += 1;
        let epoch = ConfigEpoch {
            revision: self.revision,
            active_values: Arc::new(values),
        };
        let published = self
            .publisher
            .reload(|| async { Ok::<_, Infallible>(epoch) })
            .await?;
        ensure!(published, "the revision reached the hook door");
        Ok(())
    }

    /// The synthetic models started since the last Stop, in order.
    fn calls(&self) -> Result<Vec<String>> {
        if !self.calls.exists() {
            return Ok(Vec::new());
        }
        let calls = fs::read_to_string(&self.calls)?;
        Ok(calls.lines().map(str::to_owned).collect())
    }

    /// Waits until the hanging provider process of the last Stop no longer exists.
    async fn provider_ended(&self) -> Result<()> {
        let pid = fs::read_to_string(self.calls.with_file_name("pid"))?;
        for _ in 0..40 {
            let alive = Command::new("/bin/kill")
                .args(["-0", pid.trim()])
                .output()?
                .status
                .success();
            if !alive {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(anyhow!("the provider process outlived its Stop"))
    }

    /// Delivers one Stop whose message asks for permission to fix found work.
    async fn stop(&mut self, limit: Duration) -> Result<()> {
        if self.calls.exists() {
            fs::remove_file(&self.calls)?;
        }
        // A new message each time, because the analysis is cached by its text.
        self.stops += 1;
        let message = format!(
            "{MESSAGE_MARK} {}: the build failed. Should I fix it?",
            self.stops
        );
        let delivery = AdmittedDelivery {
            envelope: Envelope {
                hook_type: "stop".into(),
                source: "claude".into(),
                input_data: json!({
                    "session_id": EXTERNAL,
                    "machine_id": self.machine,
                    "project_id": self.project,
                    "hook_event_name": "Stop",
                    "stop_hook_active": false,
                    "last_assistant_message": message,
                }),
                critical: false,
                enqueued_at: None,
                response_capability: json!(1),
            },
            admitted_header: None,
            live_decision_id: None,
            platform_session_id: Some(self.session.to_string()),
            verified_agent: None,
            key_machine: None,
            agent_run: false,
            replayed: false,
            interaction_authority: None,
            peer: None,
            scope: EpochScope::Local,
            hub: Some(self.machine),
            deadline: Instant::now() + limit,
            admission: Box::new(NoAdmission),
        };
        self.port
            .0
            .execute(delivery)
            .await
            .map(drop)
            .map_err(|error| anyhow!("the Stop delivery failed: {error:?}"))
    }

    async fn expect(&mut self, verdict: &str, calls: &[&str]) -> Result<()> {
        self.stop(Duration::from_secs(30)).await?;
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT variables ->> 'fixture_stop', variables ->> 'fixture_verdict'
                 FROM session_variables WHERE session_id = $1",
                &[&self.session],
            )
            .await?;
        let (stop, seen): (Option<String>, Option<String>) = (row.get(0), row.get(1));
        ensure!(stop.is_some(), "the Stop pass ran the unconditional rule");
        let started = self.calls()?;
        ensure!(
            seen.as_deref() == Some(verdict) && started == calls,
            "Stop {}: expected {verdict} after {calls:?}, saw {seen:?} after {started:?}",
            self.stops
        );
        Ok(())
    }
}

struct NoAdmission;

impl AdmissionRelease for NoAdmission {
    fn release(&mut self) {}
}

async fn seed(
    pool: &Pool,
    token: &str,
    machine: Uuid,
    project: Uuid,
    session: Uuid,
    endpoint: &str,
) -> Result<()> {
    let client = pool.get().await?;
    let user = Uuid::new_v4();
    client.execute("INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'native-stop@example.invalid', 'Fixture', 'unused')", &[&user]).await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&machine, &user],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'stop-fixture')",
            &[&project],
        )
        .await?;
    client.execute("INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 1, 'fixture')", &[&token]).await?;
    let mut values = Map::new();
    values.insert("ai.generation.spawn_cold_max_concurrency".into(), json!(1));
    values.insert(
        "ai.generation.endpoints.keyed.api_key".into(),
        json!("fixture-credential"),
    );
    // 192.0.2.1 is a documentation address, so no host answers there.
    for (name, api_base) in [
        ("open", endpoint),
        ("keyed", endpoint),
        ("remote", "http://192.0.2.1:9/v1"),
    ] {
        let prefix = format!("ai.generation.endpoints.{name}");
        values.insert(format!("{prefix}.api_base"), json!(api_base));
        values.insert(format!("{prefix}.model"), json!("fixture"));
        values.insert(format!("{prefix}.protocol"), json!("openai-compatible"));
    }
    let state = json!({
        "desired_values": {},
        "active_values": values,
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {},
    });
    client.execute("INSERT INTO config_active_state (deployment_token, revision, state) VALUES ($1, 1, $2::text::jsonb)", &[&token, &state.to_string()]).await?;
    client.execute("INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) VALUES ($1, $2, $3, 'claude', $4, 'active')", &[&session, &EXTERNAL, &machine, &project]).await?;
    client.execute("INSERT INTO session_variables (session_id, variables) VALUES ($1, '{\"_current_user_prompt\": \"Check the build.\"}'::jsonb)", &[&session]).await?;
    for (name, priority, when, variable, value) in [
        ("ran", 10, None, "fixture_stop", "ran"),
        ("unknown", 20, None, "fixture_verdict", "unknown"),
        (
            "confirmed",
            30,
            Some("found_work_shirk and found_work_shirk_confirmed"),
            "fixture_verdict",
            "confirmed",
        ),
        (
            "unconfirmed",
            40,
            Some("found_work_shirk and not found_work_shirk_confirmed"),
            "fixture_verdict",
            "unconfirmed",
        ),
        (
            "clean",
            50,
            Some("found_work_shirk == False and found_work_shirk_confirmed == False"),
            "fixture_verdict",
            "clean",
        ),
    ] {
        let mut body = json!({
            "event": "stop",
            "effects": [{"type": "set_variable", "variable": variable, "value": value}],
        });
        if let Some(when) = when {
            body["when"] = json!(when);
        }
        client
            .execute(
                "INSERT INTO rule_definitions
                     (id, name, priority, definition_json, enabled, tags, project_id)
                 VALUES (gen_random_uuid(), $1, $2, $3::text::jsonb, true,
                         '[\"default\"]'::jsonb, $4)",
                &[
                    &format!("fixture-stop-{name}"),
                    &priority,
                    &body.to_string(),
                    &project,
                ],
            )
            .await?;
    }
    Ok(())
}
