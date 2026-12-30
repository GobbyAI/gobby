//! The config commit core (`ConfigMutations._apply`) on the isolated PostgreSQL test hub.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use futures_util::{StreamExt, stream};
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_runtime::config_write::{
    Committed, ConfigWrite, ConfigWriteError, commit, commit_in, commit_switch_in, locked_snapshot,
};
use gobby_runtime::json::{self, Json};
use gobby_runtime::secret_write;
use gobby_runtime::secrets::SecretStore;
use gobby_runtime::validation::candidate::{ConfigPatch, SecretUpdate};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_postgres::{AsyncMessage, Client, NoTls, Notification};
use uuid::Uuid;

use super::common::{TestDb, database_case};

const MAX_REVISION: i64 = (1 << 53) - 1;
const QDRANT: &str = "databases.qdrant.api_key";
const FALKOR: &str = "databases.falkordb.password";
const DECISIONS: &str = "ai.decisions.api_key";
const JOURNAL: &str = "ai.embeddings.switch_run";
const COMPLETED: &str = "ai.embeddings.completed_switch";
const MODEL: &str = "ai.embeddings.model";

/// `(key, value, source, is_secret, revision)`.
type Row = (String, String, String, bool, i64);

/// A connection outside the pool, with the notifications it receives.
async fn connect(url: &str) -> Result<(Client, mpsc::UnboundedReceiver<Notification>)> {
    let (client, mut connection) = tokio_postgres::connect(url, NoTls).await?;
    let (sender, receiver) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut messages = stream::poll_fn(move |context| connection.poll_message(context));
        while let Some(Ok(message)) = messages.next().await {
            if let AsyncMessage::Notification(notification) = message {
                // The test may have dropped its receiver.
                let _ = sender.send(notification);
            }
        }
    });
    Ok((client, receiver))
}

struct Hub {
    pool: Arc<Pool>,
    application: String,
    store: SecretStore,
    admin: Client,
    home: TempDir,
}

impl Hub {
    async fn at_revision(db: &TestDb, revision: i64) -> Result<Self> {
        let hub = Self::without_key(db, revision).await?;
        hub.store.ensure_ready().await?;
        Ok(hub)
    }

    /// A hub with no key material.
    async fn without_key(db: &TestDb, revision: i64) -> Result<Self> {
        let home = TempDir::new()?;
        let application = format!("gobby-gdaemon-{}", Uuid::new_v4().simple());
        let pool = Arc::new(Pool::build(
            &db.url,
            PoolSettings {
                max_size: 2,
                application_name: application.clone(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let store = SecretStore::new(pool.clone(), home.path().to_path_buf());
        let (admin, _) = connect(&db.url).await?;
        admin
            .execute("UPDATE config_state SET revision = $1", &[&revision])
            .await?;
        Ok(Hub {
            pool,
            application,
            store,
            admin,
            home,
        })
    }

    /// Whether the hub has a key row, and whether the home has a key file.
    async fn key_material(&self) -> Result<(bool, bool)> {
        let row = self
            .admin
            .query_opt("SELECT 1 FROM secret_key_material", &[])
            .await?;
        Ok((row.is_some(), self.home.path().join(".secret_kek").exists()))
    }

    async fn seed(&self, key: &str, value: &str) -> Result<()> {
        self.admin
            .execute(
                "INSERT INTO config_store (key, value, source, revision) \
                 VALUES ($1, $2, 'seed', 0)",
                &[&key, &value],
            )
            .await?;
        Ok(())
    }

    async fn rows(&self) -> Result<Vec<Row>> {
        let rows = self
            .admin
            .query(
                "SELECT key, value, source, is_secret, revision FROM config_store ORDER BY key",
                &[],
            )
            .await?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get(0)?,
                    row.try_get(1)?,
                    row.try_get(2)?,
                    row.try_get(3)?,
                    row.try_get(4)?,
                ))
            })
            .collect()
    }

    async fn keys(&self) -> Result<Vec<String>> {
        Ok(self.rows().await?.into_iter().map(|row| row.0).collect())
    }

    async fn revision(&self) -> Result<i64> {
        let row = self
            .admin
            .query_one("SELECT revision FROM config_state", &[])
            .await?;
        Ok(row.try_get(0)?)
    }

    async fn set_secret(&self, name: &str, plaintext: &str) -> Result<()> {
        self.pool
            .transaction(None, async |tx| {
                secret_write::set(tx, &self.store, name, plaintext, "general", None).await
            })
            .await?;
        Ok(())
    }

    /// Resolves once a pool connection waits for a lock of the kind `event` names.
    async fn lock_wait(&self, event: &str) -> Result<()> {
        loop {
            let row = self
                .admin
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                     WHERE application_name = $1 AND wait_event_type = 'Lock' \
                       AND wait_event = $2)",
                    &[&self.application, &event],
                )
                .await?;
            if row.try_get(0)? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn user(
        &self,
        patch: &ConfigPatch,
        expected_revision: i64,
    ) -> Result<Committed, ConfigWriteError> {
        commit(&self.pool, &self.store, &user(patch, expected_revision)).await
    }

