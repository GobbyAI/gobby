//! `POST /api/auth/keys/bootstrap`: verify an email and password, claim the machine for that
//! user, and mint the machine's API key.
//!
//! A port of `bootstrap_key` (`src/gobby/servers/routes/api_keys.py:120-153`). The route reads
//! no cookie and no `Authorization`: the body is read and validated first, then the
//! failed-login limiter it shares with login decides, then the password is verified, then the
//! limiter is reset and the machine is claimed and its key minted.
//!
//! The claim and the mint are not one transaction. As in Python, `upsert_seen`'s statement,
//! the node-ref allocation and the mint each commit on their own
//! (`src/gobby/storage/hub/postgres.py:358-367`), so a later failure leaves the earlier
//! commits in place. No database error is caught: Python's global handler answers it
//! (`src/gobby/servers/exception_handlers.py:74-145`).
//!
//! With no hub database the order is the same. `_db()`, the route's only source of the 503
//! `Database not available`, runs after the password is verified, and the user lookup before it
//! fails on the absent database (`src/gobby/storage/users.py:114-119`). So an email the lookup
//! normalizes answers the global handler's 500, and every earlier answer is unchanged.
//!
//! No statement here has a time bound. Python's hub bounds one only under an active operation
//! deadline (`src/gobby/storage/hub/postgres_pool.py:405-425`), and bootstrap opens none.

use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::Context as _;
use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use gobby_core::admission::py_strip;
use gobby_core::postgres_pool::Pool;
use tokio::sync::Semaphore;

use super::body::{BootstrapKeyRequest, PyStr, read_request_body};
use super::keys::{Issued, canonical_uuid, issued_response, mint_key};
use super::limiter::{
    KeyConfig, LoginLimiter, MonotonicClock, SystemClock, lockout_response, login_client_key,
};
use super::login::verify_password;
use super::password::{Argon2idKdf, PasswordKdf};
use super::sessions::whole_micros;
use super::status::global_handler_answer;

const METHOD: &str = "POST";
pub(super) const PATH: &str = "/api/auth/keys/bootstrap";

/// The 401 for a failed verification (`src/gobby/servers/routes/api_keys.py:128-132`).
const INVALID_CREDENTIALS_BODY: &str = r#"{"ok":false,"error":"Invalid email or password"}"#;
/// The 403 for a machine another user owns (`src/gobby/servers/routes/api_keys.py:144-152`).
const NOT_OWNED_BODY: &str =
    r#"{"ok":false,"error":"Machine is owned by another user","code":"machine_not_owned"}"#;

/// `upsert_seen`'s one statement (`src/gobby/storage/machines.py:133-171`): insert the machine
/// for its owner, or refresh it when the owner matches and something changed; otherwise return
/// the owner's unchanged row. A machine another user owns returns no row.
const UPSERT_SEEN: &str = "\
WITH changed AS (
    INSERT INTO machines (
        id, hostname, os, label, tailscale_name, owner_user_id,
        first_seen, last_seen
    )
    VALUES ($1::text::uuid, $2, $3, $4, $5, $6::text::uuid, $7, $7)
    ON CONFLICT(id) DO UPDATE SET
        hostname = COALESCE(EXCLUDED.hostname, machines.hostname),
        os = COALESCE(EXCLUDED.os, machines.os),
        label = COALESCE(EXCLUDED.label, machines.label),
        tailscale_name = COALESCE(EXCLUDED.tailscale_name, machines.tailscale_name),
        last_seen = CASE
            WHEN EXCLUDED.last_seen >= machines.last_seen + INTERVAL '5 minutes'
            THEN EXCLUDED.last_seen
            ELSE machines.last_seen
        END
    WHERE machines.owner_user_id = EXCLUDED.owner_user_id
      AND (EXCLUDED.last_seen >= machines.last_seen + INTERVAL '5 minutes'
       OR EXCLUDED.hostname IS NOT NULL
          AND EXCLUDED.hostname IS DISTINCT FROM machines.hostname
       OR EXCLUDED.os IS NOT NULL AND EXCLUDED.os IS DISTINCT FROM machines.os
       OR EXCLUDED.label IS NOT NULL AND EXCLUDED.label IS DISTINCT FROM machines.label
       OR EXCLUDED.tailscale_name IS NOT NULL
          AND EXCLUDED.tailscale_name IS DISTINCT FROM machines.tailscale_name
      )
    RETURNING ref
)
SELECT ref FROM changed
UNION ALL
SELECT ref FROM machines
WHERE id = $1::text::uuid
  AND owner_user_id = $6::text::uuid
  AND NOT EXISTS (SELECT 1 FROM changed)
