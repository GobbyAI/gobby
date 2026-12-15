//! One-shot history DELETE transport on the node's configured owner connection.

use std::error::Error;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, to_bytes};
use axum::http::header::HOST;
use axum::http::{HeaderValue, Request, Response, Uri, Version};
use gobby_projects::files_owner::HistoryDeleteError;
use http_body_util::LengthLimitError;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::{Instant, Sleep, sleep, timeout, timeout_at};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

use super::super::proxy;
use super::HubRelay;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const IO_INACTIVITY: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const HISTORY_RESPONSE_LIMIT: usize = 1024 * 1024;

impl HubRelay {
    pub(crate) fn with_history_bootstrap(mut self, path: &Path) -> Self {
        self.history_bootstrap = Some(path.to_path_buf());
        self
    }

    pub(in crate::front_door) fn history_bootstrap(&self) -> Option<&Path> {
        self.history_bootstrap.as_deref()
    }

    pub(in crate::front_door) fn has_history_origin(&self) -> bool {
        self.origin.parse::<Uri>().is_ok_and(|origin| {
            let permitted_transport = match origin.scheme_str() {
                Some("https") => self.tls.is_some(),
                // Check the actual dial endpoint without resolving a hostname.
                Some("http") => {
                    self.tls.is_none()
                        && self
                            .dial
                            .parse::<SocketAddr>()
                            .is_ok_and(|address| address.ip().is_loopback())
                }
                _ => false,
            };
            permitted_transport
                && origin
                    .authority()
                    .is_some_and(|authority| !authority.as_str().contains('@'))
                && origin
                    .path_and_query()
                    .is_none_or(|target| target.as_str() == "/")
        })
    }

    pub(in crate::front_door) async fn send_history_delete(
        &self,
        mut request: Request<Body>,
    ) -> Result<Response<Body>, HistoryDeleteError> {
        let host =
            HeaderValue::from_str(&self.authority).map_err(|_| HistoryDeleteError::Unavailable)?;
        request.headers_mut().insert(HOST, host);
        *request.version_mut() = Version::HTTP_11;

        timeout(REQUEST_TIMEOUT, async {
            let deadline = Instant::now() + CONNECT_TIMEOUT;
            let stream = timeout_at(deadline, TcpStream::connect(&self.dial))
                .await
                .map_err(|_| HistoryDeleteError::TimedOut)?
                .map_err(|error| transport_error(&error))?;
            if let Some(config) = &self.tls {
                let name = ServerName::try_from(self.host.clone())
                    .map_err(|_| HistoryDeleteError::Unavailable)?;
                let stream = timeout_at(
                    deadline,
                    TlsConnector::from(config.clone()).connect(name, stream),
                )
                .await
                .map_err(|_| HistoryDeleteError::TimedOut)?
                .map_err(|error| transport_error(&error))?;
                exchange(stream, request).await
            } else {
                exchange(stream, request).await
            }
        })
        .await
        .map_err(|_| HistoryDeleteError::TimedOut)?
    }
}

async fn exchange(
    stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
    request: Request<Body>,
) -> Result<Response<Body>, HistoryDeleteError> {
    let (mut sender, connection) = http1::handshake(TokioIo::new(IdleIo::new(stream)))
        .await
        .map_err(|error| transport_error(&error))?;
    let response = async {
        let response = sender
            .send_request(request)
            .await
            .map_err(|error| transport_error(&error))?;
        let (parts, body) = response.into_parts();
        let body = collect_history_response_body(Body::new(body)).await?;
        Ok(proxy::filter_response(Response::from_parts(
            parts,
            Body::from(body),
        )))
    };
    tokio::pin!(connection, response);
    tokio::select! {
        biased;
        result = &mut response => result,
        result = &mut connection => {
            result.map_err(|error| transport_error(&error))?;
            response.await
        }
    }
}

pub(super) async fn collect_history_response_body(body: Body) -> Result<Bytes, HistoryDeleteError> {
    to_bytes(body, HISTORY_RESPONSE_LIMIT)
        .await
        .map_err(|error| transport_error(&error))
}

fn transport_error(error: &(dyn Error + 'static)) -> HistoryDeleteError {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if error.is::<LengthLimitError>() {
            return HistoryDeleteError::ResponseTooLarge;
        }
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::TimedOut)
        {
            return HistoryDeleteError::TimedOut;
        }
        cause = error.source();
    }
    HistoryDeleteError::Transport
}

/// Measure progress on the connection, including partial HTTP headers.
struct IdleIo<T> {
    stream: T,
    idle: Pin<Box<Sleep>>,
}

impl<T> IdleIo<T> {
    fn new(stream: T) -> Self {
        Self {
            stream,
            idle: Box::pin(sleep(IO_INACTIVITY)),
        }
    }

    fn check<U>(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<U>>,
        progressed: bool,
    ) -> Poll<io::Result<U>> {
        if progressed {
            self.idle.as_mut().reset(Instant::now() + IO_INACTIVITY);
        } else if result.is_pending() && self.idle.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        result
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for IdleIo<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buffer.filled().len();
        let result = Pin::new(&mut this.stream).poll_read(cx, buffer);
        this.check(cx, result, buffer.filled().len() != before)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for IdleIo<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.stream).poll_write(cx, data);
        let progressed = matches!(result, Poll::Ready(Ok(written)) if written > 0);
        this.check(cx, result, progressed)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.stream).poll_flush(cx);
        this.check(cx, result, false)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.stream).poll_shutdown(cx);
        this.check(cx, result, false)
    }
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::io::ErrorKind;
    use std::task::Poll;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, duplex};
    use tokio::time::{Instant, advance};

    use super::{IO_INACTIVITY, IdleIo};

    #[tokio::test(start_paused = true)]
    async fn history_owner_transport_times_out_when_a_read_stops_progressing() {
        let (stream, _peer) = duplex(1);
        let mut stream = IdleIo::new(stream);
        let start = Instant::now();

        let error = stream.read_u8().await.unwrap_err();

        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert_eq!(start.elapsed(), IO_INACTIVITY);
    }

    #[tokio::test(start_paused = true)]
    async fn history_owner_transport_times_out_when_a_write_stops_progressing() {
        let (stream, _peer) = duplex(1);
        let mut stream = IdleIo::new(stream);
        let start = Instant::now();

        let error = stream.write_all(b"ab").await.unwrap_err();

        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert_eq!(start.elapsed(), IO_INACTIVITY);
    }

    #[tokio::test(start_paused = true)]
    async fn history_owner_transport_restarts_the_idle_budget_after_progress() {
        let (stream, mut peer) = duplex(1);
        let mut stream = IdleIo::new(stream);
        let interval = IO_INACTIVITY - Duration::from_secs(1);

        advance(interval).await;
        peer.write_all(b"a").await.unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), b'a');

        let second = stream.read_u8();
        tokio::pin!(second);
        assert!(poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx).is_pending())).await);
        advance(interval).await;
        assert!(poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx).is_pending())).await);
        peer.write_all(b"b").await.unwrap();
        assert_eq!(second.await.unwrap(), b'b');
    }
}
