//! Reports when the client closes stdin, so `gmcp` can exit without waiting for open calls.

use std::future::Future;
use std::sync::Arc;

use rmcp::RoleServer;
use rmcp::service::{RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::Transport;
use tokio::sync::Notify;

/// Wraps a server transport and reports end of input. Messages pass through unchanged.
pub struct NotifyEnd<T> {
    inner: T,
    ended: Arc<Notify>,
}

impl<T> NotifyEnd<T> {
    /// `ended` is notified once the inbound stream closes.
    pub fn new(inner: T, ended: Arc<Notify>) -> Self {
        Self { inner, ended }
    }
}

impl<T> Transport<RoleServer> for NotifyEnd<T>
where
    T: Transport<RoleServer>,
{
    type Error = T::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleServer>>> + Send {
        let receive = self.inner.receive();
        let ended = Arc::clone(&self.ended);
        async move {
            let message = receive.await;
            if message.is_none() {
                ended.notify_one();
            }
            message
        }
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}