LIMIT 1";

/// What bootstrap reads besides the request: the hub's users, machines and keys, the
/// verification permits and failed-login limiter it shares with login, and the password
/// derivation.
pub struct Bootstrap<K = Argon2idKdf, C = SystemClock> {
    pool: Option<Arc<Pool>>,
    verifications: Arc<Semaphore>,
    limiter: Arc<LoginLimiter<C>>,
    kdf: Arc<K>,
}

/// What `_bind_and_mint` did for a verified user.
enum Bound {
    Issued(Issued),
    /// `MachineOwnershipConflictError`: another user owns the machine.
    NotOwned,
}

impl<K, C> Bootstrap<K, C>
where
    K: PasswordKdf + Send + Sync + 'static,
    C: MonotonicClock + 'static,
{
    /// Bootstrap over the hub `pool`, or with no hub database when `pool` is `None`, verifying
    /// with `kdf` under one of `verifications`' permits and counting failures in `limiter`.
    pub fn new(
        pool: Option<Arc<Pool>>,
        verifications: Arc<Semaphore>,
        limiter: Arc<LoginLimiter<C>>,
        kdf: Arc<K>,
    ) -> Self {
        Self {
            pool,
            verifications,
            limiter,
            kdf,
        }
    }

    /// Answer one bootstrap request from `peer`, keyed under `config` as login keys it.
    ///
    /// A failed user lookup answers before `record_failure`, so it counts nothing; a failure
    /// while claiming or minting follows the reset.
    pub async fn serve(
        &self,
        peer: Option<IpAddr>,
        config: Option<KeyConfig<'_>>,
        headers: &HeaderMap,
        body: Body,
    ) -> Response<Body> {
        // FastAPI reads and validates the body before the handler runs.
        let request = match read_request_body(headers, body).await {
            Ok(read) => match read.validate::<BootstrapKeyRequest>() {
                Ok(request) => request,
                Err(answer) => return *answer,
            },
            Err(answer) => return *answer,
        };
        let client_id = login_client_key(peer, headers, config);
        if let Some(retry_after) = self.limiter.retry_after(&client_id) {
            return lockout_response(retry_after);
        }
        let verified = verify_password(
            self.pool.as_deref(),
            &self.verifications,
            &self.kdf,
            &request.email,
            &request.password,
        )
        .await;
        let user_id = match verified {
            Ok(Some(user_id)) => user_id,
            Ok(None) => {
                self.limiter.record_failure(&client_id);
                return json_response(StatusCode::UNAUTHORIZED, INVALID_CREDENTIALS_BODY);
            }
            Err(error) => return global_handler_answer(METHOD, PATH, &error),
        };
        self.limiter.reset(&client_id);
        let answer = match self.bind_and_mint(&user_id, &request).await {
            Ok(Bound::Issued(issued)) => issued_response(&issued),
            Ok(Bound::NotOwned) => Ok(json_response(StatusCode::FORBIDDEN, NOT_OWNED_BODY)),
            Err(error) => Err(error),
        };
        answer.unwrap_or_else(|error| global_handler_answer(METHOD, PATH, &error))
    }

    /// `_bind_and_mint` (`src/gobby/servers/routes/api_keys.py:135-140`): claim the request's
    /// machine for `user_id`, then mint its key under the request's label.
    async fn bind_and_mint(
        &self,
        user_id: &str,
        request: &BootstrapKeyRequest,
    ) -> anyhow::Result<Bound> {
        // `str(req.machine_id)`: lower case, hyphenated.
        let machine_id = request.machine_id.to_string();
        // Only a hub verifies a user, so `_db()`'s 503 for an absent one is never reached.
        let pool = self
            .pool
            .as_deref()
            .context("no hub database is configured")?;
        let mut client = pool.get().await?;
        let claimed = upsert_seen(
            &mut client,
            &machine_id,
            user_id,
            request.hostname.as_ref(),
            request.os.as_ref(),
        )
        .await?;
        if !claimed {
            return Ok(Bound::NotOwned);
        }
        let issued = mint_key(&client, user_id, &machine_id, &request.label).await?;
        Ok(Bound::Issued(issued))
    }
}

