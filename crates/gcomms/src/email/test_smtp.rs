use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Clone, Copy)]
pub(super) enum Scenario {
    Accept,
    RefuseAuth,
    NoStartTls,
    DropAfterData,
    RefuseData,
    AcceptWithoutQuitReply,
    RefuseFirstRecipient,
}

#[derive(Clone, Default)]
pub(super) struct Session {
    pub(super) commands: Vec<String>,
    pub(super) data: Option<Vec<u8>>,
}

pub(super) struct FakeSmtp {
    address: SocketAddr,
    stopping: Arc<AtomicBool>,
    sessions: Arc<Mutex<Vec<Session>>>,
    server: Option<JoinHandle<()>>,
}

impl FakeSmtp {
    pub(super) fn serve(scenarios: impl IntoIterator<Item = Scenario>) -> Self {
        let scenarios: Vec<_> = scenarios.into_iter().collect();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake SMTP");
        let address = listener.local_addr().expect("fake SMTP address");
        let stopping = Arc::new(AtomicBool::new(false));
        let sessions = Arc::new(Mutex::new(Vec::new()));
        let server = {
            let stopping = Arc::clone(&stopping);
            let sessions = Arc::clone(&sessions);
            thread::spawn(move || {
                let mut scenarios = scenarios
                    .into_iter()
                    .chain(std::iter::repeat(Scenario::Accept));
                while let Ok((stream, _)) = listener.accept() {
                    if stopping.load(Ordering::Acquire) {
                        break;
                    }
                    let mut session = Session::default();
                    let scenario = scenarios.next().expect("unbounded fake scenarios");
                    let _ = exchange(stream, scenario, &mut session);
                    sessions.lock().expect("fake SMTP sessions").push(session);
                }
            })
        };
        Self {
            address,
            stopping,
            sessions,
            server: Some(server),
        }
    }

    pub(super) fn port(&self) -> u16 {
        self.address.port()
    }

    pub(super) fn finish(mut self) -> Vec<Session> {
        self.stop();
        std::mem::take(&mut *self.sessions.lock().expect("fake SMTP sessions"))
    }

    fn stop(&mut self) {
        if let Some(server) = self.server.take() {
            self.stopping.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.address);
            server.join().expect("fake SMTP thread");
        }
    }
}

impl Drop for FakeSmtp {
    fn drop(&mut self) {
        self.stop();
    }
}

fn exchange(stream: TcpStream, scenario: Scenario, session: &mut Session) -> io::Result<()> {
    let timeout = Some(Duration::from_secs(5));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    let mut stream = BufReader::new(stream);
    stream.get_mut().write_all(b"220 fixture ESMTP\r\n")?;
    let mut command = String::new();
    while stream.read_line(&mut command)? != 0 {
        let line = command.trim_end_matches(['\r', '\n']);
        session.commands.push(line.to_owned());
        let verb = line.split_ascii_whitespace().next().unwrap_or_default();
        let reply: &[u8] = match verb {
            "EHLO" | "HELO" => b"250-fixture\r\n250-8BITMIME\r\n250 AUTH PLAIN LOGIN XOAUTH2\r\n",
            "AUTH" if matches!(scenario, Scenario::RefuseAuth) => {
                b"535 raw-fixture-provider-text\r\n"
            }
            "AUTH" => b"235 authenticated\r\n",
            "RCPT"
                if matches!(scenario, Scenario::RefuseFirstRecipient)
                    && line == "RCPT TO:<first@example.test>" =>
            {
                b"550 raw-fixture-provider-text\r\n"
            }
            "MAIL" | "RCPT" | "RSET" | "NOOP" => b"250 OK\r\n",
            "DATA" => {
                stream.get_mut().write_all(b"354 send data\r\n")?;
                session.data = Some(read_data(&mut stream)?);
                match scenario {
                    Scenario::DropAfterData => return Ok(()),
                    Scenario::RefuseData => b"550 raw-fixture-provider-text\r\n",
                    _ => b"250 message accepted\r\n",
                }
            }
            "QUIT" => {
                if matches!(scenario, Scenario::AcceptWithoutQuitReply) {
                    // Keep the socket open beyond the client's delivery deadline.
                    stream
                        .get_mut()
                        .set_read_timeout(Some(Duration::from_secs(20)))?;
                    // The client should close the socket without sending another command.
                    if stream.read_line(&mut String::new())? != 0 {
                        return Err(io::Error::other("unexpected command after QUIT"));
                    }
                    return Ok(());
                }
                stream.get_mut().write_all(b"221 bye\r\n")?;
                return Ok(());
            }
            "STARTTLS" if matches!(scenario, Scenario::NoStartTls) => b"454 unavailable\r\n",
            _ => b"500 unexpected command\r\n",
        };
        stream.get_mut().write_all(reply)?;
        command.clear();
    }
    Ok(())
}

fn read_data(stream: &mut BufReader<TcpStream>) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut line = Vec::new();
    loop {
        if stream.read_until(b'\n', &mut line)? == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        if line == b".\r\n" {
            return Ok(data);
        }
        data.extend_from_slice(line.strip_prefix(b"..").map_or(&line, |_| &line[1..]));
        line.clear();
    }
}
