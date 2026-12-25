//! Native secret routes: `GET` and `POST /api/config/secrets`, and
//! `DELETE /api/config/secrets/{name}`. The answers are Python's
//! (`src/gobby/servers/routes/configuration_secrets.py` over
//! `ConfigStore.set_named_secret` and `delete_named_secret`), except that an invalid
//! body's 422 has a fixed text, because Python's repeats the body and so the value.
//!
//! Every key, home and value here is synthetic. Fernet tokens are random, so a stored
//! value is checked by reading its plaintext back.

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use anyhow::Result;
#[cfg(unix)]
use axum::body::Body;
#[cfg(unix)]
use axum::http::Request;
#[cfg(unix)]
use axum::http::header::CONTENT_TYPE;
use axum::http::{Method, StatusCode};
#[cfg(unix)]
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement, LauncherScope, Refusal};
use gobby_core::postgres_pool::{Pool, PoolSettings};
#[cfg(unix)]
use gobby_core::route_family::ProxiedCheck;
use gobby_core::route_family::RouteFamily;
use gobby_runtime::RuntimeFamily;
#[cfg(unix)]
use gobby_runtime::secret_write;
#[cfg(unix)]
use gobby_runtime::secrets::SecretStore;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
#[cfg(unix)]
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

#[cfg(unix)]
use super::common::{
    TestDb, api_key_admission, call, claims, database_case, family, json_body, pool,
};
#[cfg(unix)]
use super::secret_scope::python_store;

const SECRETS: &str = "/api/config/secrets";
const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";
#[cfg(unix)]
const REVISION: i64 = 3;

#[cfg(unix)]
const QDRANT: &str = "databases.qdrant.api_key";
/// The config model refuses a password with whitespace for this key, whose canonical
/// secret is `falkordb_password`.
#[cfg(unix)]
const FALKOR: &str = "databases.falkordb.password";
#[cfg(unix)]
const EMBEDDINGS: &str = "ai.embeddings.api_key";
#[cfg(unix)]
const JOURNAL: &str = "ai.embeddings.switch_run";

#[cfg(unix)]
pub(super) const BAD_NAME: &str = "Invalid secret name: must start with a letter or underscore and contain only letters, digits, and underscores";

/// `(key, value, source, is_secret, revision)`.
#[cfg(unix)]
type ConfigRow = (String, String, String, bool, i64);

/// The family and a secret store over one hub and one home, so each reads what the other
/// encrypts.
#[cfg(unix)]
pub(super) struct Hub {
    pub(super) family: RuntimeFamily,
    pool: Arc<Pool>,
    pub(super) store: SecretStore,
    pub(super) admin: Client,
    home: TempDir,
}

#[cfg(unix)]
impl Hub {
    pub(super) async fn new(db: &TestDb) -> Result<Self> {
        let hub = Self::without_key_material(db).await?;
        hub.store.ensure_ready().await?;
        Ok(hub)
    }

    /// A hub that has never held a secret.
    async fn without_key_material(db: &TestDb) -> Result<Self> {
        let home = TempDir::new()?;
        let pool = pool(&db.url)?;
        let store = SecretStore::new(pool.clone(), home.path().to_path_buf());
        let (admin, connection) = tokio_postgres::connect(&db.url, NoTls).await?;
        tokio::spawn(connection);
        admin
            .execute("UPDATE config_state SET revision = $1", &[&REVISION])
            .await?;
        Ok(Hub {
            family: family(&db.url, home.path())?,
            pool,
            store,
            admin,
            home,
        })
    }

    /// Stores a global secret of category `llm`, described as `Seeded`.
    pub(super) async fn seed_secret(&self, name: &str, plaintext: &str) -> Result<()> {
        self.pool
            .transaction(None, async |tx| {
                secret_write::set(tx, &self.store, name, plaintext, "llm", Some("Seeded")).await
            })
            .await?;
        Ok(())
    }

    /// A secret of `project` alone, holding `name`'s global ciphertext.
    async fn copy_to_project(&self, name: &str, copy: &str, project: Uuid) -> Result<()> {
        self.admin
            .execute(
                "INSERT INTO secrets (id, name, encrypted_value, project_id) \
                 SELECT gen_random_uuid(), $2, encrypted_value, $3 FROM secrets WHERE name = $1",
                &[&name, &copy, &project],
            )
            .await?;
        Ok(())
    }

    async fn seed_config(&self, key: &str, value: &str) -> Result<()> {
        self.admin
            .execute(
                "INSERT INTO config_store (key, value, source, revision) \
                 VALUES ($1, $2, 'seed', 0)",
                &[&key, &value],
            )
            .await?;
        Ok(())
    }

    async fn seed_server(&self, project: Uuid, env: &Value, headers: &Value) -> Result<()> {
        self.admin
            .execute(
                "INSERT INTO mcp_servers (id, name, project_id, transport, env, headers) \
                 VALUES (gen_random_uuid(), 'server', $1, 'http', $2::text::jsonb, $3::text::jsonb)",
                &[&project, &env.to_string(), &headers.to_string()],
            )
            .await?;
        Ok(())
    }

    /// The names and scopes of every stored secret, project rows included.
    async fn secret_names(&self) -> Result<Vec<(String, bool)>> {
        let rows = self
            .admin
            .query(
                &format!(
                    "SELECT name, project_id = '{GLOBAL_PROJECT_ID}' AS is_global \
                     FROM secrets ORDER BY name, is_global"
                ),
                &[],
            )
            .await?;
        rows.iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect()
    }

