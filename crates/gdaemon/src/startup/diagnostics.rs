use std::collections::BTreeMap;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;

use super::readiness::{ReadinessConfig, RedactedSecret};

#[derive(Default)]
pub(crate) struct StartupDiagnostics {
    _pending: (),
}

impl StartupDiagnostics {
    pub(crate) fn build_serve_pool(&self, url: &str) -> anyhow::Result<Pool> {
        crate::native_pools::build_serve(url)
    }

    pub(crate) fn connect_postgres(&self, url: &str) -> anyhow::Result<postgres::Client> {
        connect_readwrite_without_grant(url)
    }

    pub(crate) fn readiness_config(
        &self,
        revision: i64,
        test_mode: bool,
        values: BTreeMap<String, String>,
        password: Option<RedactedSecret>,
    ) -> ReadinessConfig {
        ReadinessConfig::from_values(revision, test_mode, values, password)
    }

    pub(crate) fn emit(&self) {}
}

#[cfg(test)]
mod tests;
