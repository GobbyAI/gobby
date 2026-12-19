#![allow(dead_code)] // Each test binary uses a different subset.
//! A scripted platform on loopback: it answers one connection per [`Reply`] and records each
//! request.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tokio::time::Instant;

pub enum Reply {
    /// Reads the request and answers with a status, headers and a body.
    Answer(u16, Vec<(&'static str, String)>, String),
    /// Reads the request, sends these bytes and closes.
    Raw(&'static str),
    /// Closes with the request unread, which resets the connection.
    Reset,
    /// Reads what comes and stays silent until the client gives up.
    Hold,
    /// Reads the request and answers with a body of [`OVERSIZED_BYTES`] and no length, then
    /// closes: more than a client may keep, but finite, so a client without the limit fails
    /// at once.
    Oversized,
}

impl Reply {
    pub fn json(body: &serde_json::Value) -> Self {
        let headers = vec![("content-type", "application/json".to_owned())];
        Self::Answer(200, headers, body.to_string())
    }
}

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find_map(|(key, value)| (key == name).then_some(value.as_str()))
    }
}

/// One MiB past the 8 MiB a platform answer may hold.
pub const OVERSIZED_BYTES: usize = 9 * 1024 * 1024;

pub struct FakeHttp {
    address: SocketAddr,
    done: Arc<AtomicBool>,
    server: Option<JoinHandle<Vec<Request>>>,
}

impl FakeHttp {
    pub fn serve(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let done = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&done);
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            for reply in replies {
                let (mut stream, _) = listener.accept().expect("accept");
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                requests.extend(answer(&mut stream, reply));
            }
            requests
        });
        Self {
            address,
            done,
            server: Some(server),
        }
    }

    pub fn root(&self) -> String {
        format!("http://{}", self.address)
    }

    /// The same address over TLS, which the server never speaks.
    pub fn tls_root(&self) -> String {
        format!("https://{}", self.address)
    }

    /// Stops the server and returns the requests it read, also when replies are left.
    pub fn finish(mut self) -> Vec<Request> {
        self.stop();
        let server = self.server.take().expect("a server not yet finished");
        server.join().expect("server")
    }

    fn stop(&self) {
        self.done.store(true, Ordering::SeqCst);
        // Wakes a server that still waits for a connection; one that is gone refuses it.
        drop(TcpStream::connect(self.address));
    }
}

/// A test that fails before `finish` still stops its server and frees the port.
impl Drop for FakeHttp {
    fn drop(&mut self) {
        if self.server.is_some() {
            self.stop();
        }
    }
}

/// Serves one connection. The client may hang up at any point, so failed writes are ignored.
fn answer(stream: &mut TcpStream, reply: Reply) -> Option<Request> {
    if matches!(reply, Reply::Reset) {
        stream.peek(&mut [0]).expect("request");
        return None;
    }
    let request = read_request(stream);
    match reply {
        Reply::Answer(status, headers, body) => {
            let mut head = format!("HTTP/1.1 {status} Answer\r\nconnection: close\r\n");
            for (name, value) in headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            let length = body.len();
            let text = format!("{head}content-length: {length}\r\n\r\n{body}");
            stream.write_all(text.as_bytes()).ok();
            stream.shutdown(Shutdown::Write).ok();
        }
        Reply::Raw(text) => {
            stream.write_all(text.as_bytes()).ok();
            stream.shutdown(Shutdown::Write).ok();
        }
        Reply::Hold => {
            // Ends with the client's close, in whichever way it closes.
            while matches!(stream.read(&mut [0]), Ok(1)) {}
        }
        Reply::Oversized => {
            let head = "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n";
            let body = " ".repeat(OVERSIZED_BYTES);
            if stream.write_all(head.as_bytes()).is_ok() {
                stream.write_all(body.as_bytes()).ok();
            }
            stream.shutdown(Shutdown::Write).ok();
        }
        Reply::Reset => {}
    }
    request
}

/// The request, or `None` when the client hangs up before it is whole.
fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut bytes = Vec::new();
    let mut part = [0; 4096];
    loop {
        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
            let mut lines = head.lines();
            let mut first = lines.next()?.split(' ').map(str::to_owned);
            let request = Request {
                method: first.next()?,
                path: first.next()?,
                headers: lines
                    .filter_map(|line| line.split_once(": "))
                    .map(|(name, value)| (name.to_ascii_lowercase(), value.to_owned()))
                    .collect(),
                body: bytes[end + 4..].to_vec(),
            };
            let length = request
                .header("content-length")
                .map_or(0, |value| value.parse().expect("content-length"));
            if request.body.len() >= length {
                return Some(request);
            }
        }
        match stream.read(&mut part) {
            Ok(read) if read > 0 => bytes.extend_from_slice(&part[..read]),
            _ => return None,
        }
    }
}

/// Runs `call` while the paused clock moves a second at a time, and says how long it took on
/// that clock. Between the steps the loopback bytes get real time to arrive.
pub async fn ticking<T: Send + 'static>(
    call: impl Future<Output = T> + Send + 'static,
) -> (T, Duration) {
    // An unfinished blocking task keeps the paused clock from jumping on its own.
    let (release, held) = std::sync::mpsc::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || held.recv().ok());
    let begun = Instant::now();
    let task = tokio::spawn(call);
    for _ in 0..600 {
        tokio::task::spawn_blocking(|| thread::sleep(Duration::from_millis(5)))
            .await
            .expect("settle");
        if task.is_finished() {
            break;
        }
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    assert!(task.is_finished(), "the call never ended");
    let took = begun.elapsed();
    drop(release);
    holder.await.expect("holder");
    (task.await.expect("call"), took)
}
