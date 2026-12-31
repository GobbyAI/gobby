//! A printed code against scripted panes, a scripted process table and the test hub.
//!
//! No row starts Codex. The thread under test is SESSION. OLD is the thread that held the pane
//! before it. "The window" is the process CLI, which runs in TERMINAL, the host's `slot-1`.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, Utc};
use gobby_core::write_fence::WriteFence;
use gobby_ingress::sessions::seat_search::Seat;
use gobby_terminals::control::{ControlError, Inventory, Snapshot};
use tokio::time::{Instant, sleep, timeout};
use tracing_subscriber::layer::SubscriberExt as _;

use super::*;
use crate::codex_window_code::{
    CodeOwner, HostWindows, IssuedCode, LinkOutcome, LinkRefusal, WindowLimits, WindowLinker,
};
use crate::logging::{LogSettings, routed_layer};
use crate::run_terminal::{RunHost, RunHostControl};
use crate::wake_host::TurnProbe;

#[path = "linked_submit_tests.rs"]
mod linked_submit;

const DEPLOYMENT: &str = "window-code-deployment";
const OLD: Uuid = HOLDER;
const HOST_PID: u32 = 10;
/// The time of the prompt that a code answers, in seconds.
const SUBMITTED: i64 = 1_700_000_000;
const SLOT: &str = "slot-1";
const SECOND_SLOT: &str = "slot-2";
/// Text beside a code. No log or error may repeat it.
const PRIVATE: &str = "private-screen-words";
const BOUND: LinkOutcome = LinkOutcome::Bound(TERMINAL);

fn refused(refusal: LinkRefusal) -> LinkOutcome {
    LinkOutcome::Refused(refusal)
}

fn unbound(refusal: Refusal) -> LinkOutcome {
    refused(LinkRefusal::Bind(refusal))
}

// ---------- the terminal host ----------

enum Screen {
    /// Blank until its read number `from`, counted from 1.
    Shows { from: usize, text: String },
    /// Its first `times` reads fail.
    Fails { times: usize, text: String },
    /// Its read never answers.
    Hangs,
    /// It closed after the listing.
    Gone,
}

struct Pane {
    slot: String,
    screen: Screen,
    reads: usize,
}

#[derive(Default)]
struct Screens {
    panes: Mutex<Vec<Pane>>,
    reads: Mutex<Vec<Instant>>,
    open: AtomicUsize,
    most_open: AtomicUsize,
}

impl Screens {
    fn show(&self, panes: impl IntoIterator<Item = (&'static str, Screen)>) {
        *self.panes.lock().expect("panes") = panes
            .into_iter()
            .map(|(slot, screen)| Pane {
                slot: slot.into(),
                screen,
                reads: 0,
            })
            .collect();
    }

    fn read(&self, slot: &str) -> Option<Result<Snapshot, ControlError>> {
        let refusal = |error: &str| ControlError::Host {
            error: error.into(),
            code: None,
            detail: Some(PRIVATE.into()),
        };
        let mut panes = self.panes.lock().expect("panes");
        let pane = panes.iter_mut().find(|pane| pane.slot == slot)?;
        pane.reads += 1;
        let text = match &pane.screen {
            Screen::Hangs => return None,
            Screen::Gone => return Some(Err(refusal("not_found"))),
            Screen::Fails { times, .. } if pane.reads <= *times => {
                return Some(Err(refusal("snapshot_failed")));
            }
            Screen::Shows { from, .. } if pane.reads < *from => String::new(),
            Screen::Shows { text, .. } | Screen::Fails { text, .. } => text.clone(),
        };
        Some(Ok(Snapshot {
            mode: "text".into(),
            text,
            ..Snapshot::default()
        }))
    }
}

struct HostHandle(Arc<Screens>);

impl RunHost for HostHandle {
    fn open(&self) -> BoxFut<'_, Result<Box<dyn RunHostControl>, ControlError>> {
        let control = Control(Arc::clone(&self.0));
        Box::pin(async { Ok(Box::new(control) as Box<dyn RunHostControl>) })
    }

    fn pid(&self) -> Option<u32> {
        None
    }
}

struct Control(Arc<Screens>);

impl RunHostControl for Control {
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>> {
        Box::pin(async {
            let panes = self.0.panes.lock().expect("panes");
            let terminals = panes
                .iter()
                .filter(|pane| !(matches!(pane.screen, Screen::Gone) && pane.reads > 0))
                .map(|pane| json!({"host_terminal_id": pane.slot, "commit_state": "committed"}))
                .collect();
            Ok(Inventory {
                epoch: EPOCH.into(),
                seq: 1,
                terminals,
            })
        })
    }

    fn snapshot<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        mode: &'a str,
        _max_bytes: usize,
        _max_lines: usize,
    ) -> BoxFut<'a, Result<Snapshot, ControlError>> {
        Box::pin(async move {
            assert_eq!(mode, "text");
            let screens = &self.0;
            screens.reads.lock().expect("reads").push(Instant::now());
            let open = screens.open.fetch_add(1, Ordering::SeqCst) + 1;
            screens.most_open.fetch_max(open, Ordering::SeqCst);
            sleep(Duration::from_millis(10)).await;
            let Some(answer) = screens.read(host_terminal_id) else {
                return std::future::pending().await;
            };
            screens.open.fetch_sub(1, Ordering::SeqCst);
            answer
        })
    }

    fn kill_reporting<'a>(
        &'a mut self,
        _host_terminal_id: &'a str,
        _grace_ms: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>> {
        unreachable!("a search kills nothing")
    }
}