    async fn replace(
        &self,
        namespace: &str,
        patch: &ConfigPatch,
        expected_revision: i64,
    ) -> Result<Committed, ConfigWriteError> {
        let write = ConfigWrite {
            namespace: Some(namespace),
            ..user(patch, expected_revision)
        };
        commit(&self.pool, &self.store, &write).await
    }

    async fn switch(
        &self,
        run_id: &str,
        patch: &ConfigPatch,
        expected_revision: i64,
    ) -> Result<Committed, ConfigWriteError> {
        self.pool
            .transaction(None, async |tx| {
                commit_switch_in(tx, &self.store, run_id, patch, expected_revision).await
            })
            .await
    }
}

fn user(patch: &ConfigPatch, expected_revision: i64) -> ConfigWrite<'_> {
    ConfigWrite {
        patch,
        expected_revision,
        source: "user",
        allow_internal: false,
        namespace: None,
    }
}

/// A patch of JSON texts by key, and the keys it unsets.
fn patch(values: &[(&str, &str)], unset: &[&str]) -> Result<ConfigPatch> {
    Ok(ConfigPatch {
        values: values
            .iter()
            .map(|(key, value)| Ok((key.to_string(), json::parse(value.as_bytes())?)))
            .collect::<Result<_>>()?,
        unset: strings(unset),
        secrets: Vec::new(),
    })
}

fn secret(key: &str, plaintext: &str, name: Option<&str>) -> (String, SecretUpdate) {
    (
        key.to_string(),
        SecretUpdate {
            plaintext: plaintext.to_string(),
            name: name.map(str::to_string),
            category: "general".to_string(),
            description: None,
        },
    )
}

fn strings(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(ToString::to_string).collect()
}

fn invalid(outcome: Result<Committed, ConfigWriteError>) -> Result<(String, Option<String>)> {
    match outcome {
        Err(ConfigWriteError::Invalid { message, key }) => Ok((message, key)),
        other => bail!("not an invalid write: {other:?}"),
    }
}

