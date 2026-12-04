//! Attachment routes read the active configuration stored in the hub database.

use std::fs::{self, DirBuilder};
use std::net::SocketAddr;
use std::os::unix::fs::DirBuilderExt;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use gobby_core::admission::{Admission, Caller};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, config_channel,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::family_start::{ActiveConfigSource, ConfigEpochSource};
use gobby_projects::ProjectsFamily;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::{interval, timeout};

use super::{common::TIMEOUT, fixture_database::ready_database};

const TOKEN: &str = "proj2-active-attachment-fixture";
const APP: &str = "gobby-gdaemon-active-attachment-test";
const MAX_FILE: &str = "chat.attachment_max_file_bytes";
const PROJECT: &str = "cf857580-e62a-548b-bfef-90be1a5fc6fc";
const MACHINE: &str = "be158faf-4266-40d5-91fd-75e7167f2bd8";
const LIMITS: &str = "/api/chat/attachments/limits";
const UPLOAD: &str = "/api/chat/attachments";

struct NoFrames;

impl FramePublisher for NoFrames {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Ok(())
    }
}

struct Fixture {
    family: ProjectsFamily,
    context: FamilyContext,
    source: ActiveConfigSource,
    _home: TempDir,
}

impl Fixture {
    async fn start(database: &RunDatabase) -> Result<Self> {
        let home = tempfile::tempdir()?;
        let files = home.path().join("files");
        DirBuilder::new().mode(0o700).create(&files)?;
        fs::write(
            home.path().join("bootstrap.yaml"),
            format!("datastore_mode: local\nfiles_home: {}\n", json!(files)),
        )?;
        fs::write(home.path().join("machine_id"), MACHINE)?;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: APP.into(),
                acquire_timeout: TIMEOUT,
            },
        )?);
        let source = ActiveConfigSource {
            pool: Arc::clone(&pool),
            token: TOKEN.into(),
        };
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::new(NoFrames),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool),
            config,
            home: home.path().to_path_buf(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions: Extensions::new(),
        });
        let family = ProjectsFamily::new();
        let routes: &dyn RouteFamily<()> = &family;
        routes
            .start(&context)
            .await
            .map_err(|error| anyhow::anyhow!("starting the Projects family: {error:?}"))?;
        Ok(Self {
            family,
            context,
            source,
            _home: home,
        })
    }

    async fn publish(&self, revision: i64, max_file: Option<i64>) -> Result<()> {
        let active_values = match max_file {
            // Python validates the total against the file limit times the file count.
            Some(limit) => json!({
                (MAX_FILE): limit,
                "chat.attachment_max_files_per_message": 2,
                "chat.attachment_max_total_bytes_per_message": limit * 2,
            }),
            None => json!({}),
        };
        let state = json!({
            "desired_values": active_values.clone(),
            "active_values": active_values,
            "desired_overrides": {},
            "pending_restart_keys": [],
            "failed_live_keys": {},
            "desired_bindings": {},
            "active_bindings": {},
        });
        self.source
            .pool
            .get()
            .await?
            .execute(
                "INSERT INTO config_active_state (deployment_token, revision, state) \
             VALUES ($1, $2, $3::text::jsonb) ON CONFLICT (deployment_token) DO UPDATE \
             SET revision = EXCLUDED.revision, state = EXCLUDED.state, published_at = now()",
                &[&TOKEN, &revision, &state.to_string()],
            )
            .await?;
        let publisher = self.context.config_publisher();
        let published = publisher.reload(|| self.source.read()).await?;
        assert!(published, "revision {revision} should advance the epoch");
        let epoch = self.context.config_epoch();
        assert_eq!(epoch.revision, revision);
        assert_eq!(
            epoch.active_values.get(MAX_FILE).and_then(Value::as_i64),
            max_file
        );
        Ok(())
    }

    async fn seed_project(&self) -> Result<()> {
        self.source
            .pool
            .get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash) \
             VALUES ('{MACHINE}', 'attachment@example.test', 'Fixture', 'unused');\n\
             INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{MACHINE}');\n\
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'Fixture');"
            ))
            .await?;
        Ok(())
    }

    async fn wait_for_project_lookup(&self) -> Result<()> {
        let observer = self.source.pool.get().await?;
        timeout(TIMEOUT, async {
            let mut poll = interval(Duration::from_millis(5));
            loop {
                let blocked = observer.query_one(
                    "SELECT EXISTS (SELECT FROM pg_locks AS l JOIN pg_stat_activity AS a USING (pid) \
                     WHERE a.datname = current_database() AND a.application_name = $1 \
                       AND l.relation = 'projects'::regclass AND NOT l.granted)",
                    &[&APP],
                ).await?.get::<_, bool>(0);
                if blocked {
                    return Ok::<(), tokio_postgres::Error>(());
                }
                poll.tick().await;
            }
        }).await.context("waiting for the upload's project lookup")??;
        Ok(())
    }

    async fn call(&self, mut request: Request<Body>) -> Result<(StatusCode, Value)> {
        request
            .extensions_mut()
            .insert(Admission::Admitted(Caller::BreakGlass));
        let family: &dyn RouteFamily<()> = &self.family;
        let claimed = family
            .route_claims()
            .iter()
            .any(|claim| claim.matches(request.method(), request.uri().path(), false));
        let peer = SocketAddr::from(([127, 0, 0, 1], 0));
        let Err(response) = family.serve_claim(&(), peer, request).await else {
            bail!("the Projects family did not answer the attachment route");
        };
        let status = response.status();
        assert!(
            !status.is_success() || claimed,
            "a successful native response must own its route"
        );
        let body = to_bytes(response.into_body(), usize::MAX).await?;
        Ok((status, serde_json::from_slice(&body)?))
    }
}

