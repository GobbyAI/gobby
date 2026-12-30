//! The global secret writer, delete and reference scan on the isolated PostgreSQL test
//! hub. Fernet tokens are random, so every check reads the plaintext back.

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::{Result, bail, ensure};
use gobby_core::postgres_pool::Pool;
use gobby_runtime::secret_write::{
    SecretWriteError, delete_global, find_persisted_secret_references,
    normalize_and_validate_secret_name, set,
};
use gobby_runtime::secrets::SecretStore;
use tempfile::TempDir;
use uuid::Uuid;

use super::common::{TestDb, database_case, pool};

const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";

struct Secrets {
    pool: Arc<Pool>,
    store: SecretStore,
    _home: TempDir,
}

impl Secrets {
    async fn new(db: &TestDb) -> Result<Self> {
        let home = TempDir::new()?;
        let pool = pool(&db.url)?;
        let store = SecretStore::new(pool.clone(), home.path().to_path_buf());
        store.ensure_ready().await?;
        Ok(Secrets {
            pool,
            store,
            _home: home,
        })
    }

    async fn set(
        &self,
        name: &str,
        plaintext: &str,
        category: &str,
        description: Option<&str>,
    ) -> Result<(), SecretWriteError> {
        self.pool
            .transaction(None, async |tx| {
                set(tx, &self.store, name, plaintext, category, description).await
            })
            .await
    }

    async fn references(&self) -> Result<BTreeSet<String>, SecretWriteError> {
        self.pool
            .transaction(None, async |tx| find_persisted_secret_references(tx).await)
            .await
    }

    async fn delete(&self, name: &str) -> Result<bool, SecretWriteError> {
        self.pool
            .transaction(None, async |tx| delete_global(tx, name).await)
            .await
    }

    /// `(id, category, description)` of the global secret `name`.
    async fn row(&self, name: &str) -> Result<(Uuid, String, Option<String>)> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                &format!(
                    "SELECT id, category, description FROM secrets \
                     WHERE name = $1 AND project_id = '{GLOBAL_PROJECT_ID}'"
                ),
                &[&name],
            )
            .await?;
        Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
    }

    /// A secret that belongs to `project` alone, holding `name`'s global ciphertext.
    async fn copy_to_project(&self, name: &str, project: Uuid) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO secrets (id, name, encrypted_value, project_id) \
                 SELECT gen_random_uuid(), name, encrypted_value, $2 FROM secrets WHERE name = $1",
                &[&name, &project],
            )
            .await?;
        Ok(())
    }

    async fn seed_config(&self, key: &str, value: &str) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO config_store (key, value) VALUES ($1, $2)",
                &[&key, &value],
            )
            .await?;
        Ok(())
    }

    async fn seed_server(&self, project: Uuid, env: &str, headers: &str) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO mcp_servers (id, name, project_id, transport, env, headers) \
                 VALUES (gen_random_uuid(), 'server', $1, 'http', $2::text::jsonb, $3::text::jsonb)",
                &[&project, &env, &headers],
            )
            .await?;
        Ok(())
    }
}

fn names(expected: &[&str]) -> BTreeSet<String> {
    expected.iter().map(ToString::to_string).collect()
}