#[tokio::test]
async fn plan_limit_below_minimum_is_refused_and_large_values_accepted() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 4).await?;
        let limit = "gobby-tasks.plan_file_max_bytes";
        for invalid_value in ["0", "-1"] {
            let request = patch(&[(limit, invalid_value)], &[])?;
            let (_, key) = invalid(hub.user(&request, 4).await)?;
            assert_eq!(key.as_deref(), Some(limit));
            assert!(hub.rows().await?.is_empty());
            assert_eq!(hub.revision().await?, 4);
        }
        let written = hub.user(&patch(&[(limit, "67108865")], &[])?, 4).await?;
        assert_eq!(written.revision, 5);
        let stored = hub.rows().await?;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].0, limit);
        assert_eq!(stored[0].1, "67108865");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn plan_limit_patch_applies_atomically() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 4).await?;
        let ordinary = "gobby-tasks.show_result_on_create";
        let limit = "gobby-tasks.plan_file_max_bytes";
        hub.seed(ordinary, "false").await?;
        let before = hub.rows().await?;
        let refused = patch(&[(ordinary, "true"), (limit, "0")], &[])?;
        let (_, key) = invalid(hub.user(&refused, 4).await)?;
        assert_eq!(key.as_deref(), Some(limit));
        assert_eq!(hub.rows().await?, before);
        assert_eq!(hub.revision().await?, 4);

        let accepted = patch(&[(ordinary, "true"), (limit, "4096")], &[])?;
        let written = hub.user(&accepted, 4).await?;
        assert_eq!(written.revision, 5);
        let mut stored = hub
            .rows()
            .await?
            .into_iter()
            .map(|row| (row.0, row.1))
            .collect::<Vec<_>>();
        stored.sort();
        assert_eq!(
            stored,
            [
                (limit.to_owned(), "4096".to_owned()),
                (ordinary.to_owned(), "true".to_owned())
            ]
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn waits_while_only_the_advisory_lock_is_held() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 3).await?;
        let (mut holder, _) = connect(&db.url).await?;
        let held = holder.transaction().await?;
        held.execute(
            "SELECT pg_advisory_xact_lock(hashtext('embedding_switch_journal_mutation'))",
            &[],
        )
        .await?;

        let patch = patch(&[("logging.level", r#""debug""#)], &[])?;
        let mut write = Box::pin(hub.user(&patch, 3));
        tokio::select! {
            outcome = &mut write => bail!("the write did not wait: {outcome:?}"),
            waited = hub.lock_wait("advisory") => waited?,
        }
        // The write has not locked the revision row yet.
        hub.admin
            .query_one("SELECT revision FROM config_state FOR UPDATE NOWAIT", &[])
            .await?;
        held.commit().await?;

        assert_eq!(write.await?.revision, 4);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn revision_conflict_under_the_row_lock() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 3).await?;
        let (mut holder, _) = connect(&db.url).await?;
        let held = holder.transaction().await?;
        held.execute("UPDATE config_state SET revision = 4", &[])
            .await?;

        let patch = patch(&[("logging.level", r#""debug""#)], &[])?;
        let mut write = Box::pin(hub.user(&patch, 3));
        tokio::select! {
            outcome = &mut write => bail!("the write did not wait: {outcome:?}"),
            waited = hub.lock_wait("transactionid") => waited?,
        }
        held.commit().await?;

        let outcome = write.await;
        assert!(
            matches!(
                outcome,
                Err(ConfigWriteError::Conflict {
                    expected: 3,
                    actual: 4
                })
            ),
            "{outcome:?}"
        );
        assert_eq!(hub.keys().await?, [""; 0]);

        // The conflict is decided before the stored rows are judged.
        hub.seed("no.such.key", "1").await?;
        let outcome = hub.user(&patch, 3).await;
        assert!(
            matches!(outcome, Err(ConfigWriteError::Conflict { .. })),
            "{outcome:?}"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn scoped_replacement_unsets_unnamed_unmanaged_keys() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 0).await?;
        hub.seed("logging.backup_count", "7").await?;
        hub.seed("ui.host", r#""stored""#).await?;
        hub.seed("voice.whisper_prompt", r#""stored""#).await?;
        // Managed, and outside the daemon config.
        hub.seed(MODEL, r#""stored""#).await?;
        hub.seed("ui_settings.theme", r#""dark""#).await?;

        let request = patch(
            &[("ui.host", r#""new""#), ("logging.level", r#""debug""#)],
            &[],
        )?;
        let written = hub.replace("daemon", &request, 0).await?;

        assert_eq!(written.revision, 1);
        assert_eq!(
            written.changed,
            strings(&[
                "logging.backup_count",
                "logging.level",
                "ui.host",
                "voice.whisper_prompt"
            ])
        );
        assert_eq!(
            hub.keys().await?,
            [MODEL, "logging.level", "ui.host", "ui_settings.theme"]
        );

        let outside = patch(
            &[("ui_settings.theme", "null"), ("ui.host", r#""x""#)],
            &["ui_settings.fontSize"],
        )?;
        assert_eq!(
            invalid(hub.replace("daemon", &outside, 1).await)?,
            (
                "Keys are outside configuration namespace 'daemon': \
                 ['ui_settings.fontSize', 'ui_settings.theme']"
                    .to_string(),
                None
            )
        );
        let unknown = patch(&[("no.such.key", "1")], &[])?;
        assert_eq!(
            invalid(hub.replace("daemon", &unknown, 1).await)?,
            (
                "Unknown configuration key: no.such.key".to_string(),
                Some("no.such.key".to_string())
            )
        );
        for namespace in ["", "ui.host"] {
            assert_eq!(
                invalid(hub.replace(namespace, &request, 1).await)?.0,
                "Configuration namespace must be one non-empty segment"
            );
        }

        // Any other namespace is a key prefix of whole segments.
        hub.replace("ui", &patch(&[], &[])?, 1).await?;
        assert_eq!(
            hub.keys().await?,
            [MODEL, "logging.level", "ui_settings.theme"]
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn admission_sees_the_scoped_patch_before_authorization() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 0).await?;
        hub.seed(JOURNAL, r#"{"run_id": "run-1"}"#).await?;
        hub.seed(MODEL, r#""stored""#).await?;
        hub.seed("ui.host", r#""stored""#).await?;

        // A replacement keeps the managed keys it does not name, so it is admitted.
        let written = hub.replace("daemon", &patch(&[], &[])?, 0).await?;
        assert_eq!(written.changed, strings(&["ui.host"]));

        let model = patch(&[(MODEL, r#""new""#)], &[])?;
        for (journal, refusal) in [
            (
                r#"{"run_id": "run-1"}"#,
                "Embedding switch run-1 is active; config mutation is blocked",
            ),
            (r#"{"run_id": ""}"#, "Malformed embedding switch journal"),
            (r#"{"run_id": 1}"#, "Malformed embedding switch journal"),
            (
                r#"{"run_id": "unknown"}"#,
                "Malformed embedding switch journal",
            ),
            (r#""run-1""#, "Malformed embedding switch journal"),
        ] {
            hub.admin
                .execute(
                    "UPDATE config_store SET value = $2 WHERE key = $1",
                    &[&JOURNAL, &journal],
                )
                .await?;
            for request in [&model, &patch(&[], &[MODEL])?] {
                for outcome in [
                    hub.user(request, 1).await,
                    hub.replace("daemon", request, 1).await,
                ] {
                    assert!(
                        matches!(&outcome, Err(ConfigWriteError::Blocked(message))
                            if message == refusal),
                        "{journal}: {outcome:?}"
                    );
                }
            }
        }

        hub.admin
            .execute(
                "UPDATE config_store SET value = 'null' WHERE key = $1",
                &[&JOURNAL],
            )
            .await?;
        assert_eq!(
            invalid(hub.user(&model, 1).await)?,
            (
                format!("Configuration key '{MODEL}' requires managed activation"),
                Some(MODEL.to_string())
            )
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn implicit_unsets_are_authorized() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 0).await?;
        hub.seed(JOURNAL, r#"{"run_id": "run-1"}"#).await?;
        hub.seed("ai.decisions.failure_cooldown_seconds", "61")
            .await?;

        // The restricted journal is in the namespace, and the patch does not name it.
        assert_eq!(
            invalid(hub.replace("ai", &patch(&[], &[])?, 0).await)?,
            (
                format!("Configuration key '{JOURNAL}' is restricted"),
                Some(JOURNAL.to_string())
            )
        );
        assert_eq!(hub.rows().await?.len(), 2);
        assert_eq!(hub.revision().await?, 0);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn no_op_at_max_revision_succeeds() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, MAX_REVISION).await?;
        hub.seed("voice.transcription_timeout_seconds", "1").await?;
        hub.set_secret("bound", "plaintext").await?;
        hub.seed(QDRANT, r#""$secret:bound""#).await?;
        let before = hub.rows().await?;

        // A stored value equal as Python compares it, the default of an unstored key, an
        // absent override, and a secret that already holds the plaintext.
        let mut request = patch(
            &[
                ("voice.transcription_timeout_seconds", "1.0"),
                ("logging.backup_count", "5"),
            ],
            &["ui.host"],
        )?;
        request.secrets = vec![secret(QDRANT, "plaintext", Some("bound"))];
        let written = hub.user(&request, MAX_REVISION).await?;

        assert_eq!(written.revision, MAX_REVISION);
        assert_eq!(written.changed, strings(&[]));
        assert_eq!(hub.rows().await?, before);
        Ok(())
    })
    .await
}

/// A stored value outside its key's caps never refuses the patch that repairs it (#27173 F3b).
#[tokio::test]
async fn a_valid_write_repairs_a_stored_value_outside_its_caps() -> Result<()> {
    database_case(async |db| {
        let key = "codex_hook_observations.pending_record_retries";
        let hub = Hub::at_revision(db, 1).await?;
        hub.seed(key, "6").await?;

        let written = hub.user(&patch(&[(key, "3")], &[])?, 1).await?;

        assert_eq!(written.revision, 2);
        assert_eq!(written.changed, strings(&[key]));
        let stored: Vec<(String, String)> = hub
            .rows()
            .await?
            .into_iter()
            .map(|row| (row.0, row.1))
            .collect();
        assert_eq!(stored, [(key.to_owned(), "3".to_owned())]);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn exhausted_only_on_a_change_at_max() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, MAX_REVISION).await?;
        let change = patch(&[("logging.level", r#""debug""#)], &[])?;

        let outcome = hub.user(&change, MAX_REVISION).await;
        assert!(
            matches!(outcome, Err(ConfigWriteError::Exhausted)),
            "{outcome:?}"
        );
        assert_eq!(hub.keys().await?, [""; 0]);

        hub.admin
            .execute("UPDATE config_state SET revision = revision - 1", &[])
            .await?;
        assert_eq!(
            hub.user(&change, MAX_REVISION - 1).await?.revision,
            MAX_REVISION
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn failure_after_secret_staging_rolls_back_everything() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 0).await?;
        let mut first = patch(&[("ui.host", r#""before""#)], &[])?;
        first.secrets = vec![secret(QDRANT, "before", Some("rotated"))];
        hub.user(&first, 0).await?;
        let before = hub.rows().await?;

        let mut request = patch(&[("ui.host", r#""after""#)], &[])?;
        // Written in key order, so the bad name fails after `staged` is written.
        request.secrets = vec![
            secret(QDRANT, "after", Some("not a name")),
            secret(FALKOR, "after", Some("staged")),
        ];
        let outcome = hub.user(&request, 1).await;
        assert!(
            matches!(&outcome, Err(ConfigWriteError::Secret(error))
                if error.to_string().starts_with("Invalid secret name")),
            "{outcome:?}"
        );

        // The last statement that can fail.
        hub.admin
            .batch_execute("ALTER TABLE config_state ADD CHECK (revision < 2)")
            .await?;
        request.secrets = vec![
            secret(QDRANT, "after", Some("rotated")),
            secret(FALKOR, "after", Some("staged")),
        ];
        let outcome = hub.user(&request, 1).await;
        assert!(
            matches!(
                outcome,
                Err(ConfigWriteError::Database(TransactionError::Server(_)))
            ),
            "{outcome:?}"
        );

        assert_eq!(hub.rows().await?, before);
        assert_eq!(hub.revision().await?, 1);
        assert_eq!(hub.store.secret("staged").await?, None);
        assert_eq!(
            hub.store.secret("rotated").await?.as_deref(),
            Some("before")
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn indeterminate_commit_is_reported() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 0).await?;
        // Ends the writer's connection while it commits.
        hub.admin
            .batch_execute(
                "CREATE FUNCTION lose_connection() RETURNS trigger LANGUAGE plpgsql \
                 SECURITY DEFINER AS $$ BEGIN \
                     PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NULL; \
                 END $$; \
                 CREATE CONSTRAINT TRIGGER lose_connection AFTER UPDATE ON config_state \
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW \
                 EXECUTE FUNCTION lose_connection();",
            )
            .await?;

        let outcome = hub
            .user(&patch(&[("logging.level", r#""debug""#)], &[])?, 0)
            .await;
        assert!(
            matches!(
                outcome,
                Err(ConfigWriteError::Database(
                    TransactionError::IndeterminateCommit(_)
                ))
            ),
            "{outcome:?}"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn writes_sorted_releases_bindings_keeps_referenced_secrets() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 0).await?;
        let mut first = patch(
            &[
                ("voice.whisper_prompt", r#""stored""#),
                ("ui.host", r#""stored""#),
            ],
            &[],
        )?;
        first.secrets = vec![
            secret(QDRANT, "q", Some("Repointed")),
            secret(FALKOR, "f", Some("replaced")),
            secret(DECISIONS, "d", Some("held")),
        ];
        hub.user(&first, 0).await?;
        hub.set_secret("other", "o").await?;
        let project = Uuid::new_v4();
        db.seed_project(project).await?;
        hub.admin
            .execute(
                "INSERT INTO mcp_servers (id, name, project_id, transport, env) \
                 VALUES (gen_random_uuid(), 'server', $1, 'http', \
                         '{\"TOKEN\": \"Bearer $secret:HELD\"}')",
                &[&project],
            )
            .await?;
        hub.admin
            .batch_execute(
                "CREATE TABLE write_log (position bigserial, entry text); \
                 CREATE FUNCTION log_write() RETURNS trigger LANGUAGE plpgsql \
                 SECURITY DEFINER AS $$ BEGIN \
                     INSERT INTO write_log (entry) \
                     VALUES (TG_OP || ' ' || COALESCE(NEW.key, OLD.key)); RETURN NULL; \
                 END $$; \
                 CREATE TRIGGER log_write AFTER INSERT OR UPDATE OR DELETE ON config_store \
                 FOR EACH ROW EXECUTE FUNCTION log_write();",
            )
            .await?;

        let mut request = patch(
            &[
                ("ui.host", r#""héllo""#),
                ("logging.level", r#""debug""#),
                (QDRANT, r#""$secret:other""#),
                ("logging.backup_count", "5"),
            ],
            &["voice.whisper_prompt", DECISIONS, "ui.enabled"],
        )?;
        let (key, update) = secret(FALKOR, "new", None);
        request.secrets = vec![(
            key,
            SecretUpdate {
                category: "integration".to_string(),
                ..update
            },
        )];
        let written = hub.user(&request, 1).await?;

        assert_eq!(written.revision, 2);
        assert_eq!(
            written.changed,
            strings(&[
                DECISIONS,
                FALKOR,
                QDRANT,
                "logging.level",
                "ui.host",
                "voice.whisper_prompt"
            ])
        );
        let log = hub
            .admin
            .query("SELECT entry FROM write_log ORDER BY position", &[])
            .await?;
        let log: Vec<&str> = log.iter().map(|row| row.get(0)).collect();
        assert_eq!(
            log,
            [
                format!("DELETE {DECISIONS}"),
                "DELETE voice.whisper_prompt".to_string(),
                format!("UPDATE {QDRANT}"),
                "INSERT logging.level".to_string(),
                "UPDATE ui.host".to_string(),
                format!("UPDATE {FALKOR}"),
            ]
        );
        let row = |key: &str, value: &str, is_secret: bool| -> Row {
            (
                key.to_string(),
                value.to_string(),
                "user".to_string(),
                is_secret,
                2,
            )
        };
        let host = json::dumps(&Json::Str("héllo".to_string()));
        assert_eq!(
            hub.rows().await?,
            [
                row(FALKOR, r#""$secret:falkordb_password""#, true),
                row(QDRANT, r#""$secret:other""#, true),
                row("logging.level", r#""debug""#, false),
                row("ui.host", &host, false),
            ]
        );
        assert!(host.is_ascii(), "stored as json.dumps writes it");

        for (name, plaintext) in [
            ("repointed", None),
            ("replaced", None),
            ("held", Some("d")),
            ("other", Some("o")),
            ("falkordb_password", Some("new")),
        ] {
            assert_eq!(
                hub.store.secret(name).await?.as_deref(),
                plaintext,
                "{name}"
            );
        }
        let described = hub
            .admin
            .query_one(
                "SELECT category, description FROM secrets WHERE name = 'falkordb_password'",
                &[],
            )
            .await?;
        assert_eq!(
            (
                described.try_get::<_, String>(0)?,
                described.try_get::<_, String>(1)?
            ),
            (
                "integration".to_string(),
                format!("Config secret for {FALKOR}")
            )
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn notifies_gobby_config_changed_with_next_revision() -> Result<()> {
    database_case(async |db| {
        // Every test database shares the channel, so this one's revisions are its own.
        let start = (1 << 40) + i64::from(Uuid::new_v4().as_fields().0);
        let hub = Hub::at_revision(db, start).await?;
        let (listener, mut notifications) = connect(&db.url).await?;
        listener
            .batch_execute("LISTEN gobby_config_changed")
            .await?;

        hub.user(&patch(&[("logging.backup_count", "5")], &[])?, start)
            .await?;
        hub.user(&patch(&[("logging.backup_count", "6")], &[])?, start)
            .await?;
        hub.user(&patch(&[("logging.backup_count", "7")], &[])?, start + 1)
            .await?;

        let mut received = Vec::new();
        while received.last() != Some(&(start + 2)) {
            let Some(notification) = notifications.recv().await else {
                bail!("the listener closed after {received:?}");
            };
            let revision: i64 = notification.payload().parse()?;
            if (start..=start + 2).contains(&revision) {
                received.push(revision);
            }
        }
        assert_eq!(received, [start + 1, start + 2], "a no-op notifies nobody");
        assert_eq!(hub.revision().await?, start + 2);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn request_shape_is_checked_first() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 0).await?;
        let mut overlapping = patch(
            &[("ui.host", r#""x""#), (QDRANT, r#""$secret:x""#)],
            &["ui.host", FALKOR, "logging.level"],
        )?;
        overlapping.secrets = vec![secret(QDRANT, "x", None), secret(FALKOR, "x", None)];
        // The revision is stale too.
        assert_eq!(
            invalid(hub.user(&overlapping, 9).await)?,
            (
                format!(
                    "Configuration patch operations overlap: ['{FALKOR}', '{QDRANT}', 'ui.host']"
                ),
                None
            )
        );
        for revision in [-1, MAX_REVISION + 1] {
            assert_eq!(
                invalid(hub.user(&overlapping, revision).await)?,
                (
                    format!("expected_revision must be between 0 and {MAX_REVISION}"),
                    None
                )
            );
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn unusable_stored_state_fails_closed() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 0).await?;
        let change = patch(&[("logging.level", r#""debug""#)], &[])?;
        for (key, value, revision, refusal) in [
            (
                "no.such.key",
                "1",
                0,
                "Unknown stored configuration key: no.such.key",
            ),
            (
                "ui.host",
                r#""x""#,
                1,
                "Configuration row 'ui.host' revision 1 exceeds global revision 0",
            ),
            (
                "ui.host",
                "{",
                0,
                "Invalid JSON for configuration key 'ui.host'",
            ),
            (
                QDRANT,
                r#""plaintext""#,
                0,
                "Secret configuration key 'databases.qdrant.api_key' has no reference",
            ),
            (
                QDRANT,
                r#""$secret:""#,
                0,
                "Secret configuration key 'databases.qdrant.api_key' has an empty reference",
            ),
        ] {
            hub.admin
                .execute(
                    "INSERT INTO config_store (key, value, revision) VALUES ($1, $2, $3)",
                    &[&key, &value, &i64::from(revision)],
                )
                .await?;
            let outcome = hub.user(&change, 0).await;
            assert!(
                matches!(&outcome, Err(ConfigWriteError::Internal(message))
                    if message == refusal),
                "{key} {value}: {outcome:?}"
            );
            hub.admin.execute("DELETE FROM config_store", &[]).await?;
        }

        hub.admin.execute("DELETE FROM config_state", &[]).await?;
        let outcome = hub.user(&change, 0).await;
        assert!(
            matches!(&outcome, Err(ConfigWriteError::Internal(message))
                if message == "Configuration revision state is missing"),
            "{outcome:?}"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn only_a_write_that_meets_a_secret_needs_the_key() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 0).await?;
        let other_home = TempDir::new()?;
        let keyless = SecretStore::new(hub.pool.clone(), other_home.path().to_path_buf());
        let plain = patch(&[("logging.level", r#""debug""#)], &[])?;
        let written = commit(&hub.pool, &keyless, &user(&plain, 0)).await?;
        assert_eq!(written.revision, 1);

        let mut sealed = patch(&[], &[])?;
        sealed.secrets = vec![secret(QDRANT, "plaintext", None)];
        let outcome = commit(&hub.pool, &keyless, &user(&sealed, 1)).await;
        assert!(
            matches!(outcome, Err(ConfigWriteError::Secret(_))),
            "{outcome:?}"
        );
        assert_eq!(hub.revision().await?, 1);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn only_a_secret_write_creates_the_key() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::without_key(db, 0).await?;
        let no_op = hub
            .user(&patch(&[("logging.backup_count", "5")], &[])?, 0)
            .await?;
        assert_eq!(no_op.changed, strings(&[]));
        let change = patch(&[("logging.level", r#""debug""#)], &[])?;
        let outcome = hub.user(&change, 9).await;
        assert!(
            matches!(outcome, Err(ConfigWriteError::Conflict { .. })),
            "{outcome:?}"
        );
        assert_eq!(hub.user(&change, 0).await?.revision, 1);
        assert_eq!(hub.key_material().await?, (false, false));

        let mut sealed = patch(&[], &[])?;
        sealed.secrets = vec![secret(QDRANT, "plaintext", Some("first"))];
        hub.user(&sealed, 1).await?;
        assert_eq!(hub.key_material().await?, (true, true));
        assert_eq!(
            hub.store.secret("first").await?.as_deref(),
            Some("plaintext")
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn the_first_secret_write_needs_one_connection() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::without_key(db, 0).await?;
        // The pool's smallest size is two, so this leaves one.
        let _held = hub.pool.get().await?;
        let outcome: Result<()> = hub
            .pool
            .transaction(None, async |tx| {
                secret_write::set(tx, &hub.store, "first", "lost", "general", None).await?;
                let read = secret_write::get(tx, &hub.store, "first").await?;
                ensure!(read.as_deref() == Some("lost"));
                bail!("roll back")
            })
            .await;
        assert_eq!(
            outcome.expect_err("the closure fails").to_string(),
            "roll back"
        );
        // The key file stays, as it does in Python; the key it wrapped is gone.
        assert_eq!(hub.key_material().await?, (false, true));

        hub.set_secret("first", "kept").await?;
        // A store that never saw the lost key reads the kept one.
        let fresh = SecretStore::new(hub.pool.clone(), hub.home.path().to_path_buf());
        for store in [&hub.store, &fresh] {
            assert_eq!(store.secret("first").await?.as_deref(), Some("kept"));
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_unreadable_secret_is_refused_in_its_turn() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 0).await?;
        hub.set_secret("broken", "plaintext").await?;
        hub.admin
            .execute("UPDATE secrets SET encrypted_value = 'broken'", &[])
            .await?;
        let reference = (QDRANT, r#""$secret:broken""#);

        let invalid_value = patch(&[("logging.backup_count", r#""x""#), reference], &[])?;
        assert_eq!(
            invalid(hub.user(&invalid_value, 0).await)?.1.as_deref(),
            Some("logging.backup_count")
        );
        let managed_unset = patch(&[reference], &[MODEL])?;
        assert_eq!(
            invalid(hub.user(&managed_unset, 0).await)?.1.as_deref(),
            Some(MODEL)
        );

        let reference_first = patch(&[reference, ("logging.backup_count", r#""x""#)], &[])?;
        let outcome = hub.user(&reference_first, 0).await;
        assert!(
            matches!(outcome, Err(ConfigWriteError::Secret(_))),
            "{outcome:?}"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn composes_inside_a_callers_transaction() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 0).await?;
        hub.set_secret("bound", "plaintext").await?;
        hub.seed(QDRANT, r#""$secret:Bound""#).await?;
        let journal = patch(&[(JOURNAL, r#"{"run_id": "run-1"}"#)], &[])?;
        let write = |expected_revision| ConfigWrite {
            source: "install",
            allow_internal: true,
            ..user(&journal, expected_revision)
        };

        let outcome: Result<()> = hub
            .pool
            .transaction(None, async |tx| {
                let snapshot = locked_snapshot(tx, &hub.store).await?;
                ensure!(snapshot.revision == 0);
                ensure!(snapshot.stored.overrides.len() == 1);
                let binding = &snapshot.stored.bindings[QDRANT];
                ensure!(binding.reference == "$secret:Bound");
                ensure!(binding.plaintext.as_deref() == Some("plaintext"));
                ensure!(commit_in(tx, &hub.store, &write(0)).await?.revision == 1);
                ensure!(locked_snapshot(tx, &hub.store).await?.revision == 1);
                bail!("roll back")
            })
            .await;
        assert_eq!(
            outcome.expect_err("the closure fails").to_string(),
            "roll back"
        );
        assert_eq!(hub.keys().await?, [QDRANT]);

        commit(&hub.pool, &hub.store, &write(0)).await?;
        // A payload key is marked secret too.
        assert_eq!(
            hub.rows().await?[0],
            (
                JOURNAL.to_string(),
                r#"{"run_id": "run-1"}"#.to_string(),
                "install".to_string(),
                true,
                1
            )
        );
        Ok(())
    })
    .await
}

/// `ConfigStore.complete_embedding_switch` (src/gobby/storage/config_store.py:300-327) writes
/// the values, the proof and the journal's change in one revision. Python unsets the journal
/// there; the native switch keeps it for its cleanup and unsets it afterwards.
#[tokio::test]
async fn a_switch_completes_in_one_revision_and_then_clears_its_journal() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 4).await?;
        hub.seed(JOURNAL, r#"{"run_id": "run-1", "phase": "flipping"}"#)
            .await?;
        hub.seed(MODEL, r#""stored""#).await?;
        hub.seed("ui.host", r#""stored""#).await?;
        let values = [
            ("ai.embeddings.api_base", r#""http://127.0.0.1:1234/v1""#),
            ("ai.embeddings.catalog_key", r#""new-key""#),
            (COMPLETED, r#"{"run_id": "run-1", "committed_revision": 5}"#),
            ("ai.embeddings.dim", "768"),
            (MODEL, r#""new""#),
            ("ai.embeddings.query_prefix", r#""query: ""#),
            (JOURNAL, r#"{"run_id": "run-1", "phase": "gc"}"#),
        ];
        let completion = patch(&values, &[])?;

        let outcome = hub.switch("run-1", &completion, 3).await;
        assert!(
            matches!(
                outcome,
                Err(ConfigWriteError::Conflict {
                    expected: 3,
                    actual: 4
                })
            ),
            "{outcome:?}"
        );

        let written = hub.switch("run-1", &completion, 4).await?;
        assert_eq!(written.revision, 5);
        assert_eq!(written.changed, strings(&values.map(|(key, _)| key)));
        // The lifecycle records are marked secret; the values are not.
        let mut expected: Vec<Row> = values
            .iter()
            .map(|(key, value)| {
                (
                    key.to_string(),
                    value.to_string(),
                    "embedding_switch".to_string(),
                    [COMPLETED, JOURNAL].contains(key),
                    5,
                )
            })
            .collect();
        expected.push((
            "ui.host".to_string(),
            r#""stored""#.to_string(),
            "seed".to_string(),
            false,
            0,
        ));
        assert_eq!(hub.rows().await?, expected);

        let cleared = hub.switch("run-1", &patch(&[], &[JOURNAL])?, 5).await?;
        assert_eq!(cleared.revision, 6);
        assert_eq!(cleared.changed, strings(&[JOURNAL]));
        expected.retain(|row| row.0 != JOURNAL);
        assert_eq!(hub.rows().await?, expected);
        Ok(())
    })
    .await
}

/// `ConfigMutations._validate_embedding_admission` and `_journal_run_id`
/// (src/gobby/storage/config_mutations.py:321-346, 725-731), and the owner check of
/// `delete_internal_lifecycle` (config_store.py:261-270) for a patch of the journal alone.
#[tokio::test]
async fn a_switch_writes_only_under_its_own_journal() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 0).await?;
        let requests = [patch(&[(MODEL, r#""new""#)], &[])?, patch(&[], &[JOURNAL])?];
        let mismatch =
            |active: &str| format!("Embedding switch owner mismatch: expected {active}, got run-1");
        for request in &requests {
            let outcome = hub.switch("run-1", request, 0).await;
            assert!(
                matches!(&outcome, Err(ConfigWriteError::Blocked(message))
                    if *message == mismatch("none")),
                "no journal: {outcome:?}"
            );
        }

        hub.seed(JOURNAL, "null").await?;
        let malformed = "Malformed embedding switch journal".to_string();
        for (journal, refusal) in [
            ("null", mismatch("none")),
            (r#"{"run_id": "run-2"}"#, mismatch("run-2")),
            (r#"{"run_id": ""}"#, malformed.clone()),
            (r#"{"run_id": 1}"#, malformed.clone()),
            (r#"{"run_id": "unknown"}"#, malformed.clone()),
            (r#""run-1""#, malformed),
        ] {
            hub.admin
                .execute(
                    "UPDATE config_store SET value = $2 WHERE key = $1",
                    &[&JOURNAL, &journal],
                )
                .await?;
            for request in &requests {
                let outcome = hub.switch("run-1", request, 0).await;
                assert!(
                    matches!(&outcome, Err(ConfigWriteError::Blocked(message))
                        if *message == refusal),
                    "{journal}: {outcome:?}"
                );
            }
        }
        assert_eq!(hub.keys().await?, [JOURNAL]);
        assert_eq!(hub.revision().await?, 0);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_switch_writes_only_its_own_keys() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 0).await?;
        hub.seed(JOURNAL, r#"{"run_id": "run-1"}"#).await?;
        let mut plaintext = patch(&[(MODEL, r#""new""#)], &[])?;
        plaintext.secrets = vec![secret("ai.embeddings.api_key", "plaintext", None)];

        for request in [
            patch(&[(MODEL, r#""new""#), ("ui.host", r#""new""#)], &[])?,
            patch(&[(MODEL, r#""new""#)], &["ai.embeddings.timeout_seconds"])?,
            patch(&[("ai.embeddings.api_key", r#""$secret:name""#)], &[])?,
            plaintext,
        ] {
            assert_eq!(
                invalid(hub.switch("run-1", &request, 0).await)?,
                (
                    "Embedding switch owner may write only canonical embedding values".to_string(),
                    None
                )
            );
        }
        assert_eq!(hub.keys().await?, [JOURNAL]);
        Ok(())
    })
    .await
}

/// Only the switch's own entry point gets past an active journal: an ordinary write's source
/// and `allow_internal` do not.
#[tokio::test]
async fn an_internal_write_is_still_blocked_by_an_active_switch() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::at_revision(db, 0).await?;
        hub.seed(JOURNAL, r#"{"run_id": "run-1"}"#).await?;
        let request = patch(&[(MODEL, r#""new""#)], &[JOURNAL])?;
        let write = ConfigWrite {
            source: "embedding_switch",
            allow_internal: true,
            ..user(&request, 0)
        };

        let outcome = commit(&hub.pool, &hub.store, &write).await;

        assert!(
            matches!(&outcome, Err(ConfigWriteError::Blocked(message))
                if message == "Embedding switch run-1 is active; config mutation is blocked"),
            "{outcome:?}"
        );
        assert_eq!(hub.keys().await?, [JOURNAL]);
        Ok(())
    })
    .await
}
