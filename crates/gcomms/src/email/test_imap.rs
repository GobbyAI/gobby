//! Loopback IMAP peer for email adapter tests.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::{
    RootCertStore, ServerConfig, crypto::ring::default_provider, pki_types::PrivatePkcs8KeyDer,
};

pub(super) struct TrackingReader<'a> {
    line: &'a [u8],
    body: &'a [u8],
    position: usize,
    reads: &'a mut Vec<(usize, usize)>,
}

impl<'a> TrackingReader<'a> {
    pub(super) fn new(line: &'a [u8], body: &'a [u8], reads: &'a mut Vec<(usize, usize)>) -> Self {
        Self {
            line,
            body,
            position: 0,
            reads,
        }
    }
}

impl AsyncRead for TrackingReader<'_> {
    fn poll_read(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let reader = self.get_mut();
        let position = reader.position;
        reader.reads.push((position, buffer.remaining()));
        // Deliver the protocol line separately from the body so a body read is observable.
        let remaining = if position < reader.line.len() {
            &reader.line[position..]
        } else {
            &reader.body[position - reader.line.len()..]
        };
        let count = remaining.len().min(buffer.remaining());
        buffer.put_slice(&remaining[..count]);
        reader.position += count;
        Poll::Ready(Ok(()))
    }
}

#[derive(Default)]
struct Mailbox {
    uidvalidity: u32,
    messages: BTreeMap<u32, Vec<u8>>,
    quoted_bodies: BTreeSet<u32>,
    seen: BTreeSet<u32>,
    commands: Vec<String>,
    store_reply: StoreReply,
    accepts: usize,
    handshakes: usize,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum StoreReply {
    #[default]
    Accept,
    Refuse,
    Disconnect,
}

pub(super) struct Peer {
    pub(super) port: u16,
    pub(super) roots: Option<RootCertStore>,
    state: Arc<Mutex<Mailbox>>,
    acceptor: JoinHandle<()>,
}

impl Peer {
    pub(super) async fn start(tls: bool, messages: &[(u32, &[u8])]) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind IMAP");
        let port = listener.local_addr().expect("IMAP address").port();
        let (tls, roots) = if tls {
            let ca_key = KeyPair::generate().expect("test CA key");
            let mut ca = CertificateParams::default();
            ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let ca = ca.self_signed(&ca_key).expect("test CA");
            let key_pair = KeyPair::generate().expect("test leaf key");
            let cert = CertificateParams::new(vec!["127.0.0.1".into()])
                .expect("test server name")
                .signed_by(&key_pair, &ca, &ca_key)
                .expect("test server certificate");
            let mut roots = RootCertStore::empty();
            roots.add(ca.der().clone()).expect("test root");
            let config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
                .with_safe_default_protocol_versions()
                .expect("test protocol versions")
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.der().clone()],
                    PrivatePkcs8KeyDer::from(key_pair.serialize_der()).into(),
                )
                .expect("test TLS config");
            (Some(TlsAcceptor::from(Arc::new(config))), Some(roots))
        } else {
            (None, None)
        };
        let state = Arc::new(Mutex::new(Mailbox {
            quoted_bodies: BTreeSet::new(),
            uidvalidity: 41,
            messages: messages
                .iter()
                .map(|(uid, body)| (*uid, body.to_vec()))
                .collect(),
            ..Mailbox::default()
        }));
        let mailbox = state.clone();
        let acceptor = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                mailbox.lock().expect("mailbox").accepts += 1;
                let mailbox = mailbox.clone();
                let tls = tls.clone();
                tokio::spawn(async move {
                    if let Some(tls) = tls {
                        if let Ok(stream) = tls.accept(stream).await {
                            mailbox.lock().expect("mailbox").handshakes += 1;
                            let _ = serve(stream, mailbox).await;
                        }
                    } else {
                        let _ = serve(stream, mailbox).await;
                    }
                });
            }
        });
        Self {
            port,
            roots,
            state,
            acceptor,
        }
    }

    pub(super) fn commands(&self) -> Vec<String> {
        self.state.lock().expect("mailbox").commands.clone()
    }

    pub(super) fn seen(&self) -> Vec<u32> {
        self.state
            .lock()
            .expect("mailbox")
            .seen
            .iter()
            .copied()
            .collect()
    }

    pub(super) fn store_reply(&self, reply: StoreReply) {
        self.state.lock().expect("mailbox").store_reply = reply;
    }

    pub(super) fn quote_body(&self, uid: u32) {
        self.state
            .lock()
            .expect("mailbox")
            .quoted_bodies
            .insert(uid);
    }

    pub(super) fn change_uidvalidity(&self, uidvalidity: u32) {
        self.state.lock().expect("mailbox").uidvalidity = uidvalidity;
    }

    pub(super) fn tls_counts(&self) -> (usize, usize) {
        let state = self.state.lock().expect("mailbox");
        (state.accepts, state.handshakes)
    }

    pub(super) async fn wait_for_seen(&self, expected: &[u32]) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.seen() != expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("expected STORE did not arrive");
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.acceptor.abort();
    }
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    state: Arc<Mutex<Mailbox>>,
) -> io::Result<()> {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    writer.write_all(b"* OK loopback IMAP ready\r\n").await?;
    let mut line = String::new();
    while reader.read_line(&mut line).await? != 0 {
        let Some((tag, command)) = line.trim_end().split_once(' ') else {
            return Ok(());
        };
        {
            let mut mailbox = state.lock().expect("mailbox");
            mailbox.commands.push(command.to_owned());
            if command.starts_with("UID STORE ") && mailbox.store_reply == StoreReply::Disconnect {
                return Ok(());
            }
        }
        let logout = command == "LOGOUT";
        if command.starts_with("AUTHENTICATE XOAUTH2") {
            writer.write_all(b"+ \r\n").await?;
            let mut challenge = String::new();
            reader.read_line(&mut challenge).await?;
            state
                .lock()
                .expect("mailbox")
                .commands
                .push(challenge.trim_end().to_owned());
        }
        let reply = response(&mut state.lock().expect("mailbox"), tag, command);
        writer.write_all(&reply).await?;
        if logout {
            return Ok(());
        }
        line.clear();
    }
    Ok(())
}

