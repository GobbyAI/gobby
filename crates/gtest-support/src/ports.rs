//! Free loopback ports for a full-daemon launch.
//!
//! The front door and the Python backend listen on a pair (`port` and `port + 100`), and the
//! WebSocket listener uses the same layout. Ports the shared stack owns and the isolated test hub
//! (60891, 60892) are never handed out.

use std::net::TcpListener;
use std::ops::Range;

use rand::Rng;

use crate::hub_guard::SHARED_PORTS;

/// Where a launch's ports come from: below Linux's (32768) and macOS's (49152) ephemeral
/// ranges, backends included. The worker binds its backend port seconds after the probe, and on
/// a busy host an outbound connection's kernel-chosen local port could take it in that gap.
const LAUNCH_PORTS: Range<u16> = 20_000..32_000;

/// The live hub's and the test hub's ports, which no launch may use.
pub const HUB_PORTS: [u16; 2] = [60891, 60892];

/// The offset between a public port and its backend port (tests/e2e/conftest.py:1106-1117).
pub const BACKEND_OFFSET: u16 = 100;

/// The four ports one daemon uses: the front door and WebSocket listeners, and their backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonPorts {
    /// The HTTP front door.
    pub http: u16,
    /// The WebSocket listener.
    pub websocket: u16,
}

impl DaemonPorts {
    /// The HTTP backend the front door proxies to.
    pub fn http_backend(self) -> u16 {
        self.http + BACKEND_OFFSET
    }

    /// The WebSocket backend.
    pub fn websocket_backend(self) -> u16 {
        self.websocket + BACKEND_OFFSET
    }
}

/// Whether `port` is one a launch must never take.
pub fn is_excluded(port: u16) -> bool {
    SHARED_PORTS.contains(&port) || HUB_PORTS.contains(&port)
}

/// Whether `port` is free on `127.0.0.1` right now and not excluded.
pub fn is_free(port: u16) -> bool {
    !is_excluded(port) && TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// A kernel-chosen free loopback port that is not excluded.
pub fn ephemeral_port() -> std::io::Result<u16> {
    loop {
        let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
        if !is_excluded(port) && port.checked_add(BACKEND_OFFSET).is_some() {
            return Ok(port);
        }
    }
}

/// Four distinct free ports in one layout: the public pair and each pair's backend at `+100`,
/// all from `LAUNCH_PORTS`. Returns `None` when no layout is free after `attempts` tries.
pub fn daemon_ports(attempts: usize) -> std::io::Result<Option<DaemonPorts>> {
    Ok(layout_from(LAUNCH_PORTS, attempts))
}

/// A free layout whose public ports come from `public`, or `None` after `attempts` draws.
fn layout_from(public: Range<u16>, attempts: usize) -> Option<DaemonPorts> {
    let mut rng = rand::thread_rng();
    for _ in 0..attempts {
        let http = rng.gen_range(public.clone());
        let websocket = rng.gen_range(public.clone());
        let candidates = [
            http,
            websocket,
            http + BACKEND_OFFSET,
            websocket + BACKEND_OFFSET,
        ];
        let distinct = candidates
            .iter()
            .enumerate()
            .all(|(index, port)| !candidates[..index].contains(port));
        if distinct && candidates.iter().all(|port| is_free(*port)) {
            return Some(DaemonPorts { http, websocket });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Linux's default ephemeral range starts at 32768 and macOS's at 49152.
    const FIRST_EPHEMERAL: u16 = 32768;

    #[test]
    fn a_layout_sits_below_every_ephemeral_range() {
        for _ in 0..50 {
            let ports = daemon_ports(20).unwrap().expect("a free layout");
            for port in [
                ports.http,
                ports.websocket,
                ports.http_backend(),
                ports.websocket_backend(),
            ] {
                assert!(
                    (1024..FIRST_EPHEMERAL).contains(&port) && !is_excluded(port),
                    "{port} in {ports:?} can be taken by an outbound connection's local port"
                );
            }
        }
    }

    /// A launch-range port another process holds (the isolated graph store's 26379, say) is
    /// never handed out, whether a layout would use it as a public port or as a backend.
    #[test]
    fn a_bound_launch_port_is_skipped() {
        // Three public ports and their backends, all free, so exactly the layouts over the
        // two unbound public ports remain once one is held.
        let base = LAUNCH_PORTS
            .step_by(3)
            .find(|&base| {
                (base..base + 3).all(|port| is_free(port) && is_free(port + BACKEND_OFFSET))
            })
            .expect("a free three-port window in the launch range");
        for held in [base, base + BACKEND_OFFSET] {
            let _holder = TcpListener::bind(("127.0.0.1", held)).expect("hold the port");
            assert!(!is_free(held));
            for _ in 0..50 {
                let ports = layout_from(base..base + 3, 200).expect("a layout over the free ports");
                let used = [
                    ports.http,
                    ports.websocket,
                    ports.http_backend(),
                    ports.websocket_backend(),
                ];
                assert!(
                    !used.contains(&base) && !used.contains(&(base + BACKEND_OFFSET)),
                    "{held} handed out in {ports:?}"
                );
            }
        }
    }
}
