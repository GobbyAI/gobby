//! Python-compatible daemon secret envelope and credential sealing.

use std::env;
#[cfg(unix)]
use std::fs::{self, File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::io::{ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use fernet::Fernet;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use openssl::md::Md;
use openssl::pkey::Id;
use openssl::pkey_ctx::PkeyCtx;
use openssl::symm::{Cipher, decrypt_aead, encrypt_aead};
use tokio::sync::OnceCell;
use tokio_postgres::Row;
use uuid::Uuid;

use crate::secret_write::{self, SecretWriteError};

const KEY_MATERIAL_ID: &str = "default";
const KEY_MATERIAL_QUERY: &str = "SELECT wrapped_dek, kek_posture, kek_salt, kek_kdf_n, \
     kek_kdf_r, kek_kdf_p FROM secret_key_material WHERE id = $1";
const KEK_FILENAME: &str = ".secret_kek";
const PASSPHRASE_ENV: &str = "GOBBY_SECRET_KEK_PASSPHRASE";
const POSTURE_KEY_FILE: &str = "key_file";
const POSTURE_SCRYPT: &str = "scrypt_passphrase";
const SCRYPT_N: u64 = 1 << 14;
const SCRYPT_R: u64 = 8;
const SCRYPT_P: u64 = 1;
const SEAL_INFO: &[u8] = b"gobby.secret-store.seal.v1";
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
const MIN_TOKEN_LEN: usize = 28;
// Fernet's skew check rejects tokens stamped more than a minute ahead of the clock it is given.
// Python's `Fernet.decrypt` without a TTL skips that check, so pin the clock at the maximum
// (minus the skew window) where no token can be stamped ahead of it.
const UNCHECKED_TIME: u64 = u64::MAX - 60;

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("secret key unavailable")]
    Unavailable,
    #[error("invalid sealed credential")]
    InvalidToken,
    #[error("stored secret cannot be decrypted")]
    Undecryptable,
    #[error("secret store database access failed")]
    Database(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("secret key file unavailable")]
    KeyFile(#[source] io::Error),
}

/// KEK postures supported by the shared secret envelope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KekPosture {
    KeyFile,
    Passphrase,
}

impl KekPosture {
    fn from_storage(value: &str) -> Result<Self, SecretError> {
        match value {
            POSTURE_KEY_FILE => Ok(Self::KeyFile),
            POSTURE_SCRYPT => Ok(Self::Passphrase),
            _ => Err(SecretError::Unavailable),
        }
    }

    fn storage_name(self) -> &'static str {
        match self {
            Self::KeyFile => POSTURE_KEY_FILE,
            Self::Passphrase => POSTURE_SCRYPT,
        }
    }
}

fn unavailable<E>(_: E) -> SecretError {
    SecretError::Unavailable
}

fn database(error: impl std::error::Error + Send + Sync + 'static) -> SecretError {
    SecretError::Database(Box::new(error))
}

impl From<TransactionError> for SecretError {
    fn from(error: TransactionError) -> Self {
        database(error)
    }
}

/// A credential and the revision of the exact row from which it was resolved.
pub struct VersionedSecret {
    pub value: String,
    pub id: Uuid,
    pub updated_at: SystemTime,
}

pub struct SecretStore {
    pool: Arc<Pool>,
    home: PathBuf,
    kek_passphrase: Option<String>,
    /// Only key material that is committed.
    envelope: OnceCell<Arc<Envelope>>,
}

struct Envelope {
    cipher: Fernet,
    seal_key: [u8; 32],
}

impl Envelope {
    fn new(dek: &str) -> Result<Self, SecretError> {
        Ok(Self {
            cipher: Fernet::new(dek).ok_or(SecretError::Unavailable)?,
            seal_key: seal_key(dek)?,
        })
    }

    fn decrypt(&self, encrypted: &str) -> Result<String, SecretError> {
        let value = self
            .cipher
            .decrypt_at_time(encrypted, None, UNCHECKED_TIME)
            .map_err(|_| SecretError::Undecryptable)?;
        String::from_utf8(value).map_err(|_| SecretError::Undecryptable)
    }
}

struct KeyMaterial {
    wrapped_dek: String,
    posture: String,
    salt: Option<String>,
    n: Option<i32>,
    r: Option<i32>,
    p: Option<i32>,
}