#[tokio::test]
async fn set_round_trips_decrypted_plaintext() -> Result<()> {
    database_case(async |db| {
        let secrets = Secrets::new(db).await?;
        for (name, plaintext) in [
            ("plain", "value"),
            ("empty", ""),
            ("unicode", "pässwörd\n🔑"),
        ] {
            secrets.set(name, plaintext, "general", None).await?;
            assert_eq!(
                secrets.store.secret(name).await?.as_deref(),
                Some(plaintext)
            );
            let (id, category, description) = secrets.row(name).await?;
            assert_eq!(id.get_version_num(), 4);
            assert_eq!((category.as_str(), description), ("general", None));
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn set_upserts_on_name_conflict() -> Result<()> {
    database_case(async |db| {
        let secrets = Secrets::new(db).await?;
        secrets
            .set("mine", "first", "llm", Some("described"))
            .await?;
        let (id, ..) = secrets.row("mine").await?;

        secrets.set("mine", "second", "memory", None).await?;

        assert_eq!(
            secrets.row("mine").await?,
            (id, "memory".to_string(), None),
            "the row keeps its id and takes the new category and description"
        );
        assert_eq!(
            secrets.store.secret("mine").await?.as_deref(),
            Some("second")
        );
        Ok(())
    })
    .await
}

#[test]
fn name_normalization_matches_python() -> Result<()> {
    for (name, normalized) in [
        ("mine", "mine"),
        ("  MiNe_2\n", "mine_2"),
        ("_", "_"),
        // Python strips the information separators and lowers KELVIN SIGN to `k`.
        ("\u{1c}Mine\u{1f}", "mine"),
        ("\u{212a}ey", "key"),
    ] {
        assert_eq!(
            normalize_and_validate_secret_name(name)?,
            normalized,
            "{name:?}"
        );
    }
    for name in ["", "  ", "2nd", "a-b", "a b", "clé", "a\nb", "$secret:a"] {
        let Err(error) = normalize_and_validate_secret_name(name) else {
            bail!("{name:?} is accepted");
        };
        assert_eq!(
            error.to_string(),
            "Invalid secret name: must start with a letter or underscore and contain only \
             letters, digits, and underscores"
        );
    }
    Ok(())
}

#[tokio::test]
async fn names_reserved_for_gobby_cannot_be_saved() -> Result<()> {
    database_case(async |db| {
        let secrets = Secrets::new(db).await?;
        for name in ["GOBBY_KEY", " gobby_key ", "Gobby_", "gObBy_key"] {
            let refused = secrets.set(name, "lost", "general", None).await;
            let Err(SecretWriteError::Invalid(message)) = &refused else {
                bail!("{name:?} is not refused as invalid: {refused:?}");
            };
            assert_eq!(
                message,
                "Invalid secret name: names that start with GOBBY_ are reserved for Gobby"
            );
        }
        assert_eq!(secrets.store.secret("gobby_key").await?, None);

        for name in [
            "gobbykey",
            "gobby",
            "my_gobby_key",
            "_gobby_key",
            "database_url",
        ] {
            secrets.set(name, "kept", "general", None).await?;
            assert_eq!(
                secrets.store.secret(name).await?.as_deref(),
                Some("kept"),
                "{name}"
            );
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_reserved_name_saved_earlier_can_be_read_and_deleted() -> Result<()> {
    database_case(async |db| {
        let secrets = Secrets::new(db).await?;
        secrets.set("old", "kept", "general", None).await?;
        secrets
            .pool
            .get()
            .await?
            .execute(
                "UPDATE secrets SET name = 'gobby_old' WHERE name = 'old'",
                &[],
            )
            .await?;
        assert!(
            secrets
                .set("gobby_old", "new", "general", None)
                .await
                .is_err()
        );
        assert_eq!(
            secrets.store.secret("gobby_old").await?.as_deref(),
            Some("kept")
        );
        assert!(secrets.delete("gobby_old").await?);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn invalid_category_refused() -> Result<()> {
    database_case(async |db| {
        let secrets = Secrets::new(db).await?;
        for category in ["general", "llm", "mcp_server", "memory", "integration"] {
            secrets.set("mine", "kept", category, None).await?;
        }

        // The category is checked before the name.
        for name in ["mine", "not a name"] {
            let refused = secrets.set(name, "lost", "General", None).await;
            assert!(
                matches!(&refused, Err(SecretWriteError::Invalid(message))
                    if message == "Invalid category 'General'. Must be one of: \
                        ['general', 'integration', 'llm', 'mcp_server', 'memory']"),
                "{refused:?}"
            );
        }
        let refused = secrets.set("not a name", "lost", "general", None).await;
        assert!(
            matches!(&refused, Err(SecretWriteError::Invalid(message))
                if message.starts_with("Invalid secret name: ")),
            "{refused:?}"
        );
        assert_eq!(secrets.store.secret("mine").await?.as_deref(), Some("kept"));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn scan_finds_references_in_every_projects_rows() -> Result<()> {
    database_case(async |db| {
        let secrets = Secrets::new(db).await?;
        assert_eq!(secrets.references().await?, names(&[]));
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        db.seed_project(first).await?;
        db.seed_project(second).await?;

        secrets
            .seed_config("a.b", r#"["$secret:Listed", "x $secret:one$secret:two-x"]"#)
            .await?;
        // Stored text is scanned as it is written, so an escaped marker is no reference.
        secrets
            .seed_config("a.c", r#""\u0024secret:escaped $secret:1st $secret:""#)
            .await?;
        secrets
            .seed_server(
                first,
                r#"{"TOKEN": "Bearer $secret:From_Env", "$secret:a_key": 1}"#,
                "null",
            )
            .await?;
        secrets
            .seed_server(
                second,
                "{}",
                r#"{"nested": {"list": ["\u0024secret:from_headers", 1, null]}}"#,
            )
            .await?;

        assert_eq!(
            secrets.references().await?,
            names(&["from_env", "from_headers", "listed", "one", "two"])
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn global_scope_ignores_project_secrets() -> Result<()> {
    database_case(async |db| {
        let secrets = Secrets::new(db).await?;
        let project = Uuid::new_v4();
        db.seed_project(project).await?;
        secrets.set("mine", "global", "general", None).await?;
        secrets.copy_to_project("mine", project).await?;

        assert!(secrets.delete(" MINE ").await?);

        assert_eq!(secrets.store.secret("mine").await?, None);
        assert!(
            !secrets.delete("mine").await?,
            "only the project row is left"
        );
        // The project row does not conflict with a new global one.
        secrets.set("mine", "again", "general", None).await?;
        assert_eq!(
            secrets.store.secret("mine").await?.as_deref(),
            Some("again")
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn joins_ambient_transaction() -> Result<()> {
    database_case(async |db| {
        let secrets = Secrets::new(db).await?;
        secrets.set("kept", "before", "general", None).await?;
        secrets.set("restored", "before", "general", None).await?;

        let outcome: Result<()> = secrets
            .pool
            .transaction(None, async |tx| {
                set(tx, &secrets.store, "kept", "after", "general", None).await?;
                set(tx, &secrets.store, "staged", "after", "general", None).await?;
                ensure!(delete_global(tx, "restored").await?);
                ensure!(
                    delete_global(tx, "staged").await?,
                    "its own write is visible"
                );
                tx.execute(
                    "INSERT INTO config_store (key, value) VALUES ('a.b', '\"$secret:staged\"')",
                    &[],
                )
                .await?;
                ensure!(find_persisted_secret_references(tx).await? == names(&["staged"]));
                bail!("roll back")
            })
            .await;

        assert_eq!(
            outcome.expect_err("the closure fails").to_string(),
            "roll back"
        );
        for name in ["kept", "restored"] {
            assert_eq!(
                secrets.store.secret(name).await?.as_deref(),
                Some("before"),
                "{name}"
            );
        }
        assert_eq!(secrets.store.secret("staged").await?, None);
        assert_eq!(secrets.references().await?, names(&[]));
        Ok(())
    })
    .await
}
