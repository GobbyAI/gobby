//! Behavioral OAuth contract against a loopback authorization server and an isolated hub.

#[path = "mcp_oauth/remote.rs"]
mod remote;

use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::mcp::oauth::{OAuthError, OAuthService, OAuthTarget};
use gobby_daemon::periodic::{NativeStop, SegmentSpec, natives, steps};
use gobby_runtime::secrets::SecretStore;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use remote::{
    BACKOFF, BACKOFF_REGISTRATION, DENIAL, ECHO, HOLD_DISCOVERY, HOLD_REFRESH, MALFORMED,
    PLAIN_ONLY, Remote, browser, returned_callback,
};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{Method, Request, StatusCode, Url};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::timeout;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(4);
const WAIT_BOUND: Duration = Duration::from_secs(8);
const PYTHON_BOUND: Duration = Duration::from_secs(25);
const DEPLOYMENT: &str = "mcp-oauth-test-deployment";
const EPOCH: i64 = 14;

struct Local {
    remote: Remote,
    target: OAuthTarget,
    server_id: Uuid,
    project_id: Uuid,
    secrets: SecretStore,
    service: OAuthService,
    pool: Arc<Pool>,
    admin: Client,
    database: RunDatabase,
    home: tempfile::TempDir,
}

impl Local {
    async fn new() -> Self {
        let database = tokio::task::spawn_blocking(isolated_database)
            .await
            .expect("start the isolated database fixture");
        let remote = Remote::start()
            .await
            .expect("start a loopback-only fixture");
        let (admin, connection) = tokio_postgres::connect(database.url(), NoTls)
            .await
            .expect("open an isolated database session");
        tokio::spawn(connection);
        admin
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, $2, 'oauth-fixture-signing-placeholder')",
                &[&DEPLOYMENT, &EPOCH],
            )
            .await
            .expect("seed the fixture lease");
        let fence = WriteFence::new(DEPLOYMENT, EPOCH);
        let pool = Arc::new(
            Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-mcp-oauth-fixture".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("construct the isolated OAuth pool")
            .with_fence(fence.clone()),
        );
        let home = tempfile::tempdir().expect("create an isolated OAuth key home");
        let project_id = Uuid::parse_str(GLOBAL_PROJECT_ID).expect("parse the default project id");
        let server_id = Uuid::new_v4();
        let target = OAuthTarget::new(project_id, server_id, remote.fixture.url("/mcp"));
        let secrets = SecretStore::new(Arc::clone(&pool), home.path().to_owned());
        let service = OAuthService::new(Arc::clone(&pool), home.path().to_owned(), fence);
        Self {
            remote,
            target,
            server_id,
            project_id,
            secrets,
            service,
            pool,
            admin,
            database,
            home,
        }
    }

    fn record_name(&self) -> String {
        let url = self.remote.fixture.url("/mcp");
        let identity = format!("{}\n{}\n{url}", self.project_id, self.server_id);
        format!("mcp_oauth_{:x}", Sha256::digest(identity.as_bytes()))
    }

    async fn login(&self) -> Result<(), OAuthError> {
        self.service
            .login(&self.target, LOGIN_TIMEOUT, complete_callback)
            .await
    }

    async fn require_login(&self) {
        assert!(
            self.login().await.is_ok(),
            "interactive OAuth login did not succeed"
        );
    }

    async fn record(&self) -> Option<Value> {
        let value = self
            .secrets
            .secret_scoped(&self.record_name(), Some(self.project_id))
            .await;
        let Ok(value) = value else {
            panic!("could not read the encrypted OAuth record")
        };
        value.map(|value| {
            let Ok(decoded) = serde_json::from_str(&value) else {
                panic!("invalid OAuth record shape")
            };
            decoded
        })
    }

    async fn persist_like_python(&self, value: &Value) {
        let saved = self
            .secrets
            .set_in(
                &self.record_name(),
                &value.to_string(),
                "general",
                None,
                Some(self.project_id),
            )
            .await;
        assert!(
            saved.is_ok(),
            "could not seed the interoperable OAuth record"
        );
    }

    async fn replace_lease(&self) {
        self.admin
            .execute(
                "UPDATE deployment_runtime SET fencing_epoch = $1 WHERE deployment_token = $2",
                &[&(EPOCH + 1), &DEPLOYMENT],
            )
            .await
            .expect("replace the isolated lease");
    }

    fn python_fixture(&self, operation: &str) -> tokio::process::Command {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/mcp_oauth/check_python_record.py");
        let project = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut child = tokio::process::Command::new("uv");
        child
            .args(["run", "--no-sync", "python", "-I"])
            .arg(script)
            .arg(self.home.path())
            .arg(self.project_id.to_string())
            .arg(self.server_id.to_string())
            .arg(self.remote.fixture.url("/mcp").as_str())
            .arg(operation)
            .current_dir(project)
            .env("DATABASE_URL", self.database.url())
            .env("GOBBY_HOME", self.home.path())
            .env("GOBBY_TEST_PROTECT", "1")
            .env_remove("GOBBY_SECRET_KEK_PASSPHRASE")
            .kill_on_drop(true);
        child
    }
}

