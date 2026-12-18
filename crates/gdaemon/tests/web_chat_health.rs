use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_ai::AiState;
use gobby_ai::config::SecretSource;
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::providers::health::{ProviderHealth, WebChatHealth};
use gobby_ai::providers::version_gate;
use gobby_chat::runtime_health::{ManagedBackend, ProviderHealthState};
use gobby_core::route_family::BoxFut;
use gobby_daemon::web_chat_health::WebChatHealthAdapter;
use gobby_runtime::secrets::SecretError;

/// A synthetic AI host: the binaries on `PATH` and the Antigravity version output.
#[derive(Default)]
struct Host {
    on_path: Mutex<Vec<(&'static str, PathBuf)>>,
}

impl AiHost for Host {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        panic!("web chat health must not send a request")
    }

    fn run(&self, argv: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        assert_eq!(
            argv.get(1),
            Some(&"--version"),
            "only the version probe runs"
        );
        Box::pin(async {
            Ok(CommandOutput {
                code: Some(0),
                stdout: format!("agy {}\n", version_gate::REQUIRED_VERSION),
                stderr: String::new(),
            })
        })
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        let on_path = self.on_path.lock().expect("path fixture");
        on_path
            .iter()
            .find(|(binary, _)| *binary == name)
            .map(|(_, path)| path.clone())
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

struct NoSecrets;

impl SecretSource for NoSecrets {
    fn open_sealed<'a>(
        &'a self,
        _token: &'a str,
        _aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("web chat health reads no sealed value")
    }

    fn secret<'a>(&'a self, _name: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("web chat health reads no secret")
    }
}

fn adapter(host: Arc<Host>) -> (WebChatHealthAdapter, Arc<ProviderHealthState>, Arc<AiState>) {
    let (_, config) = tokio::sync::watch::channel(None);
    let ai = AiState::new(config, Arc::new(NoSecrets), host);
    let runtime = Arc::new(ProviderHealthState::default());
    let adapter = WebChatHealthAdapter::new(Arc::clone(&runtime), Arc::clone(&ai));
    (adapter, runtime, ai)
}

fn health(available: bool, startup_error: Option<&str>) -> ProviderHealth {
    ProviderHealth {
        available,
        startup_error: startup_error.map(str::to_owned),
    }
}

#[test]
fn the_adapter_passes_latched_runtime_health_through() {
    let (adapter, runtime, _) = adapter(Arc::default());
    assert_eq!(
        adapter.health("codex"),
        health(false, Some("Codex app-server client not configured")),
    );
    runtime.started(ManagedBackend::Codex, true);
    runtime.started(ManagedBackend::Droid, false);
    assert_eq!(adapter.health("codex"), health(true, None));
    assert_eq!(
        adapter.health("droid"),
        health(false, Some("droid CLI not found in PATH")),
    );
    assert_eq!(
        adapter.health("synthetic-provider"),
        health(false, Some("unknown"))
    );
}

#[test]
fn the_adapter_reads_claude_through_the_ai_host_path() {
    let host = Arc::new(Host::default());
    let (adapter, _, _) = adapter(Arc::clone(&host));
    assert_eq!(
        adapter.health("claude"),
        health(false, Some("claude CLI not found in PATH")),
    );
    host.on_path
        .lock()
        .expect("path fixture")
        .push(("claude", PathBuf::from("/synthetic/bin/claude")));
    assert_eq!(adapter.health("claude"), health(true, None));
}

#[tokio::test]
async fn the_adapter_applies_the_published_agy_version_gate() {
    let binary = tempfile::NamedTempFile::new().expect("synthetic agy binary");
    let host = Arc::new(Host::default());
    host.on_path
        .lock()
        .expect("path fixture")
        .push(("agy", binary.path().to_path_buf()));
    let (adapter, runtime, ai) = adapter(host);
    runtime.started(ManagedBackend::Agy, true);
    assert_eq!(
        adapter.health("agy"),
        health(false, Some(version_gate::UNPUBLISHED_REASON)),
    );
    version_gate::publish(&ai).await;
    assert_eq!(adapter.health("agy"), health(true, None));
}
