use super::Pool;
use tokio_postgres::Notification;

#[cfg(test)]
mod tests;

#[derive(Debug, thiserror::Error)]
pub enum ListenError {
    #[error("invalid PostgreSQL notification channel")]
    InvalidChannel,
    #[error("timed out opening the PostgreSQL notification listener")]
    Timeout,
}

pub struct NotificationListener;

impl Pool {
    pub async fn listen(&self, _channel: &str) -> Result<NotificationListener, ListenError> {
        std::future::ready(Err(ListenError::Timeout)).await
    }
}

impl NotificationListener {
    pub async fn recv(&mut self) -> Option<Notification> {
        std::future::ready(None).await
    }
}
