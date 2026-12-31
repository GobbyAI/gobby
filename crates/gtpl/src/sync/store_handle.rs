//! Where a definition store runs its transactions.

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};

/// The pool, which gives every store step its own transaction, or one open transaction that
/// holds all of them.
#[derive(Clone, Copy)]
pub(crate) enum StoreHandle<'a, 'c> {
    Pool(&'a Pool),
    Held(&'a Transaction<'c>),
}

impl StoreHandle<'_, '_> {
    /// Runs `body` in a transaction of its own, or inside the held one. The held transaction
    /// refuses its commit after any failed statement, so its owner has to stop at an error.
    pub(crate) async fn transaction<T, E, F>(self, body: F) -> Result<T, E>
    where
        F: AsyncFnOnce(&Transaction<'_>) -> Result<T, E>,
        E: From<TransactionError>,
    {
        match self {
            Self::Pool(pool) => pool.transaction(None, body).await,
            Self::Held(txn) => body(txn).await,
        }
    }
}