fn isolated_database() -> RunDatabase {
    let url = database_url_for_tests().expect("OAuth tests require an isolated test hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("OAuth tests require an isolated test hub");
    let identity = schema_identity();
    start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = gobby_core::postgres::connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )
    .expect("migrate the isolated OAuth fixture database")
}

async fn complete_callback(url: Url) -> io::Result<()> {
    let browser = browser()?;
    let callback = returned_callback(&browser, url).await?;
    callback_status(&browser, callback).await?;
    Ok(())
}

async fn callback_status(browser: &reqwest::Client, url: Url) -> io::Result<StatusCode> {
    browser
        .get(url)
        .send()
        .await
        .map(|response| response.status())
        .map_err(|_| io::Error::other("could not reach the local callback"))
}

fn after_expiry() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("a wall clock after the epoch")
        .as_secs_f64()
        + 25.0
}

fn token<'a>(record: &'a Value, field: &str) -> &'a str {
    record["tokens"][field].as_str().unwrap_or_default()
}

#[test]
fn oauth_cli_registers_the_native_login_command() {
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_gdaemon"))
        .args(["mcp-auth", "--help"])
        .output()
        .expect("launch native OAuth help");
    assert!(
        result.status.success(),
        "native OAuth login command is absent"
    );
}

#[test]
fn oauth_cli_refuses_an_agent_seat_before_resolving_the_server() {
    let home = tempfile::tempdir().expect("create an isolated CLI home");
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_gdaemon"))
        .args(["mcp-auth", "isolated-oauth-fixture"])
        .env_clear()
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_AGENT_RUN_ID", Uuid::new_v4().to_string())
        .env("GOBBY_SESSION_ID", Uuid::new_v4().to_string())
        .output()
        .expect("launch native OAuth from a fixture agent seat");
    assert!(!result.status.success(), "agent OAuth login was accepted");
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("operator session"),
        "native OAuth did not reject the agent seat at admission"
    );
    assert!(result.stdout.is_empty(), "agent login wrote to stdout");
}

#[tokio::test]
async fn oauth_loopback_fixture_serves_the_resource_discovery_document() {
    let remote = Remote::start().await.expect("start the isolated fixture");
    let endpoint = remote
        .fixture
        .url("/.well-known/oauth-protected-resource/mcp");
    let client = browser().expect("create the isolated fixture client");
    let result = client.get(endpoint).send().await;
    assert!(result.is_ok_and(|response| response.status() == StatusCode::OK));
}

