//! Local endpoint observations live in the shared provider-capability store.

mod collectors;
mod observation;
mod route;
mod store;

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{Mutex, watch};

use crate::{LocalStore, host::AiHost};

pub use observation::{LocalContextInstance, LocalContextObservation};
pub use route::{LocalContextCredential, LocalContextRoute};

struct EndpointState {
    route: LocalContextRoute,
    generation: u64,
    inflight: Option<watch::Receiver<bool>>,
    fresh: bool,
}

/// A process-local refresh coordinator for persisted observations.
pub struct LocalContextService {
    store: LocalStore,
    host: Arc<dyn AiHost>,
    endpoints: Mutex<HashMap<String, EndpointState>>,
}

impl LocalContextService {
    pub(crate) fn new(store: LocalStore, host: Arc<dyn AiHost>) -> Self {
        Self {
            store,
            host,
            endpoints: Mutex::new(HashMap::new()),
        }
    }

    /// Join equivalent in-flight work. Cancellation of a caller cannot cancel publication.
    /// Storage and collector failures do not propagate into generation.
    pub async fn refresh(self: &Arc<Self>, route: LocalContextRoute) {
        if route.machine_id != self.store.machine_id {
            return;
        }
        let mut finished = {
            let mut endpoints = self.endpoints.lock().await;
            if let Some(current) = endpoints.get(&route.endpoint_id)
                && current.route.same_key(&route)
                && let Some(inflight) = &current.inflight
                && inflight.has_changed().is_ok()
            {
                inflight.clone()
            } else {
                let previous = endpoints
                    .get(&route.endpoint_id)
                    .map(|state| state.route.clone());
                let Some(generation) = endpoints
                    .get(&route.endpoint_id)
                    .map_or(Some(1), |state| state.generation.checked_add(1))
                else {
                    return;
                };
                let (complete, waiting) = watch::channel(false);
                endpoints.insert(
                    route.endpoint_id.clone(),
                    EndpointState {
                        route: route.clone(),
                        generation,
                        inflight: Some(waiting.clone()),
                        fresh: false,
                    },
                );
                let service = self.clone();
                tokio::spawn(async move {
                    let published = service
                        .refresh_and_publish(&route, previous.as_ref(), generation)
                        .await;
                    let mut endpoints = service.endpoints.lock().await;
                    if let Some(current) = endpoints.get_mut(&route.endpoint_id)
                        && current.generation == generation
                    {
                        current.fresh = published;
                        current.inflight = None;
                    }
                    complete.send_replace(true);
                });
                waiting
            }
        };
        while !*finished.borrow_and_update() {
            if finished.changed().await.is_err() {
                break;
            }
        }
    }

    async fn refresh_and_publish(
        &self,
        route: &LocalContextRoute,
        previous: Option<&LocalContextRoute>,
        generation: u64,
    ) -> bool {
        {
            let endpoints = self.endpoints.lock().await;
            if !is_current(&endpoints, route, generation) {
                return false;
            }
            if store::replace(&self.store, route, None).await.is_none() {
                return false;
            }
            if let Some(previous) = previous
                && previous.fingerprint != route.fingerprint
                && store::replace(&self.store, previous, None).await.is_none()
            {
                return false;
            }
        }
        let mut observation = collectors::collect(self.host.as_ref(), route).await;
        if !observation.matches_route(route) {
            observation = LocalContextObservation::new(route);
            observation
                .diagnostics
                .insert(observation::INVALID_METADATA.into());
            observation.calculate();
        }
        let endpoints = self.endpoints.lock().await;
        if !is_current(&endpoints, route, generation) {
            return false;
        }
        store::replace(&self.store, route, Some(&observation))
            .await
            .is_some()
    }

    /// Read only the current route's evidence published by this service instance.
    pub async fn get_observation(
        &self,
        route: &LocalContextRoute,
    ) -> Option<LocalContextObservation> {
        let endpoints = self.endpoints.lock().await;
        let current = endpoints.get(&route.endpoint_id)?;
        if !current.fresh || !current.route.same_key(route) {
            return None;
        }
        store::read(&self.store, route).await
    }
}

fn is_current(
    endpoints: &HashMap<String, EndpointState>,
    route: &LocalContextRoute,
    generation: u64,
) -> bool {
    endpoints
        .get(&route.endpoint_id)
        .is_some_and(|current| current.generation == generation && current.route.same_key(route))
}