impl KeyMaterial {
    /// Reads one row of [`KEY_MATERIAL_QUERY`].
    fn from_row(row: Row) -> Result<Self, SecretError> {
        Ok(Self {
            wrapped_dek: row.try_get(0).map_err(database)?,
            posture: row.try_get(1).map_err(database)?,
            salt: row.try_get(2).map_err(database)?,
            n: row.try_get(3).map_err(database)?,
            r: row.try_get(4).map_err(database)?,
            p: row.try_get(5).map_err(database)?,
        })
    }
}

impl SecretStore {
    pub fn new(pool: Arc<Pool>, home: PathBuf) -> Self {
        Self {
            pool,
            home,
            kek_passphrase: None,
            envelope: OnceCell::new(),
        }
    }

    pub fn with_kek_passphrase(mut self, passphrase: impl Into<String>) -> Self {
        self.kek_passphrase = Some(passphrase.into());
        self
    }

    /// Read the current wrapper's posture without opening or initializing it.
    pub async fn kek_posture(&self) -> Result<Option<KekPosture>, SecretError> {
        self.stored_key_material()
            .await?
            .map(|material| KekPosture::from_storage(&material.posture))
            .transpose()
    }

    /// Re-wrap the same DEK after checking the expected posture under a row lock.
    pub async fn rekey(
        self,
        expected: Option<KekPosture>,
        target: KekPosture,
        passphrase: Option<String>,
    ) -> Result<(), SecretError> {
        if (target == KekPosture::Passphrase) != passphrase.is_some()
            || passphrase.as_ref().is_some_and(String::is_empty)
        {
            return Err(SecretError::Unavailable);
        }
        self.pool
            .transaction(None, async |tx| {
                let current = tx
                    .query_opt(
                        &format!("{KEY_MATERIAL_QUERY} FOR UPDATE"),
                        &[&KEY_MATERIAL_ID],
                    )
                    .await?
                    .map(KeyMaterial::from_row)
                    .transpose()?;
                let actual = current
                    .as_ref()
                    .map(|material| KekPosture::from_storage(&material.posture))
                    .transpose()?;
                if actual != expected {
                    return Err(SecretError::Unavailable);
                }
                let dek = match current {
                    Some(material) => self.unwrap_dek(&material).await?,
                    None if secrets_exist(tx).await? => return Err(SecretError::Unavailable),
                    None => Fernet::generate_key(),
                };
                let (kek, salt, n, r, p) = match passphrase {
                    Some(passphrase) => {
                        let mut salt = [0; 16];
                        openssl::rand::rand_bytes(&mut salt).map_err(unavailable)?;
                        let kek = tokio::task::spawn_blocking(move || {
                            derive_scrypt_kek(&passphrase, &salt, SCRYPT_N, SCRYPT_R, SCRYPT_P)
                        })
                        .await
                        .map_err(unavailable)??;
                        (
                            kek,
                            Some(URL_SAFE.encode(salt)),
                            Some(i32::try_from(SCRYPT_N).map_err(unavailable)?),
                            Some(i32::try_from(SCRYPT_R).map_err(unavailable)?),
                            Some(i32::try_from(SCRYPT_P).map_err(unavailable)?),
                        )
                    }
                    None => (self.kek_file_or_create().await?, None, None, None, None),
                };
                let wrapped = Fernet::new(&kek)
                    .ok_or(SecretError::Unavailable)?
                    .encrypt(dek.as_bytes());
                // On first initialization, a concurrent insert owns the new DEK.
                let updated = tx
                    .query_opt(
                        "INSERT INTO secret_key_material (
                            id, wrapped_dek, kek_posture, kek_salt, kek_kdf_n, kek_kdf_r, kek_kdf_p
                         ) VALUES ($1, $2, $3, $4, $5, $6, $7)
                         ON CONFLICT (id) DO UPDATE SET
                            wrapped_dek = EXCLUDED.wrapped_dek, kek_posture = EXCLUDED.kek_posture,
                            kek_salt = EXCLUDED.kek_salt, kek_kdf_n = EXCLUDED.kek_kdf_n,
                            kek_kdf_r = EXCLUDED.kek_kdf_r, kek_kdf_p = EXCLUDED.kek_kdf_p,
                            updated_at = EXCLUDED.updated_at
                         WHERE $8::boolean RETURNING id",
                        &[
                            &KEY_MATERIAL_ID,
                            &wrapped,
                            &target.storage_name(),
                            &salt,
                            &n,
                            &r,
                            &p,
                            &actual.is_some(),
                        ],
                    )
                    .await?;
                updated.ok_or(SecretError::Unavailable)?;
                Ok(())
            })
            .await
    }

    /// Loads the key material, or creates it on a hub that has none.
    pub async fn ensure_ready(&self) -> Result<(), SecretError> {
        self.envelope().await.map(|_| ())
    }

    /// Loads the key material of a hub that has some, and writes nothing. Says whether the
    /// store now holds key material, so a caller that must create none can tell.
    pub(crate) async fn preload(&self) -> Result<bool, SecretError> {
        if self.envelope.initialized() {
            return Ok(true);
        }
        let material = self
            .pool
            .transaction(None, async |tx| key_material(tx).await)
            .await?;
        let Some(material) = material else {
            return Ok(false);
        };
        let load = || async { self.unwrap_envelope(&material).await.map(Arc::new) };
        self.envelope.get_or_try_init(load).await?;
        Ok(true)
    }

    pub async fn secret(&self, name: &str) -> Result<Option<String>, SecretError> {
        self.secret_scoped(name, None).await
    }

    /// The secret `name` of `project_id`: the project's own secret, else the global one.
    /// `None` reads the global secret alone.
    pub async fn secret_scoped(
        &self,
        name: &str,
        project_id: Option<Uuid>,
    ) -> Result<Option<String>, SecretError> {
        let Some(row) = self.secret_row(name, project_id).await? else {
            return Ok(None);
        };
        let encrypted: &str = row.try_get(0).map_err(database)?;
        self.stored_envelope().await?.decrypt(encrypted).map(Some)
    }

    /// Resolves a global credential with its stored revision in the same read.
    pub async fn versioned_global_secret(
        &self,
        name: &str,
    ) -> Result<Option<VersionedSecret>, SecretError> {
        let Some(row) = self.secret_row(name, None).await? else {
            return Ok(None);
        };
        let encrypted: &str = row.try_get(0).map_err(database)?;
        Ok(Some(VersionedSecret {
            value: self.stored_envelope().await?.decrypt(encrypted)?,
            id: row.try_get(1).map_err(database)?,
            updated_at: row.try_get(2).map_err(database)?,
        }))
    }

    /// Stores `value` as the secret `name` of `project_id`, or as the global one for `None`.
    pub async fn set_in(
        &self,
        name: &str,
        value: &str,
        category: &str,
        description: Option<&str>,
        project_id: Option<Uuid>,
    ) -> Result<(), SecretWriteError> {
        self.pool
            .transaction(None, async |tx| {
                secret_write::set_scoped(tx, self, name, value, category, description, project_id)
                    .await
            })
            .await
    }

    /// The plaintext of a stored `encrypted_value`.
    pub(crate) async fn decrypt_in(
        &self,
        tx: &Transaction<'_>,
        encrypted: &str,
    ) -> Result<String, SecretError> {
        self.envelope_in(tx).await?.decrypt(encrypted)
    }

    /// The `encrypted_value` that [`Self::secret`] decrypts to `plaintext`.
    pub(crate) async fn encrypt_in(
        &self,
        tx: &Transaction<'_>,
        plaintext: &str,
    ) -> Result<String, SecretError> {
        let envelope = self.envelope_in(tx).await?;
        Ok(envelope.cipher.encrypt(plaintext.as_bytes()))
    }

    pub async fn seal(&self, plaintext: &[u8], aad: &[u8]) -> Result<String, SecretError> {
        let key = self.envelope().await?.seal_key;
        let plaintext = plaintext.to_vec();
        let aad = aad.to_vec();
        tokio::task::spawn_blocking(move || seal_with_key(&key, &plaintext, &aad))
            .await
            .map_err(unavailable)?
    }

    pub async fn open_sealed(&self, token: &str, aad: &[u8]) -> Result<Vec<u8>, SecretError> {
        let key = self.envelope().await?.seal_key;
        let token = token.to_owned();
        let aad = aad.to_vec();
        tokio::task::spawn_blocking(move || open_with_key(&key, &token, &aad))
            .await
            .map_err(unavailable)?
    }

    /// The envelope of the key material the hub already holds, for a secret it already stores.
    /// It writes nothing to the hub, so it reads outside the write fence: readiness opens a
    /// stored password before the first lease lifetime. Missing key material is refused, as in
    /// [`Self::load_envelope`].
    async fn stored_envelope(&self) -> Result<&Arc<Envelope>, SecretError> {
        let load = || async {
            let material = self
                .stored_key_material()
                .await?
                .ok_or(SecretError::Unavailable)?;
            self.unwrap_envelope(&material).await.map(Arc::new)
        };
        self.envelope.get_or_try_init(load).await
    }

    async fn stored_key_material(&self) -> Result<Option<KeyMaterial>, SecretError> {
        let client = self.pool.get().await.map_err(database)?;
        let row = client
            .query_opt(KEY_MATERIAL_QUERY, &[&KEY_MATERIAL_ID])
            .await
            .map_err(database)?;
        row.map(KeyMaterial::from_row).transpose()
    }

    async fn envelope(&self) -> Result<&Arc<Envelope>, SecretError> {
        let load = || {
            self.pool
                .transaction(None, async |tx| self.load_envelope(tx).await)
        };
        self.envelope.get_or_try_init(load).await
    }

    /// The envelope as `tx` sees it, with no second connection. One loaded here is not
    /// cached, because `tx` may have created it and may still roll back.
    async fn envelope_in(&self, tx: &Transaction<'_>) -> Result<Arc<Envelope>, SecretError> {
        match self.envelope.get() {
            Some(envelope) => Ok(Arc::clone(envelope)),
            None => self.load_envelope(tx).await,
        }
    }

    async fn load_envelope(&self, tx: &Transaction<'_>) -> Result<Arc<Envelope>, SecretError> {
        let envelope = match key_material(tx).await? {
            Some(material) => self.unwrap_envelope(&material).await?,
            None => {
                // Python's guard: a missing envelope beside encrypted secrets is
                // corruption, and a fresh DEK would strand those secrets.
                if secrets_exist(tx).await? {
                    return Err(SecretError::Unavailable);
                }
                self.initialize_envelope(tx).await?
            }
        };
        Ok(Arc::new(envelope))
    }

    async fn unwrap_envelope(&self, material: &KeyMaterial) -> Result<Envelope, SecretError> {
        Envelope::new(&self.unwrap_dek(material).await?)
    }

    async fn secret_row(
        &self,
        name: &str,
        project_id: Option<Uuid>,
    ) -> Result<Option<Row>, SecretError> {
        let name = name.trim().to_lowercase();
        let client = self.pool.get().await.map_err(database)?;
        client
            .query_opt(secret_write::SCOPED_READ, &[&name, &project_id])
            .await
            .map_err(database)
    }

    async fn initialize_envelope(&self, tx: &Transaction<'_>) -> Result<Envelope, SecretError> {
        let kek = self.kek_file_or_create().await?;
        let dek = Fernet::generate_key();
        let wrapped = Fernet::new(&kek)
            .ok_or(SecretError::Unavailable)?
            .encrypt(dek.as_bytes());
        let inserted = tx
            .query_opt(
                "INSERT INTO secret_key_material (id, wrapped_dek, kek_posture) \
                 VALUES ($1, $2, $3) ON CONFLICT (id) DO NOTHING RETURNING id",
                &[&KEY_MATERIAL_ID, &wrapped, &POSTURE_KEY_FILE],
            )
            .await?;
        if inserted.is_some() {
            return Envelope::new(&dek);
        }
        // Lost the insert race: the winner's row is authoritative.
        let winner = key_material(tx).await?.ok_or(SecretError::Unavailable)?;
        self.unwrap_envelope(&winner).await
    }

    async fn unwrap_dek(&self, material: &KeyMaterial) -> Result<String, SecretError> {
        let kek = match material.posture.as_str() {
            POSTURE_KEY_FILE => self.existing_kek().await?,
            POSTURE_SCRYPT => self.scrypt_kek(material).await?,
            _ => return Err(SecretError::Unavailable),
        };
        let fernet = Fernet::new(&kek).ok_or(SecretError::Unavailable)?;
        let dek = fernet
            .decrypt_at_time(&material.wrapped_dek, None, UNCHECKED_TIME)
            .map_err(|_| SecretError::Unavailable)?;
        String::from_utf8(dek).map_err(unavailable)
    }

    async fn existing_kek(&self) -> Result<String, SecretError> {
        let home = self.home.clone();
        tokio::task::spawn_blocking(move || read_kek_file(&home.join(KEK_FILENAME)))
            .await
            .map_err(unavailable)??
            .ok_or(SecretError::Unavailable)
    }

    async fn kek_file_or_create(&self) -> Result<String, SecretError> {
        let home = self.home.clone();
        tokio::task::spawn_blocking(move || kek_file_or_create(&home))
            .await
            .map_err(unavailable)?
    }

    async fn scrypt_kek(&self, material: &KeyMaterial) -> Result<String, SecretError> {
        let passphrase = self
            .kek_passphrase
            .clone()
            .or_else(|| env::var(PASSPHRASE_ENV).ok())
            .filter(|passphrase| !passphrase.is_empty())
            .ok_or(SecretError::Unavailable)?;
        let salt = URL_SAFE
            .decode(material.salt.as_deref().ok_or(SecretError::Unavailable)?)
            .map_err(unavailable)?;
        let n = kdf_param(material.n, SCRYPT_N)?;
        let r = kdf_param(material.r, SCRYPT_R)?;
        let p = kdf_param(material.p, SCRYPT_P)?;
        tokio::task::spawn_blocking(move || derive_scrypt_kek(&passphrase, &salt, n, r, p))
            .await
            .map_err(unavailable)?
    }
}

