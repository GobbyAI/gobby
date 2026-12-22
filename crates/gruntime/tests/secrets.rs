//! Secret envelope and credential sealing against Python's committed vector and
//! the isolated PostgreSQL test hub.

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::panic::AssertUnwindSafe;
#[cfg(unix)]
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
#[cfg(unix)]
use base64::Engine as _;
#[cfg(unix)]
use base64::engine::general_purpose::STANDARD;
#[cfg(unix)]
use fernet::Fernet;
use futures_util::FutureExt;
use gobby_core::postgres_pool::{Pool, PoolSettings};
#[cfg(unix)]
use gobby_runtime::secrets::publish_private_file;
use gobby_runtime::secrets::{SecretError, SecretStore};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub};
use serde_json::Value;
use tempfile::TempDir;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

const VECTOR: &str = include_str!("fixtures/secret_seal_vector.json");
const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";
const DAEMON_ROLE: &str = "LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE;
DO $roles$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'gobby_daemon_runtime') THEN
        CREATE ROLE gobby_daemon_runtime;
    END IF;
    ALTER ROLE gobby_daemon_runtime
        NOLOGIN NOSUPERUSER INHERIT NOCREATEROLE NOCREATEDB
        NOREPLICATION NOBYPASSRLS;
END
$roles$;";

struct TestDb {
    admin: Client,
    schema: String,
    url: String,
}

impl TestDb {
    fn table(&self, name: &str) -> String {
        format!("{}.{name}", self.schema)
    }

    async fn count(&self, table: &str) -> Result<i64> {
        let row = self
            .admin
            .query_one(&format!("SELECT count(*) FROM {}", self.table(table)), &[])
            .await?;
        Ok(row.try_get(0)?)
    }

    #[cfg(unix)]
    async fn seed_key_file_row(&self, wrapped_dek: &str) -> Result<()> {
        self.admin
            .execute(
                &format!(
                    "INSERT INTO {} (id, wrapped_dek, kek_posture) VALUES ('default', $1, 'key_file')",
                    self.table("secret_key_material")
                ),
                &[&wrapped_dek],
            )
            .await?;
        Ok(())
    }

    async fn seed_scrypt_row(&self, vector: &Value) -> Result<()> {
        let scrypt = &vector["scrypt"];
        let n = i32::try_from(text_i64(scrypt, "kek_kdf_n")?)?;
        let r = i32::try_from(text_i64(scrypt, "kek_kdf_r")?)?;
        let p = i32::try_from(text_i64(scrypt, "kek_kdf_p")?)?;
        self.admin
            .execute(
                &format!(
                    "INSERT INTO {} (id, wrapped_dek, kek_posture, kek_salt, kek_kdf_n, kek_kdf_r, kek_kdf_p) \
                     VALUES ('default', $1, 'scrypt_passphrase', $2, $3, $4, $5)",
                    self.table("secret_key_material")
                ),
                &[&text(scrypt, "wrapped_dek")?, &text(scrypt, "kek_salt")?, &n, &r, &p],
            )
            .await?;
        Ok(())
    }

    async fn seed_secret(&self, name: &str, encrypted_value: &str) -> Result<()> {
        self.admin
            .execute(
                &format!(
                    "INSERT INTO {} (id, name, encrypted_value, project_id) \
                     VALUES (gen_random_uuid(), $1, $2, '{GLOBAL_PROJECT_ID}'::uuid)",
                    self.table("secrets")
                ),
                &[&name, &encrypted_value],
            )
            .await?;
        Ok(())
    }
}

fn schema_sql(schema: &str) -> String {
    format!(
        "{DAEMON_ROLE}
CREATE SCHEMA {schema};
GRANT USAGE ON SCHEMA {schema} TO gobby_daemon_runtime;
CREATE TABLE {schema}.secret_key_material (
    id text NOT NULL PRIMARY KEY,
    wrapped_dek text NOT NULL,
    kek_posture text NOT NULL,
    kek_salt text,
    kek_kdf_n integer,
    kek_kdf_r integer,
    kek_kdf_p integer,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);
CREATE TABLE {schema}.secrets (
    id uuid NOT NULL PRIMARY KEY,
    name text NOT NULL,
    encrypted_value text NOT NULL,
    category text DEFAULT 'general'::text,
    description text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    project_id uuid DEFAULT '{GLOBAL_PROJECT_ID}'::uuid NOT NULL,
    UNIQUE (name, project_id)
);
GRANT SELECT, INSERT, UPDATE, DELETE ON {schema}.secret_key_material, {schema}.secrets TO gobby_daemon_runtime;"
    )
}

