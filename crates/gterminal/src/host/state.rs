//! Host registry, reservations, and control-verb implementations.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
#[cfg(feature = "vt-engine")]
use std::time::Duration;
use std::time::Instant;

use serde_json::{json, Map, Value};
use tokio::sync::{watch, Mutex, RwLock};

use super::backpressure::FrameMailbox;
use super::config::HostConfig;
use super::events::{EventReceiver, HostEvents};
use super::helpers::{err, list_rows, resolved_spawn_cwd, s, spawn_fingerprint};
use super::image::PinnedImage;
#[cfg(feature = "vt-engine")]
use super::spawn::{spawn_prepared, PreparedChild};
use crate::protocol::render_ansi::BlitEncoder;
use crate::protocol::{
    validate_dimensions, FrameData, ObservationReason, ObservationState, RenderEncoding,
    ServerMessage, LIFECYCLE_RESERVED_SLOTS,
};
use crate::terminal_theme::ThemeDeclaration;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Identity {
    pub terminal_id: String,
    pub spawn_key: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommitState {
    Prepared,
    Committed,
}

#[derive(Clone, Debug)]
pub(crate) enum ObserverBind {
    #[cfg(any(feature = "vt-engine", test))]
    None,
    #[cfg(feature = "vt-engine")]
    Reserved {
        reservation_id: String,
        generation: u64,
    },
    Bound {
        reservation_id: String,
        generation: u64,
        attachment_id: u64,
    },
    Entitled {
        reservation_id: String,
        generation: u64,
    },
}

pub(crate) struct Reservation {
    pub(crate) id: String,
    pub(crate) key: String,
    pub(crate) generation: u64,
    pub(crate) terminal_id: String,
    pub(crate) conn_id: u64,
    pub(crate) identity: Option<Identity>,
    pub(crate) prepared: bool,
}

pub(crate) struct TerminalSlot {
    pub(crate) identity: Identity,
    pub(crate) host_terminal_id: String,
    pub(crate) commit_state: CommitState,
    pub(crate) pgid: i32,
    pub(crate) start_time: f64,
    pub(crate) title: String,
    pub(crate) rows: u16,
    pub(crate) cols: u16,
    pub(crate) last_seq: u64,
    pub(crate) observation_state: ObservationState,
    pub(crate) observation_reason: Option<ObservationReason>,
    pub(crate) observation_generation: u64,
    pub(crate) fingerprint: u64,
    pub(crate) reservation_id: String,
    pub(crate) reserve_key: String,
    pub(crate) reserve_generation: u64,
    pub(crate) observer_bind: ObserverBind,
    pub(crate) commit_deadline: Option<Instant>,
    /// Set while a kill proves its group gone. The slot stays listed so an
    /// in-flight kill never reads as absence; commit and reapers leave it alone.
    pub(crate) killing: bool,
    /// Set once a kill failed to prove its group gone. From then on the
    /// slot's death is its group's death, not its leader's exit.
    pub(crate) kill_unproven: bool,
    #[cfg(feature = "vt-engine")]
    pub(crate) child: Option<PreparedChild>,
    #[cfg(feature = "vt-engine")]
    pub(crate) written_bytes: u64,
    #[cfg(feature = "vt-engine")]
    pub(crate) dropped_bytes: u64,
    #[cfg(feature = "vt-engine")]
    pub(crate) total_bytes: u64,
    #[cfg(feature = "vt-engine")]
    pub(crate) truncated: bool,
    pub(crate) user_attachments: HashSet<u64>,

    #[cfg(feature = "vt-engine")]
    pub(crate) observer_generation: u64,
}

pub(super) enum AttachmentOwner {
    Direct,
    Proxy,
    Observer(String),
}

pub struct Attachment {
    pub id: u64,
    pub host_terminal_id: String,
    pub encoding: RenderEncoding,
    pub rows: u16,
    pub cols: u16,
    pub scroll: u32,
    pub(crate) view_revision: u64,
    pub reservation_id: Option<String>,
    pub(super) is_proxy: bool,
    /// Daemon attachment name this stream bound with `BindAttachment`. It names
    /// the stream for input attribution and theme relay.
    pub client_attachment_id: Option<String>,
    pub mailbox: FrameMailbox,
    pub last_send: Instant,
    pub desynced: bool,
    pub delta_len: usize,
    pub delta_bytes: usize,
    /// Last semantic frame queued for this attachment's viewport.
    pub(crate) last_semantic_frame: Option<FrameData>,
    /// Pane content generation of the last frame built for this attachment.
    /// While it matches and the stream is in sync, the frame pass skips the
    /// rebuild; viewport and scroll changes resync through `desynced`.
    pub(crate) built_generation: Option<u64>,
    /// Per-attachment diff state for `terminal_ansi` frames.
    pub(crate) encoder: BlitEncoder,
    /// Last `SetTerminalTheme` this stream declared, with the host-wide
    /// sequence it was declared at. The slot shows the newest declaration
    /// among its streams.
    pub(crate) declared_theme: Option<(u64, crate::terminal_theme::ThemeDeclaration)>,
}

pub(crate) struct Inner {
    pub(crate) terminals: HashMap<Identity, TerminalSlot>,
    pub(crate) by_host_id: HashMap<String, Identity>,
    #[cfg(feature = "vt-engine")]
    pub(crate) next_host_id: u64,
    pub(crate) reservations: HashMap<String, Reservation>,
    pub(crate) attachments: HashMap<u64, Attachment>,
    pub(crate) next_attachment: u64,
    /// Sequence of the most recent theme declaration on this host.
    pub(crate) next_theme_seq: u64,
    /// Final text of retired terminals; see `exit_tails`.
    pub(crate) exit_tails: super::exit_tails::ExitTails,
    control_owners: HashSet<u64>,
}

impl Inner {
    /// Registry state with no connections: attachments and control owners
    /// are connection-scoped and never outlive the image that held them.
    pub(crate) fn restored(
        terminals: HashMap<Identity, TerminalSlot>,
        next_host_id: u64,
        next_attachment: u64,
        reservations: HashMap<String, Reservation>,
    ) -> Self {
        #[cfg(not(feature = "vt-engine"))]
        let _ = next_host_id;
        let by_host_id = terminals
            .values()
            .map(|slot| (slot.host_terminal_id.clone(), slot.identity.clone()))
            .collect();
        Self {
            terminals,
            by_host_id,
            #[cfg(feature = "vt-engine")]
            next_host_id,
            reservations,
            attachments: HashMap::new(),
            next_attachment,
            next_theme_seq: 0,
            exit_tails: Default::default(),
            control_owners: HashSet::new(),
        }
    }
}

pub struct HostState {
    pub config: HostConfig,
    pub token: String,
    pub host_epoch: String,
    pub version: String,
    /// The pinned image this host runs from; `version` is its `CARGO_PKG_VERSION`.
    pub image: PinnedImage,
    pub host_pid: u32,
    /// Shared with the SIGTERM handler, which sets it; see `sigterm`.
    pub draining: Arc<AtomicBool>,
    pub socket_dir_removed: AtomicBool,
    pub shutdown: watch::Sender<bool>,
    pub next_conn: AtomicU64,
    /// Upgrades this host epoch has survived; a cold start is generation 0.
    #[cfg(all(unix, feature = "vt-engine"))]
    pub(crate) generation: u64,
    /// The last upgrade attempt and its outcome, carried across the exec.
    #[cfg(all(unix, feature = "vt-engine"))]
    pub(crate) upgrade: std::sync::Mutex<Option<super::handover::UpgradeRecord>>,
    /// `upgrade_lock` and the attempt in progress.
    #[cfg(all(unix, feature = "vt-engine"))]
    pub(crate) attempts: super::upgrade::Attempts,
    /// Decision 9: gated verbs hold the read side while they mutate; an
    /// upgrade holds the write side from acceptance until exec or rollback.
    pub(crate) mutation_gate: Arc<RwLock<()>>,
    pub(crate) events: HostEvents,
    pub(crate) inner: Mutex<Inner>,
    #[cfg(feature = "vt-engine")]
    pub(crate) frame_build: Mutex<HashSet<u64>>,
}

impl HostState {
    pub fn new(
        config: HostConfig,
        token: String,
        host_epoch: String,
        image: PinnedImage,
        host_pid: u32,
        shutdown: watch::Sender<bool>,
    ) -> Arc<Self> {
        let events = HostEvents::new(host_epoch.clone(), config.event_queue_bytes as usize);
        let inner = Inner::restored(HashMap::new(), 1, 1, HashMap::new());
        Arc::new(Self {
            config,
            token,
            host_epoch,
            version: env!("CARGO_PKG_VERSION").to_string(),
            image,
            host_pid,
            draining: Arc::new(AtomicBool::new(false)),
            socket_dir_removed: AtomicBool::new(false),
            shutdown,
            next_conn: AtomicU64::new(1),
            #[cfg(all(unix, feature = "vt-engine"))]
            generation: 0,
            #[cfg(all(unix, feature = "vt-engine"))]
            upgrade: std::sync::Mutex::new(None),
            #[cfg(all(unix, feature = "vt-engine"))]
            attempts: Default::default(),
            mutation_gate: Default::default(),
            events,

            inner: Mutex::new(inner),
            #[cfg(feature = "vt-engine")]
            frame_build: Mutex::new(HashSet::new()),
        })
    }

    /// A host rebuilt from a handover: the carried epoch, generation, event
    /// log, slots, and reservations, with this image's config and tokens.
    #[cfg(all(unix, feature = "vt-engine"))]
    pub(crate) fn restored(
        config: HostConfig,
        token: String,
        image: PinnedImage,
        host_pid: u32,
        shutdown: watch::Sender<bool>,
        carried: super::handover::CarriedHost,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            token,
            host_epoch: carried.host_epoch,
            version: env!("CARGO_PKG_VERSION").to_string(),
            image,
            host_pid,
            draining: Arc::new(AtomicBool::new(false)),
            socket_dir_removed: AtomicBool::new(false),
            shutdown,
            next_conn: AtomicU64::new(1),
            generation: carried.generation,
            upgrade: std::sync::Mutex::new(Some(carried.upgrade)),
            attempts: Default::default(),
            mutation_gate: Default::default(),
            events: carried.events,

            inner: Mutex::new(carried.inner),
            frame_build: Mutex::new(HashSet::new()),
        })
    }

    pub fn alloc_conn(&self) -> u64 {
        self.next_conn.fetch_add(1, Ordering::SeqCst)
    }

    pub async fn claim_control_owner(&self, conn_id: u64) {
        let mut inner = self.inner.lock().await;
        inner.control_owners.insert(conn_id);
    }

    pub async fn ping_json(&self) -> Value {
        let (direct, proxy, observer) = {
            let inner = self.inner.lock().await;
            let mut counts = (0, 0, 0);
            for attachment in inner.attachments.values() {
                if attachment.reservation_id.is_some() {
                    counts.2 += 1;
                } else if attachment.is_proxy {
                    counts.1 += 1;
                } else {
                    counts.0 += 1;
                }
            }
            counts
        };
        self.with_upgrade(json!({
            "ok": true,
            "host_epoch": self.host_epoch,
            "version": self.version,
            "binary_version": self.version,
            "binary_sha256": self.image.sha256,
            "host_pid": self.host_pid,
            "attachment_counts": {
                "total": direct + proxy + observer,
                "direct": direct,
                "proxy": proxy,
                "observer": observer,
            },
        }))
    }

    #[cfg(not(all(unix, feature = "vt-engine")))]
    fn with_upgrade(&self, ping: Value) -> Value {
        ping
    }

    #[cfg(not(all(unix, feature = "vt-engine")))]
    pub(super) fn served_reply(
        self: &Arc<Self>,
        _reply: &Value,
    ) -> Option<super::backpressure::OnWritten> {
        None
    }

    pub async fn list_json(&self) -> Value {
        let inner = self.inner.lock().await;
        let (epoch, seq) = self.events.cursor().await;
        json!({ "ok": true, "terminals": list_rows(&inner), "epoch": epoch, "seq": seq })
    }

    pub async fn on_control_disconnect(&self, conn_id: u64) {
        let mut inner = self.inner.lock().await;
        inner.control_owners.remove(&conn_id);
        let drop_ids: Vec<String> = inner
            .reservations
            .iter()
            .filter(|(_, res)| res.conn_id == conn_id && !res.prepared)
            .map(|(id, _)| id.clone())
            .collect();
        for id in drop_ids {
            inner.reservations.remove(&id);
        }
    }

    /// A spawn the host answers with an error releases the reservation it named,
    /// so a failed launch does not hold every later upgrade at `host_busy`
    /// until the control connection closes.
    pub async fn spawn(&self, conn_id: u64, extra: &Map<String, Value>) -> Value {
        let Ok(_gate) = self.mutation_gate.try_read() else {
            return err("host_upgrading");
        };
        let response = self.spawn_gated(conn_id, extra).await;
        if response["ok"] != true && response["error"] != "invalid_reservation" {
            self.release_failed_reservation(extra).await;
        }
        response
    }

    async fn spawn_gated(&self, conn_id: u64, extra: &Map<String, Value>) -> Value {
        if self.draining.load(Ordering::SeqCst) {
            return err("host_draining");
        }
        let clear_env = match extra.get("clear_env") {
            None => false,
            Some(Value::Bool(clear_env)) => *clear_env,
            Some(_) => return err("invalid_clear_env"),
        };
        let terminal_id = s(extra, "terminal_id");
        let spawn_key = s(extra, "spawn_key");
        let reservation_id = s(extra, "reservation_id");
        let reserve_key = s(extra, "reserve_key");
        if terminal_id.is_empty()
            || spawn_key.is_empty()
            || reservation_id.is_empty()
            || reserve_key.is_empty()
        {
            return err("invalid_reservation");
        }
        let rows = extra.get("rows").and_then(Value::as_i64).unwrap_or(0);
        let cols = extra.get("cols").and_then(Value::as_i64).unwrap_or(0);
        let dims = match validate_dimensions(rows, cols) {
            Ok(dims) => dims,
            Err(e) => return err(e.code()),
        };
        let argv = extra
            .get("argv")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let cwd = resolved_spawn_cwd(extra);
        let env = extra
            .get("env")
            .and_then(Value::as_object)
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|val| (k.clone(), val.to_string())))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if clear_env
            && argv.first().is_some_and(|program| !program.contains('/'))
            && !env.iter().any(|(name, _)| name == "PATH")
        {
            return err("spawn_path_required");
        }
        let deadline_ms = extra
            .get("commit_deadline_ms")
            .and_then(Value::as_u64)
            .unwrap_or(30_000);
        let explicit_theme = match extra.get("terminal_theme") {
            None | Some(Value::Null) => None,
            Some(value) => match serde_json::from_value::<ThemeDeclaration>(value.clone()) {
                Ok(theme) => Some(theme),
                Err(_) => return err("invalid_terminal_theme"),
            },
        };
        let identity = Identity {
            terminal_id: terminal_id.clone(),
            spawn_key: spawn_key.clone(),
        };
        let fingerprint = spawn_fingerprint(&argv, &env, &cwd, dims, &reservation_id, &reserve_key);
        // Preserve the legacy fingerprint and distinguish the same spawn in clean mode.
        let fingerprint = if clear_env { !fingerprint } else { fingerprint };
        // The child waits at the gate until commit, so the theme resolved here
        // answers its first OSC 10/11 query: the spawning client's own theme,
        // else the current ground of the `theme_from` pane (the daemon names
        // the spawning session's own pane), else the unset theme, which gives
        // no reply. Another client's declaration never seeds it.
        let theme_from = s(extra, "theme_from");
        let inherited_theme = if explicit_theme.is_none() {
            self.inherited_theme(&theme_from).await
        } else {
            None
        };
        let spawn_theme = {
            let inner = self.inner.lock().await;
            if let Some(existing) = inner.terminals.get(&identity) {
                if existing.fingerprint == fingerprint {
                    return json!({
                        "ok": true,
                        "method": "spawn_prepared",
                        "terminal_id": terminal_id,
                        "spawn_key": spawn_key,
                        "host_terminal_id": existing.host_terminal_id,
                        "pgid": existing.pgid,
                        "start_time": existing.start_time,
                        "reservation_id": existing.reservation_id,
                        "reserve_key": existing.reserve_key,
                        "reserve_generation": existing.reserve_generation,
                        "commit_state": match existing.commit_state {
                            CommitState::Prepared => "prepared",
                            CommitState::Committed => "committed",
                        },
                    });
                }
                return err("spawn_conflict");
            }
            let res = inner.reservations.get(&reservation_id);
            let Some(res) = res else {
                return err("invalid_reservation");
            };
            if res.key != reserve_key || res.terminal_id != terminal_id {
                return err("invalid_reservation");
            }
            explicit_theme.or(inherited_theme)
        };
        #[cfg(not(feature = "vt-engine"))]
        {
            let _ = (conn_id, deadline_ms, argv, cwd, env, spawn_theme);
            err("not_implemented")
        }
        #[cfg(feature = "vt-engine")]
        {
            let child = match spawn_prepared(
                dims,
                &cwd,
                &argv,
                &env,
                clear_env,
                self.config.scrollback_limits(),
                spawn_theme.as_ref(),
            ) {
                Ok(child) => child,
                Err(_) => return err("spawn_failed"),
            };
            let mut inner = self.inner.lock().await;
            if inner.terminals.contains_key(&identity) {
                drop(child);
                let existing = inner.terminals.get(&identity).expect("just inserted");
                return json!({
                    "ok": true,
                    "method": "spawn_prepared",
                    "terminal_id": terminal_id,
                    "spawn_key": spawn_key,
                    "host_terminal_id": existing.host_terminal_id,
                    "pgid": existing.pgid,
                    "start_time": existing.start_time,
                    "reservation_id": existing.reservation_id,
                    "reserve_key": existing.reserve_key,
                    "reserve_generation": existing.reserve_generation,
                });
            }
            let Some(res) = inner.reservations.get_mut(&reservation_id) else {
                drop(child);
                return err("invalid_reservation");
            };
            if res.key != reserve_key || res.terminal_id != terminal_id {
                drop(child);
                return err("invalid_reservation");
            }
            res.prepared = true;
            res.identity = Some(identity.clone());
            let generation = res.generation;
            let host_terminal_id = format!("ht-{}", inner.next_host_id);
            inner.next_host_id += 1;
            let slot = TerminalSlot {
                identity: identity.clone(),
                host_terminal_id: host_terminal_id.clone(),
                commit_state: CommitState::Prepared,
                pgid: child.pgid,
                start_time: child.start_time,
                title: String::new(),
                rows: dims.0,
                cols: dims.1,
                last_seq: 0,
                observation_state: ObservationState::Live,
                observation_reason: None,
                observation_generation: 1,
                fingerprint,
                reservation_id: reservation_id.clone(),
                reserve_key: reserve_key.clone(),
                reserve_generation: generation,
                observer_bind: ObserverBind::Reserved {
                    reservation_id: reservation_id.clone(),
                    generation,
                },
                commit_deadline: Some(Instant::now() + Duration::from_millis(deadline_ms)),
                killing: false,
                kill_unproven: false,
                child: Some(child),
                written_bytes: 0,
                dropped_bytes: 0,
                total_bytes: 0,
                truncated: false,
                user_attachments: HashSet::new(),

                observer_generation: 0,
            };
            inner
                .by_host_id
                .insert(host_terminal_id.clone(), identity.clone());
            inner.terminals.insert(identity, slot);
            let _ = conn_id;
            json!({
                "ok": true,
                "method": "spawn_prepared",
                "terminal_id": terminal_id,
                "spawn_key": spawn_key,
                "host_terminal_id": host_terminal_id,
                "pgid": inner.by_host_id.get(&host_terminal_id).and_then(|id| inner.terminals.get(id)).map(|t| t.pgid),
                "start_time": inner.by_host_id.get(&host_terminal_id).and_then(|id| inner.terminals.get(id)).map(|t| t.start_time),
                "reservation_id": reservation_id,
                "reserve_key": reserve_key,
                "reserve_generation": generation,
                "commit_state": "prepared",
            })
        }
    }

    pub async fn subscribe_events(&self, since: Option<u64>) -> (Value, EventReceiver) {
        self.events.subscribe(since).await
    }

    #[cfg(test)]
    pub async fn attach(
        &self,
        host_terminal_id: &str,
        reservation_id: Option<String>,
        encoding: RenderEncoding,
        rows: u16,
        cols: u16,
    ) -> Result<(u64, FrameMailbox), &'static str> {
        let owner = reservation_id.map_or(AttachmentOwner::Direct, AttachmentOwner::Observer);
        self.replace_attachment(None, host_terminal_id, owner, encoding, rows, cols)
            .await
    }

    pub(super) async fn replace_attachment(
        &self,
        previous_id: Option<u64>,
        host_terminal_id: &str,
        owner: AttachmentOwner,
        encoding: RenderEncoding,
        rows: u16,
        cols: u16,
    ) -> Result<(u64, FrameMailbox), &'static str> {
        // The upgrade captures next_attachment under its write guard, so an id
        // allocated while that guard is held would be missing from the image.
        let Ok(_gate) = self.mutation_gate.try_read() else {
            return Err("host_upgrading");
        };
        let mut inner = self.inner.lock().await;
        let identity = inner
            .by_host_id
            .get(host_terminal_id)
            .cloned()
            .ok_or("not_found")?;
        let previous = previous_id.and_then(|id| inner.attachments.get(&id));
        let replacing_user_here = previous.is_some_and(|attachment| {
            attachment.host_terminal_id == host_terminal_id && attachment.reservation_id.is_none()
        });
        let user_count = inner
            .terminals
            .get(&identity)
            .map(|s| s.user_attachments.len())
            .unwrap_or(0)
            .saturating_sub(usize::from(replacing_user_here));
        let is_proxy = matches!(owner, AttachmentOwner::Proxy);
        if let Some(limit) = self.config.max_attachments_total {
            let used = inner.attachments.len() - usize::from(previous.is_some());
            if used >= limit {
                return Err("capacity");
            }
            if !matches!(owner, AttachmentOwner::Observer(_)) {
                let ordinary = inner
                    .attachments
                    .values()
                    .filter(|item| item.reservation_id.is_none())
                    .count()
                    - usize::from(previous.is_some_and(|item| item.reservation_id.is_none()));
                if ordinary >= limit.saturating_sub(LIFECYCLE_RESERVED_SLOTS) {
                    return Err("capacity");
                }
            }
        }
        let reservation_id = if let AttachmentOwner::Observer(rid) = owner {
            let res = inner.reservations.get(&rid).ok_or("invalid_reservation")?;
            if res.identity.as_ref() != Some(&identity) && res.terminal_id != identity.terminal_id {
                return Err("invalid_reservation");
            }
            Some(rid)
        } else {
            if user_count >= self.config.max_attachments_per_terminal {
                return Err("capacity");
            }
            None
        };
        // The frame socket is already open. Keep one descriptor available for
        // the next connection so it can receive a refusal too.
        #[cfg(unix)]
        if std::fs::File::open("/dev/null")
            .is_err_and(|error| matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)))
        {
            return Err("descriptor_exhausted");
        }
        let mailbox = FrameMailbox::new();
        let id = inner.next_attachment;
        inner.next_attachment = id.checked_add(1).ok_or("capacity")?;
        if let Some(previous_id) = previous_id {
            Self::detach_locked(&mut inner, previous_id);
        }
        inner.attachments.insert(
            id,
            Attachment {
                id,
                host_terminal_id: host_terminal_id.to_string(),
                encoding,
                rows,
                cols,
                scroll: 0,
                view_revision: 0,
                reservation_id: reservation_id.clone(),
                is_proxy,
                client_attachment_id: None,
                mailbox: mailbox.clone(),
                last_send: Instant::now(),
                desynced: true,
                delta_len: 0,
                delta_bytes: 0,
                last_semantic_frame: None,
                built_generation: None,
                encoder: BlitEncoder::new(),
                declared_theme: None,
            },
        );
        if let Some(slot) = inner.terminals.get_mut(&identity) {
            if let Some(rid) = reservation_id {
                slot.observer_bind = ObserverBind::Bound {
                    reservation_id: rid,
                    generation: slot.reserve_generation,
                    attachment_id: id,
                };
            } else {
                slot.user_attachments.insert(id);
            }
        }
        Ok((id, mailbox))
    }

    pub async fn detach(&self, attachment_id: u64) {
        let mut inner = self.inner.lock().await;
        Self::detach_locked(&mut inner, attachment_id);
    }

    fn detach_locked(inner: &mut Inner, attachment_id: u64) {
        let Some(att) = inner.attachments.remove(&attachment_id) else {
            return;
        };
        att.mailbox.close();
        if let Some(identity) = inner.by_host_id.get(&att.host_terminal_id).cloned() {
            if let Some(slot) = inner.terminals.get_mut(&identity) {
                slot.user_attachments.remove(&attachment_id);
                if let ObserverBind::Bound {
                    reservation_id,
                    generation,
                    attachment_id: bound_id,
                } = &slot.observer_bind
                {
                    if *bound_id == attachment_id {
                        slot.observer_bind = ObserverBind::Entitled {
                            reservation_id: reservation_id.clone(),
                            generation: *generation,
                        };
                    }
                }
            }
        }
    }

    /// Names the daemon attachment id the frame attachment types as.
    pub async fn bind_attachment(
        &self,
        attachment_id: u64,
        client_attachment_id: String,
    ) -> Result<(), &'static str> {
        let _gate = self
            .mutation_gate
            .try_read()
            .map_err(|_| "host_upgrading")?;
        let mut inner = self.inner.lock().await;
        let attachment = inner
            .attachments
            .get(&attachment_id)
            .ok_or("terminal_gone")?;
        let host_terminal_id = attachment.host_terminal_id.clone();
        if inner.attachments.iter().any(|(id, other)| {
            *id != attachment_id
                && other.host_terminal_id == host_terminal_id
                && other.client_attachment_id.as_deref() == Some(&client_attachment_id)
        }) {
            return Err("attachment_already_bound");
        }
        inner
            .attachments
            .get_mut(&attachment_id)
            .expect("attachment checked above")
            .client_attachment_id = Some(client_attachment_id);
        let theme = super::theme::slot_theme_work(&inner, &host_terminal_id);
        drop(inner);
        super::theme::apply_theme_work(theme).await;
        Ok(())
    }

    pub async fn set_viewport(
        &self,
        attachment_id: u64,
        rows: u16,
        cols: u16,
    ) -> Result<(), &'static str> {
        validate_dimensions(i64::from(rows), i64::from(cols)).map_err(|e| e.code())?;
        let mut inner = self.inner.lock().await;
        let Some(att) = inner.attachments.get_mut(&attachment_id) else {
            return Err("not_found");
        };
        att.rows = rows;
        att.cols = cols;
        att.desynced = true;
        att.view_revision = att.view_revision.wrapping_add(1);
        Ok(())
    }

    pub async fn set_scroll(
        &self,
        attachment_id: u64,
        rows_from_live_edge: u32,
    ) -> Result<ServerMessage, &'static str> {
        let inner = self.inner.lock().await;
        let host_id = inner
            .attachments
            .get(&attachment_id)
            .ok_or("not_found")?
            .host_terminal_id
            .clone();
        let identity = inner.by_host_id.get(&host_id).cloned().ok_or("not_found")?;
        #[cfg(feature = "vt-engine")]
        let terminal = inner
            .terminals
            .get(&identity)
            .and_then(|slot| slot.child.as_ref())
            .map(|child| child.runtime.terminal_handle());
        drop(inner);
        let max_rows = self.config.native_scrollback_max_lines;
        #[cfg(feature = "vt-engine")]
        let max_rows = if let Some(terminal) = terminal.as_ref() {
            let terminal = terminal.clone();
            tokio::task::spawn_blocking(move || {
                terminal
                    .scroll_metrics()
                    .map(|metrics| metrics.max_offset_from_bottom as u32)
            })
            .await
            .map_err(|_| "read_failed")?
            .unwrap_or(max_rows)
            .min(max_rows)
        } else {
            max_rows
        };
        let mut inner = self.inner.lock().await;
        #[cfg(feature = "vt-engine")]
        if let Some(terminal) = terminal {
            if !inner
                .terminals
                .get(&identity)
                .and_then(|slot| slot.child.as_ref())
                .is_some_and(|child| Arc::ptr_eq(&terminal, &child.runtime.terminal_handle()))
            {
                return Err("terminal_gone");
            }
        }
        #[cfg(not(feature = "vt-engine"))]
        let _ = identity;
        let applied = rows_from_live_edge.min(max_rows);
        let Some(att) = inner.attachments.get_mut(&attachment_id) else {
            return Err("not_found");
        };
        att.scroll = applied;
        att.desynced = true;
        att.view_revision = att.view_revision.wrapping_add(1);
        Ok(ServerMessage::ScrollOffsetApplied {
            applied_rows: applied,
            max_rows,
        })
    }

    pub async fn read_text(
        &self,
        attachment_id: u64,
        start_rows_from_live_edge: u32,
        start_col: u16,
        end_rows_from_live_edge: u32,
        end_col: u16,
    ) -> Result<String, &'static str> {
        let inner = self.inner.lock().await;
        let host_id = &inner
            .attachments
            .get(&attachment_id)
            .ok_or("terminal_gone")?
            .host_terminal_id;
        let identity = inner.by_host_id.get(host_id).ok_or("terminal_gone")?;
        let slot = inner.terminals.get(identity).ok_or("terminal_gone")?;

        #[cfg(feature = "vt-engine")]
        {
            let terminal = slot
                .child
                .as_ref()
                .ok_or("terminal_gone")?
                .runtime
                .terminal_handle();
            let capture = terminal.begin_history_capture()?;
            let host_id = host_id.clone();
            drop(inner);
            let text = tokio::task::spawn_blocking(move || {
                capture.read_selection(
                    start_rows_from_live_edge,
                    start_col,
                    end_rows_from_live_edge,
                    end_col,
                )
            })
            .await
            .map_err(|_| "read_failed")??;
            let inner = self.inner.lock().await;
            if !inner
                .by_host_id
                .get(&host_id)
                .and_then(|id| inner.terminals.get(id))
                .and_then(|slot| slot.child.as_ref())
                .is_some_and(|child| Arc::ptr_eq(&terminal, &child.runtime.terminal_handle()))
            {
                return Err("terminal_gone");
            }
            Ok(text)
        }
        #[cfg(not(feature = "vt-engine"))]
        {
            let _ = (
                slot,
                start_rows_from_live_edge,
                start_col,
                end_rows_from_live_edge,
                end_col,
            );
            Err("terminal_gone")
        }
    }
}