#[tokio::test]
async fn oauth_daemon_without_a_stored_client_requests_authorization_without_network_calls() {
    let local = Local::new().await;
    let result = local
        .service
        .refresh_due(&local.target, after_expiry())
        .await;
    assert!(matches!(result, Err(OAuthError::AuthorizationRequired)));
    let fixture = &local.remote.fixture;
    assert_eq!(fixture.registration_calls.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.exchange_calls.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.refresh_calls.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.resource_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn oauth_login_discovers_uses_s256_and_reuses_the_registered_client() {
    let local = Local::new().await;
    local.require_login().await;
    let fixture = &local.remote.fixture;
    assert_eq!(fixture.registration_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.exchange_calls.load(Ordering::SeqCst), 1);
    let record = local
        .record()
        .await
        .expect("native login stores an encrypted record");
    assert!(
        fixture.is_access(token(&record, "access_token")),
        "incorrect initial token"
    );
    assert!(record["expires_at"].is_number(), "missing expiry");
    assert_eq!(
        record["resource"]["resource"].as_str(),
        Some(fixture.url("/mcp").as_str())
    );
    local.require_login().await;
    assert_eq!(
        fixture.registration_calls.load(Ordering::SeqCst),
        1,
        "client registered twice"
    );
    assert!(
        fixture.used_two_distinct_states(),
        "login reused a callback state"
    );
}

#[tokio::test]
async fn oauth_does_not_register_when_only_plain_pkce_is_supported() {
    let local = Local::new().await;
    local.remote.fixture.mode(PLAIN_ONLY);
    let result = local.login().await;
    assert!(matches!(result, Err(OAuthError::Protocol)));
    assert_eq!(
        local
            .remote
            .fixture
            .registration_calls
            .load(Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn oauth_rejects_a_stored_redirect_outside_the_callback_path_before_network() {
    let local = Local::new().await;
    local.require_login().await;
    let fixture = &local.remote.fixture;
    let mut record = local.record().await.expect("read the registered client");
    record["client"]["redirect_uris"] = serde_json::json!(["http://127.0.0.1:9/wrong"]);
    local.persist_like_python(&record).await;
    let before = fixture.resource_calls.load(Ordering::SeqCst);
    let result = local.login().await;
    assert!(matches!(result, Err(OAuthError::Callback)));
    assert_eq!(fixture.resource_calls.load(Ordering::SeqCst), before);
    assert_eq!(fixture.registration_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn oauth_native_encrypted_record_is_readable_through_python_oauth_storage() {
    let local = Local::new().await;
    local.require_login().await;
    assert!(matches!(
        local
            .service
            .refresh_due(&local.target, after_expiry())
            .await,
        Ok(true)
    ));
    let fixture = &local.remote.fixture;
    let ciphertext = local
        .admin
        .query_one(
            "SELECT encrypted_value FROM secrets WHERE name = $1 AND project_id = $2::text::uuid",
            &[&local.record_name(), &local.project_id.to_string()],
        )
        .await
        .expect("read the isolated encrypted OAuth row");
    fixture.assert_hidden(&ciphertext.get::<_, String>(0));
    let mut child = local.python_fixture("read");
    child.stdin(std::process::Stdio::null());
    let result = timeout(PYTHON_BOUND, child.output()).await;
    let Ok(Ok(result)) = result else {
        panic!("the isolated Python record reader did not run")
    };
    fixture.assert_hidden(&String::from_utf8_lossy(&result.stdout));
    fixture.assert_hidden(&String::from_utf8_lossy(&result.stderr));
    assert!(
        result.status.success(),
        "Python could not read the native OAuth record"
    );
    assert!(
        result.stdout.is_empty() && result.stderr.is_empty(),
        "unexpected Python reader output"
    );
}

#[tokio::test]
async fn oauth_callback_accepts_only_loopback_path_expected_state_and_issuer_once() {
    let local = Local::new().await;
    let login = local
        .service
        .login(&local.target, LOGIN_TIMEOUT, async |url| {
            let client = browser()?;
            let callback = returned_callback(&client, url).await?;
            let mut wrong_path = callback.clone();
            wrong_path.set_path("/unexpected");
            assert!(!callback_status(&client, wrong_path).await?.is_success());
            for (key, replacement) in [("state", "incorrect-state"), ("iss", "http://127.0.0.1:1")]
            {
                let values: Vec<_> = callback.query_pairs().into_owned().collect();
                let mut invalid = callback.clone();
                invalid.set_query(None);
                invalid
                    .query_pairs_mut()
                    .extend_pairs(values.iter().map(|(name, value)| {
                        (
                            name.as_str(),
                            if name == key {
                                replacement
                            } else {
                                value.as_str()
                            },
                        )
                    }));
                assert!(!callback_status(&client, invalid).await?.is_success());
            }
            assert!(
                callback_status(&client, callback.clone())
                    .await?
                    .is_success()
            );
            let replay = callback_status(&client, callback).await;
            assert!(
                !replay.is_ok_and(|status| status.is_success()),
                "callback replay was accepted"
            );
            Ok(())
        })
        .await;
    assert!(
        login.is_ok(),
        "the valid callback did not complete OAuth login"
    );
    assert_eq!(
        local.remote.fixture.exchange_calls.load(Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn oauth_denied_consent_does_not_exchange_or_return_provider_text() {
    let local = Local::new().await;
    local.remote.fixture.mode(DENIAL);
    let result = local.login().await;
    local.remote.fixture.assert_hidden(&format!("{result:?}"));
    assert!(
        matches!(result, Err(OAuthError::ConsentDenied)),
        "denial was not classified"
    );
    assert_eq!(
        local.remote.fixture.exchange_calls.load(Ordering::SeqCst),
        0
    );
    assert!(
        local
            .record()
            .await
            .is_none_or(|state| state["tokens"].is_null())
    );
}

#[tokio::test]
async fn oauth_discovery_rejects_the_wrong_issuer_before_registration() {
    let local = Local::new().await;
    let other = Remote::start()
        .await
        .expect("start the second fixture issuer");
    local
        .remote
        .fixture
        .advertise_issuer(other.fixture.url("/"));
    let result = local.login().await;
    assert!(matches!(result, Err(OAuthError::DisallowedEndpoint)));
    assert_eq!(
        local
            .remote
            .fixture
            .registration_calls
            .load(Ordering::SeqCst),
        0
    );
    assert_eq!(other.fixture.registration_calls.load(Ordering::SeqCst), 0);
    assert_eq!(local.remote.fixture.token_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn oauth_callback_times_out_without_an_exchange() {
    let local = Local::new().await;
    let result = local
        .service
        .login(&local.target, Duration::from_secs(1), async |_| Ok(()))
        .await;
    assert!(
        matches!(result, Err(OAuthError::CallbackExpired)),
        "missing bounded callback wait"
    );
    assert_eq!(
        local.remote.fixture.exchange_calls.load(Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn oauth_concurrent_refresh_reloads_rotation_and_persists_before_return() {
    let local = Local::new().await;
    local.require_login().await;
    let now = after_expiry();
    let (first, second) = tokio::join!(
        local.service.refresh_due(&local.target, now),
        local.service.refresh_due(&local.target, now),
    );
    assert!(matches!(
        (&first, &second),
        (Ok(true), Ok(false)) | (Ok(false), Ok(true))
    ));
    let fixture = &local.remote.fixture;
    assert_eq!(fixture.refresh_calls.load(Ordering::SeqCst), 1);
    let record = local.record().await.expect("the rotated record is present");
    assert!(
        fixture.is_rotated_access(token(&record, "access_token")),
        "old access token persisted"
    );
    assert!(
        fixture.is_rotated_refresh(token(&record, "refresh_token")),
        "old refresh token persisted"
    );
}

#[tokio::test]
async fn oauth_reload_uses_the_token_written_while_python_holds_the_lock() {
    let local = Local::new().await;
    local.require_login().await;
    let digest = Sha256::digest(local.record_name().as_bytes());
    let high = i64::from(u32::from_be_bytes(
        digest[..4].try_into().expect("first key word"),
    ));
    let low = i64::from(u32::from_be_bytes(
        digest[4..8].try_into().expect("second key word"),
    ));
    let mut python = local
        .python_fixture("rotate")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start the isolated Python writer");
    let mut input = python.stdin.take().expect("Python fixture input");
    let mut output = BufReader::new(python.stdout.take().expect("Python fixture output"));
    let mut locked = String::new();
    let ready = timeout(PYTHON_BOUND, output.read_line(&mut locked)).await;
    assert!(
        matches!(ready, Ok(Ok(_))) && locked == "locked\n",
        "Python did not take its OAuth lock"
    );
    let refresh = local.service.refresh_due(&local.target, after_expiry());
    let release = async {
        timeout(WAIT_BOUND, async {
            loop {
                let row = local.admin.query_one(
                    "SELECT EXISTS (
                        SELECT 1 FROM pg_locks
                        WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1
                          AND classid::bigint = $1 AND objid::bigint = $2
                          AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                    )",
                    &[&high, &low],
                ).await.expect("read pending advisory locks");
                if row.get::<_, bool>(0) { break; }
            }
        }).await.expect("native refresh waits on the Python-compatible lock");
        let fixture = &local.remote.fixture;
        assert_eq!(fixture.refresh_calls.load(Ordering::SeqCst), 0);
        let replacement = fixture.rotated_token_response().to_string();
        input
            .write_all(replacement.as_bytes())
            .await
            .expect("pass the synthetic replacement privately");
        input
            .write_all(b"\n")
            .await
            .expect("complete the fixture input");
        input.shutdown().await.expect("close the fixture input");
        let exit = timeout(PYTHON_BOUND, python.wait_with_output()).await;
        let Ok(Ok(exit)) = exit else {
            panic!("the isolated Python writer did not finish")
        };
        assert!(
            exit.status.success(),
            "Python did not save the rotated OAuth state"
        );
        fixture.assert_hidden(&String::from_utf8_lossy(&exit.stderr));
        assert!(exit.stderr.is_empty(), "unexpected Python writer output");
    };
    let (result, ()) = tokio::join!(refresh, release);
    assert!(
        matches!(result, Ok(false)),
        "the already-fresh record was not reused"
    );
    let fixture = &local.remote.fixture;
    assert_eq!(fixture.refresh_calls.load(Ordering::SeqCst), 0);
    let request = Request::new(Method::GET, fixture.url("/mcp"));
    let response = local.service.send(&local.target, request).await;
    assert!(response.is_ok_and(|reply| reply.status() == StatusCode::NO_CONTENT));
    assert_eq!(fixture.rotated_bearer_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn oauth_registration_backoff_is_persisted_without_a_client_or_tokens() {
    let local = Local::new().await;
    local.remote.fixture.mode(BACKOFF_REGISTRATION);
    let before = after_expiry() - 25.0;
    assert!(matches!(local.login().await, Err(OAuthError::RateLimited)));
    let record = local
        .record()
        .await
        .expect("load persisted registration backoff");
    assert!(record["client"].is_null() && record["tokens"].is_null());
    assert!(
        record["retry_not_before"]
            .as_f64()
            .is_some_and(|retry| retry >= before + 17.0)
    );
    assert!(matches!(local.login().await, Err(OAuthError::RateLimited)));
    assert_eq!(
        local
            .remote
            .fixture
            .registration_calls
            .load(Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn oauth_retry_after_is_persisted_and_prevents_an_early_retry() {
    let local = Local::new().await;
    local.require_login().await;
    local.remote.fixture.mode(BACKOFF);
    let now = after_expiry();
    assert!(matches!(
        local.service.refresh_due(&local.target, now).await,
        Err(OAuthError::RateLimited)
    ));
    let record = local.record().await.expect("load persisted backoff");
    assert!(
        record["retry_not_before"]
            .as_f64()
            .is_some_and(|retry| retry >= now + 17.0)
    );
    assert!(matches!(
        local.service.refresh_due(&local.target, now + 1.0).await,
        Ok(false)
    ));
    assert_eq!(local.remote.fixture.refresh_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn oauth_refresh_rejects_changed_metadata_without_contacting_a_token_endpoint() {
    let local = Local::new().await;
    local.require_login().await;
    let other = Remote::start()
        .await
        .expect("start a distinct token endpoint");
    local
        .remote
        .fixture
        .advertise_token_endpoint(other.fixture.url("/token"));
    let initial_calls = local.remote.fixture.token_calls.load(Ordering::SeqCst);
    let result = local
        .service
        .refresh_due(&local.target, after_expiry())
        .await;
    assert!(matches!(result, Err(OAuthError::AuthorizationRequired)));
    assert_eq!(
        local.remote.fixture.token_calls.load(Ordering::SeqCst),
        initial_calls
    );
    assert_eq!(other.fixture.token_calls.load(Ordering::SeqCst), 0);
    // An isolated request without credentials proves that accepting the changed endpoint
    // would be visible to the zero-contact assertion above.
    let client = browser().expect("create the isolated control client");
    let reached = client.post(other.fixture.url("/token")).send().await;
    assert!(reached.is_ok());
    assert_eq!(other.fixture.token_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn oauth_refresh_does_not_follow_a_token_endpoint_redirect() {
    let local = Local::new().await;
    local.require_login().await;
    let other = Remote::start()
        .await
        .expect("start an isolated redirect destination");
    local
        .remote
        .fixture
        .redirect_token_to(other.fixture.url("/token"));
    let initial_calls = local.remote.fixture.token_calls.load(Ordering::SeqCst);
    let result = local
        .service
        .refresh_due(&local.target, after_expiry())
        .await;
    assert!(result.is_err(), "a token endpoint redirect was accepted");
    assert_eq!(
        local.remote.fixture.token_calls.load(Ordering::SeqCst),
        initial_calls + 1
    );
    assert_eq!(other.fixture.token_calls.load(Ordering::SeqCst), 0);
    // A one-hop control carries no credentials and proves the fixture emits a real redirect.
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::limited(1))
        .timeout(Duration::from_secs(3))
        .build()
        .expect("create the isolated redirect control client");
    let reached = client.post(local.remote.fixture.url("/token")).send().await;
    assert!(reached.is_ok());
    assert_eq!(other.fixture.token_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn oauth_lease_loss_or_replacement_while_refresh_is_in_flight_refuses_the_write() {
    for replaced in [false, true] {
        let (result, state_preserved) = refresh_across_lease_loss(replaced).await;
        assert!(
            matches!(result, Err(OAuthError::StaleLease)),
            "lease loss did not reject the write (replaced={replaced})"
        );
        assert!(
            state_preserved,
            "stale refresh changed stored OAuth state (replaced={replaced})"
        );
    }
}

#[tokio::test]
async fn oauth_refresh_dispatch_refuses_a_lease_lost_during_issuer_discovery() {
    let local = Local::new().await;
    local.require_login().await;
    let fixture = &local.remote.fixture;
    fixture.mode(HOLD_DISCOVERY);
    let before = fixture.token_calls.load(Ordering::SeqCst);
    let (result, ()) = tokio::join!(
        local.service.refresh_due(&local.target, after_expiry()),
        revoke_during_discovery(&local),
    );
    assert!(matches!(result, Err(OAuthError::StaleLease)));
    assert_eq!(fixture.token_calls.load(Ordering::SeqCst), before);
}

#[tokio::test]
async fn oauth_registration_dispatch_refuses_a_lease_lost_during_issuer_discovery() {
    let local = Local::new().await;
    let fixture = &local.remote.fixture;
    fixture.mode(HOLD_DISCOVERY);
    let (result, ()) = tokio::join!(local.login(), revoke_during_discovery(&local));
    assert!(matches!(result, Err(OAuthError::StaleLease)));
    assert_eq!(fixture.registration_calls.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.token_calls.load(Ordering::SeqCst), 0);
}

async fn revoke_during_discovery(local: &Local) {
    let fixture = &local.remote.fixture;
    timeout(WAIT_BOUND, fixture.discovery_arrived.notified())
        .await
        .expect("issuer discovery reached the loopback fixture");
    local.pool.revoke_fence();
    fixture.release_discovery.notify_one();
}

#[tokio::test]
async fn oauth_code_dispatch_refuses_a_lease_lost_after_the_callback() {
    let local = Local::new().await;
    let result = local
        .service
        .login(&local.target, LOGIN_TIMEOUT, async |url| {
            complete_callback(url).await?;
            local.pool.revoke_fence();
            Ok(())
        })
        .await;
    assert!(matches!(result, Err(OAuthError::StaleLease)));
    assert_eq!(
        local.remote.fixture.exchange_calls.load(Ordering::SeqCst),
        0
    );
}

async fn refresh_across_lease_loss(replaced: bool) -> (Result<bool, OAuthError>, bool) {
    let local = Local::new().await;
    local.require_login().await;
    let original = local
        .record()
        .await
        .expect("read the original fixture state");
    local.remote.fixture.mode(HOLD_REFRESH);
    let revoke = async {
        timeout(WAIT_BOUND, local.remote.fixture.refresh_arrived.notified())
            .await
            .expect("a refresh reaches the isolated token endpoint");
        if replaced {
            local.replace_lease().await;
        } else {
            local.pool.revoke_fence();
        }
        local.remote.fixture.release_refresh.notify_one();
    };
    let (result, ()) = tokio::join!(
        local.service.refresh_due(&local.target, after_expiry()),
        revoke
    );
    (result, local.record().await.as_ref() == Some(&original))
}

#[tokio::test]
async fn oauth_keepalive_refreshes_a_due_registration_and_obeys_stop() {
    let local = Local::new().await;
    local.require_login().await;
    let mut expired = local
        .record()
        .await
        .expect("read the registered fixture state");
    expired["expires_at"] = serde_json::json!(after_expiry() - 26.0);
    local.persist_like_python(&expired).await;
    let targets = [OAuthTarget::new(
        local.project_id,
        local.server_id,
        local.remote.fixture.url("/mcp"),
    )];
    let fixture = &local.remote.fixture;
    fixture.mode(HOLD_REFRESH);
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let stop_after_refresh_starts = async {
        fixture.refresh_arrived.notified().await;
        fixture.release_refresh.notify_one();
        stop.send(true).expect("stop the keepalive");
    };
    timeout(WAIT_BOUND, async {
        tokio::join!(
            local.service.keepalive(&targets, stopping),
            stop_after_refresh_starts
        );
    })
    .await
    .expect("keepalive refreshes and stops within the bound");
    let state = local.record().await.expect("read the keepalive state");
    assert!(fixture.is_rotated_access(token(&state, "access_token")));
    assert_eq!(fixture.refresh_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn periodic_oauth_keepalive_reads_enabled_targets_on_each_tick() {
    const GROUP: &str = "mcp-oauth-keepalive";
    const STEP: &str = "oauth-keepalive";
    const TICK_SECONDS: u64 = 1_900_000_000;

    let mut entries = natives::registered().filter(|entry| entry.group == GROUP);
    let entry = entries
        .next()
        .expect("periodic OAuth keepalive is registered");
    assert!(
        entries.next().is_none(),
        "OAuth keepalive has one native entry"
    );
    assert_eq!(entry.step, STEP);
    let group = steps::groups()
        .into_iter()
        .find(|group| group.group == GROUP)
        .expect("existing periodic OAuth group");
    assert_eq!(group.cadence.first_run, Duration::ZERO);
    assert_eq!(group.cadence.next, Duration::from_secs(60));
    assert_eq!(
        group.segments,
        [SegmentSpec::Python {
            steps: vec![STEP.to_owned()]
        }],
    );

    let local = Local::new().await;
    local.require_login().await;
    let url = local.remote.fixture.url("/mcp").to_string();
    local
        .admin
        .execute(
            "INSERT INTO mcp_servers (id, project_id, name, transport, url, enabled, requires_oauth)
             VALUES ($1, $2, 'fixture-oauth', 'http', $3, false, true)",
            &[&local.server_id, &local.project_id, &url],
        )
        .await
        .expect("register a disabled OAuth target");

    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let family = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&local.pool)),
        config,
        home: local.home.path().into(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Default::default(),
    });
    let fence = WriteFence::new(DEPLOYMENT, EPOCH);
    let context = natives::NativeContext {
        database_url: local.database.url(),
        home: local.home.path(),
        fence: Some(&fence),
        family: Some(&family),
        native_families: None,
        clock: Some(|| UNIX_EPOCH + Duration::from_secs(TICK_SECONDS)),
    };
    let cut = entry.cut.expect("OAuth keepalive has a cut owner");
    assert_eq!(cut.id, "CP-WAVE5-CUT");
    assert!(
        !(cut.active)(cut.id, &context),
        "the native owner stays dormant"
    );
    let step = (entry.construct)(&context).expect("construct the admitted native step");
    let (_stop, stopping) = tokio::sync::watch::channel(false);
    let mut record = local
        .record()
        .await
        .expect("read the persisted OAuth record");
    let fixture = &local.remote.fixture;

    for (enabled, seconds_until_expiry, expected_calls) in
        [(false, 600, 0), (true, 601, 0), (true, 600, 1)]
    {
        local
            .admin
            .execute(
                "UPDATE mcp_servers SET enabled = $1 WHERE id = $2",
                &[&enabled, &local.server_id],
            )
            .await
            .expect("update the current target inventory");
        record["expires_at"] = serde_json::json!(TICK_SECONDS + seconds_until_expiry);
        local.persist_like_python(&record).await;

        let outcome = timeout(WAIT_BOUND, step.run(NativeStop(stopping.clone())))
            .await
            .expect("OAuth keepalive completes one bounded tick");
        assert!(outcome.ok, "the native tick should complete: {outcome:?}");
        assert_eq!(
            fixture.refresh_calls.load(Ordering::SeqCst),
            expected_calls,
            "enabled={enabled}, seconds_until_expiry={seconds_until_expiry}",
        );
    }
    let rotated = local
        .record()
        .await
        .expect("read the refreshed OAuth record");
    assert!(fixture.is_rotated_access(token(&rotated, "access_token")));
}

#[derive(Clone, Default)]
struct Trace(Arc<Mutex<Vec<u8>>>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Trace {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Write for Trace {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .expect("fixture trace mutex")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn oauth_echoes_and_malformed_replies_never_expose_credentials_in_trace_or_errors() {
    let trace = Trace::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(trace.clone())
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);
    for mode in [ECHO, MALFORMED] {
        let local = Local::new().await;
        local.require_login().await;
        local.remote.fixture.mode(mode);
        let result = local
            .service
            .refresh_due(&local.target, after_expiry())
            .await;
        assert!(result.is_err(), "the malformed token response was accepted");
        local.remote.fixture.assert_hidden(&format!("{result:?}"));
        let trace = trace.0.lock().expect("fixture trace mutex");
        local
            .remote
            .fixture
            .assert_hidden(&String::from_utf8_lossy(&trace));
    }
}

#[tokio::test]
async fn oauth_sends_no_credential_to_changed_identity_or_cross_origin_redirect() {
    let local = Local::new().await;
    local.require_login().await;
    let other = Remote::start()
        .await
        .expect("start a distinct local origin");
    let original = &local.remote.fixture;
    for target in [
        OAuthTarget::new(local.project_id, Uuid::new_v4(), original.url("/mcp")),
        OAuthTarget::new(Uuid::new_v4(), local.server_id, original.url("/mcp")),
        OAuthTarget::new(local.project_id, local.server_id, other.fixture.url("/mcp")),
    ] {
        assert!(matches!(
            local.service.refresh_due(&target, after_expiry()).await,
            Err(OAuthError::AuthorizationRequired)
        ));
    }
    assert_eq!(other.fixture.registration_calls.load(Ordering::SeqCst), 0);
    let foreign = Request::new(Method::GET, other.fixture.url("/mcp"));
    assert!(matches!(
        local.service.send(&local.target, foreign).await,
        Err(OAuthError::DisallowedEndpoint)
    ));
    original.redirect_to(other.fixture.url("/mcp"));
    let redirect = Request::new(Method::GET, original.url("/redirect"));
    let result = local.service.send(&local.target, redirect).await;
    assert!(
        matches!(result, Err(OAuthError::DisallowedEndpoint))
            || result.is_ok_and(|reply| reply.status().is_redirection())
    );
    assert_eq!(
        other.fixture.resource_calls.load(Ordering::SeqCst),
        0,
        "a foreign origin was contacted"
    );
}

#[tokio::test]
async fn oauth_authenticated_send_delivers_the_bearer_to_the_configured_origin() {
    let local = Local::new().await;
    local.require_login().await;
    assert!(matches!(
        local
            .service
            .refresh_due(&local.target, after_expiry())
            .await,
        Ok(true)
    ));
    let fixture = &local.remote.fixture;
    let resource = Request::new(Method::GET, fixture.url("/mcp"));
    let result = local.service.send(&local.target, resource).await;
    assert!(result.is_ok_and(|reply| reply.status() == StatusCode::NO_CONTENT));
}

#[derive(Default)]
struct ChangingDns(AtomicUsize);

impl Resolve for ChangingDns {
    fn resolve(&self, _: Name) -> Resolving {
        let attempt = self.0.fetch_add(1, Ordering::SeqCst);
        let ip = if attempt == 0 {
            Ipv4Addr::LOCALHOST
        } else {
            Ipv4Addr::new(127, 0, 0, 2)
        };
        let address = SocketAddr::new(IpAddr::V4(ip), 0);
        Box::pin(async move { Ok(Box::new([address].into_iter()) as Addrs) })
    }
}

#[tokio::test]
async fn oauth_connection_uses_the_validated_address_without_a_second_dns_lookup() {
    let remote = Remote::start().await.expect("start an isolated origin");
    let mut endpoint = remote
        .fixture
        .url("/.well-known/oauth-protected-resource/mcp");
    endpoint
        .set_host(Some("localhost"))
        .expect("use the loopback hostname");
    let target = OAuthTarget::new(Uuid::new_v4(), Uuid::new_v4(), endpoint.clone());
    let resolver = Arc::new(ChangingDns::default());
    let client = target.pinned_http(&endpoint, resolver.clone()).await;
    let Ok(client) = client else {
        panic!("the validated endpoint did not produce a client")
    };
    let response = client.get(endpoint).send().await;
    assert!(response.is_ok_and(|reply| reply.status() == StatusCode::OK));
    assert_eq!(resolver.0.load(Ordering::SeqCst), 1);
}

#[test]
fn oauth_discovery_blocks_nonpublic_resolutions_for_nonlocal_servers() {
    let target = OAuthTarget::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        Url::parse("https://mcp.example.invalid/mcp").expect("a synthetic public origin"),
    );
    let endpoint = Url::parse("https://auth.example.invalid/token").expect("a synthetic endpoint");
    for address in [
        "127.0.0.1",
        "10.0.0.9",
        "169.254.169.254",
        "::1",
        "fe80::1",
        "fc00::1",
    ] {
        let address = address.parse().expect("a fixture address");
        assert!(matches!(
            target.validate_discovered_endpoint(&endpoint, &[address]),
            Err(OAuthError::DisallowedEndpoint)
        ));
    }
    let address = "93.184.216.34".parse().expect("a fixture public address");
    assert!(
        target
            .validate_discovered_endpoint(&endpoint, &[address])
            .is_ok()
    );
    let insecure =
        Url::parse("http://auth.example.invalid/token").expect("an insecure synthetic endpoint");
    assert!(matches!(
        target.validate_discovered_endpoint(&insecure, &[address]),
        Err(OAuthError::DisallowedEndpoint)
    ));
}

#[test]
fn oauth_discovery_blocks_link_local_resolutions_even_for_loopback_resources() {
    let target = OAuthTarget::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        Url::parse("http://127.0.0.1/mcp").expect("a loopback origin"),
    );
    let endpoint = Url::parse("https://auth.example.invalid/token").expect("a synthetic endpoint");
    for address in ["169.254.169.254", "fe80::1", "::ffff:169.254.169.254"] {
        let address = address.parse().expect("a fixture link-local address");
        assert!(matches!(
            target.validate_discovered_endpoint(&endpoint, &[address]),
            Err(OAuthError::DisallowedEndpoint)
        ));
    }
}