// ---------- the host's windows and the threads' turns ----------

struct Windows(Mutex<Option<Vec<Seat>>>);

impl HostWindows for Windows {
    fn windows(&self, host_pid: u32) -> BoxFut<'_, Option<Vec<Seat>>> {
        assert_eq!(host_pid, HOST_PID);
        Box::pin(async { self.0.lock().expect("windows").clone() })
    }
}

/// Whether OLD's turn is open. SESSION is never in one. It is asked about only when OLD proves
/// itself on a pane that SESSION holds. The count is how often OLD's turn was read.
struct OldTurn(Mutex<Option<bool>>, AtomicUsize);

impl TurnProbe for OldTurn {
    fn turn_open(&self, session: Uuid) -> BoxFut<'_, Option<bool>> {
        Box::pin(async move {
            if session == OLD {
                self.1.fetch_add(1, Ordering::Relaxed);
                *self.0.lock().expect("turn")
            } else {
                Some(false)
            }
        })
    }
}

// ---------- the scene ----------

type Fault = Arc<Mutex<Option<BoxFut<'static, ()>>>>;

struct Scene {
    fixture: Fixture,
    linker: Arc<WindowLinker>,
    host: Arc<Screens>,
    windows: Arc<Windows>,
    turn: Arc<OldTurn>,
    /// Runs once, between the search and the locked transaction.
    fault: Fault,
}

/// The configured defaults.
fn limits() -> WindowLimits {
    WindowLimits::default()
}

/// Limits for a search that is meant to run to its end.
fn short() -> WindowLimits {
    WindowLimits {
        search: Duration::from_millis(300),
        ..limits()
    }
}

fn owner(session: Uuid) -> CodeOwner {
    let thread = if session == SESSION { "thread" } else { "old" };
    CodeOwner {
        thread: thread.into(),
        session,
        host_pid: HOST_PID,
        submitted_at: submitted_at(),
    }
}

/// When the prompt was raised that a code answers.
fn submitted_at() -> DateTime<Utc> {
    DateTime::from_timestamp(SUBMITTED, 0).expect("a time")
}

fn new_linker(
    fixture: &Fixture,
    host: &Arc<Screens>,
    windows: &Arc<Windows>,
    turn: &Arc<OldTurn>,
    fault: &Fault,
) -> Arc<WindowLinker> {
    let fault = Arc::clone(fault);
    let repair = fixture.repair().with_before_lock(Box::new(move || {
        let fault = Arc::clone(&fault);
        Box::pin(async move {
            let next = fault.lock().expect("fault").take();
            if let Some(next) = next {
                next.await;
            }
        })
    }));
    Arc::new(WindowLinker::new(
        repair,
        Arc::new(HostHandle(Arc::clone(host))),
        windows.clone(),
        turn.clone(),
    ))
}

impl Scene {
    fn new(fixture: Fixture) -> Self {
        let host = Arc::new(Screens::default());
        let window = Seat {
            pid: CLI,
            create_time: CLI_START,
        };
        let windows = Arc::new(Windows(Mutex::new(Some(vec![window]))));
        let turn = Arc::new(OldTurn(Mutex::new(Some(false)), AtomicUsize::new(0)));
        let fault = Fault::default();
        Self {
            linker: new_linker(&fixture, &host, &windows, &turn, &fault),
            fixture,
            host,
            windows,
            turn,
            fault,
        }
    }

    fn code(&self, session: Uuid, limits: &WindowLimits) -> Arc<IssuedCode> {
        let code = self.linker.codes.issue(owner(session), limits);
        code.expect("a code for the thread")
    }

    /// The pane of the window shows `code`.
    fn show(&self, code: &IssuedCode) {
        self.host.show([(SLOT, screen(code.text()))]);
    }

    async fn link(&self, code: &IssuedCode) -> LinkOutcome {
        self.linker.link(code, &limits()).await
    }

    /// One whole proof of `session`: a new code, shown in the window's pane.
    async fn prove(&self, session: Uuid) -> LinkOutcome {
        let code = self.code(session, &limits());
        self.show(&code);
        self.link(&code).await
    }

    /// One failed proof of SESSION: no pane shows its code.
    async fn fail(&self) {
        let code = self.code(SESSION, &short());
        self.host.show([(SLOT, screen("no code here"))]);
        let outcome = self.linker.link(&code, &short()).await;
        assert_eq!(outcome, refused(LinkRefusal::NoPane));
    }

    fn failures(&self) -> u32 {
        self.linker.codes.failures(&owner(SESSION).thread)
    }

    fn before_lock(&self, fault: impl Future<Output = ()> + Send + 'static) {
        *self.fault.lock().expect("fault") = Some(Box::pin(fault));
    }

