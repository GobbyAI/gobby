use std::future::poll_fn;

use deadpool_postgres::HookError;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_postgres::{AsyncMessage, Client, Connection, NoTls, Notification, Socket};

use super::{Pool, SessionHook, quote_identifier};

#[cfg(test)]
mod tests;

// PostgreSQL truncates identifiers past this length with its default NAMEDATALEN.
const MAX_CHANNEL_BYTES: usize = 63;
const PENDING_NOTIFICATIONS: usize = 64;

/// Failure to open and subscribe a dedicated PostgreSQL connection.
#[derive(Debug, thiserror::Error)]
pub enum ListenError {
    #[error("invalid PostgreSQL notification channel")]
    InvalidChannel,
    #[error("timed out opening the PostgreSQL notification listener")]
    Timeout,
    #[error("could not configure the PostgreSQL notification listener")]
    Session(#[source] HookError),
    #[error("could not connect or subscribe the PostgreSQL notification listener")]
    Postgres(#[from] tokio_postgres::Error),
}

/// A subscription on its own connection, released when this handle is dropped.
pub struct NotificationListener {
    client: Client,
    driver: JoinHandle<()>,
    pending: mpsc::Receiver<Notification>,
}

impl Pool {
    /// Subscribe outside the checkout pool. Returns only after PostgreSQL acknowledges LISTEN.
    pub async fn listen(&self, channel: &str) -> Result<NotificationListener, ListenError> {
        if channel.len() > MAX_CHANNEL_BYTES {
            return Err(ListenError::InvalidChannel);
        }
        let channel = quote_identifier(channel).map_err(|_| ListenError::InvalidChannel)?;
        let statement = format!("LISTEN {channel}");
        timeout(self.acquire_timeout(), async {
            match &self.tls {
                Some(tls) => {
                    let (client, connection) = self.listen_config.connect(tls.clone()).await?;
                    subscribe(client, connection, &self.listen_session, &statement).await
                }
                None => {
                    let (client, connection) = self.listen_config.connect(NoTls).await?;
                    subscribe(client, connection, &self.listen_session, &statement).await
                }
            }
        })
        .await
        .map_err(|_| ListenError::Timeout)?
    }
}

impl NotificationListener {
    /// Receive the next committed notification. On `None`, reconnect and recover durable state.
    pub async fn recv(&mut self) -> Option<Notification> {
        self.pending.recv().await
    }
}

impl Drop for NotificationListener {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

async fn subscribe<T>(
    client: Client,
    mut connection: Connection<Socket, T>,
    session: &SessionHook,
    statement: &str,
) -> Result<NotificationListener, ListenError>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (tx, pending) = mpsc::channel(PENDING_NOTIFICATIONS);
    let driver = tokio::spawn(async move {
        while let Some(Ok(message)) = poll_fn(|cx| connection.poll_message(cx)).await {
            // Overflow ends the stream so the caller can rescan durable state.
            // Blocking here would stop the driver that must acknowledge LISTEN.
            if let AsyncMessage::Notification(notification) = message
                && tx.try_send(notification).is_err()
            {
                break;
            }
        }
    });
    // Own the driver before the first await so cancellation also closes the socket.
    let listener = NotificationListener {
        client,
        driver,
        pending,
    };
    session
        .establish(&listener.client)
        .await
        .map_err(ListenError::Session)?;
    listener.client.batch_execute(statement).await?;
    Ok(listener)
}
