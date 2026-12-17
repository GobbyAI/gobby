//! Project-scoped secret writes and reads on the isolated PostgreSQL test hub, as
//! Python's `SecretStore.set`, `.get` and `.delete` take `project_id`: a write and a
//! delete touch exactly the given scope, and a project's read falls back to the global
//! secret. `None` is the global scope. The owned-slot write and delete, as Python's MCP
//! managed slots use them, touch a row only when its description equals the caller's
//! marker. Every value here is synthetic and no assertion message carries one.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use gobby_core::postgres_pool::Pool;
use gobby_runtime::secret_write::{self, SecretWriteError};
use gobby_runtime::secrets::SecretStore;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use super::common::{TestDb, database_case, pool};

const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";

/// Runs `[operation, name, project, value]` steps on Python's `SecretStore` and prints what
/// each read answered.
const PYTHON_STORE: &str = r#"
import json
import os
import sys
from pathlib import Path

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.secrets import SecretStore

db = PostgresHubDatabase(os.environ['DATABASE_URL'])
try:
    store = SecretStore(db, gobby_home=Path(os.environ['GOBBY_HOME']))
    answers = []
    for operation, name, project, value in json.load(sys.stdin):
        if operation == 'set':
            store.set(name, value, 'mcp_server', project_id=project)
        else:
            answers.append(store.get(name, project_id=project))
    print(json.dumps(answers))
finally:
    db.close()
"#;