    /// Runs `sql` between the search and the locked transaction.
    fn sql_before_lock(&self, sql: &str) {
        let pool = Arc::clone(&self.fixture.pool);
        let sql = sql.to_owned();
        self.before_lock(async move {
            let client = pool.get().await.expect("fault connection");
            client.batch_execute(&sql).await.expect("fault");
        });
    }

    async fn sql(&self, sql: &str) -> anyhow::Result<()> {
        self.fixture.pool.get().await?.batch_execute(sql).await?;
        Ok(())
    }

    async fn holder(&self) -> anyhow::Result<Option<Uuid>> {
        Ok(self.fixture.binding().await?.0)
    }

    /// The window that `session` records.
    async fn window_of(&self, session: Uuid) -> anyhow::Result<Option<u64>> {
        let context: Value = self
            .fixture
            .pool
            .get()
            .await?
            .query_one(
                "SELECT terminal_context FROM sessions WHERE id = $1",
                &[&session],
            )
            .await?
            .try_get(0)?;
        Ok(context.get("parent_pid").and_then(Value::as_u64))
    }

    /// SESSION holds the pane and records the window.
    async fn assert_linked(&self) -> anyhow::Result<()> {
        assert_eq!(self.holder().await?, Some(SESSION));
        assert_eq!(self.window_of(SESSION).await?, Some(u64::from(CLI)));
        Ok(())
    }
}

/// A screen that shows `code` among other words from its first read.
fn screen(code: &str) -> Screen {
    Screen::Shows {
        from: 1,
        text: format!("{PRIVATE}\n warning: Gobby is linking this window: {code}\n> "),
    }
}

/// SESSION records no window, and the pool is armed.
const FREE: &str = "UPDATE sessions SET terminal_context = '{}';
    INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
    VALUES ('window-code-deployment', 1, 'synthetic');";

/// Takes every pane and every recorded window away again.
const UNLINKED: &str = "UPDATE terminals SET session_id = NULL;
    UPDATE sessions SET terminal_context = '{}'";

/// Runs `test` with SESSION unbound and the pane free.
fn with_scene(test: impl AsyncFnOnce(Scene) -> anyhow::Result<()>) -> anyhow::Result<()> {
    with_setup(FREE, test)
}

/// Runs `test` with OLD bound to the pane by the process `pid`.
fn with_old_thread(
    pid: u32,
    start: f64,
    test: impl AsyncFnOnce(Scene) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let setup = format!(
        "{FREE}
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                               status, session_type, terminal_context)
         VALUES ('{OLD}', 'old', '{MACHINE}', 'codex', '{PROJECT}', 11, 'active', 'terminal',
                 '{{\"parent_pid\": {pid}, \"parent_create_time\": {start}, \"keep\": true,
                    \"gobby_terminal_id\": \"{TERMINAL}\"}}');
         UPDATE terminals SET session_id = '{OLD}', last_bound_session_id = '{OLD}';"
    );
    with_setup(&setup, test)
}

fn with_setup(
    setup: &str,
    test: impl AsyncFnOnce(Scene) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    with_pool_fixture(
        setup,
        |pool| pool.with_fence(WriteFence::new(DEPLOYMENT, 1)),
        async |fixture| test(Scene::new(fixture)).await,
    )
}

/// Everything logged on this thread, at every level.
#[derive(Clone, Default)]
pub(super) struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("logs").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Logs {
    pub(super) fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let logs = Self::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }

    pub(super) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("logs")).into_owned()
    }
}

// ---------- search ----------

/// F1 (FAIL at RED: no pane found).
#[test]
fn one_pane_that_shows_the_code_is_bound() -> anyhow::Result<()> {
    with_scene(async |scene| {
        assert_eq!(scene.prove(SESSION).await, BOUND);
        scene.assert_linked().await?;
        assert_eq!(scene.failures(), 0);
        Ok(())
    })
}

/// F2 (FAIL at RED: no pane found). A narrow window wraps the line inside the code.
#[test]
fn a_code_across_a_wrapped_line_is_found() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let code = scene.code(SESSION, &limits());
        let line = format!("Gobby is linking this window: {}", code.text());
        let letters: Vec<char> = line.chars().collect();
        let wrapped: Vec<String> = letters.chunks(40).map(|row| row.iter().collect()).collect();
        assert!(wrapped.len() > 1, "the code must wrap at 40 columns");
        let text = wrapped.join("  \n  ");
        scene.host.show([(SLOT, Screen::Shows { from: 1, text })]);
        assert_eq!(scene.link(&code).await, BOUND);
        scene.assert_linked().await
    })
}

/// F3 (FAIL at RED on the whole code; the partial codes are the guard half).
#[test]
fn a_partial_code_binds_nothing() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let code = scene.code(SESSION, &limits());
        let whole = code.text();
        let middle = whole.len() / 2;
        let prefix = &whole[..whole.len() - 1];
        let gap = format!("{}{}", &whole[..middle], &whole[middle + 1..]);
        for partial in [prefix, &gap] {
            scene.host.show([(SLOT, screen(partial))]);
            let outcome = scene.linker.link(&code, &short()).await;
            assert_eq!(outcome, refused(LinkRefusal::NoPane));
        }
        assert_eq!(scene.holder().await?, None);
        scene.show(&code);
        assert_eq!(scene.link(&code).await, BOUND);
        Ok(())
    })
}