async fn secrets_exist(tx: &Transaction<'_>) -> Result<bool, SecretError> {
    let row = tx.query_opt("SELECT 1 FROM secrets LIMIT 1", &[]).await?;
    Ok(row.is_some())
}

async fn key_material(tx: &Transaction<'_>) -> Result<Option<KeyMaterial>, SecretError> {
    let row = tx
        .query_opt(KEY_MATERIAL_QUERY, &[&KEY_MATERIAL_ID])
        .await?;
    row.map(KeyMaterial::from_row).transpose()
}

fn kdf_param(value: Option<i32>, default: u64) -> Result<u64, SecretError> {
    match value {
        None => Ok(default),
        Some(value) => u64::try_from(value).map_err(unavailable),
    }
}

fn derive_scrypt_kek(
    passphrase: &str,
    salt: &[u8],
    n: u64,
    r: u64,
    p: u64,
) -> Result<String, SecretError> {
    let maxmem = 128u64
        .checked_mul(r)
        .and_then(|v| v.checked_mul(n.checked_add(p)?.checked_add(2)?))
        .ok_or(SecretError::Unavailable)?;
    let mut key = [0u8; 32];
    openssl::pkcs5::scrypt(passphrase.as_bytes(), salt, n, r, p, maxmem, &mut key)
        .map_err(unavailable)?;
    Ok(URL_SAFE.encode(key))
}

