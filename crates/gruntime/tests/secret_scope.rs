//! Project-scoped secret writes and reads on the isolated PostgreSQL test hub, as
//! Python's `SecretStore.set`, `.get` and `.delete` take `project_id`: a write and a
//! delete touch exactly the given scope, and a project's read falls back to the global
//! secret. `None` is the global scope. Every value here is synthetic and no assertion
//! message carries one.

use std::sync::Arc;

use anyhow::Result;
use gobby_core::postgres_pool::Pool;
use gobby_runtime::secret_write::{self, SecretWriteError};
use gobby_runtime::secrets::SecretStore;
use tempfile::TempDir;
use uuid::Uuid;

use super::common::{TestDb, database_case, pool};

const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";

struct Scoped {
    pool: Arc<Pool>,
    store: SecretStore,
    project: Uuid,
    /// A second project, whose same-name rows `project` must never read or change.
    other: Uuid,
    global: Uuid,
    _home: TempDir,
}

impl Scoped {
    async fn new(db: &TestDb) -> Result<Self> {
        let home = TempDir::new()?;
        let pool = pool(&db.url)?;
        let store = SecretStore::new(pool.clone(), home.path().to_path_buf());
        store.ensure_ready().await?;
        let project = Uuid::new_v4();
        db.seed_project(project).await?;
        let other = Uuid::new_v4();
        db.seed_project(other).await?;
        Ok(Scoped {
            pool,
            store,
            project,
            other,
            global: Uuid::parse_str(GLOBAL_PROJECT_ID)?,
            _home: home,
        })
    }

    /// `(project_id, category, description)` of every row named `name`, by scope.
    async fn rows(&self, name: &str) -> Result<Vec<(Uuid, String, Option<String>)>> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT project_id, category, description FROM secrets \
                 WHERE name = $1 ORDER BY project_id",
                &[&name],
            )
            .await?;
        rows.iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
            .collect()
    }

    async fn id(&self, name: &str, scope: Uuid) -> Result<Uuid> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT id FROM secrets WHERE name = $1 AND project_id = $2",
                &[&name, &scope],
            )
            .await?;
        Ok(row.try_get(0)?)
    }

    async fn get(&self, name: &str, project: Option<Uuid>) -> Result<Option<String>> {
        Ok(self
            .pool
            .transaction(None, async |tx| {
                secret_write::get_scoped(tx, &self.store, name, project).await
            })
            .await?)
    }

    async fn delete(&self, name: &str, project: Option<Uuid>) -> Result<bool> {
        Ok(self
            .pool
            .transaction(None, async |tx| {
                secret_write::delete_scoped(tx, name, project).await
            })
            .await?)
    }
}

