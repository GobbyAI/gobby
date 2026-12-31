use std::path::Path;

use tokio::net::UnixStream;

use super::{ControlClient, ControlError, Hello};

impl ControlClient<UnixStream> {
    /// Opens only the existing local host. This never starts or adopts a host.
    pub async fn connect_local(home: &Path) -> Result<Self, ControlError> {
        let stream = UnixStream::connect(home.join("gterm-control.sock")).await?;
        let (client, _) = Self::hello_local(home, stream).await?;
        Ok(client)
    }

    /// Authenticates an already connected local stream using the host token file.
    pub async fn hello_local(
        home: &Path,
        stream: UnixStream,
    ) -> Result<(Self, Hello), ControlError> {
        let token = tokio::fs::read_to_string(home.join("gterm-control.token"))
            .await
            .map_err(|_| ControlError::NotAuthenticated)?;
        let token = token.trim();
        if token.is_empty() {
            return Err(ControlError::NotAuthenticated);
        }
        let mut client = Self::new(stream);
        let hello = client.hello(token).await?;
        Ok((client, hello))
    }
}
