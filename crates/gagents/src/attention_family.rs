//! Dormant HTTP attention family.

use std::sync::Arc;

use axum::Router;
use gobby_core::route_family::RouteFamily;

use crate::attention::AttentionStore;

pub struct AttentionFamily;

impl AttentionFamily {
    pub fn new(_store: Option<Arc<AttentionStore>>) -> Self {
        Self
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for AttentionFamily {
    fn name(&self) -> &'static str {
        "attention"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }
}
