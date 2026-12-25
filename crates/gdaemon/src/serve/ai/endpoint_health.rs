//! Admin status reads the native AI owner's cache without probing endpoints.

use std::sync::Arc;

use gobby_ai::providers::endpoint_rows::EndpointRows;
use gobby_obs::status::GenerationEndpoints;
use serde_json::{Value, json};

use super::Extensions;

pub(super) fn install(extensions: &mut Extensions, rows: EndpointRows) {
    extensions.insert(Arc::new(CachedEndpoints(rows)) as Arc<dyn GenerationEndpoints>);
}

struct CachedEndpoints(EndpointRows);

impl GenerationEndpoints for CachedEndpoints {
    fn snapshot(&self) -> Vec<Value> {
        self.0
            .snapshot()
            .into_iter()
            .map(|row| json!(row))
            .collect()
    }
}
