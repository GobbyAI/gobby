use gobby_core::postgres::connect_readonly;
use serde_json::Value;

use crate::startup::readiness::database_error_class;

const BUILD_ROOT: &str = "agent_build.build_root";
const AGENT_SANDBOX: &str = "agent_sandbox.enabled";
const WEB_CHAT_SANDBOX: &str = "web_chat_sandbox.enabled";
const KEYS: [&str; 3] = [BUILD_ROOT, AGENT_SANDBOX, WEB_CHAT_SANDBOX];
const CATALOG_REMEDY: &str = "Start the isolated test hub or set GOBBY_SCHEMA_TEST_DATABASE_URL";

pub(super) struct ProofValues {
    pub build_root: Option<String>,
    pub sandbox_enabled: bool,
}

pub(super) fn read(url: &str) -> Result<ProofValues, String> {
    let rows = configuration_rows(url).map_err(|error| {
        format!(
            "start proof configuration read failed: {}",
            error_class(&error)
        )
    })?;
    let mut build_root = None;
    let mut agent_sandbox = true;
    let mut web_chat_sandbox = true;
    for (key, value) in rows {
        match (key.as_str(), serde_json::from_str(&value)) {
            (BUILD_ROOT, Ok(Value::Null)) => {}
            (BUILD_ROOT, Ok(Value::String(root))) => build_root = Some(root),
            (AGENT_SANDBOX, Ok(Value::Bool(enabled))) => agent_sandbox = enabled,
            (WEB_CHAT_SANDBOX, Ok(Value::Bool(enabled))) => web_chat_sandbox = enabled,
            _ => return Err(format!("start proof configuration value is invalid: {key}")),
        }
    }
    Ok(ProofValues {
        build_root,
        sandbox_enabled: agent_sandbox || web_chat_sandbox,
    })
}

fn configuration_rows(url: &str) -> anyhow::Result<Vec<(String, String)>> {
    let mut connection = connect_config(url)?;
    let keys = &KEYS[..];
    connection
        .query(
            "SELECT key, value FROM config_store WHERE key = ANY($1)",
            &[&keys],
        )?
        .into_iter()
        .map(|row| Ok((row.try_get("key")?, row.try_get("value")?)))
        .collect()
}

pub(super) fn verify_catalog_cluster(url: &str) -> Result<(), String> {
    let test_url = std::env::var("GOBBY_SCHEMA_TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            format!(
                "Candidate catalog preflight requires an isolated schema-test URL. {CATALOG_REMEDY}"
            )
        })?;
    let failure = |error: anyhow::Error| {
        format!(
            "Candidate catalog preflight failed: {}. {CATALOG_REMEDY}",
            error_class(&error)
        )
    };
    let hub = cluster_id(url).map_err(failure)?;
    let test = cluster_id(&test_url).map_err(failure)?;
    if hub == test {
        return Err(format!(
            "Candidate catalog preflight requires a separate PostgreSQL cluster; the \
             schema-test URL resolves to the live hub cluster. {CATALOG_REMEDY}"
        ));
    }
    Ok(())
}

fn cluster_id(url: &str) -> anyhow::Result<String> {
    let mut connection = connect_config(url)?;
    let row = connection.query_one(
        "SELECT system_identifier::text FROM pg_control_system()",
        &[],
    )?;
    Ok(row.try_get(0)?)
}

fn connect_config(url: &str) -> anyhow::Result<postgres::Client> {
    let mut connection = connect_readonly(url)?;
    connection.batch_execute("SET statement_timeout = '5s'")?;
    Ok(connection)
}

fn error_class(error: &anyhow::Error) -> String {
    error.downcast_ref::<postgres::Error>().map_or_else(
        || "database connection unavailable".to_owned(),
        database_error_class,
    )
}

#[cfg(test)]
mod tests {
    use super::{AGENT_SANDBOX, BUILD_ROOT, WEB_CHAT_SANDBOX, read};
    use anyhow::Result;
    use gobby_core::postgres::connect_readwrite_without_grant;

    #[test]
    fn reads_only_proof_configuration_from_migrated_hub() -> Result<()> {
        let database = super::super::tests::migrated_proof_database()?;
        let url = database.url();
        let defaults = read(url).expect("read proof defaults");
        assert!(defaults.build_root.is_none());
        assert!(defaults.sandbox_enabled);

        let mut client = connect_readwrite_without_grant(url)?;
        for (key, value) in [
            (BUILD_ROOT, r#""/fixture/builds""#),
            (AGENT_SANDBOX, "false"),
            (WEB_CHAT_SANDBOX, "false"),
            ("fixture.unrelated", "not-json"),
        ] {
            client.execute(
                "INSERT INTO config_store (key, value) VALUES ($1, $2) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&key, &value],
            )?;
        }
        let configured = read(url).expect("read explicit proof configuration");
        assert_eq!(configured.build_root.as_deref(), Some("/fixture/builds"));
        assert!(!configured.sandbox_enabled);

        client.execute(
            "UPDATE config_store SET value = 'invalid' WHERE key = $1",
            &[&WEB_CHAT_SANDBOX],
        )?;
        assert_eq!(
            read(url).err().as_deref(),
            Some("start proof configuration value is invalid: web_chat_sandbox.enabled")
        );
        Ok(())
    }
}
