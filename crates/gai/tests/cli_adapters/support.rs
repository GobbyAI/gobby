use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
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
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::watch;

const PROMPT: &str = "Describe the synthetic fixture.";
const ANSWER: &str = "The synthetic fixture is ready.";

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
            "active_values": {},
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

    async fn generate(&self, provider: &str, model: &str) -> TextGenerationResult {
        let result = self
            .service
            .generate_result(TextGenerationRequest {
                provider: Some(provider.into()),
                model: Some(model.into()),
                prompt: PROMPT.into(),
                ..Default::default()
            })
            .await;
        let Ok(result) = result else {
            panic!("ordinary synthetic CLI generation should succeed");
        };
        assert_eq!(result.text, ANSWER);
        assert_eq!(result.provider, provider);
        assert_eq!(result.model.as_deref(), Some(model));
        result
    }

    fn record(&self) -> Record {
        Record::read(self.dir.path(), 1).expect("synthetic fake provider call")
    }
}

fn has_option(record: &Record, name: &str, value: &str) -> bool {
    record
        .argv
        .windows(2)
        .any(|pair| pair[0] == name && pair[1] == value)
}

fn has_prompt(record: &Record) -> bool {
    record
        .argv
        .iter()
        .any(|arg| arg.to_str().is_some_and(|arg| arg.contains(PROMPT)))
}