fn seal_key(dek: &str) -> Result<[u8; 32], SecretError> {
    let ikm = URL_SAFE.decode(dek).map_err(unavailable)?;
    let mut context = PkeyCtx::new_id(Id::HKDF).map_err(unavailable)?;
    context.derive_init().map_err(unavailable)?;
    context.set_hkdf_md(Md::sha256()).map_err(unavailable)?;
    context.set_hkdf_key(&ikm).map_err(unavailable)?;
    context.add_hkdf_info(SEAL_INFO).map_err(unavailable)?;
    let mut key = [0u8; 32];
    context.derive(Some(&mut key)).map_err(unavailable)?;
    Ok(key)
}

fn seal_with_key(key: &[u8; 32], plaintext: &[u8], aad: &[u8]) -> Result<String, SecretError> {
    let mut nonce = [0u8; NONCE_LEN];
    openssl::rand::rand_bytes(&mut nonce).map_err(unavailable)?;
    let mut tag = [0u8; TAG_LEN];
    let ciphertext = encrypt_aead(
        Cipher::aes_256_gcm(),
        key,
        Some(&nonce),
        aad,
        plaintext,
        &mut tag,
    )
    .map_err(unavailable)?;
    let mut token = Vec::with_capacity(NONCE_LEN + ciphertext.len() + TAG_LEN);
    token.extend_from_slice(&nonce);
    token.extend_from_slice(&ciphertext);
    token.extend_from_slice(&tag);
    Ok(STANDARD.encode(token))
}

