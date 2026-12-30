use std::io::{self, Write};
use std::os::unix::fs::symlink;
use std::process::Command;
use std::sync::Mutex;

use anyhow::ensure;
use gobby_ai::config::AiConfigSnapshot;
use gobby_core::family::ConfigEpoch;
use gobby_runtime::config::ActiveState;

use super::*;

const OMITTED: &str = "tests/test_widget_hidden.py";
const PRIVATE_CONTENT: &str = "omitted_fixture_payload";

#[derive(Clone, Default)]
struct TraceBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for TraceBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("trace capture").write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Provider(Mutex<Vec<Value>>);

impl AiHost for Provider {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            self.0
                .lock()
                .expect("provider requests")
                .push(serde_json::from_slice(&request.body).expect("request JSON"));
            Ok(HostResponse {
                status: axum::http::StatusCode::BAD_REQUEST,
                headers: Default::default(),
                body: axum::body::Bytes::from_static(
                    br#"{"error":{"message":"synthetic provider refusal"}}"#,
                ),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("repository verification commands are prompt text")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

fn init_sources(root: &Path) -> Result<()> {
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("tests"))?;
    fs::write(root.join("src/widget.rs"), "included_main_source")?;
    fs::write(root.join("tests/test_widget.py"), "included_related_test")?;
    fs::write(root.join(OMITTED), "tracked placeholder")?;
    fs::write(root.join("private-fixture.txt"), PRIVATE_CONTENT)?;
    for args in [
        &["init", "--quiet"][..],
        &[
            "add",
            "--",
            "src/widget.rs",
            "tests/test_widget.py",
            OMITTED,
        ],
    ] {
        let result = Command::new("git")
            .current_dir(root)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .output()?;
        ensure!(result.status.success(), "fixture Git command failed");
    }
    fs::remove_file(root.join(OMITTED))?;
    symlink("../private-fixture.txt", root.join(OMITTED))?;
    fs::write(
        root.join(".gobby/project.json"),
        json!({"id": PROJECT, "verification": {"unit_tests": "touch verification-ran"}})
            .to_string(),
    )?;
    Ok(())
}

#[test]
fn model_expansion_collects_guarded_context_before_provider_access() -> Result<()> {
    let fixture = fixture();
    let dir = tempfile::tempdir()?;
    seed_checkout(&fixture, dir.path())?;
    init_sources(dir.path())?;
    fixture.query(
        "UPDATE tasks SET title = 'Improve widget', description = 'Review `src/widget.rs`' WHERE id = $1",
        &[&ROOT],
    );
    fixture.query(
        "INSERT INTO prompts (id, name, content, scope, project_id)
         VALUES (gen_random_uuid(), 'fixture/expansion-user', $1, 'project', $3),
                (gen_random_uuid(), 'fixture/expansion-system', $2, 'project', $3)",
        &[
            &"{{ title }}: {{ description }}\n{{ context_str }}",
            &"Synthetic expansion fixture",
            &PROJECT,
        ],
    );
    let active_values = json!({
        "ai.generation.endpoints.context-fixture.api_base": "http://127.0.0.1:9/v1",
        "ai.generation.endpoints.context-fixture.model": "fixture-model",
        "ai.generation.endpoints.context-fixture.protocol": "openai-compatible",
        "gobby-tasks.expansion.prompt_path": "fixture/expansion-user",
        "gobby-tasks.expansion.system_prompt_path": "fixture/expansion-system",
        "gobby-tasks.expansion.candidates": ["endpoint:context-fixture/fixture-model"],
        "gobby-tasks.expansion.repository_context_file_max_bytes": 1024,
        "gobby-tasks.expansion.repository_context_total_max_bytes": 8192,
        "verification_defaults.unit_tests": "touch default-verification-ran",
    });
    let document = serde_json::from_value(json!({
        "active_values": active_values,
        "active_bindings": {},
        "desired_values": {},
        "desired_bindings": {},
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
    }))?;
    let config = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 1,
            document,
        },
        "expansion-fixture",
    )
    .expect("valid fixture model configuration");
    let (_, config) = watch::channel(Some(Arc::new(config)));
    let provider = Arc::new(Provider::default());
    let generation =
        TextGenerationService::new(AiState::new(config, Arc::new(NoProvider), provider.clone()));
    let context = FamilyContext::unconfigured();
    let config = context.config_publisher();
    let pool = pool(&fixture);
    let waiter = Arc::new(CompletionWaiter::default());
    let wake = Arc::new(DeclineWake::default());
    let mailbox = Mailbox::new(Arc::clone(&pool), wake);
    let compiler = ExpansionCompiler::new(
        Arc::clone(&pool),
        Arc::new(generation),
        config.clone(),
        MACHINE,
    );
    let runtime = ExpansionRuntime::new(
        Arc::clone(&pool),
        compiler,
        Arc::clone(&waiter),
        Arc::new(mailbox),
    );
    let reads = CompletionReads::native(pool);
    let trace = TraceBuffer::default();
    let writer = trace.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let live = fixture.run(async {
        config
            .reload(|| async {
                Ok::<_, anyhow::Error>(ConfigEpoch {
                    revision: 1,
                    active_values: Arc::new(
                        active_values.as_object().expect("active values").clone(),
                    ),
                })
            })
            .await?;
        let run = runtime.start(FIRST, start_request(None, false)).await?;
        ensure!(
            run.options
                .as_ref()
                .and_then(|options| options.get("repository_checkout"))
                .is_some(),
            "no guarded repository checkout was pinned at admission"
        );
        waiter
            .wait(run.id, Some(Duration::from_secs(10)), &reads)
            .await
            .map_err(|error| anyhow::anyhow!("guarded context fixture did not settle: {error:?}"))
    })?;
    let captured = trace.0.lock().expect("trace capture");
    let log = std::str::from_utf8(&captured)?;
    let collected = log.contains("Guarded repository context collected");
    let requests = provider.0.lock().expect("provider requests");
    let first = requests.first().with_context(|| {
        format!(
            "no provider request received (context collected: {collected}, status: {}, error: {})",
            live["status"], live["error"]
        )
    })?;
    let messages = first["messages"].to_string();
    assert!(messages.contains("included_main_source"));
    assert!(messages.contains("included_related_test"));
    assert!(messages.contains("1 unreadable"));
    assert!(messages.contains("touch verification-ran"));
    assert!(!messages.contains("default-verification-ran"));
    assert!(collected);
    assert!(log.contains("omitted_files=1"));
    for forbidden in [OMITTED, PRIVATE_CONTENT] {
        assert!(!messages.contains(forbidden));
        assert!(!live.to_string().contains(forbidden));
        assert!(!log.contains(forbidden));
    }
    assert!(!dir.path().join("verification-ran").exists());
    assert!(!dir.path().join("default-verification-ran").exists());
    Ok(())
}