/// F4 (FAIL at RED: no pane found). The second pane is a plain shell that printed the code.
#[test]
fn two_panes_that_show_the_code_refuse() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let code = scene.code(SESSION, &limits());
        scene.host.show([
            (SLOT, screen(code.text())),
            (SECOND_SLOT, screen(code.text())),
        ]);
        let outcome = scene.link(&code).await;
        assert_eq!(outcome, refused(LinkRefusal::TwoPanes));
        assert_eq!(scene.failures(), 1);
        assert_eq!(scene.holder().await?, None);
        Ok(())
    })
}

/// F5 (FAIL at RED: no pane found). The second pane shows the code one pass later.
#[test]
fn a_second_pane_in_the_next_pass_refuses() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let code = scene.code(SESSION, &limits());
        let later = Screen::Shows {
            from: 2,
            text: code.text().into(),
        };
        scene
            .host
            .show([(SLOT, screen(code.text())), (SECOND_SLOT, later)]);
        let outcome = scene.link(&code).await;
        assert_eq!(outcome, refused(LinkRefusal::TwoPanes));
        assert_eq!(scene.failures(), 1);
        Ok(())
    })
}

/// F6 (FAIL at RED: no pane found). A listed pane that stays unreadable refuses the search and
/// logs its id once. A pane that closed does not, and a pane that reads again does not.
#[test]
fn an_unreadable_pane_refuses_and_is_named_once() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let (logs, _guard) = Logs::capture();
        let code = scene.code(SESSION, &limits());
        let fails = |times| Screen::Fails {
            times,
            text: PRIVATE.into(),
        };
        scene.host.show([
            (SLOT, screen(code.text())),
            (SECOND_SLOT, fails(usize::MAX)),
        ]);
        let outcome = scene.linker.link(&code, &short()).await;
        assert_eq!(outcome, refused(LinkRefusal::Unreadable));
        assert_eq!(scene.failures(), 1);
        let text = logs.text();
        assert_eq!(text.matches(SECOND_SLOT).count(), 1, "one warning");
        assert!(text.contains("WARN"));
        assert!(!text.contains(PRIVATE) && !text.contains(code.text()));

        for harmless in [Screen::Gone, fails(1)] {
            scene.sql(UNLINKED).await?;
            let code = scene.code(SESSION, &limits());
            scene
                .host
                .show([(SLOT, screen(code.text())), (SECOND_SLOT, harmless)]);
            assert_eq!(scene.link(&code).await, BOUND);
        }
        Ok(())
    })
}

/// F7 (FAIL at RED: no pane found). A host that never answers ends the search at its limit, and
/// sending the answer never waits for it.
#[test]
fn a_hanging_host_ends_at_the_limit() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let code = scene.code(SESSION, &limits());
        scene.host.show([(SLOT, Screen::Hangs)]);
        let outcome = timeout(Duration::from_secs(5), scene.linker.link(&code, &short())).await?;
        assert_eq!(outcome, refused(LinkRefusal::Unreadable));
        assert_eq!(scene.failures(), 1);

        let notice = scene.linker.notice(owner(SESSION), short());
        let notice = notice.expect("a line for the second prompt");
        let before = Instant::now();
        notice.0.sent();
        assert!(before.elapsed() < short().search / 2, "the answer waited");
        timeout(Duration::from_secs(5), async {
            while scene.failures() < 2 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(())
    })
}

/// F8 (FAIL at RED: nothing read).
#[test]
fn a_search_reads_a_few_panes_at_once() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let slots = [
            "slot-2", "slot-3", "slot-4", "slot-5", "slot-6", "slot-7", "slot-8", "slot-9",
        ];
        let few = WindowLimits {
            panes_at_once: 3,
            ..limits()
        };
        let code = scene.code(SESSION, &few);
        let mut panes = vec![(SLOT, screen(code.text()))];
        panes.extend(slots.map(|slot| (slot, screen("another pane"))));
        scene.host.show(panes);
        let outcome = scene.linker.link(&code, &few).await;
        assert_eq!(scene.host.most_open.load(Ordering::SeqCst), 3);
        assert_eq!(outcome, BOUND);
        Ok(())
    })
}

/// F9 (FAIL at RED: no line). No screen is read before the answer that carries the code went out,
/// so a screen from before the code was made can never match.
#[test]
fn no_screen_is_read_before_the_answer_went_out() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let notice = scene.linker.notice(owner(SESSION), limits());
        let notice = notice.expect("a line for the prompt");
        let line = notice.0.line();
        let code = line.split_whitespace().last().expect("a code").to_owned();
        scene.host.show([(SLOT, screen(&code))]);
        sleep(Duration::from_millis(100)).await;
        assert!(scene.host.reads.lock().expect("reads").is_empty());

        let sent = Instant::now();
        notice.0.sent();
        timeout(Duration::from_secs(5), async {
            while scene.holder().await? != Some(SESSION) {
                sleep(Duration::from_millis(10)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        let first = scene.host.reads.lock().expect("reads").first().copied();
        assert!(first.is_some_and(|read| read >= sent));
        Ok(())
    })
}

/// F10 (FAIL at RED: no pane found). Codex draws the line only once every hook of the prompt has
/// ended, which can be seconds after it got the answer.
#[test]
fn a_line_that_appears_late_is_found() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let code = scene.code(SESSION, &limits());
        scene.host.show([(SLOT, screen("nothing yet"))]);
        let host = Arc::clone(&scene.host);
        let text = code.text().to_owned();
        let drawing = tokio::spawn(async move {
            sleep(Duration::from_secs(4)).await;
            host.show([(SLOT, screen(&text))]);
        });
        assert_eq!(scene.link(&code).await, BOUND);
        drawing.await?;
        Ok(())
    })
}