/// `LocalMachineManager.upsert_seen` (`src/gobby/storage/machines.py:115-196`) with no label
/// or tailscale name: whether `owner_user_id` now owns `machine_id`. A machine without a node
/// ref gets the owner's lowest free ref in a transaction of its own.
///
/// # Errors
///
/// An id that is not a UUID, a `hostname` or `os` with a lone surrogate, which Python fails to
/// encode as a parameter of the first statement, a statement that fails, or a machine the upsert
/// neither claimed nor finds (Python's `RuntimeError`, `:186-188`).
async fn upsert_seen(
    client: &mut deadpool_postgres::Client,
    machine_id: &str,
    owner_user_id: &str,
    hostname: Option<&PyStr>,
    os: Option<&PyStr>,
) -> anyhow::Result<bool> {
    let machine = canonical_uuid(machine_id)?;
    let owner = canonical_uuid(owner_user_id)?;
    let now = whole_micros(SystemTime::now())?;
    let hostname = hostname.map(PyStr::encode).transpose()?;
    let os = os.map(PyStr::encode).transpose()?;
    let no_text: Option<&str> = None;
    let row = client
        .query_opt(
            UPSERT_SEEN,
            &[
                &machine,
                &clean_optional_text(hostname),
                &clean_optional_text(os),
                &no_text,
                &no_text,
                &owner,
                &now,
            ],
        )
        .await?;
    let claimed = match row {
        Some(row) if row.try_get::<_, Option<i32>>(0)?.is_none() => {
            allocate_node_ref(client, &machine, &owner).await?
        }
        Some(_) => true,
        None => false,
    };
    if claimed {
        return Ok(true);
    }
    // `LocalMachineManager.get` (`src/gobby/storage/machines.py:255-262`).
    let existing = client
        .query_opt(
            "SELECT owner_user_id::text FROM machines WHERE id = $1::text::uuid",
            &[&machine],
        )
        .await?;
    match existing {
        Some(_) => Ok(false),
        None => anyhow::bail!("Machine upsert returned no row: {machine}"),
    }
}

/// `_allocate_node_ref` (`src/gobby/storage/machines.py:282-296`) in its own transaction:
/// assign the owner's lowest free node ref while holding the owner row lock, and say whether
/// the machine row still exists. A failed statement rolls the transaction back before the
/// error returns, so no lock outlives it.
async fn allocate_node_ref(
    client: &mut deadpool_postgres::Client,
    machine: &str,
    owner: &str,
) -> anyhow::Result<bool> {
    let transaction = client.transaction().await?;
    match allocate_in(&transaction, machine, owner).await {
        Ok(found) => {
            transaction.commit().await?;
            Ok(found)
        }
        Err(error) => {
            if let Err(rollback) = transaction.rollback().await {
                tracing::warn!(error = %rollback, "node ref allocation rollback failed");
            }
            Err(error)
        }
    }
}

/// The statements of `_allocate_node_ref`, in Python's order.
async fn allocate_in(
    transaction: &deadpool_postgres::Transaction<'_>,
    machine: &str,
    owner: &str,
) -> anyhow::Result<bool> {
    transaction
        .execute(
            "SELECT id FROM users WHERE id = $1::text::uuid FOR UPDATE",
            &[&owner],
        )
        .await?;
    let taken = transaction
        .query(
            "SELECT ref FROM machines WHERE owner_user_id = $1::text::uuid AND ref IS NOT NULL",
            &[&owner],
        )
        .await?
        .iter()
        .map(|row| row.try_get::<_, i32>(0))
        .collect::<Result<HashSet<i32>, _>>()?;
    let updated = transaction
        .query_opt(
            "UPDATE machines SET ref = $1 WHERE id = $2::text::uuid AND ref IS NULL RETURNING ref",
            &[&lowest_free_ref(&taken), &machine],
        )
        .await?;
    if updated.is_some() {
        return Ok(true);
    }
    // A concurrent upsert assigned the ref first; its commit is visible now.
    let current = transaction
        .query_opt(
            "SELECT ref FROM machines WHERE id = $1::text::uuid",
            &[&machine],
        )
        .await?;
    Ok(current.is_some())
}

/// `lowest_free_ref` (`src/gobby/storage/machines.py:47-53`): the lowest non-negative ref
/// absent from `taken`, so released refs are reused.
fn lowest_free_ref(taken: &HashSet<i32>) -> i32 {
    let mut candidate = 0;
    while taken.contains(&candidate) {
        candidate += 1;
    }
    candidate
}

/// `_clean_optional_text` (`src/gobby/storage/machines.py:36-38`): stripped of Python's
/// whitespace, with a blank value as `None`.
fn clean_optional_text(value: Option<&str>) -> Option<&str> {
    value.map(py_strip).filter(|text| !text.is_empty())
}

fn json_response(status: StatusCode, body: &'static str) -> Response<Body> {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