/// Python's answers to the reads in `steps`, over the hub at `url` and the key file in
/// `home`. The steps go through stdin, and a failure repeats none of Python's output.
pub(super) async fn python_store(url: &str, home: &Path, steps: &Value) -> Result<Value> {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut python = tokio::process::Command::new("uv")
        .args(["run", "--no-sync", "python", "-c", PYTHON_STORE])
        .current_dir(&repository)
        .env("PYTHONPATH", repository.join("src"))
        .env("GOBBY_HOME", home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("DATABASE_URL", url)
        .env_remove("GOBBY_SECRET_KEK_PASSPHRASE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("run Python's secret store")?;
    let mut stdin = python.stdin.take().context("Python's stdin")?;
    stdin.write_all(steps.to_string().as_bytes()).await?;
    drop(stdin);
    let output = python.wait_with_output().await?;
    ensure!(output.status.success(), "Python's secret store failed");
    serde_json::from_slice(&output.stdout)
        .ok()
        .context("Python's secret store answered no JSON")
}

struct Scoped {
    pool: Arc<Pool>,
    store: SecretStore,
    project: Uuid,
    /// A second project, whose same-name rows `project` must never read or change.
    other: Uuid,
    global: Uuid,
    home: TempDir,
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
            home,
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

    /// The global scope, then this project's, each with a name prefix of its own.
    fn scopes(&self) -> [(Option<Uuid>, &'static str); 2] {
        [(None, "global"), (Some(self.project), "project")]
    }

    fn scope_id(&self, project: Option<Uuid>) -> Uuid {
        project.unwrap_or(self.global)
    }

    /// `(id, encrypted_value, category, description)` of `name` in exactly `scope`.
    async fn snapshot(&self, name: &str, scope: Uuid) -> Result<Option<Snapshot>> {
        let row = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT id, encrypted_value, category, description FROM secrets \
                 WHERE name = $1 AND project_id = $2",
                &[&name, &scope],
            )
            .await?;
        row.map(|row| {
            Ok((
                row.try_get(0)?,
                row.try_get(1)?,
                row.try_get(2)?,
                row.try_get(3)?,
            ))
        })
        .transpose()
    }

    async fn set_owned(
        &self,
        name: &str,
        plaintext: &str,
        category: &str,
        marker: &str,
        project: Option<Uuid>,
    ) -> Result<bool, SecretWriteError> {
        self.pool
            .transaction(None, async |tx| {
                secret_write::set_owned_scoped(
                    tx,
                    &self.store,
                    name,
                    plaintext,
                    category,
                    marker,
                    project,
                )
                .await
            })
            .await
    }

    async fn delete_owned(&self, name: &str, marker: &str, project: Option<Uuid>) -> Result<bool> {
        Ok(self
            .pool
            .transaction(None, async |tx| {
                secret_write::delete_owned_scoped(tx, name, marker, project).await
            })
            .await?)
    }
}

type Snapshot = (Uuid, String, String, Option<String>);

const MARKER: &str = "Owned slot";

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

#[tokio::test]
async fn an_owned_write_inserts_an_absent_slot_and_updates_its_own() -> Result<()> {
    database_case(async |db| {
        let hub = Scoped::new(db).await?;
        for (project, label) in hub.scopes() {
            let name = format!("{label}_slot");
            let scope = hub.scope_id(project);

            assert!(
                hub.set_owned(
                    &format!(" {} ", name.to_uppercase()),
                    "first-value",
                    "mcp_server",
                    MARKER,
                    project
                )
                .await?,
                "an owned write into an absent slot is refused"
            );
            let Some((id, _, category, description)) = hub.snapshot(&name, scope).await? else {
                panic!("the owned write stored no row in its scope");
            };
            assert!(
                category == "mcp_server" && description.as_deref() == Some(MARKER),
                "the inserted slot does not carry the category and the marker"
            );
            assert!(
                hub.get(&name, project).await?.as_deref() == Some("first-value"),
                "the inserted slot does not read back"
            );

            assert!(
                hub.set_owned(&name, "second-value", "llm", MARKER, project)
                    .await?,
                "an owned write into its own slot is refused"
            );
            let Some((updated_id, _, category, description)) = hub.snapshot(&name, scope).await?
            else {
                panic!("the owned update removed the row");
            };
            assert!(updated_id == id, "the owned update made a new row");
            assert!(
                category == "llm" && description.as_deref() == Some(MARKER),
                "the owned update does not keep the marker and take the category"
            );
            assert!(
                hub.get(&name, project).await?.as_deref() == Some("second-value"),
                "the owned update does not read back"
            );
            assert_eq!(
                hub.rows(&name).await?.len(),
                1,
                "the owned write touched another scope"
            );
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_owned_write_refuses_a_foreign_or_unmarked_slot() -> Result<()> {
    database_case(async |db| {
        let hub = Scoped::new(db).await?;
        for (project, label) in hub.scopes() {
            let scope = hub.scope_id(project);
            for (suffix, description) in [
                ("foreign", Some("Another slot")),
                ("case", Some("owned slot")),
                ("unmarked", None),
            ] {
                let name = format!("{label}_{suffix}");
                hub.store
                    .set_in(&name, "kept-value", "general", description, project)
                    .await?;
                let before = hub.snapshot(&name, scope).await?;

                assert!(
                    !hub.set_owned(&name, "refused-value", "mcp_server", MARKER, project)
                        .await?,
                    "an owned write into another owner's slot is not refused"
                );
                assert!(
                    hub.snapshot(&name, scope).await? == before,
                    "a refused owned write changed the row"
                );
                assert!(
                    hub.get(&name, project).await?.as_deref() == Some("kept-value"),
                    "a refused owned write changed the value"
                );
            }

            let name = format!("{label}_foreign");
            assert!(
                hub.set_owned(&name, "owner-value", "general", "Another slot", project)
                    .await?,
                "the owner of a marked slot cannot write it"
            );
            assert!(
                hub.get(&name, project).await?.as_deref() == Some("owner-value"),
                "the owner's write does not read back"
            );
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_owned_delete_removes_only_its_own_slot() -> Result<()> {
    database_case(async |db| {
        let hub = Scoped::new(db).await?;
        for (project, label) in hub.scopes() {
            let scope = hub.scope_id(project);

            let own = format!("{label}_own");
            hub.store
                .set_in(&own, "own-value", "mcp_server", Some(MARKER), project)
                .await?;
            assert!(
                hub.delete_owned(&format!(" {} ", own.to_uppercase()), MARKER, project)
                    .await?,
                "an owned delete of its own slot is refused"
            );
            assert!(
                hub.snapshot(&own, scope).await?.is_none(),
                "the owned delete left its own row"
            );
            assert!(
                !hub.delete_owned(&own, MARKER, project).await?,
                "an owned delete of an absent slot reports a deletion"
            );

            for (suffix, description) in [
                ("foreign", Some("Another slot")),
                ("case", Some("owned slot")),
                ("unmarked", None),
            ] {
                let name = format!("{label}_{suffix}");
                hub.store
                    .set_in(&name, "kept-value", "general", description, project)
                    .await?;
                let before = hub.snapshot(&name, scope).await?;
                assert!(
                    !hub.delete_owned(&name, MARKER, project).await?,
                    "an owned delete of another owner's slot is not refused"
                );
                assert!(
                    hub.snapshot(&name, scope).await? == before,
                    "a refused owned delete changed the row"
                );
            }
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_owned_write_decides_on_a_row_inserted_after_its_read() -> Result<()> {
    database_case(async |db| {
        let hub = Scoped::new(db).await?;
        let racer = pool(&db.url)?;
        for (project, label) in hub.scopes() {
            let scope = hub.scope_id(project);
            for (suffix, racer_marker, owned) in [("own", MARKER, true), ("foreign", "Another slot", false)] {
                let name = format!("{label}_raced_{suffix}");
                let written = hub
                    .pool
                    .transaction(None, async |tx| {
                        let seen = secret_write::get_scoped(tx, &hub.store, &name, project).await?;
                        assert!(seen.is_none(), "the slot is present before the race");
                        racer
                            .get()
                            .await?
                            .execute(
                                "INSERT INTO secrets \
                                     (id, name, encrypted_value, category, description, project_id) \
                                 VALUES (gen_random_uuid(), $1, 'racer-ciphertext', 'general', $2, $3)",
                                &[&name, &racer_marker, &scope],
                            )
                            .await?;
                        let written = secret_write::set_owned_scoped(
                            tx,
                            &hub.store,
                            &name,
                            "owner-value",
                            "mcp_server",
                            MARKER,
                            project,
                        )
                        .await?;
                        Ok::<bool, anyhow::Error>(written)
                    })
                    .await?;
                let Some((_, encrypted, category, description)) = hub.snapshot(&name, scope).await?
                else {
                    panic!("the raced slot has no row");
                };
                assert!(written == owned, "the owned write misjudged the raced row's owner");
                assert!(
                    description.as_deref() == Some(racer_marker),
                    "the raced row's marker changed"
                );
                if owned {
                    assert!(
                        category == "mcp_server"
                            && hub.get(&name, project).await?.as_deref() == Some("owner-value"),
                        "the owned write did not update the raced own row"
                    );
                } else {
                    assert!(
                        category == "general" && encrypted == "racer-ciphertext",
                        "the refused owned write changed the raced foreign row"
                    );
                }
                assert_eq!(hub.rows(&name).await?.len(), 1, "the race left more than one row");
            }
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn owned_writes_and_deletes_keep_to_their_exact_scope() -> Result<()> {
    database_case(async |db| {
        let hub = Scoped::new(db).await?;
        let project = Some(hub.project);
        let other = Some(hub.other);
        hub.store
            .set_in("shared", "global-value", "mcp_server", Some(MARKER), None)
            .await?;
        hub.store
            .set_in("shared", "other-value", "mcp_server", Some(MARKER), other)
            .await?;
        let global_before = hub.snapshot("shared", hub.global).await?;
        let other_before = hub.snapshot("shared", hub.other).await?;

        assert!(
            hub.set_owned("shared", "project-value", "mcp_server", MARKER, project)
                .await?,
            "an owned project write beside a global and another project's slot is refused"
        );
        assert!(
            hub.get("shared", project).await?.as_deref() == Some("project-value"),
            "the owned project write does not read back"
        );
        assert!(
            hub.snapshot("shared", hub.global).await? == global_before
                && hub.snapshot("shared", hub.other).await? == other_before,
            "the owned project write changed another scope"
        );

        assert!(hub.delete_owned("shared", MARKER, project).await?);
        assert!(
            !hub.delete_owned("shared", MARKER, project).await?,
            "a second owned project delete reported another scope's row"
        );
        assert!(
            hub.snapshot("shared", hub.global).await? == global_before
                && hub.snapshot("shared", hub.other).await? == other_before,
            "the owned project delete changed another scope"
        );

        hub.store
            .set_in(
                "guarded",
                "foreign-value",
                "general",
                Some("Another slot"),
                None,
            )
            .await?;
        assert!(
            hub.set_owned("guarded", "project-value", "mcp_server", MARKER, project)
                .await?,
            "a foreign global slot blocks the owned project write"
        );
        assert!(
            hub.store.secret("guarded").await?.as_deref() == Some("foreign-value"),
            "the owned project write changed the foreign global slot"
        );

        assert!(hub.delete_owned("shared", MARKER, None).await?);
        assert!(hub.snapshot("shared", hub.global).await?.is_none());
        assert!(
            hub.snapshot("shared", hub.other).await? == other_before,
            "the owned global delete changed another project's slot"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn owned_writes_keep_the_category_and_name_refusals() -> Result<()> {
    database_case(async |db| {
        let hub = Scoped::new(db).await?;
        for (project, _) in hub.scopes() {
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
                    .set_owned(name, "synthetic-value", category, MARKER, project)
                    .await;
                assert!(
                    matches!(&refused, Err(SecretWriteError::Invalid(message)) if message == refusal),
                    "the owned write is not refused with Python's text"
                );
                assert!(
                    !format!("{refused:?}").contains("synthetic-value"),
                    "the refusal carries the value"
                );
            }
        }
        assert!(hub.rows("mine").await?.is_empty());
        assert!(hub.rows("not a name").await?.is_empty());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn set_in_round_trips_with_python() -> Result<()> {
    database_case(async |db| {
        let hub = Scoped::new(db).await?;
        let project = Some(hub.project);
        let scope = hub.project.to_string();
        hub.store
            .set_in("from_rust", "rust-global", "general", None, None)
            .await?;
        hub.store
            .set_in("from_rust", "rust-project", "mcp_server", None, project)
            .await?;
        hub.store
            .set_in("shared", "rust-shared", "general", None, None)
            .await?;
        let rust_row = hub.id("from_rust", hub.project).await?;

        let answers = python_store(
            &db.url,
            hub.home.path(),
            &json!([
                ["get", "from_rust", scope, null],
                ["get", "from_rust", null, null],
                ["get", "shared", scope, null],
                ["set", "from_rust", scope, "python-update"],
                ["set", "from_python", null, "python-global"],
                ["set", "from_python", scope, "python-project"],
            ]),
        )
        .await?;
        assert!(
            answers == json!(["rust-project", "rust-global", "rust-shared"]),
            "Python does not read what set_in wrote in each scope"
        );

        assert!(
            hub.store
                .secret_scoped("from_rust", project)
                .await?
                .as_deref()
                == Some("python-update"),
            "the project read does not answer Python's update"
        );
        assert_eq!(
            hub.id("from_rust", hub.project).await?,
            rust_row,
            "Python's upsert made a new row"
        );
        assert!(
            hub.store.secret("from_rust").await?.as_deref() == Some("rust-global"),
            "Python's project update changed the global secret"
        );
        assert!(
            hub.store
                .secret_scoped("from_python", project)
                .await?
                .as_deref()
                == Some("python-project"),
            "the project read does not answer Python's project secret"
        );
        assert!(
            hub.store.secret("from_python").await?.as_deref() == Some("python-global"),
            "the global read does not answer Python's global secret"
        );

        let python_row = hub.id("from_python", hub.project).await?;
        hub.store
            .set_in("from_python", "rust-update", "mcp_server", None, project)
            .await?;
        assert_eq!(
            hub.id("from_python", hub.project).await?,
            python_row,
            "the upsert over Python's row made a new row"
        );
        let answers = python_store(
            &db.url,
            hub.home.path(),
            &json!([
                ["get", "from_python", scope, null],
                ["get", "from_python", null, null],
            ]),
        )
        .await?;
        assert!(
            answers == json!(["rust-update", "python-global"]),
            "Python does not read the upsert over its own row"
        );
        Ok(())
    })
    .await
}