/// F11 (FAIL at RED: no pane found). The pane shows the code, but no window of the thread's host
/// is in its foreground: a shell, an editor, a `--no-daemon` window or another host's window. A
/// window list that cannot be read proves none either.
#[test]
fn a_pane_without_the_hosts_window_refuses() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let code = scene.code(SESSION, &limits());
        scene.show(&code);
        let listed = scene.windows.0.lock().expect("windows").clone();
        for windows in [Some(Vec::new()), None] {
            *scene.windows.0.lock().expect("windows") = windows;
            let outcome = scene.link(&code).await;
            assert_eq!(outcome, refused(LinkRefusal::NotAWindow));
        }
        *scene.windows.0.lock().expect("windows") = listed;
        let probe = &scene.fixture.probe;
        probe.edit(CLI, |window| {
            window.facts = Ok(facts(CLI, Some(SHELL), TTY))
        });
        let outcome = scene.link(&code).await;
        assert_eq!(outcome, refused(LinkRefusal::NotAWindow));
        assert_eq!(scene.failures(), 3);
        assert_eq!(scene.holder().await?, None);
        Ok(())
    })
}

// ---------- bind ----------

/// B1 (FAIL at RED: no pane found). A code binds once.
#[test]
fn a_code_is_spent_by_its_bind() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let code = scene.code(SESSION, &limits());
        scene.show(&code);
        assert_eq!(scene.link(&code).await, BOUND);
        scene.assert_linked().await?;
        let before = scene.fixture.snapshot().await?;
        assert_eq!(scene.link(&code).await, unbound(Refusal::CodeEnded));
        assert_eq!(scene.fixture.snapshot().await?, before);
        Ok(())
    })
}

/// B2 (FAIL at RED: no pane found). The code ends between the search and the lock.
#[test]
fn a_code_that_ends_before_the_lock_binds_nothing() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let brief = WindowLimits {
            lifetime: Duration::from_millis(1_500),
            ..limits()
        };
        let before = scene.fixture.snapshot().await?;
        let code = scene.code(SESSION, &brief);
        scene.show(&code);
        let ends = code.ends;
        scene.before_lock(async move {
            tokio::time::sleep_until(ends + Duration::from_millis(10)).await;
        });
        let outcome = scene.linker.link(&code, &brief).await;
        assert_eq!(outcome, unbound(Refusal::CodeEnded));
        assert_eq!(scene.fixture.snapshot().await?, before);
        assert_eq!(scene.prove(SESSION).await, BOUND);
        Ok(())
    })
}

/// B3 (FAIL at RED: the code stays open). A hook that cannot be tied to its session arrives
/// between the code and the match. It may be the holder's, so the code binds nothing.
#[test]
fn a_code_voided_before_its_match_binds_nothing() -> anyhow::Result<()> {
    with_old_thread(CLI, CLI_START, async |scene| {
        let before = scene.fixture.snapshot().await?;
        let code = scene.code(SESSION, &limits());
        scene.show(&code);
        scene.linker.codes.void_open();
        assert_eq!(scene.link(&code).await, unbound(Refusal::CodeEnded));
        assert_eq!(scene.fixture.snapshot().await?, before);
        assert_eq!(scene.prove(SESSION).await, BOUND, "a later code is fine");
        Ok(())
    })
}

/// B3 (FAIL at RED: no pane found). The thread's newer code replaces the older one.
#[test]
fn an_older_code_of_the_thread_refuses() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let older = scene.code(SESSION, &limits());
        let newer = scene.code(SESSION, &limits());
        scene.show(&older);
        assert_eq!(scene.link(&older).await, unbound(Refusal::CodeEnded));
        assert_eq!(scene.holder().await?, None);
        scene.show(&newer);
        assert_eq!(scene.link(&newer).await, BOUND);
        Ok(())
    })
}