fn upload() -> Result<Request<Body>> {
    let mut body = b"--epoch\r\nContent-Disposition: form-data; name=\"file\"; filename=\"pixel.png\"\r\nContent-Type: image/png\r\n\r\n\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();
    body.extend_from_slice(format!(
        "\r\n--epoch\r\nContent-Disposition: form-data; name=\"project_id\"\r\n\r\n{PROJECT}\r\n--epoch--\r\n"
    ).as_bytes());
    Ok(Request::post(UPLOAD)
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=epoch")
        .body(Body::from(body))?)
}

#[tokio::test]
async fn limits_read_the_active_revision_and_fall_back_when_unset() -> Result<()> {
    let Some(database) = tokio::task::spawn_blocking(ready_database).await? else {
        return Ok(());
    };
    let fixture = Fixture::start(&database).await?;
    fixture.publish(1, Some(16)).await?;
    let configured = fixture
        .call(Request::get(LIMITS).body(Body::empty())?)
        .await?;
    fixture.publish(2, None).await?;
    let unset = fixture
        .call(Request::get(LIMITS).body(Body::empty())?)
        .await?;
    assert_eq!(
        configured,
        (StatusCode::OK, json!({"max_file_bytes": 16})),
        "configured revision"
    );
    assert_eq!(
        unset,
        (StatusCode::OK, json!({"max_file_bytes": 100_000_000})),
        "unset revision"
    );
    Ok(())
}

#[tokio::test]
async fn upload_keeps_the_revision_captured_before_project_lookup() -> Result<()> {
    let Some(database) = tokio::task::spawn_blocking(ready_database).await? else {
        return Ok(());
    };
    let fixture = Fixture::start(&database).await?;
    fixture.seed_project().await?;
    fixture.publish(1, Some(16)).await?;

    let (mut owner, connection) =
        tokio_postgres::connect(database.url(), tokio_postgres::NoTls).await?;
    let driver = tokio::spawn(connection);
    let lock = owner.transaction().await?;
    lock.batch_execute("LOCK TABLE projects IN ACCESS EXCLUSIVE MODE")
        .await?;
    let request = fixture.call(upload()?);
    tokio::pin!(request);
    tokio::select! {
        result = &mut request => bail!("upload returned before project lookup: {:?}", result?),
        blocked = fixture.wait_for_project_lookup() => blocked?,
    }
    fixture.publish(2, Some(15)).await?;
    lock.rollback().await?;
    drop(owner);
    driver.await??;

    let (status, body) = timeout(TIMEOUT, request).await??;
    assert_eq!(status, StatusCode::OK, "in-flight 16-byte upload: {body}");
    assert_eq!(body["size_bytes"], 16);
    assert_eq!(
        fixture.call(upload()?).await?,
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({"detail": "Attachment exceeds configured 15 byte limit"}),
        )
    );
    Ok(())
}
