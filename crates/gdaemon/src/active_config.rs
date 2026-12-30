//! Own the active config publication only inside the workerless writer lease.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use gobby_ai::config::AiConfigSnapshot;
use gobby_core::family::FamilyContext;
use gobby_core::grant::deployment_token;
use gobby_core::postgres_pool::{NotificationListener, Pool};
use gobby_runtime::config::ActiveState;
use gobby_runtime::config_publication::{self, PublicationError};
use gobby_runtime::secrets::SecretStore;
use serde_json::json;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout};

use crate::family_start::ConfigEpochSource;

const CHANNEL: &str = "gobby_config_changed";
const POLL: Duration = Duration::from_secs(30);
const CONSUMER_WAIT: Duration = Duration::from_secs(5);

pub(crate) struct Workerless {
    source: Arc<dyn ConfigEpochSource>,
    // The activation baseline belongs to the daemon process, across lease lifetimes.
    last_projected: Mutex<Option<Arc<ActiveState>>>,
}

pub(crate) struct PublishingTask(JoinHandle<()>);

impl PublishingTask {
    pub(crate) async fn stop(mut self) {
        self.0.abort();
        if let Err(error) = (&mut self.0).await
            && !error.is_cancelled()
        {
            tracing::warn!("the active configuration publisher exited unexpectedly");
        }
    }
}

impl Drop for PublishingTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Workerless {
    pub(crate) fn new(source: Arc<dyn ConfigEpochSource>) -> Self {
        Self {
            source,
            last_projected: Mutex::new(None),
        }
    }

    fn remember(&self, state: ActiveState) -> Arc<ActiveState> {
        let state = Arc::new(state);
        *self
            .last_projected
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&state));
        state
    }

    pub(crate) async fn start(
        self: &Arc<Self>,
        pool: Arc<Pool>,
        home: &Path,
        context: &FamilyContext,
    ) -> anyhow::Result<PublishingTask> {
        let secrets = SecretStore::new(Arc::clone(&pool), home.to_owned());
        timeout(CONSUMER_WAIT, secrets.ensure_ready())
            .await
            .map_err(|_| PublicationError::Bindings)?
            .map_err(PublicationError::from)?;
        let token = deployment_token(home);
        let listener = subscribe(&pool).await;
        let previous = self
            .last_projected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let prepared =
            config_publication::prepare(&pool, &secrets, &token, previous.as_deref()).await?;
        let initial = match prepared {
            Some(mut next) => {
                validate_subscribers(&mut next, previous.as_deref(), &token);
                self.remember(next)
            }
            None => previous.ok_or(PublicationError::InvalidConfiguration)?,
        };
        let mut publisher = Publisher {
            pool,
            token,
            secrets,
            workerless: Arc::clone(self),
            context: context.clone(),
            state: initial,
            published: false,
        };
        publisher.try_publish().await;
        Ok(PublishingTask(tokio::spawn(publisher.run(listener))))
    }
}

struct Publisher {
    pool: Arc<Pool>,
    token: String,
    secrets: SecretStore,
    workerless: Arc<Workerless>,
    context: FamilyContext,
    state: Arc<ActiveState>,
    published: bool,
}

impl Publisher {
    async fn run(mut self, mut listener: Option<NotificationListener>) {
        let mut ticks = interval_at(Instant::now() + POLL, POLL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let tick = match listener.as_mut() {
                Some(subscription) => tokio::select! {
                    _ = ticks.tick() => true,
                    result = subscription.recv() => {
                        if result.is_none() {
                            listener = None;
                        }
                        false
                    }
                },
                None => {
                    ticks.tick().await;
                    true
                }
            };
            if tick && listener.is_none() {
                listener = subscribe(&self.pool).await;
            }
            self.refresh().await;
        }
    }

    async fn refresh(&mut self) {
        match config_publication::prepare(&self.pool, &self.secrets, &self.token, Some(&self.state))
            .await
        {
            Ok(Some(mut next)) => {
                validate_subscribers(&mut next, Some(&self.state), &self.token);
                self.state = self.workerless.remember(next);
                self.published = false;
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!("could not refresh the active configuration: {error}");
                return;
            }
        }
        if !self.published {
            self.try_publish().await;
        }
    }

    async fn try_publish(&mut self) {
        let written = match config_publication::publish(&self.pool, &self.token, &self.state).await
        {
            Ok(written) => written,
            Err(error) => {
                tracing::warn!(
                    target: "gobby.daemon",
                    "could not publish the active configuration: {error}"
                );
                return;
            }
        };
        self.published = true;
        if !written {
            return;
        }
        let publisher = self.context.config_publisher();
        let refreshed = timeout(
            CONSUMER_WAIT,
            publisher.reload(|| self.workerless.source.read()),
        )
        .await;
        if !matches!(refreshed, Ok(Ok(_))) {
            tracing::warn!("could not refresh consumers of the published configuration");
        }
        let event = json!({"type": "config_event", "revision": self.state.revision});
        if self
            .context
            .publisher()
            .publish_frames(&event, vec![event.to_string()])
            .is_err()
        {
            tracing::debug!("could not deliver the configuration revision event");
        }
    }
}

async fn subscribe(pool: &Pool) -> Option<NotificationListener> {
    match pool.listen(CHANNEL).await {
        Ok(listener) => Some(listener),
        Err(_) => {
            tracing::warn!("could not subscribe to configuration changes; polling remains active");
            None
        }
    }
}

fn validate_subscribers(candidate: &mut ActiveState, previous: Option<&ActiveState>, token: &str) {
    let snapshot = ActiveState {
        revision: candidate.revision,
        document: candidate.document.clone(),
    };
    if AiConfigSnapshot::from_active(snapshot, token).is_err() {
        config_publication::reject_live(candidate, previous, "ai", AiConfigSnapshot::reads_key);
    }
}
