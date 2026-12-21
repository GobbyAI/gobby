//! Free loopback ports for a full-daemon launch.
//!
//! The front door and the Python backend listen on a pair (`port` and `port + 100`), and the
//! WebSocket listener uses the same layout. Ports the shared stack owns, the live hub (60891) and
//! the nine isolated test hubs (60892 through 60900) are never handed out.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::TcpListener;
use std::ops::Range;

use rand::Rng;

use crate::hub_guard::SHARED_PORTS;

/// Where a launch's ports come from: below Linux's (32768) and macOS's (49152) ephemeral
/// ranges, backends included. The worker binds its backend port seconds after the probe, and on
/// a busy host an outbound connection's kernel-chosen local port could take it in that gap.
const LAUNCH_PORTS: Range<u16> = 20_000..32_000;

/// The ports of one nextest slot's slice, backends included: 40 slices in `LAUNCH_PORTS`.
const SLICE_PORTS: u16 = 300;

/// The live hub's and all test hubs' ports, which no launch may use.
pub const HUB_PORTS: [u16; 10] = [
    60891, 60892, 60893, 60894, 60895, 60896, 60897, 60898, 60899, 60900,
];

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

/// Four distinct free ports in one layout: the public pair and each pair's backend at `+100`.
/// Under nextest they come from the running test's own slice of `LAUNCH_PORTS`, elsewhere from
/// the whole range. Returns `None` when no layout is free after `attempts` tries.
pub fn daemon_ports(attempts: usize) -> std::io::Result<Option<DaemonPorts>> {
    let slot = std::env::var("NEXTEST_TEST_GLOBAL_SLOT")
        .ok()
        .and_then(|slot| slot.parse().ok());
    let public = match (slot, std::env::var("NEXTEST_RUN_ID")) {
        (Some(slot), Ok(run)) => slice_public_ports(slot, &run),
        _ => LAUNCH_PORTS,
    };
    Ok(layout_from(public, attempts))
}

/// The public ports of one slot's slice. Two tests of a run never share a slot at the same time,
/// so in a run of at most 40 test threads neither can take a port the other has probed and not
/// yet bound. Slots 40 apart share a slice, so a run of more threads has no such guarantee. The
/// run's id rotates the slices, so that runs in two checkouts seldom start on the same one.
fn slice_public_ports(slot: usize, run: &str) -> Range<u16> {
    let mut hasher = DefaultHasher::new();
    run.hash(&mut hasher);
    let slices = LAUNCH_PORTS.len() / usize::from(SLICE_PORTS);
    let rotation = hasher.finish() as usize % slices;
    let index = (slot + rotation) % slices;
    let start = LAUNCH_PORTS.start + index as u16 * SLICE_PORTS;
    start..start + SLICE_PORTS - BACKEND_OFFSET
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

    /// The live hub and all isolated test hubs are never handed out.
    #[test]
    fn every_hub_port_is_excluded() {
        for port in [
            60891, 60892, 60893, 60894, 60895, 60896, 60897, 60898, 60899, 60900,
        ] {
            assert!(is_excluded(port), "hub port {port} can be handed out");
        }
    }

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

    /// Backends included, the slices of a run's first 40 slots are disjoint and fill the range.
    #[test]
    fn forty_slots_of_one_run_never_share_a_port() {
        for run in ["run-a", "run-b"] {
            let mut slices: Vec<_> = (0..40)
                .map(|slot| slice_public_ports(slot, run))
                .map(|public| public.start..public.end + BACKEND_OFFSET)
                .collect();
            slices.sort_by_key(|slice| slice.start);
            assert_eq!(slices[0].start, LAUNCH_PORTS.start);
            assert_eq!(slices[39].end, LAUNCH_PORTS.end);
            for pair in slices.windows(2) {
                assert_eq!(pair[0].end, pair[1].start, "{pair:?}");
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