/// Inserts a committed native slot that owns no PTY writer, which is the state
/// a slot holds before its child is prepared and after the child has gone. Only
/// the slot's bookkeeping is filled in, so this serves both feature builds.
#[cfg(test)]
pub(crate) async fn insert_native_slot(
    state: &HostState,
    host_terminal_id: &str,
    rows: u16,
    cols: u16,
) {
    let identity = Identity {
        terminal_id: format!("term-{host_terminal_id}"),
        spawn_key: format!("spawn-{host_terminal_id}"),
    };
    let slot = TerminalSlot {
        identity: identity.clone(),
        host_terminal_id: host_terminal_id.to_owned(),
        commit_state: CommitState::Committed,
        pgid: 0,
        start_time: 0.0,
        title: String::new(),
        rows,
        cols,
        last_seq: 0,
        observation_state: ObservationState::Live,
        observation_reason: None,
        observation_generation: 1,
        fingerprint: 0,
        reservation_id: String::new(),
        reserve_key: String::new(),
        reserve_generation: 0,
        observer_bind: ObserverBind::None,
        commit_deadline: None,
        killing: false,
        kill_unproven: false,
        #[cfg(feature = "vt-engine")]
        child: None,
        #[cfg(feature = "vt-engine")]
        written_bytes: 0,
        #[cfg(feature = "vt-engine")]
        dropped_bytes: 0,
        #[cfg(feature = "vt-engine")]
        total_bytes: 0,
        #[cfg(feature = "vt-engine")]
        truncated: false,
        user_attachments: HashSet::new(),

        #[cfg(feature = "vt-engine")]
        observer_generation: 1,
    };
    let mut inner = state.inner.lock().await;
    inner
        .by_host_id
        .insert(host_terminal_id.to_owned(), identity.clone());
    inner.terminals.insert(identity, slot);
}