/// B4 (FAIL at RED: no pane found). What the search proved changes before the lock.
#[test]
fn a_change_before_the_lock_binds_nothing() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let changes = [
            (
                "UPDATE sessions SET external_id = 'another'",
                "UPDATE sessions SET external_id = 'thread'",
                Refusal::SessionChanged,
            ),
            (
                "UPDATE sessions SET status = 'expired'",
                "UPDATE sessions SET status = 'active'",
                Refusal::SessionChanged,
            ),
            (
                "UPDATE terminals SET host_epoch = 'epoch-2'",
                "UPDATE terminals SET host_epoch = 'epoch-1'",
                Refusal::TerminalChanged,
            ),
        ];
        for (change, undo, refusal) in changes {
            scene.sql_before_lock(change);
            assert_eq!(scene.prove(SESSION).await, unbound(refusal), "{change}");
            scene.sql(undo).await?;
        }
        scene.linker.codes.thread_started(&owner(SESSION).thread);
        let probe = Arc::clone(&scene.fixture.probe);
        scene.before_lock(async move {
            probe.edit(CLI, |window| window.start = Ok(CLI_START + 60.0));
        });
        let outcome = scene.prove(SESSION).await;
        assert_eq!(outcome, unbound(Refusal::PostLockProof), "another process");
        assert_eq!(scene.holder().await?, None);
        assert_eq!(scene.window_of(SESSION).await?, None);

        let probe = &scene.fixture.probe;
        probe.edit(CLI, |window| window.start = Ok(CLI_START));
        scene.linker.codes.thread_started(&owner(SESSION).thread);
        assert_eq!(scene.prove(SESSION).await, BOUND);
        Ok(())
    })
}

/// B5 (FAIL at RED: no pane found). The lease is superseded, revoked, or lost and won again
/// while the search ran.
#[test]
fn a_lease_that_changed_during_the_search_writes_nothing() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let before = scene.fixture.snapshot().await?;
        let changed = unbound(Refusal::LeaseChanged);

        scene.sql_before_lock("UPDATE deployment_runtime SET fencing_epoch = 2");
        assert_eq!(scene.prove(SESSION).await, changed, "superseded");
        scene
            .sql("UPDATE deployment_runtime SET fencing_epoch = 1")
            .await?;

        let pool = Arc::clone(&scene.fixture.pool);
        scene.before_lock(async move { pool.revoke_fence() });
        assert_eq!(scene.prove(SESSION).await, changed, "revoked");
        let pool = Arc::clone(&scene.fixture.pool);
        pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));

        scene.before_lock(async move {
            pool.revoke_fence();
            let client = pool.get().await.expect("fault connection");
            client
                .batch_execute("UPDATE deployment_runtime SET fencing_epoch = 2")
                .await
                .expect("the next epoch");
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
        });
        assert_eq!(scene.prove(SESSION).await, changed, "lost and won again");
        assert_eq!(scene.fixture.snapshot().await?, before);

        scene.linker.codes.thread_started(&owner(SESSION).thread);
        assert_eq!(scene.prove(SESSION).await, BOUND);
        Ok(())
    })
}

/// B6 (FAIL at RED: no line). A new daemon process knows no earlier code. The next prompt gets a
/// new one.
#[test]
fn a_new_process_binds_no_earlier_code() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let first = scene.linker.notice(owner(SESSION), limits());
        let first = first.expect("a line before the restart").0.line();
        let code = scene.code(SESSION, &limits());
        scene.show(&code);

        let after = new_linker(
            &scene.fixture,
            &scene.host,
            &scene.windows,
            &scene.turn,
            &scene.fault,
        );
        let outcome = after.link(&code, &limits()).await;
        assert_eq!(outcome, unbound(Refusal::CodeEnded));
        assert_eq!(scene.holder().await?, None);
        let next = after.notice(owner(SESSION), limits());
        assert_ne!(next.expect("a line after the restart").0.line(), first);
        Ok(())
    })
}

/// B7 (FAIL at RED: no pane found). Two threads prove the same pane at the same time. The pane
/// ends with one of them, and only that one records the window.
#[test]
fn two_threads_never_share_a_pane() -> anyhow::Result<()> {
    with_old_thread(HOLDER_PID, HOLDER_START, async |scene| {
        scene.sql(UNLINKED).await?;
        let first = scene.code(SESSION, &limits());
        let second = scene.code(OLD, &limits());
        scene.show_both(&first, &second);
        let (first, second) = tokio::join!(scene.link(&first), scene.link(&second));
        assert!(first == BOUND || second == BOUND, "{first:?}, {second:?}");
        let holder = scene.holder().await?.expect("one holder");
        let other = if holder == SESSION { OLD } else { SESSION };
        assert_eq!(scene.window_of(holder).await?, Some(u64::from(CLI)));
        assert_eq!(scene.window_of(other).await?, None);
        Ok(())
    })
}

impl Scene {
    fn show_both(&self, first: &IssuedCode, second: &IssuedCode) {
        let both = format!("{}\n{}", first.text(), second.text());
        self.host.show([(SLOT, screen(&both))]);
    }
}

// ---------- moving a pane ----------

/// M1 (FAIL at RED: no pane found). `/new` in the window: OLD is idle, SESSION proves itself.
#[test]
fn an_idle_threads_pane_moves_to_the_proven_thread() -> anyhow::Result<()> {
    with_old_thread(CLI, CLI_START, async |scene| {
        assert_eq!(scene.prove(SESSION).await, BOUND);
        scene.assert_linked().await?;
        assert_eq!(scene.window_of(OLD).await?, None, "OLD records no window");
        let kept: bool = scene
            .fixture
            .pool
            .get()
            .await?
            .query_one(
                "SELECT terminal_context = '{\"keep\": true}'::jsonb FROM sessions WHERE id = $1",
                &[&OLD],
            )
            .await?
            .try_get(0)?;
        assert!(kept, "OLD keeps what is not about its window");
        Ok(())
    })
}

