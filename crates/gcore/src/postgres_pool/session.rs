use super::{Pool, PoolError, TransactionError};
use tokio_postgres::{Error, Row, SimpleQueryMessage, types::ToSql};

/// One verified pool checkout for session-level work.
///
/// It consumes a slot from `max_size` while held. Dropping it discards the
/// connection, so locks and other session state cannot reach another borrower.
pub struct DedicatedSession {
    client: Option<deadpool_postgres::Client>,
}

impl Pool {
    /// Reserve a runtime-role session that will never be recycled.
    pub async fn dedicated_session(&self) -> Result<DedicatedSession, PoolError> {
        Ok(DedicatedSession {
            client: Some(self.checkout().await?),
        })
    }

    /// Reserve a session holding the session-level advisory lock on `key`, or `None` when
    /// another session holds it. The refused connection goes back to the pool, so a caller that
    /// waits between tries holds none.
    pub async fn try_locked_dedicated_session(
        &self,
        key: &str,
    ) -> Result<Option<DedicatedSession>, TransactionError> {
        // Dedicated until the server answers: a call dropped before then may have the lock.
        let mut session = self.dedicated_session().await?;
        if session.try_session_lock(key).await? {
            return Ok(Some(session));
        }
        drop(session.client.take());
        Ok(None)
    }
}

impl DedicatedSession {
    /// Lock rows for an external effect without holding the deployment lock across I/O.
    /// Check the external authority on the transaction after locking the rows. Persist any
    /// resulting database changes in a separate fenced transaction.
    pub async fn external_work_transaction(
        &mut self,
    ) -> Result<deadpool_postgres::Transaction<'_>, Error> {
        self.client_mut()
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
            .start()
            .await
    }

    pub(crate) fn cancel_token(&self) -> tokio_postgres::CancelToken {
        self.client().cancel_token()
    }

    /// Run a PostgreSQL simple query on this session.
    pub async fn simple_query(&self, query: &str) -> Result<Vec<SimpleQueryMessage>, Error> {
        self.client().simple_query(query).await
    }

    /// Run a query with positional parameters on this session.
    pub async fn query(
        &self,
        query: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, Error> {
        self.client().query(query, params).await
    }

    /// Try the session-level advisory lock using the shared Python key format.
    pub async fn try_session_lock(&self, key: &str) -> Result<bool, Error> {
        self.client()
            .query_one("SELECT pg_try_advisory_lock(hashtext($1))", &[&key])
            .await?
            .try_get(0)
    }

    /// Release one acquisition of the session-level advisory lock.
    pub async fn session_unlock(&self, key: &str) -> Result<bool, Error> {
        self.client()
            .query_one("SELECT pg_advisory_unlock(hashtext($1))", &[&key])
            .await?
            .try_get(0)
    }

    /// The session's connection, for reads that take a client.
    pub fn client(&self) -> &tokio_postgres::Client {
        // Only Drop takes the checkout, after all borrows of self have ended.
        self.client
            .as_ref()
            .expect("dedicated session owns its checkout")
    }

    /// The checkout itself, for [`Pool::fenced_transaction_on`].
    pub(super) fn client_mut(&mut self) -> &mut deadpool_postgres::Client {
        self.client
            .as_mut()
            .expect("dedicated session owns its checkout")
    }
}

impl Drop for DedicatedSession {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            drop(deadpool_postgres::Object::take(client));
        }
    }
}