async fn database_case(case: impl AsyncFnOnce(&TestDb) -> Result<()>) -> Result<()> {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        bail!("DATABASE_URL must name the isolated test hub for secret envelope tests");
    };
    ensure!(
        std::env::var("GOBBY_TEST_PROTECT").as_deref() == Ok("1"),
        "secret envelope tests require the protected isolated test hub"
    );
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    ensure!(
        guard.mode == GuardMode::TestHub,
        "secret envelope tests require the isolated test hub database"
    );
    let config: tokio_postgres::Config = url.parse()?;
    let (admin, connection) = config.connect(NoTls).await?;
    let driver = tokio::spawn(connection);
    let schema = format!("test_rust_secrets_{}", Uuid::new_v4().simple());
    admin.batch_execute(&schema_sql(&schema)).await?;
    let separator = if url.contains('?') { '&' } else { '?' };
    let db = TestDb {
        admin,
        url: format!("{url}{separator}options=-csearch_path%3D{schema}"),
        schema,
    };
    let outcome = AssertUnwindSafe(case(&db)).catch_unwind().await;
    let cleanup = db
        .admin
        .batch_execute(&format!("DROP SCHEMA {} CASCADE", db.schema))
        .await;
    drop(db);
    driver.abort();
    let _ = driver.await;
    match outcome {
        Ok(result) => {
            cleanup?;
            result
        }
        Err(panic) => {
            if let Err(error) = cleanup {
                eprintln!("secret envelope test cleanup failed: {error}");
            }
            std::panic::resume_unwind(panic)
        }
    }
}

fn pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-runtime-secrets-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

fn vector() -> Result<Value> {
    Ok(serde_json::from_str(VECTOR)?)
}

fn text<'a>(value: &'a Value, name: &str) -> Result<&'a str> {
    value[name]
        .as_str()
        .with_context(|| format!("vector field `{name}` must be a string"))
}

fn text_i64(value: &Value, name: &str) -> Result<i64> {
    value[name]
        .as_i64()
        .with_context(|| format!("vector field `{name}` must be an integer"))
}

#[cfg(unix)]
fn write_kek(home: &Path, kek: &str) -> Result<()> {
    let path = home.join(".secret_kek");
    fs::write(&path, kek)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(unix)]