/// The bind that moves the window's pane to SESSION also releases SESSION's other open pane. A
/// refused proof releases nothing, and OLD keeps its other pane.
#[test]
fn a_proven_window_releases_the_sessions_other_open_pane() -> anyhow::Result<()> {
    with_old_thread(CLI, CLI_START, async |scene| {
        scene.fixture.add_open_panes().await?;
        let before = [Some(OLD), Some(SESSION), Some(SESSION), Some(OLD)];
        *scene.turn.0.lock().expect("turn") = Some(true);
        assert_eq!(scene.prove(SESSION).await, unbound(Refusal::HolderBusy));
        assert_eq!(scene.fixture.holders().await?, before);
        *scene.turn.0.lock().expect("turn") = Some(false);
        assert_eq!(scene.prove(SESSION).await, BOUND);
        assert_eq!(
            scene.fixture.holders().await?,
            [Some(SESSION), None, Some(SESSION), Some(OLD)]
        );
        Ok(())
    })
}

/// M2 and M5 (FAIL at RED: no pane found). OLD's agent may have shown the code while its own
/// window was covered, so an open turn refuses, and so does a turn that cannot be read. The
/// refusal is no failed proof (S6).
#[test]
fn a_thread_that_may_be_in_a_turn_keeps_its_pane() -> anyhow::Result<()> {
    with_old_thread(CLI, CLI_START, async |scene| {
        let before = scene.fixture.snapshot().await?;
        for open in [Some(true), None] {
            *scene.turn.0.lock().expect("turn") = open;
            let outcome = scene.prove(SESSION).await;
            assert_eq!(outcome, unbound(Refusal::HolderBusy), "{open:?}");
            assert_eq!(scene.failures(), 0);
        }
        assert_eq!(scene.fixture.snapshot().await?, before);
        *scene.turn.0.lock().expect("turn") = Some(false);
        assert_eq!(scene.prove(SESSION).await, BOUND);
        Ok(())
    })
}

/// M3 (FAIL at RED: no pane found). OLD is in no turn now, but one of its hooks arrived after the
/// code was made.
#[test]
fn a_hook_of_the_old_thread_after_the_code_keeps_its_pane() -> anyhow::Result<()> {
    with_old_thread(CLI, CLI_START, async |scene| {
        scene.linker.codes.hook_arrived(OLD);
        sleep(Duration::from_millis(5)).await;
        let code = scene.code(SESSION, &limits());
        scene.show(&code);
        sleep(Duration::from_millis(5)).await;
        scene.linker.codes.hook_arrived(OLD);
        assert_eq!(scene.link(&code).await, unbound(Refusal::HolderBusy));
        assert_eq!(scene.holder().await?, Some(OLD));
        sleep(Duration::from_millis(5)).await;
        assert_eq!(scene.prove(SESSION).await, BOUND, "an earlier hook is fine");
        Ok(())
    })
}

/// M4 (FAIL at RED: the turn is read again under the locks). OLD's turn starts between the search
/// and the lock. Its hook tells, so no transcript is read while the rows are locked.
#[test]
fn a_turn_that_starts_before_the_lock_keeps_the_pane() -> anyhow::Result<()> {
    with_old_thread(CLI, CLI_START, async |scene| {
        let linker = Arc::clone(&scene.linker);
        scene.before_lock(async move { linker.codes.hook_arrived(OLD) });
        let outcome = scene.prove(SESSION).await;
        assert_eq!(outcome, unbound(Refusal::HolderBusy));
        assert_eq!(scene.holder().await?, Some(OLD));
        sleep(Duration::from_millis(5)).await;
        assert_eq!(scene.prove(SESSION).await, BOUND);
        assert_eq!(scene.turn.1.load(Ordering::Relaxed), 2, "once per attempt");
        Ok(())
    })
}

/// M6 (FAIL at RED: no pane found). OLD records another live process than the window.
#[test]
fn a_holder_with_another_live_process_keeps_the_pane() -> anyhow::Result<()> {
    with_old_thread(HOLDER_PID, HOLDER_START, async |scene| {
        scene.fixture.probe.insert(
            HOLDER_PID,
            FakeProcess {
                start: Ok(HOLDER_START),
                name: "codex".into(),
                env: None,
                ancestors: vec![1],
                facts: Err(ProbeError::Unreadable),
            },
        );
        let outcome = scene.prove(SESSION).await;
        assert_eq!(outcome, unbound(Refusal::LiveHolder));
        assert_eq!(scene.holder().await?, Some(OLD));
        scene
            .sql(&format!(
                "UPDATE sessions SET terminal_context = terminal_context ||
                     '{{\"parent_pid\": {CLI}, \"parent_create_time\": {CLI_START}}}'
                 WHERE id = '{OLD}'"
            ))
            .await?;
        assert_eq!(scene.prove(SESSION).await, BOUND, "the same process");
        Ok(())
    })
}

