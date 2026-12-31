//! One plain checkout, and what becomes of its connection when a read on it is cut.

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use deadpool_postgres::{ClientWrapper, Object};
use tokio::time::Instant;
use tokio_postgres::error::SqlState;
use tokio_postgres::{CancelToken, NoTls};

use super::{FenceCapture, Pool, PoolError};

/// A pooled connection. Dropping it returns it to the pool, unless the cutoff that was in force
/// at its checkout has passed: a statement may still run on it then. Such a connection never
/// reaches another borrower. A task of its own cancels the statement, keeps the slot until the
/// server confirms or the pool's recycle timeout ends, and closes the connection.
pub struct PooledClient {
    // Only Drop and `detach` take it, after all borrows of self have ended.
    client: Option<Object>,
    cut: Option<Cut>,
    /// Whether the session's transaction state is open: the connection is closed on drop.
    pub(super) unsettled: bool,
}

/// How a read on the connection ends.
struct Cut {
    at: Instant,
    tls: Option<postgres_openssl::MakeTlsConnector>,
    limit: Duration,
    /// The pool's count of cuts the server did not confirm.
    failed: Arc<AtomicU64>,
}

impl Pool {
    /// Check out a verified connection within `acquire_timeout`, and before the cutoff in force
    /// on this task, if any: past it, no connection is asked for. Expiry, or dropping this
    /// future, releases any slot a stalled hook held and closes that connection.
    pub async fn get(&self) -> Result<PooledClient, PoolError> {
        self.get_with_cutoff_reason()
            .await
            .map_err(|error| match error {
                PoolError::CheckoutCutoff { .. } => PoolError::AcquireTimeout,
                other => other,
            })
    }

    /// Check out a connection and report hook cutoff expiry as a separate error.
    pub async fn get_with_cutoff_reason(&self) -> Result<PooledClient, PoolError> {
        let mut attempted = false;
        let checkout = FenceCapture::cut(async {
            attempted = true;
            self.checkout().await
        })
        .await;
        let client = checkout.map_err(|_| PoolError::CheckoutCutoff { attempted })??;
        Ok(PooledClient {
            client: Some(client),
            cut: FenceCapture::cutoff().map(|at| Cut {
                at,
                tls: self.tls.clone(),
                limit: self.recycle_timeout(),
                failed: Arc::clone(&self.failed_cancels),
            }),
            unsettled: false,
        })
    }
}

impl PooledClient {
    /// The connection taken out of the pool, which may open another in its place.
    pub fn detach(mut self) -> ClientWrapper {
        Object::take(self.client.take().expect("a checkout owns its connection"))
    }
}

impl Deref for PooledClient {
    type Target = ClientWrapper;

    fn deref(&self) -> &ClientWrapper {
        self.client
            .as_ref()
            .expect("a checkout owns its connection")
    }
}

impl DerefMut for PooledClient {
    fn deref_mut(&mut self) -> &mut ClientWrapper {
        self.client
            .as_mut()
            .expect("a checkout owns its connection")
    }
}

impl fmt::Debug for PooledClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PooledClient").finish_non_exhaustive()
    }
}

impl Drop for PooledClient {
    fn drop(&mut self) {
        let Some(client) = self.client.take() else {
            return;
        };
        match self.cut.take().filter(|cut| Instant::now() >= cut.at) {
            Some(cut) => cut.end(client),
            None if self.unsettled => drop(Object::take(client)),
            None => {}
        }
    }
}

impl Cut {
    fn end(self, client: Object) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.unconfirmed("no runtime is left to cancel it");
            drop(Object::take(client));
            return;
        };
        runtime.spawn(async move {
            let confirmed = tokio::time::timeout(self.limit, async {
                cancel(client.cancel_token(), self.tls.as_ref()).await?;
                // Answered once the server is done with the statement before it. A cancel that
                // arrives late ends this one instead, which confirms the same.
                match client.batch_execute("").await {
                    Err(error) if error.code() == Some(&SqlState::QUERY_CANCELED) => Ok(()),
                    answered => answered,
                }
            })
            .await;
            match confirmed {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self.unconfirmed(&error.to_string()),
                Err(_) => self.unconfirmed(&format!("no answer within {:?}", self.limit)),
            }
            // The connection closes whether or not the server confirmed.
            drop(Object::take(client));
        });
    }

    /// Logs and counts a statement that may still run on the server.
    fn unconfirmed(&self, reason: &str) {
        let count = self.failed.fetch_add(1, Ordering::Relaxed) + 1;
        log::warn!(
            "the server did not confirm the end of a cut statement ({count} so far): {reason}"
        );
    }
}

/// Asks the server to end the statement `token` names. The request takes a connection of its
/// own, under the TLS policy of the original one.
pub(super) async fn cancel(
    token: CancelToken,
    tls: Option<&postgres_openssl::MakeTlsConnector>,
) -> Result<(), tokio_postgres::Error> {
    match tls {
        Some(tls) => token.cancel_query(tls.clone()).await,
        None => token.cancel_query(NoTls).await,
    }
}
