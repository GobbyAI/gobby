use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::{TextGenerationRequest, TextGenerationResult, TextGenerationService};
use gobby_core::child::fake::Record;
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::sync::watch;

const PROMPT: &str = "Describe the synthetic fixture.";
const ANSWER: &str = "The synthetic fixture is ready.";

// Python: src/gobby/ai/_text_generation_helpers.py:208-226.
fn composed_prompt() -> String {
    format!(
        "Non-interactive one-shot request: answer directly from the information \
         in this prompt. Do not use tools, run commands, read or write files, or \
         explore the workspace; any tool request will be denied. Do not narrate \
         plans or actions. Reply with only the requested output.\n\n{PROMPT}"
    )
}

struct FakeHost {
    provider: &'static str,
    path: PathBuf,
}

impl AiHost for FakeHost {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        unreachable!("CLI fixture does not use HTTP")
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        Box::pin(async {
            Ok(CommandOutput {
                code: Some(0),
                stdout: "1.99.0\n".into(),
                stderr: String::new(),
            })
        })
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        (name == self.provider).then(|| self.path.clone())
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

struct NoSecrets;

impl SecretSource for NoSecrets {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        unreachable!("synthetic CLI fixture")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

struct Fixture {
    dir: TempDir,
    service: TextGenerationService,
}

impl Fixture {
    fn new(provider: &'static str, script: &str) -> Self {
        Self::with_values(provider, script, json!({}))
    }

    /// A fixture whose active configuration holds `active_values`.
    fn with_values(provider: &'static str, script: &str, active_values: Value) -> Self {
        let driver = PathBuf::from(std::env::var_os("GOBBY_TEST_FAKE_CHILD").expect(
            "GOBBY_TEST_FAKE_CHILD names the fake_child_driver test binary; cargo nextest sets it",
        ));
        let dir = tempfile::Builder::new()
            .prefix("gai-cli-fixture-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("fixture directory");
        let path = dir.path().join(provider);
        fs::copy(driver, &path).expect("copy fake provider driver");
        fs::write(dir.path().join(".fake-child-script"), script).expect("fixture script");
        let document = serde_json::from_value(json!({
            "desired_values": {},
            "active_values": active_values,
            "desired_overrides": {},
            "pending_restart_keys": [],
            "failed_live_keys": {},
            "desired_bindings": {},
            "active_bindings": {},
        }))
        .expect("fixture config document");
        let config = Arc::new(
            AiConfigSnapshot::from_active(
                ActiveState {
                    revision: 1,
                    document,
                },
                "cli-fixture",
            )
            .expect("fixture config snapshot"),
        );
        let (_, config) = watch::channel(Some(config));
        let state = AiState::new(
            config,
            Arc::new(NoSecrets),
            Arc::new(FakeHost { provider, path }),
        );
        Self {
            dir,
            service: TextGenerationService::new(state),
        }
    }

    async fn generate(&self, provider: &str, model: &str, usage: Option<Map<String, Value>>) {
        self.generate_with_images(provider, model, usage, None)
            .await;
    }

    async fn generate_with_images(
        &self,
        provider: &str,
        model: &str,
        usage: Option<Map<String, Value>>,
        images: Option<Vec<String>>,
    ) {
        let result = self
            .service
            .generate_result(TextGenerationRequest {
                provider: Some(provider.into()),
                model: Some(model.into()),
                prompt: PROMPT.into(),
                images,
                ..Default::default()
            })
            .await;
        let Ok(result) = result else {
            panic!("ordinary synthetic CLI generation should succeed");
        };
        assert_eq!(
            result,
            TextGenerationResult {
                text: ANSWER.into(),
                provider: provider.into(),
                model: Some(model.into()),
                usage,
                applied_reasoning_effort: None,
            }
        );
    }

    fn record(&self) -> Record {
        Record::read(self.dir.path(), 1).expect("synthetic fake provider call")
    }
}

// Project only ordinary generation options and the synthetic positional prompt.
fn assert_ordinary_args(record: &Record, expected: &[&str]) {
    let mut actual = Vec::new();
    let mut args = record.argv.iter().skip(1);
    while let Some(arg) = args.next() {
        let Some(arg) = arg.to_str() else { continue };
        match arg {
            "--model" | "--output-format" | "--input-format" | "--single" | "--print" => {
                actual.push(arg);
                actual.push(
                    args.next()
                        .and_then(|v| v.to_str())
                        .expect("ordinary option value"),
                );
            }
            "--output-last-message" | "--prompt-file" => {
                actual.push(arg);
                let path = args.next().expect("last message filename");
                actual.push(
                    Path::new(path)
                        .file_name()
                        .and_then(|v| v.to_str())
                        .expect("last message basename"),
                );
            }
            "exec" | "-" => actual.push(arg),
            arg if arg.contains(PROMPT) => actual.push(arg),
            _ => {}
        }
    }
    assert!(
        actual == expected,
        "ordinary CLI argument projection differs"
    );
}
