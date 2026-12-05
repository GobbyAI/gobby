use postgres::Client;

use crate::write_fence::WriteFence;
use crate::write_fence::sync::{GuardedError, transaction};

fn test_schema_created_epoch(schema_name: &str) -> Option<i64> {
    // A non-public hub owns `<schema>_agent_auth`; it ages with its hub.
    let hub_schema = schema_name
        .strip_suffix("_agent_auth")
        .unwrap_or(schema_name);
    let mut parts = hub_schema.split('_');
    if parts.next()? != "gobby" || parts.next()? != "test" {
        return None;
    }
    let created_epoch = parts.next()?;
    let process_id = parts.next()?;
    let worker_label = parts.next()?;
    let nonce = parts.next()?;
    if parts.next().is_some()
        || created_epoch.is_empty()
        || !created_epoch.bytes().all(|byte| byte.is_ascii_digit())
        || process_id.is_empty()
        || !process_id.bytes().all(|byte| byte.is_ascii_digit())
        || worker_label.is_empty()
        || nonce.is_empty()
    {
        return None;
    }
    created_epoch.parse().ok()
}

fn test_schema_is_sweep_eligible(schema_name: &str, cutoff_epoch: i64) -> bool {
    test_schema_created_epoch(schema_name).is_some_and(|epoch| epoch <= cutoff_epoch)
}

/// Drops the aged, unlocked test schemas. With `fence`, each DROP runs in a guarded
/// transaction under it, so a sweep whose lease authority has passed drops nothing.
pub fn sweep_test_schemas(
    client: &mut Client,
    cutoff_epoch: i64,
    fence: Option<&WriteFence>,
) -> Result<usize, GuardedError> {
    let candidates = client.query(
        "SELECT schema_name FROM information_schema.schemata \
         WHERE schema_name LIKE 'gobby_test_%'",
        &[],
    )?;
    let mut dropped = 0;
    for candidate in candidates {
        let schema_name: String = candidate.get(0);
        // Companion auth schemas share their parent hub's lifetime and lease.
        let lease_schema = schema_name
            .strip_suffix("_agent_auth")
            .unwrap_or(&schema_name);
        let lease_acquired: bool = client
            .query_one(
                "SELECT pg_try_advisory_lock(hashtext($1))",
                &[&lease_schema],
            )?
            .get(0);
        if !lease_acquired {
            continue;
        }

        let sweep_result = sweep_candidate(client, &schema_name, cutoff_epoch, fence);
        let unlock_result =
            client.query_one("SELECT pg_advisory_unlock(hashtext($1))", &[&lease_schema]);
        match sweep_result {
            Ok(was_dropped) => {
                unlock_result?;
                dropped += usize::from(was_dropped);
            }
            Err(error) => {
                let _ = unlock_result;
                return Err(error);
            }
        }
    }
    Ok(dropped)
}

fn sweep_candidate(
    client: &mut Client,
    candidate_name: &str,
    cutoff_epoch: i64,
    fence: Option<&WriteFence>,
) -> Result<bool, GuardedError> {
    let current = client.query_opt(
        "SELECT schema_name FROM information_schema.schemata WHERE schema_name = $1",
        &[&candidate_name],
    )?;
    let Some(current) = current else {
        return Ok(false);
    };
    let schema_name: String = current.get(0);
    if !test_schema_is_sweep_eligible(&schema_name, cutoff_epoch) {
        return Ok(false);
    }
    let quoted_name = schema_name.replace('"', "\"\"");
    let drop_schema = format!("DROP SCHEMA \"{quoted_name}\" CASCADE");
    match fence {
        Some(fence) => transaction(client, fence, |txn| txn.batch_execute(&drop_schema))?,
        None => client.batch_execute(&drop_schema)?,
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{sweep_test_schemas, test_schema_is_sweep_eligible};
    use crate::write_fence::WriteFence;
    use crate::write_fence::sync::GuardedError;
    use postgres::{Client, NoTls};

    fn schema_exists(client: &mut Client, name: &str) -> bool {
        client
            .query_opt(
                "SELECT 1 FROM information_schema.schemata WHERE schema_name = $1",
                &[&name],
            )
            .expect("the schema lookup runs")
            .is_some()
    }

    /// A fenced sweep drops nothing once its epoch has rotated, and drops under the current one.
    /// Only the case's own schema is old enough for its cutoff.
    #[test]
    fn fenced_sweep_drops_only_under_the_current_epoch() -> anyhow::Result<()> {
        let url = match gobby_test_support::hub_guard::database_url_with_env(&|name| {
            std::env::var(name).ok()
        }) {
            Ok(url) => url,
            Err(gobby_test_support::hub_guard::DbUrlError::Unset) => return Ok(()),
            Err(error) => panic!("{error}"),
        };
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let token = &nonce[..16];
        let runtime = format!("gobby_fence_sweep_{nonce}");
        let candidate = format!("gobby_test_100_{}_fence_{nonce}", std::process::id());
        let mut client = Client::connect(&url, NoTls)?;
        client.batch_execute(&format!(
            "CREATE SCHEMA {runtime}; CREATE SCHEMA {candidate}; SET search_path TO {runtime}; \
             CREATE TABLE deployment_runtime (deployment_token text PRIMARY KEY, \
             fencing_epoch bigint NOT NULL); \
             INSERT INTO deployment_runtime VALUES ('{token}', 2)"
        ))?;

        let stale = sweep_test_schemas(&mut client, 100, Some(&WriteFence::new(token, 1)));
        let kept = schema_exists(&mut client, &candidate);
        let current = sweep_test_schemas(&mut client, 100, Some(&WriteFence::new(token, 2)));
        let dropped = !schema_exists(&mut client, &candidate);
        client.batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {candidate} CASCADE; DROP SCHEMA {runtime} CASCADE"
        ))?;

        assert!(
            matches!(stale, Err(GuardedError::Stale(_))),
            "a rotated epoch refuses the drop: {stale:?}"
        );
        assert!(kept, "the refused sweep dropped nothing");
        assert_eq!(current.ok(), Some(1), "the current epoch drops the schema");
        assert!(dropped);
        Ok(())
    }

    #[test]
    fn sweep_eligibility_requires_an_aged_six_part_test_schema_name() {
        assert!(test_schema_is_sweep_eligible(
            "gobby_test_100_42_master_abc123",
            101,
        ));
        assert!(!test_schema_is_sweep_eligible(
            "gobby_test_101_42_master_abc123",
            100,
        ));
        assert!(!test_schema_is_sweep_eligible(
            "gobby_test_100_42_master",
            101,
        ));
        assert!(!test_schema_is_sweep_eligible(
            "gobby_test_invalid_42_master_abc123",
            101,
        ));
        assert!(test_schema_is_sweep_eligible(
            "gobby_test_100_42_master_abc123_agent_auth",
            101,
        ));
        assert!(!test_schema_is_sweep_eligible(
            "gobby_test_101_42_master_abc123_agent_auth",
            100,
        ));
    }
}
