use std::io::{self, Write};

use anyhow::{Context, Result, ensure};
use gobby_core::config::exact_key_default;
use gobby_core::provider_hook_config::ProviderHookSettings;
use serde_json::{Map, Value};

use super::{Caller, managed_services::OperatorHub};
use crate::logging;

const TIMEOUT: &str = "hooks.provider_timeout";
const HOLD_MARGIN: &str = "hooks.hold_answer_margin_seconds";

pub(super) fn run(caller: Caller) -> i32 {
    if caller.agent_token_present() {
        logging::raw_stderr("Error: Provider hook settings require a local operator.");
        return 1;
    }
    let result = (|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let settings = runtime.block_on(read())?;
        let mut stdout = io::stdout().lock();
        serde_json::to_writer(&mut stdout, &settings)?;
        writeln!(stdout)?;
        Ok::<(), anyhow::Error>(())
    })();
    if result.is_err() {
        logging::raw_stderr("Error: Could not read provider hook settings from the hub.");
        return 1;
    }
    0
}

async fn read() -> Result<ProviderHookSettings> {
    let home = gobby_core::gobby_home()?;
    let pool = OperatorHub { home: &home }
        .pool()
        .map_err(anyhow::Error::msg)?;
    let client = pool.get().await?;
    let keys = [TIMEOUT, HOLD_MARGIN];
    let rows = client
        .query(
            "SELECT key, value FROM config_store WHERE key = ANY($1)",
            &[&keys.as_slice()],
        )
        .await?;
    let mut values = Map::new();
    for row in rows {
        let key: String = row.try_get("key")?;
        let raw: &str = row.try_get("value")?;
        values.insert(key, serde_json::from_str::<Value>(raw)?);
    }
    let setting = |key: &str| values.get(key).or_else(|| exact_key_default(key));
    let provider_timeout = setting(TIMEOUT)
        .and_then(Value::as_u64)
        .context("invalid provider timeout")?;
    let hold_answer_margin_seconds = setting(HOLD_MARGIN)
        .and_then(Value::as_f64)
        .context("invalid tool hold margin")?;
    ensure!(provider_timeout > 0, "provider timeout must be positive");
    ensure!(
        hold_answer_margin_seconds > 0.0 && hold_answer_margin_seconds <= 300.0,
        "tool hold margin is out of range"
    );
    Ok(ProviderHookSettings {
        provider_timeout,
        hold_answer_margin_seconds,
    })
}