    async fn config(&self) -> Result<Vec<ConfigRow>> {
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

    async fn revision(&self) -> Result<i64> {
        let row = self
            .admin
            .query_one("SELECT revision FROM config_state", &[])
            .await?;
        Ok(row.try_get(0)?)
    }

    /// Every secret row with its ciphertext and times, every config row and the revision,
    /// one line each. Two equal states mean that nothing was written between them.
    pub(super) async fn state(&self) -> Result<Vec<String>> {
        let rows = self
            .admin
            .query(
                "SELECT concat_ws(' | ', 'secret', id, name, encrypted_value, category, \
                                  coalesce(description, 'NULL'), created_at, updated_at, project_id) \
                 FROM secrets \
                 UNION ALL \
                 SELECT concat_ws(' | ', 'config', key, value, source, is_secret, revision, updated_at) \
                 FROM config_store \
                 UNION ALL \
                 SELECT concat_ws(' | ', 'revision', revision) FROM config_state \
                 ORDER BY 1",
                &[],
            )
            .await?;
        rows.iter().map(|row| Ok(row.try_get(0)?)).collect()
    }

    /// Whether the family serves the request to a caller with this admission.
    fn serves_to(&self, method: &Method, uri: &str, admission: Admission) -> Result<bool> {
        let (mut parts, ()) = Request::builder()
            .method(method.clone())
            .uri(uri)
            .body(())?
            .into_parts();
        parts.extensions.insert(admission);
        Ok(claims(&self.family, &parts))
    }

    fn serves(&self, method: Method, uri: &str) -> Result<bool> {
        self.serves_to(&method, uri, api_key_admission())
    }

    async fn list(&self) -> Result<(StatusCode, Value)> {
        self.send(Method::GET, SECRETS, None).await
    }

    async fn save(&self, body: &Value) -> Result<(StatusCode, Value)> {
        self.send(Method::POST, SECRETS, Some(body.to_string()))
            .await
    }

    /// Deletes the secret the last path segment names, sent as `segment` is written.
    async fn delete(&self, segment: &str) -> Result<(StatusCode, Value)> {
        self.send(Method::DELETE, &format!("{SECRETS}/{segment}"), None)
            .await
    }

    async fn send(
        &self,
        method: Method,
        uri: &str,
        body: Option<String>,
    ) -> Result<(StatusCode, Value)> {
        let builder = Request::builder()
            .method(method)
            .uri(uri)
            .extension(api_key_admission());
        let request = match body {
            Some(body) => builder
                .header("content-type", "application/json")
                .body(Body::from(body))?,
            None => builder.body(Body::empty())?,
        };
        self.answer(request).await
    }

    /// Saves `body` as it is, declared as `content_type`.
    async fn save_raw(
        &self,
        content_type: Option<&str>,
        body: &'static [u8],
    ) -> Result<(StatusCode, Value)> {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri(SECRETS)
            .extension(api_key_admission());
        if let Some(content_type) = content_type {
            builder = builder.header(CONTENT_TYPE, content_type);
        }
        self.answer(builder.body(Body::from(body))?).await
    }

    /// The family's check of Python's `status` to an API-key `DELETE` of `segment`. The
    /// deletion check reads only the state, so Python's body is not consulted.
    async fn check_deletion(&self, segment: &str, status: StatusCode) -> Result<ProxiedCheck> {
        let (mut parts, ()) = Request::builder()
            .method(Method::DELETE)
            .uri(format!("{SECRETS}/{segment}"))
            .body(())?
            .into_parts();
        parts.extensions.insert(api_key_admission());
        let family = &self.family;
        Ok(
            <RuntimeFamily as RouteFamily<()>>::check_proxied(family, &parts, b"", status, b"{}")
                .await,
        )
    }

    async fn answer(&self, request: Request<Body>) -> Result<(StatusCode, Value)> {
        let response = call(&self.family, request).await;
        let status = response.status();
        Ok((status, json_body(response).await))
    }
}

#[cfg(unix)]
fn detail(status: StatusCode, text: impl Into<String>) -> (StatusCode, Value) {
    (status, json!({"detail": text.into()}))
}

#[cfg(unix)]
fn internal() -> (StatusCode, Value) {
    detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

#[cfg(unix)]
pub(super) fn bad_category(category: &str) -> (StatusCode, Value) {
    detail(
        StatusCode::BAD_REQUEST,
        format!(
            "Invalid category '{category}'. Must be one of: \
             ['general', 'integration', 'llm', 'mcp_server', 'memory']"
        ),
    )
}

#[cfg(unix)]
fn deleted() -> (StatusCode, Value) {
    (StatusCode::OK, json!({"ok": true}))
}

/// What a save's answer says of the secret besides its id and times.
#[cfg(unix)]
fn saved_as(answer: &(StatusCode, Value)) -> (StatusCode, Value) {
    let (status, body) = answer;
    let secret = &body["secret"];
    (
        *status,
        json!({
            "ok": body["ok"],
            "name": secret["name"],
            "category": secret["category"],
            "description": secret["description"],
            "project_id": secret["project_id"],
            "scope": secret["scope"],
        }),
    )
}

#[cfg(unix)]
fn saved(name: &str, category: &str, description: Option<&str>) -> (StatusCode, Value) {
    (
        StatusCode::OK,
        json!({
            "ok": true,
            "name": name,
            "category": category,
            "description": description,
            "project_id": GLOBAL_PROJECT_ID,
            "scope": "global",
        }),
    )
}

/// One caller of every class, then the requests that were not admitted.
#[cfg(unix)]
fn admissions() -> Vec<(&'static str, Admission)> {
    let callers = [
        (
            "browser",
            Caller::Browser {
                user_id: "user-1".into(),
            },
        ),
        ("break_glass", Caller::BreakGlass),
        (
            "browser_confined",
            Caller::BrowserConfined(Confinement {
                user_id: "user-1".into(),
                project_id: "project-1".into(),
                session_id: None,
                run_id: None,
                expires_at: i64::MAX,
            }),
        ),
        (
            "agent",
            Caller::Agent(AgentClaims {
                kind: "session".into(),
                session_id: "session-1".into(),
                project_id: "project-1".into(),
                machine_id: "machine-1".into(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: 0,
                exp: i64::MAX,
            }),
        ),
        (
            "internal",
            Caller::Internal {
                family: "runtime",
                on_behalf: None,
            },
        ),
        (
            "daemon_owned",
            Caller::DaemonOwned {
                pipeline_execution_id: None,
                launcher: LauncherScope::unbound(),
            },
        ),
    ];
    let mut admissions = vec![("api_key", api_key_admission())];
    admissions.extend(
        callers
            .into_iter()
            .map(|(label, caller)| (label, Admission::Admitted(caller))),
    );
    admissions.push(("unauthenticated", Admission::Unauthenticated));
    admissions.push((
        "rejected",
        Admission::Rejected(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth"))),
    ));
    admissions
}

// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn list_is_metadata_only_with_sorted_categories() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        hub.seed_secret("zeta", "zeta-plaintext").await?;
        hub.seed_secret("alpha", "alpha-plaintext").await?;
        let project = Uuid::new_v4();
        db.seed_project(project).await?;
        hub.copy_to_project("alpha", "project_only", project)
            .await?;
        // `isoformat` writes six fraction digits, or none for a whole second.
        hub.admin
            .batch_execute(
                "UPDATE secrets SET created_at = '2026-01-02 03:04:05+00', \
                                    updated_at = '2026-01-02 05:04:05.0006+02'; \
                 UPDATE secrets SET category = NULL, description = NULL WHERE name = 'zeta';",
            )
            .await?;
        let stored = hub
            .admin
            .query(
                "SELECT id::text, encrypted_value FROM secrets \
                 WHERE name IN ('alpha', 'zeta') ORDER BY name",
                &[],
            )
            .await?;
        let stored: Vec<(String, String)> = stored
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<Result<_>>()?;

        assert!(
            hub.serves(Method::GET, SECRETS)?,
            "the family does not serve the secret list"
        );

        let row = |id: &str, name: &str, category: Value, description: Value| {
            json!({
                "id": id,
                "name": name,
                "category": category,
                "description": description,
                "created_at": "2026-01-02T03:04:05+00:00",
                "updated_at": "2026-01-02T03:04:05.000600+00:00",
                "project_id": GLOBAL_PROJECT_ID,
                "scope": "global",
            })
        };
        let listed = hub.list().await?;
        assert_eq!(
            listed,
            (
                StatusCode::OK,
                json!({
                    "secrets": [
                        row(&stored[0].0, "alpha", json!("llm"), json!("Seeded")),
                        row(&stored[1].0, "zeta", Value::Null, Value::Null),
                    ],
                    "categories": ["general", "integration", "llm", "mcp_server", "memory"],
                })
            )
        );
        let text = listed.1.to_string();
        for value in [
            "alpha-plaintext",
            "zeta-plaintext",
            &stored[0].1,
            &stored[1].1,
        ] {
            assert!(!text.contains(value), "the list holds a secret value");
        }

        // API-key and unconfined browser callers only; every other request is Python's.
        let mut served = Vec::new();
        for (method, uri) in [
            (Method::GET, SECRETS.to_owned()),
            (Method::POST, SECRETS.to_owned()),
            (Method::DELETE, format!("{SECRETS}/alpha")),
        ] {
            for (label, admission) in admissions() {
                if hub.serves_to(&method, &uri, admission)? {
                    served.push(format!("{method} {label}"));
                }
            }
        }
        assert_eq!(
            served,
            [
                "GET api_key",
                "GET browser",
                "POST api_key",
                "POST browser",
                "DELETE api_key",
                "DELETE browser",
            ]
        );
        Ok(())
    })
    .await
}

// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn save_rotates_secret_bound_to_existing_config_key() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        hub.seed_secret("bound", "before").await?;
        hub.seed_config(QDRANT, r#""$secret:bound""#).await?;

        assert!(
            hub.serves(Method::POST, SECRETS)?,
            "the family does not serve a bound secret's save"
        );

        let config_at = |revision| -> Vec<ConfigRow> {
            vec![(
                QDRANT.to_owned(),
                r#""$secret:bound""#.to_owned(),
                "user".to_owned(),
                true,
                revision,
            )]
        };
        let default_description = format!("Config secret for {QDRANT}");

        // A bound save with no description takes one that names the config key.
        let rotated = hub
            .save(&json!({
                "name": "  BoUnD ", "value": "rotated",
                "category": "integration", "description": null,
            }))
            .await?;
        assert_eq!(
            saved_as(&rotated),
            saved("bound", "integration", Some(&default_description))
        );
        assert_eq!(hub.list().await?.1["secrets"], json!([rotated.1["secret"]]));
        assert_eq!(hub.store.secret("bound").await?.as_deref(), Some("rotated"));
        assert_eq!(hub.revision().await?, REVISION + 1);
        assert_eq!(hub.config().await?, config_at(REVISION + 1));

        // The value is stored already, so nothing is written, and the category that
        // only a write would check is not checked.
        let before = hub.state().await?;
        for category in ["memory", "no_such_category"] {
            let again = hub
                .save(&json!({
                    "name": "bound", "value": "rotated",
                    "category": category, "description": "Ignored",
                }))
                .await?;
            assert_eq!(again, rotated, "{category}");
            assert_eq!(hub.state().await?, before, "{category}");
        }

        let described = hub
            .save(&json!({"name": "bound", "value": "third", "description": "Mine"}))
            .await?;
        assert_eq!(
            saved_as(&described),
            saved("bound", "general", Some("Mine"))
        );
        assert_eq!(described.1["secret"]["id"], rotated.1["secret"]["id"]);
        assert_eq!(hub.store.secret("bound").await?.as_deref(), Some("third"));
        assert_eq!(hub.revision().await?, REVISION + 2);
        assert_eq!(hub.config().await?, config_at(REVISION + 2));
        Ok(())
    })
    .await
}

// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn save_validates_canonical_reference_secret() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        let before = hub.state().await?;

        assert!(
            hub.serves(Method::POST, SECRETS)?,
            "the family does not serve a canonical secret's save"
        );

        // The value is judged before the category.
        for category in ["general", "no_such_category"] {
            let refused = hub
                .save(&json!({
                    "name": "FalkorDB_Password", "value": "has a space", "category": category,
                }))
                .await?;
            assert_eq!(
                refused,
                detail(
                    StatusCode::BAD_REQUEST,
                    "Secret configuration value is invalid"
                ),
                "{category}"
            );
            assert_eq!(hub.state().await?, before, "{category}");
        }

        let accepted = hub
            .save(&json!({"name": "FalkorDB_Password", "value": "Valid-Password-123"}))
            .await?;
        assert_eq!(
            saved_as(&accepted),
            saved("falkordb_password", "general", None)
        );
        assert_eq!(
            hub.store.secret("falkordb_password").await?.as_deref(),
            Some("Valid-Password-123")
        );
        assert_eq!(hub.config().await?, []);
        assert_eq!(hub.revision().await?, REVISION);

        // Any other name takes the same value.
        let unrelated = hub
            .save(&json!({"name": "unrelated", "value": "has a space"}))
            .await?;
        assert_eq!(saved_as(&unrelated), saved("unrelated", "general", None));
        Ok(())
    })
    .await
}

