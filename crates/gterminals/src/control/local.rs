use std::path::Path;

use tokio::net::UnixStream;

use super::{ControlClient, ControlError, Hello, TransportClient};

impl ControlClient<UnixStream> {
    /// Opens only the existing local host. This never starts or adopts a host.
    pub async fn connect_local(home: &Path) -> Result<Self, ControlError> {
        TransportClient::connect_local(home).await.map(Self)
    }

    pub(crate) async fn hello_local(
        home: &Path,
        stream: UnixStream,
    ) -> Result<(Self, Hello), ControlError> {
        let (client, hello) = TransportClient::hello_local(home, stream).await?;
        Ok((Self(client), hello))
    }
}
