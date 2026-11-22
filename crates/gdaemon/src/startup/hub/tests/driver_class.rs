//! The safe class a driver error renders as when it carries no usable SQLSTATE. Each driver
//! error comes from a real startup handshake over an in-memory stream, so no server is needed:
//! the stream ends, fails a read with a chosen I/O kind, or answers with an error response
//! whose code is or is not a well-formed SQLSTATE.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use deadpool_postgres::tokio_postgres::config::SslMode;
use deadpool_postgres::tokio_postgres::{Config, NoTls};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::startup::hub::driver_error_class;

/// The server text an error response carries; no class may show it.
const MESSAGE: &str = "sentinel-response-message-77c4";

/// A read half whose every read fails with one I/O kind.
struct FailingRead(io::ErrorKind);

impl AsyncRead for FailingRead {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::new(self.0, "scripted read failure")))
    }
}

/// The driver error a startup handshake over `stream` ends with.
fn handshake_error<S>(stream: S) -> postgres::Error
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut config = Config::new();
    config.user("gobby_test").ssl_mode(SslMode::Disable);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a current-thread runtime builds");
    match runtime.block_on(config.connect_raw(stream, NoTls)) {
        Ok(_) => panic!("the scripted stream completes no handshake"),
        Err(error) => error,
    }
}

/// The class of the driver error a handshake ends with when every read fails with `kind`.
fn class_after_read_failure(kind: io::ErrorKind) -> String {
    driver_error_class(&handshake_error(tokio::io::join(
        FailingRead(kind),
        tokio::io::sink(),
    )))
}

/// An error response with SQLSTATE field `code` and the marked message.
fn error_response(code: &str) -> Vec<u8> {
    let mut fields = Vec::new();
    for (tag, value) in [(b'S', "ERROR"), (b'C', code), (b'M', MESSAGE)] {
        fields.push(tag);
        fields.extend_from_slice(value.as_bytes());
        fields.push(0);
    }
    fields.push(0);
    let length = i32::try_from(fields.len() + 4).expect("the response length fits an i32");
    let mut message = vec![b'E'];
    message.extend_from_slice(&length.to_be_bytes());
    message.extend_from_slice(&fields);
    message
}

/// The code the driver reports and the class it renders as, for a response with `code`.
fn class_of_response(code: &str) -> (Option<String>, String) {
    let response = error_response(code);
    let error = handshake_error(tokio::io::join(response.as_slice(), tokio::io::sink()));
    (
        error.code().map(|state| state.code().to_owned()),
        driver_error_class(&error),
    )
}

#[test]
fn a_driver_error_without_a_code_renders_as_its_fixed_kind_word() {
    let closed = handshake_error(tokio::io::join(tokio::io::empty(), tokio::io::sink()));
    let other = "connect_timeout=never"
        .parse::<Config>()
        .expect_err("a non-numeric connect timeout is refused");
    assert_eq!(
        (
            closed.is_closed(),
            driver_error_class(&closed),
            class_after_read_failure(io::ErrorKind::TimedOut),
            class_after_read_failure(io::ErrorKind::ConnectionReset),
            driver_error_class(&other),
        ),
        (
            true,
            "closed connection".to_owned(),
            "timeout".to_owned(),
            "I/O error".to_owned(),
            "other driver error".to_owned(),
        ),
        "a closed stream, a timed-out read, any other failed read and a driver error with no \
         I/O cause each render as their fixed word"
    );
}

#[test]
fn only_a_five_character_uppercase_or_digit_code_renders_as_a_sqlstate() {
    let cases = ["57P03", "57P0", "57P031", "57p03", "57P0-", ""];
    let classes: Vec<(Option<String>, String)> = cases.into_iter().map(class_of_response).collect();
    let reported: Vec<Option<String>> = cases.map(|code| Some(code.to_owned())).into();
    assert_eq!(
        classes
            .iter()
            .map(|(code, _)| code.clone())
            .collect::<Vec<_>>(),
        reported,
        "the driver reports every scripted code as the server sent it"
    );
    assert_eq!(
        classes
            .into_iter()
            .map(|(_, class)| class)
            .collect::<Vec<_>>(),
        vec![
            "SQLSTATE 57P03".to_owned(),
            "other driver error".to_owned(),
            "other driver error".to_owned(),
            "other driver error".to_owned(),
            "other driver error".to_owned(),
            "other driver error".to_owned(),
        ],
        "a code that is not five uppercase letters or digits is never printed and falls back to \
         the kind word, and no class carries the server's message"
    );
}