fn open_with_key(key: &[u8; 32], token: &str, aad: &[u8]) -> Result<Vec<u8>, SecretError> {
    let raw = STANDARD
        .decode(token)
        .map_err(|_| SecretError::InvalidToken)?;
    if raw.len() < MIN_TOKEN_LEN {
        return Err(SecretError::InvalidToken);
    }
    let (nonce, rest) = raw.split_at(NONCE_LEN);
    let (ciphertext, tag) = rest.split_at(rest.len() - TAG_LEN);
    decrypt_aead(
        Cipher::aes_256_gcm(),
        key,
        Some(nonce),
        aad,
        ciphertext,
        tag,
    )
    .map_err(|_| SecretError::InvalidToken)
}

/// Reads the key-file KEK, enforcing 0600 as Python's `_read_kek_file` does.
#[cfg(unix)]
fn read_kek_file(path: &Path) -> Result<Option<String>, SecretError> {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SecretError::KeyFile(error)),
    };
    let key = std::str::from_utf8(raw.trim_ascii())
        .map_err(unavailable)?
        .to_owned();
    if Fernet::new(&key).is_none() {
        return Err(SecretError::Unavailable);
    }
    // Python only warns when the chmod fails; keep reading the same way.
    if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
        tracing::warn!(
            target: "gobby.runtime",
            "could not restrict {} to mode 0600: {error}",
            path.display()
        );
    }
    Ok(Some(key))
}