#[tokio::test]
async fn set_in_writes_the_project_scope_and_leaves_the_global_secret() -> Result<()> {
    database_case(async |db| {
        let hub = Scoped::new(db).await?;
        let project = Some(hub.project);

        hub.store
            .set_in("mine", "global-value", "general", None, None)
            .await?;
        let written = hub
            .store
            .set_in(
                " Mine ",
                "project-value",
                "mcp_server",
                Some("Slot"),
                project,
            )
            .await;
        assert!(written.is_ok(), "the project secret is not stored");
        let mut expected = vec![
            (hub.global, "general".to_owned(), None),
            (
                hub.project,
                "mcp_server".to_owned(),
                Some("Slot".to_owned()),
            ),
        ];
        expected.sort();
        assert_eq!(hub.rows("mine").await?, expected);

        assert!(
            hub.store.secret("mine").await?.as_deref() == Some("global-value"),
            "the global read does not answer the global secret"
        );
        assert!(
            hub.store.secret_scoped("mine", None).await?.as_deref() == Some("global-value"),
            "the unscoped read does not answer the global secret"
        );
        assert!(
            hub.store.secret_scoped("MINE", project).await?.as_deref() == Some("project-value"),
            "the project read does not prefer the project secret"
        );
        assert!(
            hub.get("mine", project).await?.as_deref() == Some("project-value"),
            "the transaction read does not prefer the project secret"
        );

        let id = hub.id("mine", hub.project).await?;
        hub.store
            .set_in("mine", "project-update", "llm", None, project)
            .await?;
        assert_eq!(
            hub.id("mine", hub.project).await?,
            id,
            "the upsert made a new row"
        );
        assert!(
            hub.store.secret_scoped("mine", project).await?.as_deref() == Some("project-update"),
            "the project secret is not updated"
        );
        assert!(
            hub.store.secret("mine").await?.as_deref() == Some("global-value"),
            "the project update changed the global secret"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_project_read_falls_back_to_the_global_secret() -> Result<()> {
    database_case(async |db| {
        let hub = Scoped::new(db).await?;
        let project = Some(hub.project);
        hub.store
            .set_in("shared", "global-value", "general", None, None)
            .await?;

        assert!(
            hub.store.secret_scoped("shared", project).await?.as_deref() == Some("global-value"),
            "the project read does not fall back to the global secret"
        );
        assert!(
            hub.get(" SHARED ", project).await?.as_deref() == Some("global-value"),
            "the transaction read does not fall back to the global secret"
        );
        assert!(hub.store.secret_scoped("absent", project).await?.is_none());
        assert!(hub.get("absent", project).await?.is_none());

        hub.pool
            .transaction(None, async |tx| {
                secret_write::set_scoped(
                    tx,
                    &hub.store,
                    "private",
                    "project-value",
                    "general",
                    None,
                    project,
                )
                .await
            })
            .await?;
        assert!(
            hub.store.secret("private").await?.is_none(),
            "the global read sees a project secret"
        );
        assert!(
            hub.get("private", None).await?.is_none(),
            "the unscoped transaction read sees a project secret"
        );
        assert!(
            hub.get("private", project).await?.as_deref() == Some("project-value"),
            "the transaction write did not store the project secret"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn delete_removes_exactly_the_given_scope() -> Result<()> {
    database_case(async |db| {
        let hub = Scoped::new(db).await?;
        let project = Some(hub.project);
        hub.store
            .set_in("both", "global-value", "general", None, None)
            .await?;
        hub.store
            .set_in("both", "project-value", "general", None, project)
            .await?;
        hub.store
            .set_in("only_project", "project-value", "general", None, project)
            .await?;

        assert!(hub.delete(" BOTH ", project).await?);
        assert_eq!(
            hub.rows("both").await?,
            vec![(hub.global, "general".to_owned(), None)]
        );
        assert!(
            !hub.delete("both", project).await?,
            "a project delete removed or reported the global secret"
        );
        assert_eq!(hub.rows("both").await?.len(), 1);

        assert!(
            !hub.delete("only_project", None).await?,
            "the global delete reported a project secret"
        );
        assert_eq!(
            hub.rows("only_project").await?,
            vec![(hub.project, "general".to_owned(), None)]
        );

        assert!(hub.delete("both", None).await?);
        assert!(hub.rows("both").await?.is_empty());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn another_projects_secret_is_never_read_or_changed() -> Result<()> {
    database_case(async |db| {
        let hub = Scoped::new(db).await?;
        let project = Some(hub.project);
        let other = Some(hub.other);
        hub.store
            .set_in("shared", "other-value", "general", None, other)
            .await?;
        let other_id = hub.id("shared", hub.other).await?;

        assert!(
            hub.store.secret_scoped("shared", project).await?.is_none(),
            "a project read without its own or a global row selected another project's row"
        );
        assert!(
            hub.get("shared", project).await?.is_none(),
            "a transaction read without its own or a global row selected another project's row"
        );
        assert!(
            !hub.delete("shared", project).await?,
            "a project delete without its own row reported another project's row"
        );

        hub.store
            .set_in("shared", "global-value", "general", None, None)
            .await?;
        assert!(
            hub.store.secret_scoped("shared", project).await?.as_deref() == Some("global-value"),
            "the project read did not fall back to the global row"
        );
        assert!(
            hub.get("shared", project).await?.as_deref() == Some("global-value"),
            "the transaction read did not fall back to the global row"
        );

        hub.store
            .set_in("shared", "project-value", "llm", None, project)
            .await?;
        assert!(hub.delete("shared", project).await?);
        assert!(
            !hub.delete("shared", project).await?,
            "a second project delete reported another scope's row"
        );

        let mut expected = vec![
            (hub.global, "general".to_owned(), None),
            (hub.other, "general".to_owned(), None),
        ];
        expected.sort();
        assert_eq!(hub.rows("shared").await?, expected);
        assert_eq!(
            hub.id("shared", hub.other).await?,
            other_id,
            "another project's row was replaced"
        );
        assert!(
            hub.store.secret_scoped("shared", other).await?.as_deref() == Some("other-value"),
            "another project's secret changed"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn project_writes_keep_the_category_and_name_refusals() -> Result<()> {
    database_case(async |db| {
        let hub = Scoped::new(db).await?;
        let project = Some(hub.project);
        for (name, category, refusal) in [
            (
                "mine",
                "no_such_category",
                "Invalid category 'no_such_category'. Must be one of: \
                 ['general', 'integration', 'llm', 'mcp_server', 'memory']",
            ),
            (
                "not a name",
                "general",
                "Invalid secret name: must start with a letter or underscore and contain \
                 only letters, digits, and underscores",
            ),
        ] {
            let refused = hub
                .store
                .set_in(name, "synthetic-value", category, None, project)
                .await;
            assert!(
                matches!(&refused, Err(SecretWriteError::Invalid(message)) if message == refusal),
                "the project write is not refused with Python's text"
            );
            assert!(
                !format!("{refused:?}").contains("synthetic-value"),
                "the refusal carries the value"
            );
        }
        assert!(hub.rows("mine").await?.is_empty());
        assert!(hub.rows("not a name").await?.is_empty());
        Ok(())
    })
    .await
}
