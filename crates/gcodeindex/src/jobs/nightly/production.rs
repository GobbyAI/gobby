use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use tokio::sync::watch;

#[derive(Debug, PartialEq, Eq)]
pub enum Summary {
    Completed(String),
    Skipped(&'static str),
}

pub struct NightlyCron;

impl NightlyCron {
    pub fn new(_pool: Arc<Pool>, _home: PathBuf, _database_url: String, _machine: String) -> Self {
        Self
    }

    pub async fn run(
        &self,
        _run_id: &str,
        _stop: watch::Receiver<bool>,
    ) -> Result<Summary, String> {
        Err("nightly repair producer unavailable".into())
    }
}
