//! Current route authority for native Teams connections.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gobby_core::postgres_pool::{Pool, TransactionError};
use tokio::time::Instant;
use uuid::Uuid;

use crate::adapter::AdapterError;
use crate::model::ChannelConfig;

const STORE_TIMEOUT: Duration = Duration::from_secs(10);

// Match the precise references and revisions the connection resolved. In particular,
// a still-draining connection may not repopulate a route after its references change.
const CURRENT_CREDENTIALS: &str = "\
SELECT c.id FROM comms_channels c\n\
JOIN secrets app_credential ON app_credential.id = $4 AND app_credential.updated_at = $5\n\
JOIN secrets password_credential ON password_credential.id = $6 AND password_credential.updated_at = $7\n\
WHERE c.id = $1 AND c.enabled AND c.channel_type = 'teams'\n\
  AND c.config_json ->> 'app_id' = $8\n\
  AND c.config_json ->> 'app_password' = $9";

/// The private store bound to one connection's resolved credential revisions.
pub struct TeamsRouteStore {
    pool: Arc<Pool>,
    channel_id: Uuid,
    channel_revision: SystemTime,
    app_reference: String,
    password_reference: String,
    app_revision: (Uuid, SystemTime),
    password_revision: (Uuid, SystemTime),
}

impl TeamsRouteStore {
    pub async fn new(
        pool: Arc<Pool>,
        channel: &ChannelConfig,
        app_revision: (Uuid, SystemTime),
        password_revision: (Uuid, SystemTime),
    ) -> Result<Self, AdapterError> {
        let reference = |key: &str| {
            channel
                .config_json
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| AdapterError::Config("Teams credential reference is missing".into()))
        };
        let app_reference = reference("app_id")?;
        let password_reference = reference("app_password")?;
        let channel_revision = pool
            .transaction_until(Instant::now() + STORE_TIMEOUT, None, async |tx| {
                let row = tx
                    .query_opt(
                        "SELECT updated_at FROM comms_channels
                         WHERE id = $1 AND enabled AND channel_type = 'teams'
                           AND config_json ->> 'app_id' = $2
                           AND config_json ->> 'app_password' = $3",
                        &[&channel.id, &app_reference, &password_reference],
                    )
                    .await?;
                row.map(|row| row.try_get(0).map_err(TransactionError::from))
                    .transpose()
            })
            .await
            .map_err(unavailable)?
            .ok_or_else(|| AdapterError::Config("Teams channel has changed".into()))?;
        Ok(Self {
            pool,
            channel_id: channel.id,
            channel_revision,
            app_reference,
            password_reference,
            app_revision,
            password_revision,
        })
    }

    pub(super) async fn lookup(
        &self,
        app_id: &str,
        destination: &str,
    ) -> Result<Option<String>, AdapterError> {
        let sql = format!(
            "SELECT route.service_root FROM comms_teams_verified_routes route
             WHERE route.channel_id = $1 AND route.app_id = $2 AND route.conversation_id = $3
               AND route.app_secret_id = $4 AND route.app_secret_updated_at = $5
               AND route.password_secret_id = $6 AND route.password_secret_updated_at = $7
               AND EXISTS ({CURRENT_CREDENTIALS})"
        );
        self.pool
            .transaction_until(Instant::now() + STORE_TIMEOUT, None, async |tx| {
                let row = tx
                    .query_opt(
                        &sql,
                        &[
                            &self.channel_id,
                            &app_id,
                            &destination,
                            &self.app_revision.0,
                            &self.app_revision.1,
                            &self.password_revision.0,
                            &self.password_revision.1,
                            &self.app_reference,
                            &self.password_reference,
                        ],
                    )
                    .await?;
                row.map(|row| row.try_get(0).map_err(TransactionError::from))
                    .transpose()
                    .map(Option::flatten)
            })
            .await
            .map_err(unavailable)
    }

    /// Called only after the Teams delivery proof has matched this connection.
    pub(super) async fn observe(
        &self,
        app_id: &str,
        destination: &str,
        root: Option<&str>,
    ) -> Result<(), AdapterError> {
        let sql = format!(
            "WITH authority AS (
                 {CURRENT_CREDENTIALS} AND c.updated_at = $11
                 FOR SHARE OF c, app_credential, password_credential
             )
             INSERT INTO comms_teams_verified_routes (
                 channel_id, app_id, conversation_id, service_root,
                 app_secret_id, app_secret_updated_at, password_secret_id, password_secret_updated_at
             )
             SELECT id, $2, $3, $10, $4, $5, $6, $7 FROM authority
             ON CONFLICT (channel_id, app_id, conversation_id) DO UPDATE SET
                 service_root = EXCLUDED.service_root,
                 app_secret_id = EXCLUDED.app_secret_id,
                 app_secret_updated_at = EXCLUDED.app_secret_updated_at,
                 password_secret_id = EXCLUDED.password_secret_id,
                 password_secret_updated_at = EXCLUDED.password_secret_updated_at"
        );
        let written = self
            .pool
            .transaction_until(Instant::now() + STORE_TIMEOUT, None, async |tx| {
                tx.execute(
                    &sql,
                    &[
                        &self.channel_id,
                        &app_id,
                        &destination,
                        &self.app_revision.0,
                        &self.app_revision.1,
                        &self.password_revision.0,
                        &self.password_revision.1,
                        &self.app_reference,
                        &self.password_reference,
                        &root,
                        &self.channel_revision,
                    ],
                )
                .await
            })
            .await
            .map_err(unavailable)?;
        if written == 0 {
            return Err(AdapterError::Config(
                "Teams channel or credentials have changed".into(),
            ));
        }
        Ok(())
    }
}

fn unavailable(_: TransactionError) -> AdapterError {
    AdapterError::Transient("Teams route storage unavailable".into())
}