/// Covers database state. `failed_first_save_leaves_only_a_reusable_key_file` covers the
/// key file.
// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn save_failure_writes_nothing() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        hub.seed_secret("bound", "before").await?;
        hub.seed_config(FALKOR, r#""$secret:bound""#).await?;
        let before = hub.state().await?;

        assert!(
            hub.serves(Method::POST, SECRETS)?,
            "the family does not serve a save that fails"
        );

        let unknown_category = hub
            .save(&json!({"name": "bound", "value": "after", "category": "no_such_category"}))
            .await?;
        assert_eq!(unknown_category, bad_category("no_such_category"));
        assert_eq!(hub.state().await?, before);

        let invalid_value = hub
            .save(&json!({"name": "bound", "value": "has a space"}))
            .await?;
        assert_eq!(
            invalid_value,
            detail(
                StatusCode::BAD_REQUEST,
                "Secret configuration value is invalid"
            )
        );
        assert_eq!(hub.state().await?, before);

        // The revision is written after the secret and the config row.
        hub.admin
            .batch_execute(&format!(
                "ALTER TABLE config_state ADD CONSTRAINT held CHECK (revision <= {REVISION})"
            ))
            .await?;
        let save = json!({"name": "bound", "value": "after"});
        assert_eq!(hub.save(&save).await?, internal());
        assert_eq!(hub.state().await?, before);
        assert_eq!(hub.store.secret("bound").await?.as_deref(), Some("before"));

        hub.admin
            .batch_execute("ALTER TABLE config_state DROP CONSTRAINT held")
            .await?;
        assert_eq!(hub.save(&save).await?.0, StatusCode::OK);
        assert_eq!(hub.store.secret("bound").await?.as_deref(), Some("after"));
        Ok(())
    })
    .await
}

/// As in Python, the key file is created before the rows that need it, and stays when they
/// roll back: another process may already use it.
// The first save publishes a file-backed key with Unix permissions.
#[cfg(unix)]
#[tokio::test]
async fn failed_first_save_leaves_only_a_reusable_key_file() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::without_key_material(db).await?;
        let key_file = hub.home.path().join(".secret_kek");
        let key_rows = async || -> Result<i64> {
            let row = hub
                .admin
                .query_one("SELECT count(*) FROM secret_key_material", &[])
                .await?;
            Ok(row.try_get(0)?)
        };
        let before = hub.state().await?;
        assert!(!key_file.exists());
        assert_eq!(key_rows().await?, 0);

        // The secret is written after the key material.
        hub.admin
            .batch_execute("ALTER TABLE secrets ADD CONSTRAINT held CHECK (name <> 'first')")
            .await?;
        let save = json!({"name": "first", "value": "kept"});
        assert_eq!(hub.save(&save).await?, internal());
        assert_eq!(hub.state().await?, before);
        assert_eq!(key_rows().await?, 0);
        let left = fs::read(&key_file)?;
        assert_eq!(fs::metadata(&key_file)?.permissions().mode() & 0o777, 0o600);

        hub.admin
            .batch_execute("ALTER TABLE secrets DROP CONSTRAINT held")
            .await?;
        assert_eq!(
            saved_as(&hub.save(&save).await?),
            saved("first", "general", None)
        );
        assert!(
            fs::read(&key_file)? == left,
            "the retry replaced the key file"
        );
        assert_eq!(key_rows().await?, 1);
        assert_eq!(hub.store.secret("first").await?.as_deref(), Some("kept"));
        Ok(())
    })
    .await
}

/// Saves and deletes the embedding API key's secret, and asserts that both are refused
/// with the generic 500 and write nothing.
#[cfg(unix)]
async fn assert_embedding_secret_held(hub: &Hub, case: &str) -> Result<()> {
    let before = hub.state().await?;
    for project in [Value::Null, json!(GLOBAL_PROJECT_ID)] {
        let save = json!({"name": " Embeddings_API_Key ", "value": "after", "project_id": project});
        assert_eq!(hub.save(&save).await?, internal(), "save, {case}");
    }
    assert_eq!(
        hub.delete("Embeddings_API_Key").await?,
        internal(),
        "delete, {case}"
    );
    assert_eq!(hub.state().await?, before, "{case}");
    Ok(())
}

// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn save_refused_while_embedding_journal_active() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        hub.seed_config(JOURNAL, r#"{"run_id": "run-1", "phase": "flipping"}"#)
            .await?;

        assert!(
            hub.serves(Method::POST, SECRETS)?,
            "the family does not serve a save during an embedding switch"
        );
        assert!(
            hub.serves(Method::DELETE, &format!("{SECRETS}/embeddings_api_key"))?,
            "the family does not serve a delete during an embedding switch"
        );

        assert_embedding_secret_held(&hub, "not stored").await?;
        hub.seed_secret("embeddings_api_key", "before").await?;
        assert_embedding_secret_held(&hub, "stored, not referenced").await?;
        hub.seed_config(EMBEDDINGS, r#""$secret:embeddings_api_key""#)
            .await?;
        assert_embedding_secret_held(&hub, "stored and referenced").await?;

        // The switch holds no other secret.
        let unrelated = hub
            .save(&json!({"name": "unrelated", "value": "stored"}))
            .await?;
        assert_eq!(saved_as(&unrelated), saved("unrelated", "general", None));
        assert_eq!(
            hub.store.secret("unrelated").await?.as_deref(),
            Some("stored")
        );
        assert_eq!(hub.delete("unrelated").await?, deleted());
        Ok(())
    })
    .await
}

// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn save_refused_on_malformed_embedding_journal() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        hub.seed_secret("embeddings_api_key", "before").await?;
        hub.seed_config(JOURNAL, "null").await?;

        assert!(
            hub.serves(Method::POST, SECRETS)?,
            "the family does not serve a save beside a malformed embedding journal"
        );
        assert!(
            hub.serves(Method::DELETE, &format!("{SECRETS}/embeddings_api_key"))?,
            "the family does not serve a delete beside a malformed embedding journal"
        );

        for journal in [
            "{",
            "[]",
            r#"{"run_id": ""}"#,
            r#"{"phase": "gc"}"#,
            r#""run-1""#,
        ] {
            hub.admin
                .execute(
                    "UPDATE config_store SET value = $2 WHERE key = $1",
                    &[&JOURNAL, &journal],
                )
                .await?;
            assert_embedding_secret_held(&hub, journal).await?;
        }

        // A null journal is no switch.
        hub.admin
            .execute(
                "UPDATE config_store SET value = 'null' WHERE key = $1",
                &[&JOURNAL],
            )
            .await?;
        let save = json!({"name": "embeddings_api_key", "value": "after"});
        assert_eq!(hub.save(&save).await?.0, StatusCode::OK);
        assert_eq!(
            hub.store.secret("embeddings_api_key").await?.as_deref(),
            Some("after")
        );
        assert_eq!(hub.delete("embeddings_api_key").await?, deleted());
        Ok(())
    })
    .await
}

// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn delete_referenced_is_409() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        for name in ["in_config", "in_env", "in_headers"] {
            hub.seed_secret(name, "kept").await?;
        }
        hub.seed_config(QDRANT, r#""$secret:In_Config""#).await?;
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        db.seed_project(first).await?;
        db.seed_project(second).await?;
        hub.seed_server(first, &json!({"TOKEN": "$secret:in_env"}), &json!({}))
            .await?;
        hub.seed_server(
            second,
            &json!({}),
            &json!({"Authorization": "Bearer $secret:IN_HEADERS"}),
        )
        .await?;
        let before = hub.state().await?;

        assert!(
            hub.serves(Method::DELETE, &format!("{SECRETS}/in_config"))?,
            "the family does not serve a referenced secret's delete"
        );

        for name in ["in_config", "In_Config", "in_env", "IN_ENV", "in_headers"] {
            assert_eq!(
                hub.delete(name).await?,
                detail(
                    StatusCode::CONFLICT,
                    format!("Secret '{name}' is still referenced")
                )
            );
        }
        assert_eq!(hub.state().await?, before);
        Ok(())
    })
    .await
}

// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn delete_missing_is_404() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        let project = Uuid::new_v4();
        db.seed_project(project).await?;
        hub.seed_secret("global_only", "kept").await?;
        hub.copy_to_project("global_only", "project_only", project)
            .await?;
        hub.seed_config(QDRANT, r#""$secret:never_stored""#).await?;
        let before = hub.state().await?;

        assert!(
            hub.serves(Method::DELETE, &format!("{SECRETS}/absent"))?,
            "the family does not serve a missing secret's delete"
        );

        for (segment, name) in [
            ("absent", "absent"),
            ("%20Absent%20", " Absent "),
            ("not-a-name", "not-a-name"),
            ("never_stored", "never_stored"),
            ("project_only", "project_only"),
        ] {
            assert_eq!(
                hub.delete(segment).await?,
                detail(StatusCode::NOT_FOUND, format!("Secret '{name}' not found"))
            );
        }
        assert_eq!(hub.state().await?, before);

        // Python matches its route on the decoded path, where this is two segments.
        for segment in ["global%2Fonly", "global%2fonly", "%2F"] {
            assert!(
                !hub.serves(Method::DELETE, &format!("{SECRETS}/{segment}"))?,
                "{segment}"
            );
        }
        Ok(())
    })
    .await
}

/// Python's delete reads the embedding journal's row and scans the references as text, so
/// a config row that no save could read past does not stop it.
// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn delete_removes_an_unreferenced_secret() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        let project = Uuid::new_v4();
        db.seed_project(project).await?;
        hub.seed_secret("mine", "gone").await?;
        hub.seed_secret("other", "kept").await?;
        hub.seed_secret("embeddings_api_key", "gone").await?;
        hub.copy_to_project("mine", "mine", project).await?;
        hub.seed_config("ui.host", "{").await?;
        hub.seed_config("no.such.key", "1").await?;
        let config = hub.config().await?;

        assert!(
            hub.serves(Method::DELETE, &format!("{SECRETS}/mine"))?,
            "the family does not serve an unreferenced secret's delete"
        );

        assert_eq!(hub.delete("%20MINE").await?, deleted());
        assert_eq!(hub.delete("embeddings_api_key").await?, deleted());
        assert_eq!(
            hub.secret_names().await?,
            [("mine".to_owned(), false), ("other".to_owned(), true)],
            "the project's own secret and the other global one stay"
        );
        assert_eq!(
            hub.delete("mine").await?,
            detail(StatusCode::NOT_FOUND, "Secret 'mine' not found")
        );
        assert_eq!(hub.config().await?, config);
        assert_eq!(hub.revision().await?, REVISION);
        Ok(())
    })
    .await
}

// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn bad_category_is_400_sorted() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        let before = hub.state().await?;

        assert!(
            hub.serves(Method::POST, SECRETS)?,
            "the family does not serve a save with a bad category"
        );

        // The category is checked before the name.
        for (name, category) in [("mine", "invalid"), ("mine", "General"), ("2nd", "")] {
            assert_eq!(
                hub.save(&json!({"name": name, "value": "lost", "category": category}))
                    .await?,
                bad_category(category)
            );
        }
        for name in ["", "  ", "2nd", "a-b", "a b", "cl\u{e9}", "$secret:a"] {
            assert_eq!(
                hub.save(&json!({"name": name, "value": "lost"})).await?,
                detail(StatusCode::BAD_REQUEST, BAD_NAME),
                "{name:?}"
            );
        }
        assert_eq!(hub.state().await?, before);
        Ok(())
    })
    .await
}

// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn invalid_bodies_are_422() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        let before = hub.state().await?;

        assert!(
            hub.serves(Method::POST, SECRETS)?,
            "the family does not serve a save with an invalid body"
        );

        // The fixed text repeats nothing the body holds.
        let invalid = detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid secret request");
        for body in [
            r#"{"value": "lost"}"#,
            r#"{"name": "mine"}"#,
            r#"{"name": null, "value": "lost"}"#,
            r#"{"name": 1, "value": "lost"}"#,
            r#"{"name": ["mine"], "value": "lost"}"#,
            r#"{"name": "mine", "value": null}"#,
            r#"{"name": "mine", "value": 1}"#,
            r#"{"name": "mine", "value": {"lost": "lost"}}"#,
            r#"{"name": "mine", "value": "lost", "category": null}"#,
            r#"{"name": "mine", "value": "lost", "category": 1}"#,
            r#"{"name": "mine", "value": "lost", "description": 1}"#,
            r#"{"name": "mine", "value": "lost""#,
            "name=mine&value=lost",
            r#"["mine", "lost"]"#,
            r#""lost""#,
            "null",
            "",
        ] {
            assert_eq!(
                hub.send(Method::POST, SECRETS, Some(body.to_owned()))
                    .await?,
                invalid,
                "{body}"
            );
        }
        assert_eq!(hub.state().await?, before);

        // A member the request model does not have is ignored.
        let extra = hub
            .save(&json!({"name": "mine", "value": "kept", "extra": 1}))
            .await?;
        assert_eq!(saved_as(&extra), saved("mine", "general", None));
        assert_eq!(hub.store.secret("mine").await?.as_deref(), Some("kept"));
        Ok(())
    })
    .await
}

/// Every row but those in `project`'s scope, as [`Hub::state`] gives them.
#[cfg(unix)]
async fn state_outside(hub: &Hub, project: Uuid) -> Result<Vec<String>> {
    let project = project.to_string();
    let mut rows = hub.state().await?;
    rows.retain(|row| !row.ends_with(&project));
    Ok(rows)
}

// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn save_writes_the_given_projects_secret() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        let project = Uuid::new_v4();
        db.seed_project(project).await?;
        hub.seed_secret("bound", "global-value").await?;
        hub.seed_config(QDRANT, r#""$secret:bound""#).await?;
        let before = hub.state().await?;

        // A config key references the global secret of this name. The project's own secret
        // is no part of the config, so neither that secret nor the revision moves.
        let answer = hub
            .save(&json!({
                "name": " Bound ", "value": "project-value",
                "category": "mcp_server", "description": "Mine", "project_id": project,
            }))
            .await?;
        assert_eq!(
            saved_as(&answer),
            (
                StatusCode::OK,
                json!({
                    "ok": true,
                    "name": "bound",
                    "category": "mcp_server",
                    "description": "Mine",
                    "project_id": project,
                    "scope": "project",
                }),
            )
        );
        assert!(
            state_outside(&hub, project).await? == before,
            "the project save changed something outside its scope"
        );

        let again = hub
            .save(&json!({"name": "bound", "value": "project-update", "project_id": project}))
            .await?;
        assert_eq!(
            again.1["secret"]["id"], answer.1["secret"]["id"],
            "the second save made a new row"
        );
        assert!(
            state_outside(&hub, project).await? == before,
            "the project update changed something outside its scope"
        );

        let answers = python_store(
            &db.url,
            hub.home.path(),
            &json!([
                ["get", "bound", project, null],
                ["get", "bound", null, null]
            ]),
        )
        .await?;
        assert!(
            answers == json!(["project-update", "global-value"]),
            "Python does not read the saved value in each scope"
        );
        Ok(())
    })
    .await
}

// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn a_null_or_global_project_saves_the_global_secret() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        hub.seed_secret("bound", "before").await?;
        hub.seed_config(QDRANT, r#""$secret:bound""#).await?;

        // The global project's own id is still a config change of the keys that reference
        // the secret, so the revision moves as it does with no project.
        let mut revision = REVISION;
        for (project, value) in [(Value::Null, "first"), (json!(GLOBAL_PROJECT_ID), "second")] {
            let answer = hub
                .save(&json!({"name": "bound", "value": value, "project_id": project}))
                .await?;
            assert_eq!(
                saved_as(&answer),
                saved(
                    "bound",
                    "general",
                    Some(&format!("Config secret for {QDRANT}"))
                )
            );
            revision += 1;
            assert_eq!(hub.revision().await?, revision);
            assert!(
                hub.store.secret("bound").await?.as_deref() == Some(value),
                "the global secret is not saved"
            );
        }
        Ok(())
    })
    .await
}

// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn an_unusable_project_saves_nothing() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        let before = hub.state().await?;

        let invalid = detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid secret request");
        for project in [
            r#""""#,
            r#""not-a-project""#,
            r#""00000000-0000-0000-0000-00000000000""#,
            r#""\ud800""#,
            "1",
            "false",
            "[]",
            "{}",
        ] {
            let body = format!(r#"{{"name": "mine", "value": "lost", "project_id": {project}}}"#);
            assert_eq!(
                hub.send(Method::POST, SECRETS, Some(body)).await?,
                invalid,
                "{project}"
            );
        }

        let deleted = Uuid::new_v4();
        db.seed_project(deleted).await?;
        db.retire_project(deleted).await?;
        for (label, project) in [("absent", Uuid::new_v4()), ("deleted", deleted)] {
            let answer = hub
                .save(&json!({"name": "mine", "value": "lost", "project_id": project}))
                .await?;
            assert_eq!(
                answer,
                detail(StatusCode::BAD_REQUEST, "Unknown project"),
                "{label}"
            );
        }

        let project = Uuid::new_v4();
        db.seed_project(project).await?;
        for (name, category, expected) in [
            ("mine", "invalid", bad_category("invalid")),
            ("2nd", "general", detail(StatusCode::BAD_REQUEST, BAD_NAME)),
        ] {
            let answer = hub
                .save(&json!({
                    "name": name, "value": "lost", "category": category, "project_id": project,
                }))
                .await?;
            assert_eq!(answer, expected);
        }
        assert!(
            hub.state().await? == before,
            "a refused save wrote something"
        );
        Ok(())
    })
    .await
}

/// A save names its project in the body, so admission alone keeps a caller that is confined
/// to one project from saving any project's secret.
// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn project_scoped_callers_cannot_save() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        let mut served = Vec::new();
        for (label, admission) in admissions() {
            if hub.serves_to(&Method::POST, SECRETS, admission)? {
                served.push(label);
            }
        }
        assert_eq!(served, ["api_key", "browser"]);
        Ok(())
    })
    .await
}

// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn unreadable_bodies_write_nothing() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        let before = hub.state().await?;
        let json_type = Some("application/json");

        let unencodable = detail(StatusCode::BAD_REQUEST, "Secret text must be valid Unicode");
        for body in [
            br#"{"name": "mine", "value": "ab\ud800cd"}"#.as_slice(),
            br#"{"name": "mine", "value": "lost", "category": "\ud800"}"#,
            br#"{"name": "mine", "value": "lost", "description": "\udfff"}"#,
        ] {
            assert_eq!(
                hub.save_raw(json_type, body).await?,
                unencodable,
                "{}",
                body.escape_ascii()
            );
        }
        assert_eq!(
            hub.save_raw(json_type, br#"{"name": "mine\ud800", "value": "lost"}"#)
                .await?,
            detail(StatusCode::BAD_REQUEST, BAD_NAME)
        );
        assert_eq!(
            hub.save_raw(json_type, b"{\"name\": \"mine\", \"value\": \"\xff\"}")
                .await?,
            detail(
                StatusCode::BAD_REQUEST,
                "There was an error parsing the body"
            )
        );
        for content_type in [None, Some("text/plain")] {
            assert_eq!(
                hub.save_raw(content_type, br#"{"name": "mine", "value": "lost"}"#)
                    .await?,
                detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid secret request"),
                "{content_type:?}"
            );
        }
        assert_eq!(hub.state().await?, before);
        Ok(())
    })
    .await
}

/// The id, category, description and scope of the one secret named `name`.
#[cfg(unix)]
async fn only_row(hub: &Hub, name: &str) -> Result<(Uuid, String, Option<String>, Uuid)> {
    let row = hub
        .admin
        .query_one(
            "SELECT id, category, description, project_id FROM secrets WHERE name = $1",
            &[&name],
        )
        .await?;
    Ok((
        row.try_get(0)?,
        row.try_get(1)?,
        row.try_get(2)?,
        row.try_get(3)?,
    ))
}

// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn set_in_stores_global_secrets() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        let global = Uuid::parse_str(GLOBAL_PROJECT_ID)?;

        let first = hub
            .store
            .set_in(" Mine ", "first", "llm", Some("Described"), None)
            .await;
        assert!(first.is_ok(), "the global secret is not stored: {first:?}");
        assert_eq!(hub.store.secret("mine").await?.as_deref(), Some("first"));
        let (id, category, description, scope) = only_row(&hub, "mine").await?;
        assert_eq!(
            (category.as_str(), description.as_deref(), scope),
            ("llm", Some("Described"), global)
        );

        let second = hub
            .store
            .set_in("mine", "second", "memory", None, None)
            .await;
        assert!(second.is_ok(), "the secret is not updated: {second:?}");
        assert_eq!(hub.store.secret("mine").await?.as_deref(), Some("second"));
        assert_eq!(
            only_row(&hub, "mine").await?,
            (id, "memory".to_owned(), None, global)
        );

        let before = hub.state().await?;
        for (name, category, refusal) in [
            (
                "mine",
                "no_such_category",
                bad_category("no_such_category").1,
            ),
            (
                "not a name",
                "general",
                detail(StatusCode::BAD_REQUEST, BAD_NAME).1,
            ),
        ] {
            let refused = hub
                .store
                .set_in(name, "synthetic-value", category, None, None)
                .await;
            let message = refused.as_ref().map_err(ToString::to_string);
            assert_eq!(
                message.err().map(Value::from),
                Some(refusal["detail"].clone())
            );
            assert!(
                !format!("{refused:?}").contains("synthetic-value"),
                "the refusal carries the value"
            );
        }
        assert_eq!(hub.state().await?, before);
        Ok(())
    })
    .await
}