fn count_temp_files(home: &Path) -> Result<usize> {
    let mut count = 0;
    for entry in fs::read_dir(home)? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".secret_kek.") && name.ends_with(".tmp") {
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(unix)]
#[tokio::test]
async fn opens_python_sealed_vector() -> Result<()> {
    let vector = vector()?;
    database_case(async |db| {
        let home = TempDir::new()?;
        write_kek(home.path(), text(&vector, "kek")?)?;
        db.seed_key_file_row(text(&vector, "wrapped_dek")?).await?;
        db.seed_secret("fixture", text(&vector, "encrypted_secret")?)
            .await?;
        let store = SecretStore::new(pool(&db.url)?, home.path().to_path_buf());

        assert_eq!(
            store.secret("fixture").await?.as_deref(),
            Some(text(&vector, "secret_plaintext")?)
        );
        let opened = store
            .open_sealed(
                text(&vector, "python_token")?,
                text(&vector, "python_aad")?.as_bytes(),
            )
            .await?;
        assert_eq!(opened, text(&vector, "python_plaintext")?.as_bytes());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn unwraps_both_postures() -> Result<()> {
    let vector = vector()?;
    #[cfg(unix)]
    database_case(async |db| {
        let home = TempDir::new()?;
        write_kek(home.path(), text(&vector, "kek")?)?;
        db.seed_key_file_row(text(&vector, "wrapped_dek")?).await?;
        db.seed_secret("fixture", text(&vector, "encrypted_secret")?)
            .await?;
        let store = SecretStore::new(pool(&db.url)?, home.path().to_path_buf());

        store.ensure_ready().await?;
        assert_eq!(
            store.secret("fixture").await?.as_deref(),
            Some(text(&vector, "secret_plaintext")?)
        );
        Ok(())
    })
    .await?;

    database_case(async |db| {
        let home = TempDir::new()?;
        db.seed_scrypt_row(&vector).await?;
        db.seed_secret("fixture", text(&vector, "encrypted_secret")?)
            .await?;
        let store = SecretStore::new(pool(&db.url)?, home.path().to_path_buf())
            .with_kek_passphrase(text(&vector["scrypt"], "passphrase")?);

        store.ensure_ready().await?;
        assert_eq!(
            store.secret("fixture").await?.as_deref(),
            Some(text(&vector, "secret_plaintext")?)
        );
        ensure!(
            !home.path().join(".secret_kek").exists(),
            "the scrypt posture must not create a key file"
        );
        Ok(())
    })
    .await?;

    database_case(async |db| {
        let home = TempDir::new()?;
        db.seed_scrypt_row(&vector).await?;
        let store = SecretStore::new(pool(&db.url)?, home.path().to_path_buf())
            .with_kek_passphrase("wrong-passphrase");

        assert!(matches!(
            store.ensure_ready().await,
            Err(SecretError::Unavailable)
        ));
        Ok(())
    })
    .await
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_envelope_initialization_converges() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let leftover = home.path().join(".secret_kek.4242.0123456789abcdef.tmp");
        fs::write(&leftover, b"partial")?;
        let pool = pool(&db.url)?;
        let first = SecretStore::new(Arc::clone(&pool), home.path().to_path_buf());
        let second = SecretStore::new(pool, home.path().to_path_buf());

        let (a, b) = tokio::join!(first.ensure_ready(), second.ensure_ready());
        a?;
        b?;

        ensure!(
            db.count("secret_key_material").await? == 1,
            "exactly one key-material row must win the race"
        );
        let kek = home.path().join(".secret_kek");
        ensure!(
            fs::read(&kek)? != b"partial",
            "the reader must not adopt the planted partial temp file"
        );
        ensure!(
            fs::metadata(&kek)?.permissions().mode() & 0o777 == 0o600,
            "the KEK file must be 0600"
        );
        let token = first.seal(b"converged", b"aad").await?;
        assert_eq!(second.open_sealed(&token, b"aad").await?, b"converged");
        let token = second.seal(b"both ways", b"aad").await?;
        assert_eq!(first.open_sealed(&token, b"aad").await?, b"both ways");
        ensure!(
            count_temp_files(home.path())? == 1,
            "publishers must remove their own temp files"
        );

        let existing = fs::read(&kek)?;
        ensure!(
            !publish_private_file(&kek, b"replacement")?,
            "a racing publish must lose to the existing KEK"
        );
        ensure!(
            fs::read(&kek)? == existing,
            "the winning KEK must not be replaced"
        );
        ensure!(
            count_temp_files(home.path())? == 1,
            "a losing publish must remove its temp file"
        );

        let locked = home.path().join("locked");
        fs::create_dir(&locked)?;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500))?;
        let outcome = publish_private_file(&locked.join(".secret_kek"), b"new");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700))?;
        ensure!(
            outcome.is_err(),
            "an unwritable directory must fail the publish"
        );
        ensure!(
            fs::read_dir(&locked)?.next().is_none(),
            "a publish that fails before the link leaves neither final nor temp file"
        );
        Ok(())
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn open_rejects_wrong_aad_and_truncation() -> Result<()> {
    let vector = vector()?;
    database_case(async |db| {
        let home = TempDir::new()?;
        write_kek(home.path(), text(&vector, "kek")?)?;
        db.seed_key_file_row(text(&vector, "wrapped_dek")?).await?;
        let store = SecretStore::new(pool(&db.url)?, home.path().to_path_buf());

        let token = store.seal(b"plaintext", b"right aad").await?;
        assert_eq!(store.open_sealed(&token, b"right aad").await?, b"plaintext");
        assert!(matches!(
            store.open_sealed(&token, b"wrong aad").await,
            Err(SecretError::InvalidToken)
        ));
        let raw = STANDARD.decode(&token)?;
        let short = STANDARD.encode(&raw[..27]);
        assert!(matches!(
            store.open_sealed(&short, b"right aad").await,
            Err(SecretError::InvalidToken)
        ));
        let clipped = STANDARD.encode(&raw[..raw.len() - 1]);
        assert!(matches!(
            store.open_sealed(&clipped, b"right aad").await,
            Err(SecretError::InvalidToken)
        ));
        assert!(matches!(
            store
                .open_sealed(text(&vector, "python_token")?, b"wrong aad")
                .await,
            Err(SecretError::InvalidToken)
        ));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn missing_envelope_with_existing_secrets_fails_closed() -> Result<()> {
    let vector = vector()?;
    database_case(async |db| {
        let home = TempDir::new()?;
        db.seed_secret("fixture", text(&vector, "encrypted_secret")?)
            .await?;
        let store = SecretStore::new(pool(&db.url)?, home.path().to_path_buf());

        assert!(matches!(
            store.ensure_ready().await,
            Err(SecretError::Unavailable)
        ));
        assert!(matches!(
            store.secret("fixture").await,
            Err(SecretError::Unavailable)
        ));
        ensure!(
            !home.path().join(".secret_kek").exists(),
            "fail-closed initialization must not create a KEK file"
        );
        ensure!(
            db.count("secret_key_material").await? == 0,
            "fail-closed initialization must not insert key material"
        );
        ensure!(
            db.count("secrets").await? == 1,
            "the secrets table must be unchanged"
        );
        let stored: String = db
            .admin
            .query_one(
                &format!("SELECT encrypted_value FROM {}", db.table("secrets")),
                &[],
            )
            .await?
            .try_get(0)?;
        ensure!(
            stored == text(&vector, "encrypted_secret")?,
            "the stored secret must be unchanged"
        );
        Ok(())
    })
    .await
}

/// A pool with no admitted lease lifetime, as the daemon's serve pool is while it starts.
fn revoked_pool(url: &str) -> Result<Arc<Pool>> {
    let pool = pool(url)?;
    pool.revoke_fence();
    Ok(pool)
}

#[cfg(unix)]
#[tokio::test]
async fn stored_secret_opens_before_a_lease_lifetime() -> Result<()> {
    let vector = vector()?;
    database_case(async |db| {
        let home = TempDir::new()?;
        write_kek(home.path(), text(&vector, "kek")?)?;
        db.seed_key_file_row(text(&vector, "wrapped_dek")?).await?;
        db.seed_secret("fixture", text(&vector, "encrypted_secret")?)
            .await?;
        let store = SecretStore::new(revoked_pool(&db.url)?, home.path().to_path_buf());

        let opened = store.secret("fixture").await;

        assert_eq!(
            opened.ok().flatten().as_deref(),
            Some(text(&vector, "secret_plaintext")?),
            "a read of existing key material needs no lease lifetime"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn no_key_material_is_created_before_a_lease_lifetime() -> Result<()> {
    let vector = vector()?;
    database_case(async |db| {
        let home = TempDir::new()?;
        let store = SecretStore::new(revoked_pool(&db.url)?, home.path().to_path_buf());

        let empty_hub = store.ensure_ready().await;
        db.seed_secret("fixture", text(&vector, "encrypted_secret")?)
            .await?;
        let missing_envelope = store.secret("fixture").await;

        assert!(
            matches!(empty_hub, Err(SecretError::Database(_))),
            "creating key material is refused without a lease lifetime: {empty_hub:?}"
        );
        assert!(
            matches!(missing_envelope, Err(SecretError::Unavailable)),
            "a missing envelope beside a stored secret is refused"
        );
        ensure!(
            !home.path().join(".secret_kek").exists(),
            "neither call may create a KEK file"
        );
        ensure!(
            db.count("secret_key_material").await? == 0,
            "neither call may insert key material"
        );
        Ok(())
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn decrypts_envelope_stamped_ahead_of_the_local_clock() -> Result<()> {
    let vector = vector()?;
    database_case(async |db| {
        let home = TempDir::new()?;
        write_kek(home.path(), text(&vector, "kek")?)?;
        // Python's Fernet.decrypt without a TTL has no clock-skew check, so a row written by
        // a clock more than 60 s ahead must still open.
        let future = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 61;
        let kek = Fernet::new(text(&vector, "kek")?).context("the fixture KEK is a Fernet key")?;
        let dek = Fernet::generate_key();
        db.seed_key_file_row(&kek.encrypt_at_time(dek.as_bytes(), future))
            .await?;
        let cipher = Fernet::new(&dek).context("the generated DEK is a Fernet key")?;
        db.seed_secret("future", &cipher.encrypt_at_time(b"future secret", future))
            .await?;
        let store = SecretStore::new(pool(&db.url)?, home.path().to_path_buf());

        assert_eq!(
            store.secret("future").await?.as_deref(),
            Some("future secret")
        );
        Ok(())
    })
    .await
}

/// The committed Rust half of the vector stays openable by the current store;
/// `tests/storage/test_secret_seal_vector.py` opens the same token from Python.
#[cfg(unix)]
#[tokio::test]
async fn opens_rust_sealed_vector() -> Result<()> {
    let vector = vector()?;
    database_case(async |db| {
        let home = TempDir::new()?;
        write_kek(home.path(), text(&vector, "kek")?)?;
        db.seed_key_file_row(text(&vector, "wrapped_dek")?).await?;
        let store = SecretStore::new(pool(&db.url)?, home.path().to_path_buf());

        let opened = store
            .open_sealed(
                text(&vector, "rust_token")?,
                text(&vector, "rust_aad")?.as_bytes(),
            )
            .await?;
        assert_eq!(opened, text(&vector, "rust_plaintext")?.as_bytes());
        Ok(())
    })
    .await
}
