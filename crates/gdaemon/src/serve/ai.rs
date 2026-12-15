//! The shared AI state slot for a daemon that owns a serve pool.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_core::family::{ConfigEpoch, Extensions};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use tokio::sync::watch;

use crate::family_start::{ActiveConfigSource, ConfigEpochSource};

pub(super) fn install(
    extensions: &mut Extensions,
    pool: &Arc<Pool>,
    home: &Path,
) -> Arc<dyn ConfigEpochSource> {
    let (snapshots, config) = watch::channel(None);
    let dormant = Arc::new(DormantAiHost);
    extensions.insert(AiState::new(config, dormant.clone(), dormant));
    Arc::new(ServeConfigSource {
        active: ActiveConfigSource {
            pool: Arc::clone(pool),
            token: gobby_core::grant::deployment_token(home),
        },
        snapshots,
        invalid: AtomicBool::new(false),
    })
}

struct ServeConfigSource {
    active: ActiveConfigSource,
    snapshots: watch::Sender<Option<Arc<AiConfigSnapshot>>>,
    invalid: AtomicBool,
}

impl ConfigEpochSource for ServeConfigSource {
    fn read(&self) -> BoxFut<'_, anyhow::Result<ConfigEpoch>> {
        Box::pin(async move {
            Ok(publish_ai_config(
                self.active.load().await?,
                &self.active.token,
                &self.snapshots,
                &self.invalid,
            ))
        })
    }
}

fn publish_ai_config(
    active: Option<ActiveState>,
    token: &str,
    snapshots: &watch::Sender<Option<Arc<AiConfigSnapshot>>>,
    invalid: &AtomicBool,
) -> ConfigEpoch {
    let Some(active) = active else {
        invalid.store(false, Ordering::Relaxed);
        snapshots.send_replace(None);
        return ConfigEpoch::unpublished();
    };
    let epoch = ConfigEpoch {
        revision: active.revision,
        active_values: Arc::new(active.document.active_values.clone()),
    };
    let snapshot = match AiConfigSnapshot::from_active(active, token) {
        Ok(snapshot) => {
            invalid.store(false, Ordering::Relaxed);
            Some(Arc::new(snapshot))
        }
        Err(_) => {
            if invalid.swap(true, Ordering::Relaxed) {
                tracing::debug!(
                    revision = epoch.revision,
                    "active AI configuration is invalid"
                );
            } else {
                tracing::warn!(
                    revision = epoch.revision,
                    "active AI configuration is invalid"
                );
            }
            None
        }
    };
    snapshots.send_replace(snapshot);
    epoch
}

// Native activation also requires a separately reviewed effect-capable host.
struct DormantAiHost;

impl AiHost for DormantAiHost {
    fn send(&self, _request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async { Err(TransportError::Other("AI HTTP transport is dormant".into())) })
    }

    fn run(
        &self,
        _argv: &[&str],
        _timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        Box::pin(async { Err(CommandError::Other("AI process host is dormant".into())) })
    }

    fn which(&self, _name: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _high: f64) -> f64 {
        low
    }
}

impl SecretSource for DormantAiHost {
    fn open_sealed<'a>(
        &'a self,
        _token: &'a str,
        _aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        Box::pin(async { Err(SecretError::Unavailable) })
    }

    fn secret<'a>(&'a self, _name: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Err(SecretError::Unavailable) })
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, Request};
    use gobby_ai::host::HostTimeouts;
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::family::{ContextParts, FamilyContext, config_channel};
    use serde_json::{Value, json};

    use super::*;
    use crate::front_door::registry::{FAMILIES, activation_plan};

    #[tokio::test]
    async fn serve_context_exposes_shared_ai_without_claiming_generation() {
        let home = tempfile::tempdir().expect("temporary daemon home");
        let pool = Arc::new(
            crate::native_pools::build_serve("postgresql://test@127.0.0.1:9/gobby")
                .expect("unopened serve pool"),
        );
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let mut extensions = Extensions::new();
        let _source = install(&mut extensions, &pool, home.path());
        let ctx = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool),
            config,
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });

        let ai = ctx
            .extension::<Arc<AiState>>()
            .expect("the serve context exposes shared AI state");
        let second = ctx
            .extension::<Arc<AiState>>()
            .expect("another consumer sees the same state");
        assert!(Arc::ptr_eq(ai.as_ref(), second.as_ref()));
        assert!(ai.config().is_none(), "config starts unpublished");
        let timeout = Duration::from_secs(1);
        let http = ai
            .host()
            .send(HostRequest {
                method: Method::POST,
                url: "http://127.0.0.1:9/synthetic".into(),
                headers: Default::default(),
                body: Default::default(),
                timeouts: HostTimeouts {
                    connect: timeout,
                    read: timeout,
                },
            })
            .await;
        assert!(
            matches!(http, Err(TransportError::Other(message)) if message == "AI HTTP transport is dormant")
        );
        let command = ai.host().run(&["synthetic-program"], timeout).await;
        assert!(
            matches!(command, Err(CommandError::Other(message)) if message == "AI process host is dormant")
        );
        assert!(matches!(
            ai.secrets().secret("synthetic").await,
            Err(SecretError::Unavailable)
        ));

        let plan = activation_plan(FAMILIES, &Default::default());
        let ai = plan
            .iter()
            .find(|entry| entry.family.name() == "ai")
            .expect("the dormant family is registered");
        assert_eq!(ai.backend, RouteBackend::Proxy);
        let (request, _) = Request::post("/api/llm/generate")
            .body(())
            .expect("synthetic generation request")
            .into_parts();
        assert!(!ai.family.claims(&request));
    }

    #[test]
    fn ai_config_rejection_preserves_the_general_epoch_and_clears_the_snapshot() {
        let (snapshots, config) = watch::channel(None);
        let rejected = AtomicBool::new(false);
        let valid = json!({"ai.embeddings.model": "synthetic-embed", "ai.embeddings.dim": 2});
        let epoch = publish_ai_config(
            Some(active_state(1, valid)),
            "fixture",
            &snapshots,
            &rejected,
        );
        assert_eq!(epoch.revision, 1);
        assert_eq!(config.borrow().as_ref().map(|s| s.revision()), Some(1));

        let invalid = json!({"ai.embeddings.dim": "invalid", "test.value": true});
        let epoch = publish_ai_config(
            Some(active_state(2, invalid)),
            "fixture",
            &snapshots,
            &rejected,
        );
        assert_eq!(epoch.revision, 2);
        assert_eq!(epoch.active_values.get("test.value"), Some(&json!(true)));
        assert!(config.borrow().is_none());
        assert!(rejected.load(Ordering::Relaxed));

        let epoch = publish_ai_config(None, "fixture", &snapshots, &rejected);
        assert_eq!(epoch, ConfigEpoch::unpublished());
        assert!(!rejected.load(Ordering::Relaxed));
    }

    fn active_state(revision: i64, values: Value) -> ActiveState {
        ActiveState {
            revision,
            document: serde_json::from_value(json!({
                "desired_values": {},
                "active_values": values,
                "desired_overrides": {},
                "pending_restart_keys": [],
                "failed_live_keys": {},
                "desired_bindings": {},
                "active_bindings": {},
            }))
            .expect("synthetic active state"),
        }
    }
}