#[cfg(not(unix))]
fn read_kek_file(_path: &Path) -> Result<Option<String>, SecretError> {
    Err(SecretError::KeyFile(io::Error::from(
        io::ErrorKind::Unsupported,
    )))
}

#[cfg(unix)]
fn kek_file_or_create(home: &Path) -> Result<String, SecretError> {
    fs::create_dir_all(home).map_err(SecretError::KeyFile)?;
    let path = home.join(KEK_FILENAME);
    if let Some(kek) = read_kek_file(&path)? {
        return Ok(kek);
    }
    let kek = Fernet::generate_key();
    if publish_private_file(&path, kek.as_bytes()).map_err(SecretError::KeyFile)? {
        return Ok(kek);
    }
    // A racing initializer won the link; adopt its file.
    read_kek_file(&path)?.ok_or(SecretError::Unavailable)
}

#[cfg(not(unix))]
fn kek_file_or_create(_home: &Path) -> Result<String, SecretError> {
    Err(SecretError::KeyFile(io::Error::from(
        io::ErrorKind::Unsupported,
    )))
}

/// Publishes `data` at `path` with mode 0600 and never replaces an existing file.
/// Returns `false` when another publisher won the link.
#[cfg(unix)]
pub fn publish_private_file(path: &Path, data: &[u8]) -> io::Result<bool> {
    publish_with(path, data, fsync_directory)
}

/// Refuse to publish a private file without platform-specific permission checks.
#[cfg(not(unix))]
pub fn publish_private_file(_path: &Path, _data: &[u8]) -> io::Result<bool> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(unix)]
fn fsync_directory(directory: &Path) -> io::Result<()> {
    File::open(directory)?.sync_all()
}

#[cfg(unix)]
fn publish_with(
    path: &Path,
    data: &[u8],
    sync: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<bool> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "path has no file name"))?;
    let temp = directory.join(format!(
        ".{}.{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let outcome = write_and_link(&mut file, data, &temp, path);
    drop(file);
    let removed = fs::remove_file(&temp);
    let published = outcome?;
    match removed {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            // The link already decided the outcome; only a losing publisher reports the failure.
            if !published {
                return Err(error);
            }
            tracing::warn!(
                target: "gobby.runtime",
                "could not remove temp file {}: {error}",
                temp.display()
            );
        }
        _ => {}
    }
    if published && let Err(error) = sync(directory) {
        tracing::warn!(
            target: "gobby.runtime",
            "could not sync directory {} after publishing {}: {error}",
            directory.display(),
            path.display()
        );
    }
    Ok(published)
}

#[cfg(unix)]
fn write_and_link(file: &mut File, data: &[u8], temp: &Path, path: &Path) -> io::Result<bool> {
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(data)?;
    file.sync_all()?;
    // A hard link is an atomic, no-clobber publication within one directory.
    match fs::hard_link(temp, path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(all(test, unix))]
#[path = "secrets/tests.rs"]
mod tests;