fn response(state: &mut Mailbox, tag: &str, command: &str) -> Vec<u8> {
    let mut reply = Vec::new();
    let status = match command.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["LOGIN", ..] | ["AUTHENTICATE", "XOAUTH2"] | ["NOOP"] => "OK",
        ["CAPABILITY"] => {
            reply.extend_from_slice(b"* CAPABILITY IMAP4rev1 AUTH=XOAUTH2\r\n");
            "OK"
        }
        ["SELECT", "INBOX" | "\"INBOX\""] => {
            reply.extend_from_slice(
                format!(
                    "* {} EXISTS\r\n* OK [UIDVALIDITY {}] mailbox generation\r\n",
                    state.messages.len(),
                    state.uidvalidity
                )
                .as_bytes(),
            );
            "OK"
        }
        ["UID", "SEARCH", "UNSEEN"] => {
            reply.extend_from_slice(b"* SEARCH");
            for uid in state
                .messages
                .keys()
                .filter(|uid| !state.seen.contains(uid))
            {
                reply.extend_from_slice(format!(" {uid}").as_bytes());
            }
            reply.extend_from_slice(b"\r\n");
            "OK"
        }
        ["UID", "FETCH", uid, ..] => {
            let uid = uid.parse::<u32>().expect("single UID fetch");
            if let Some(body) = state.messages.get(&uid) {
                let cap = command
                    .split("BODY.PEEK[]<0.")
                    .nth(1)
                    .and_then(|range| range.split_once('>'))
                    .and_then(|(cap, _)| cap.parse::<usize>().ok())
                    .unwrap_or(body.len());
                let bytes = &body[..body.len().min(cap)];
                reply.extend_from_slice(
                    format!("* 1 FETCH (UID {uid} RFC822.SIZE {} BODY[]<0> ", body.len())
                        .as_bytes(),
                );
                let quoted = state.quoted_bodies.contains(&uid);
                if quoted {
                    assert!(bytes.iter().all(u8::is_ascii_alphanumeric));
                    reply.push(b'"');
                } else {
                    reply.extend_from_slice(format!("{{{}}}\r\n", bytes.len()).as_bytes());
                }
                reply.extend_from_slice(bytes);
                if quoted {
                    reply.push(b'"');
                }
                reply.extend_from_slice(b")\r\n");
            }
            "OK"
        }
        ["UID", "STORE", uids, "+FLAGS.SILENT", "(\\Seen)"]
            if state.store_reply == StoreReply::Accept =>
        {
            state
                .seen
                .extend(uids.split(',').map(|uid| uid.parse::<u32>().expect("UID")));
            "OK"
        }
        ["UID", "STORE", ..] => "NO",
        ["LOGOUT"] => {
            reply.extend_from_slice(b"* BYE logout\r\n");
            "OK"
        }
        _ => "BAD",
    };
    reply.extend_from_slice(format!("{tag} {status} loopback\r\n").as_bytes());
    reply
}