/// M7 (FAIL at RED: no pane found). OLD sits wrongly on SESSION's pane and stays busy for four
/// prompts of SESSION. Each prompt still gets a code. Once OLD is idle SESSION takes the pane,
/// and OLD's next prompt gets a code of its own.
#[test]
fn a_busy_holder_never_uses_up_the_proofs() -> anyhow::Result<()> {
    with_old_thread(CLI, CLI_START, async |scene| {
        *scene.turn.0.lock().expect("turn") = Some(true);
        for prompt in 1..=4 {
            let outcome = scene.prove(SESSION).await;
            assert_eq!(outcome, unbound(Refusal::HolderBusy), "prompt {prompt}");
        }
        *scene.turn.0.lock().expect("turn") = Some(false);
        assert_eq!(scene.prove(SESSION).await, BOUND);
        assert_eq!(scene.window_of(OLD).await?, None);
        let next = scene.linker.codes.issue(owner(OLD), &limits());
        assert!(next.is_some(), "OLD proves its own pane next");
        Ok(())
    })
}

/// M8 (FAIL at RED: no pane found). OLD was fooled onto a pane that is not its own. The next
/// proof of the pane's own thread corrects it.
#[test]
fn the_panes_own_thread_corrects_a_wrong_bind() -> anyhow::Result<()> {
    with_old_thread(CLI, CLI_START, async |scene| {
        scene.sql(UNLINKED).await?;
        assert_eq!(scene.prove(OLD).await, BOUND);
        assert_eq!(scene.holder().await?, Some(OLD));
        assert_eq!(scene.prove(SESSION).await, BOUND);
        scene.assert_linked().await?;
        assert_eq!(scene.window_of(OLD).await?, None);
        Ok(())
    })
}

// ---------- the count ----------

/// C1 and C2 (FAIL at RED on the fourth code). Three failed proofs in a row stop the codes until
/// the thread starts again.
#[test]
fn three_failures_stop_the_codes_until_the_thread_starts() -> anyhow::Result<()> {
    with_scene(async |scene| {
        for _ in 0..3 {
            scene.fail().await;
        }
        let codes = &scene.linker.codes;
        assert!(codes.issue(owner(SESSION), &limits()).is_none());
        assert!(scene.linker.notice(owner(SESSION), limits()).is_none());
        codes.thread_started(&owner(SESSION).thread);
        assert_eq!(scene.failures(), 0);
        assert!(codes.issue(owner(SESSION), &limits()).is_some());
        Ok(())
    })
}

/// C3 (FAIL at RED on the count). A success between failures starts the count again.
#[test]
fn a_success_starts_the_count_again() -> anyhow::Result<()> {
    with_scene(async |scene| {
        scene.fail().await;
        scene.fail().await;
        assert_eq!(scene.failures(), 2);
        assert_eq!(scene.prove(SESSION).await, BOUND);
        assert_eq!(scene.failures(), 0);
        scene.fail().await;
        assert_eq!(scene.failures(), 1);
        Ok(())
    })
}

// ---------- logs ----------

/// K4 (FAIL at RED: no pane found). A bind, a refusal and a failed read log neither the code nor
/// the text of a screen.
#[test]
fn no_log_holds_a_code_or_a_screen() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let (logs, _guard) = Logs::capture();
        let bound = scene.code(SESSION, &limits());
        scene.show(&bound);
        assert_eq!(scene.link(&bound).await, BOUND);
        assert_eq!(scene.link(&bound).await, unbound(Refusal::CodeEnded));

        let unread = scene.code(SESSION, &short());
        let fails = Screen::Fails {
            times: usize::MAX,
            text: PRIVATE.into(),
        };
        scene
            .host
            .show([(SLOT, screen(unread.text())), (SECOND_SLOT, fails)]);
        let outcome = scene.linker.link(&unread, &short()).await;
        assert_eq!(outcome, refused(LinkRefusal::Unreadable));

        let text = logs.text();
        for secret in [bound.text(), unread.text(), PRIVATE] {
            assert!(!text.contains(secret));
        }
        Ok(())
    })
}

/// FAIL at RED: `daemon.log` holds neither line. Both outcomes reach the operator's log at its
/// default level, each once, and no routed file holds the code or the text of a screen.
#[test]
fn daemon_log_records_both_outcomes_of_a_code() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let dir = tempfile::tempdir()?;
        let layer = routed_layer(LogSettings::defaults(dir.path().to_path_buf()));
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
        let code = scene.code(SESSION, &limits());
        scene.show(&code);
        assert_eq!(scene.link(&code).await, BOUND);
        assert_eq!(scene.link(&code).await, unbound(Refusal::CodeEnded));

        let daemon = std::fs::read_to_string(dir.path().join("daemon.log")).unwrap_or_default();
        let line = |message: &str| {
            let found: Vec<&str> = daemon.lines().filter(|l| l.contains(message)).collect();
            assert_eq!(found.len(), 1, "{message}: {daemon}");
            found[0]
        };
        let session = SESSION.to_string();
        let linked = line("A printed code linked a Codex thread to its pane");
        assert!(linked.contains(&session) && linked.contains(&TERMINAL.to_string()));
        assert!(line("A printed code linked no pane").contains(&session));

        for file in std::fs::read_dir(dir.path())? {
            let text = std::fs::read_to_string(file?.path())?;
            assert!(!text.contains(code.text()) && !text.contains(PRIVATE));
        }
        Ok(())
    })
}

#[path = "../session_liveness/codex_shared/joined_tests.rs"]
mod joined_liveness;