/// 5.2.4: a proxied deletion is checked against the state Python left. A 200 needs the
/// global row gone, a 409 needs it present and still referenced, a 404 needs it absent, and
/// any other status is not checked.
// The shared hub fixture initializes a file-backed key.
#[cfg(unix)]
#[tokio::test]
async fn proxied_deletions_are_checked() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        hub.seed_secret("present", "kept").await?;
        hub.seed_secret("in_config", "kept").await?;
        hub.seed_config(QDRANT, r#""$secret:In_Config""#).await?;
        let project = Uuid::new_v4();
        db.seed_project(project).await?;
        hub.copy_to_project("present", "project_only", project)
            .await?;
        let before = hub.state().await?;

        let mut actual = Vec::new();
        for (segment, status) in [
            ("absent", StatusCode::OK),
            ("present", StatusCode::OK),
            ("%20Present%20", StatusCode::OK),
            ("project_only", StatusCode::OK),
            ("in_config", StatusCode::CONFLICT),
            ("In_Config", StatusCode::CONFLICT),
            ("present", StatusCode::CONFLICT),
            ("absent", StatusCode::CONFLICT),
            ("absent", StatusCode::NOT_FOUND),
            ("project_only", StatusCode::NOT_FOUND),
            ("present", StatusCode::NOT_FOUND),
            ("present", StatusCode::INTERNAL_SERVER_ERROR),
            ("present", StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            let checked = hub.check_deletion(segment, status).await?;
            actual.push((format!("{segment} {}", status.as_u16()), checked));
        }

        let row = |label: &str, checked: ProxiedCheck| (label.to_owned(), checked);
        let mismatch = |pointer: &str| ProxiedCheck::Mismatch(pointer.into());
        assert_eq!(
            actual,
            vec![
                row("absent 200", ProxiedCheck::Verified),
                row("present 200", mismatch("/ok")),
                row("%20Present%20 200", mismatch("/ok")),
                row("project_only 200", ProxiedCheck::Verified),
                row("in_config 409", ProxiedCheck::Verified),
                row("In_Config 409", ProxiedCheck::Verified),
                row("present 409", mismatch("/detail")),
                row("absent 409", mismatch("/detail")),
                row("absent 404", ProxiedCheck::Verified),
                row("project_only 404", ProxiedCheck::Verified),
                row("present 404", mismatch("/detail")),
                row("present 500", ProxiedCheck::Skipped),
                row("present 422", ProxiedCheck::Skipped),
            ]
        );
        assert_eq!(hub.state().await?, before, "a check wrote state");
        Ok(())
    })
    .await
}

/// `body` in UTF-16 little-endian after its byte order mark, which `json.loads` reads.
fn utf16(body: &str) -> Vec<u8> {
    let mut bytes = vec![0xff, 0xfe];
    bytes.extend(body.encode_utf16().flat_map(u16::to_le_bytes));
    bytes
}

/// The family's screen of a save before a forward to Python reads the body as `json.loads`
/// does and lets through only an object whose `project_id` names the global scope. Duplicate
/// keys take their last value, as in Python.
#[tokio::test]
async fn only_plainly_global_saves_pass_the_forward_screen() -> Result<()> {
    let home = TempDir::new()?;
    let pool = Arc::new(Pool::build(
        "postgresql://test@127.0.0.1:1/test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-secret-screen-test".into(),
            acquire_timeout: std::time::Duration::from_secs(1),
        },
    )?);
    let family = RuntimeFamily::new(pool, home.path().to_owned());
    let screen = |method: Method, path: &str| {
        <RuntimeFamily as RouteFamily<()>>::forward_screen(&family, &method, path)
    };
    assert!(
        screen(Method::GET, SECRETS).is_none()
            && screen(Method::POST, "/api/config/secrets/k").is_none(),
        "a route other than the save is screened"
    );
    let save = screen(Method::POST, SECRETS).expect("the save is screened");
    let project = Uuid::new_v4();
    let global =
        |selector: &str| format!(r#"{{"name": "k", "value": "v", "project_id": {selector}}}"#);
    let forwarded = [
        br#"{"name": "k", "value": "v"}"#.to_vec(),
        global("null").into_bytes(),
        global(&format!(r#""{GLOBAL_PROJECT_ID}""#)).into_bytes(),
        global(&format!(r#""{}""#, GLOBAL_PROJECT_ID.to_uppercase())).into_bytes(),
        format!(r#"{{"project_id": "{project}", "name": "k", "value": "v", "project_id": null}}"#)
            .into_bytes(),
        utf16(&global("null")),
    ];
    let refused = [
        global(&format!(r#""{project}""#)).into_bytes(),
        format!(r#"{{"project_id": null, "name": "k", "value": "v", "project_id": "{project}"}}"#)
            .into_bytes(),
        utf16(&global(&format!(r#""{project}""#))),
        global(r#""mine""#).into_bytes(),
        b"[]".to_vec(),
        br#""text""#.to_vec(),
        b"not json".to_vec(),
        Vec::new(),
        b"\xff{}".to_vec(),
    ];
    let mut answers = Vec::new();
    for body in forwarded.iter().chain(&refused) {
        answers.push(match save(body) {
            None => None,
            Some(response) => {
                let status = response.status();
                let bytes = response.into_body().collect().await?.to_bytes();
                Some((status, serde_json::from_slice::<Value>(&bytes)?))
            }
        });
    }
    let refusal = Some((
        StatusCode::BAD_REQUEST,
        json!({"detail": "A project-scoped secret save is served natively only"}),
    ));
    let expected: Vec<_> = forwarded
        .iter()
        .map(|_| None)
        .chain(refused.iter().map(|_| refusal.clone()))
        .collect();
    assert!(answers == expected, "a save is screened against its scope");
    Ok(())
}
