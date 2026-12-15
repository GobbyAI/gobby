#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use gobby_core::admission::{Admission, Caller};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_cron::family::CronFamily;
use serde_json::Value;
use tower_service::Service;
use uuid::{Uuid, uuid};

use super::TestDb;

pub const MACHINE: Uuid = uuid!("21000000-0000-4000-8000-000000000002");
const NAMESPACE: Uuid = uuid!("5d1e0c6a-2b47-4f0e-9a3c-7e1f2d4b6a80");

#[cfg(unix)]
pub fn trusted_files_home() -> Result<tempfile::TempDir> {
    let home = tempfile::tempdir()?;
    std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700))?;
    Ok(home)
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub bytes: Bytes,
}

impl Reply {
    pub fn json(&self) -> Result<Value> {
        Ok(serde_json::from_slice(&self.bytes)?)
    }
}

pub fn family(db: &TestDb) -> Result<CronFamily> {
    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-cron-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    Ok(CronFamily::with_pool(Arc::new(pool)))
}

pub fn request(
    method: Method,
    path: &str,
    body: &Value,
    caller: Option<Caller>,
) -> Result<Request<Body>> {
    let mut request = Request::builder().method(method).uri(path);
    let body = if body.is_null() {
        Body::empty()
    } else {
        request = request.header("content-type", "application/json");
        Body::from(serde_json::to_vec(body)?)
    };
    let mut request = request.body(body)?;
    if let Some(caller) = caller {
        request.extensions_mut().insert(Admission::Admitted(caller));
    }
    Ok(request)
}

pub async fn send(family: &CronFamily, request: Request<Body>) -> Result<Reply> {
    let route: &dyn RouteFamily<()> = family;
    let (parts, body) = request.into_parts();
    assert!(
        route.claims(&parts),
        "Cron did not claim {} {}",
        parts.method,
        parts.uri.path()
    );
    let request = Request::from_parts(parts, body);
    let response = route.router().as_service().call(request).await?;
    let (parts, body) = response.into_parts();
    Ok(Reply {
        status: parts.status,
        headers: parts.headers,
        bytes: to_bytes(body, usize::MAX).await?,
    })
}

pub struct Case {
    pub fixture: Value,
    pub project: Uuid,
    name: String,
}

impl Case {
    pub fn http(name: &str) -> Result<Self> {
        Self::load(format!("catalog_cron_http_{name}"))
    }

    pub fn load(name: String) -> Result<Self> {
        Ok(Self {
            fixture: serde_json::from_slice(&std::fs::read(
                corpus().join(format!("{name}.json")),
            )?)?,
            project: Uuid::new_v5(&NAMESPACE, name.as_bytes()),
            name,
        })
    }

    pub async fn seed(&self, db: &TestDb) -> Result<()> {
        self.seed_identity(db).await?;
        self.seed_rows(db).await
    }

    pub async fn seed_identity(&self, db: &TestDb) -> Result<()> {
        let user = uuid!("21000000-0000-4000-8000-000000000001");
        db.client.execute(
            "INSERT INTO users (id,email,name,password_hash) VALUES ($1,'cron-test@example.invalid','Cron fixture','fixture')",
            &[&user],
        ).await?;
        db.client
            .execute(
                "INSERT INTO machines (id,owner_user_id) VALUES ($1,$2)",
                &[&MACHINE, &user],
            )
            .await?;
        for seed in self.fixture["seed"]
            .as_array()
            .context("expected a fixture seed array")?
        {
            if let Some(project) = seed.get("project") {
                let name = match project["as"].as_str() {
                    Some(label) => format!("{}/{label}", self.name),
                    None => self.name.clone(),
                };
                let id = Uuid::new_v5(&NAMESPACE, name.as_bytes());
                db.client
                    .execute(
                        "INSERT INTO projects (id,name) VALUES ($1,$2)",
                        &[&id, &name.replace('/', "-")],
                    )
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn seed_rows(&self, db: &TestDb) -> Result<()> {
        for seed in self.fixture["seed"]
            .as_array()
            .context("expected a fixture seed array")?
        {
            if let Some(file) = seed["sql"].as_str() {
                db.client
                    .batch_execute(&std::fs::read_to_string(corpus().join("seeds").join(file))?)
                    .await?;
            }
        }
        Ok(())
    }

    pub fn request(&self) -> Result<Request<Body>> {
        let recorded = &self.fixture["request"];
        let mut path = recorded["path"]
            .as_str()
            .context("expected HTTP path")?
            .to_owned();
        for (index, (key, value)) in recorded["query"]
            .as_object()
            .context("expected a query object")?
            .iter()
            .enumerate()
        {
            let separator = if index == 0 { '?' } else { '&' };
            let value = match value.as_str() {
                Some(value) => value.to_owned(),
                None => value.to_string(),
            };
            path.push_str(&format!("{separator}{key}={value}"));
        }
        let method = recorded["method"]
            .as_str()
            .context("expected HTTP method")?
            .parse()?;
        request(method, &path, &recorded["body"], Some(Caller::BreakGlass))
    }

    pub fn assert_status(&self, reply: &Reply) {
        assert_eq!(
            Some(u64::from(reply.status.as_u16())),
            self.fixture["response"]["status"].as_u64(),
            "{} status",
            self.name
        );
        assert_eq!(
            reply.headers["content-type"], "application/json",
            "{} content type",
            self.name
        );
    }

    pub fn assert_body(&self, expected: &Value, actual: &Value) {
        assert_value(
            expected,
            actual,
            "/response/body",
            &self.fixture["mask"],
            &self.name,
        );
    }

    pub fn assert_tool_result(&self, expected: &Value, actual: &Value) {
        assert_value(
            expected,
            actual,
            "/response/result",
            &self.fixture["mask"],
            &self.name,
        );
    }
}

fn corpus() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/v3"
    ))
}

fn assert_value(expected: &Value, actual: &Value, pointer: &str, masks: &Value, name: &str) {
    if masks
        .as_array()
        .is_some_and(|masks| masks.iter().any(|mask| mask == pointer))
    {
        return;
    }
    match expected {
        Value::Object(expected) => {
            let actual = actual
                .as_object()
                .unwrap_or_else(|| panic!("{name} {pointer}: expected object"));
            assert_eq!(
                expected.keys().collect::<std::collections::BTreeSet<_>>(),
                actual.keys().collect::<std::collections::BTreeSet<_>>(),
                "{name} {pointer} keys"
            );
            for (key, value) in expected {
                assert_value(
                    value,
                    &actual[key],
                    &format!("{pointer}/{key}"),
                    masks,
                    name,
                );
            }
        }
        Value::Array(expected) => {
            let actual = actual
                .as_array()
                .unwrap_or_else(|| panic!("{name} {pointer}: expected array"));
            assert_eq!(expected.len(), actual.len(), "{name} {pointer} length");
            for (index, (expected, actual)) in expected.iter().zip(actual).enumerate() {
                assert_value(expected, actual, &format!("{pointer}/{index}"), masks, name);
            }
        }
        Value::String(marker) if marker.starts_with("@uuid:") => {
            assert!(
                actual
                    .as_str()
                    .is_some_and(|value| Uuid::parse_str(value).is_ok()),
                "{name} {pointer}: expected UUID"
            );
        }
        Value::String(marker) if marker == "@ts@" => {
            assert!(
                actual
                    .as_str()
                    .is_some_and(|value| chrono::DateTime::parse_from_rfc3339(value).is_ok()),
                "{name} {pointer}: expected timestamp"
            );
        }
        _ => assert_eq!(expected, actual, "{name} {pointer}"),
    }
}
