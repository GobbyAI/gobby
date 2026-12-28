//! The seat rules over a fixed process table. No row starts Codex.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

const THREAD: &str = "019b5000-0000-7000-8000-000000000001";
const OTHER_THREAD: &str = "019b5000-0000-7000-8000-000000000002";
const HOST: u32 = 10;
const TUI: u32 = 42;
const SECOND: u32 = 43;
const UNPROVEN: Option<ThreadSeat> = Some(ThreadSeat::Unproven);

fn seat(pid: u32) -> Seat {
    Seat {
        pid,
        create_time: 1_000.0 + f64::from(pid),
    }
}

fn proven(pid: u32) -> Option<ThreadSeat> {
    Some(ThreadSeat::Proven(seat(pid)))
}

fn process(pid: u32, argv: &[&str]) -> CodexProcess {
    CodexProcess {
        seat: seat(pid),
        argv: Some(argv.iter().map(|&argument| argument.into()).collect()),
        cwd: "/fixture/seat".into(),
        codex_parent: false,
        own_user: Some(true),
    }
}

/// Codex's own managed worker.
fn managed_host(pid: u32) -> CodexProcess {
    process(pid, &["codex", "app-server", "--managed-daemon"])
}

fn resumes(pid: u32) -> CodexProcess {
    process(pid, &["codex", "resume", THREAD])
}

struct Facts {
    /// `None` when the table cannot be read.
    table: Option<Vec<CodexProcess>>,
    /// `None` when the owner read fails.
    owner: Option<SeatOwner>,
    /// The panes that show a TUI, by its pid. `None` when the read fails.
    panes: Option<Vec<(u32, PaneBinding)>>,
    clear: Option<Seat>,
    scans: AtomicUsize,
}

impl Facts {
    fn new(table: Option<Vec<CodexProcess>>) -> Self {
        Self {
            table,
            owner: Some(SeatOwner::None),
            panes: Some(Vec::new()),
            clear: None,
            scans: AtomicUsize::new(0),
        }
    }

    /// The managed host, plus `others`.
    fn of(others: impl IntoIterator<Item = CodexProcess>) -> Self {
        let mut table = vec![managed_host(HOST)];
        table.extend(others);
        Self::new(Some(table))
    }

    fn owned(self, owner: Option<SeatOwner>) -> Self {
        Self { owner, ..self }
    }

    /// The pane of `TUI` has this record, its times counted in seconds from the TUI's start.
    fn bound(self, last: LastBound, created: f64, changed: f64) -> Self {
        let start = seat(TUI).create_time;
        let binding = PaneBinding {
            last,
            created: start + created,
            changed: start + changed,
        };
        Self {
            panes: Some(vec![(TUI, binding)]),
            ..self
        }
    }

    fn cleared(self, seat: Seat) -> Self {
        Self {
            clear: Some(seat),
            ..self
        }
    }
}

impl ThreadSeatFacts for Facts {
    fn is_live(&self, seat: Seat) -> bool {
        self.table
            .iter()
            .flatten()
            .any(|process| process.seat == seat)
    }

    fn processes(&self) -> BoxFut<'_, Option<Vec<CodexProcess>>> {
        self.scans.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { self.table.clone() })
    }

    fn other_owner<'a>(
        &'a self,
        _thread_id: &'a str,
        _seat: Seat,
    ) -> BoxFut<'a, Result<SeatOwner, DispatchError>> {
        Box::pin(async { self.owner.ok_or(DispatchError::SeamUnavailable) })
    }

    fn pane_binding<'a>(
        &'a self,
        _thread_id: &'a str,
        seat: Seat,
    ) -> BoxFut<'a, Result<Option<PaneBinding>, DispatchError>> {
        Box::pin(async move {
            let panes = self.panes.as_ref().ok_or(DispatchError::SeamUnavailable)?;
            Ok(panes
                .iter()
                .find(|(pid, _)| *pid == seat.pid)
                .map(|(_, binding)| *binding))
        })
    }

    fn proves_clear<'a>(
        &'a self,
        _thread_id: &'a str,
        seat: Seat,
    ) -> BoxFut<'a, Result<bool, DispatchError>> {
        Box::pin(async move { Ok(self.clear == Some(seat)) })
    }
}

/// The decision for `hook` when the thread's row records `recorded`.
async fn decide(facts: &Facts, hook: SeatHook, recorded: Option<Seat>) -> Option<ThreadSeat> {
    let request = ThreadSeatRequest {
        thread_id: THREAD,
        hook,
        host_pid: HOST,
        recorded,
    };
    resolve(request, facts).await.ok()
}

/// R2 (FAIL at RED on the match). The command line names the thread, so another TUI in the same
/// directory does not matter. Two TUIs that name it prove nothing.
#[tokio::test]
async fn only_one_tui_that_resumes_the_thread_is_its_seat() {
    let bystander = process(SECOND, &["codex"]);
    let facts = Facts::of([resumes(TUI), bystander]);
    for hook in [SeatHook::Start, SeatHook::Prompt] {
        assert_eq!(decide(&facts, hook, None).await, proven(TUI), "{hook:?}");
    }

    let facts = Facts::of([resumes(TUI), resumes(SECOND)]);
    assert_eq!(decide(&facts, SeatHook::Start, None).await, UNPROVEN);
}

/// R2 (FAIL at RED on the match). The id is the first positional argument after `resume`, past
/// options whose arity is known. An option of unknown arity before it proves nothing.
#[tokio::test]
async fn the_thread_is_the_first_positional_argument_after_resume() {
    let named = process(TUI, &["codex", "resume", "--model", "m", THREAD, "go on"]);
    let facts = Facts::of([named]);
    assert_eq!(decide(&facts, SeatHook::Start, None).await, proven(TUI));

    let unknown = process(TUI, &["codex", "resume", "--not-an-option", THREAD]);
    let facts = Facts::of([unknown]);
    assert_eq!(decide(&facts, SeatHook::Start, None).await, UNPROVEN);
}

/// R2's refusals (PASS at RED, guards), one fact away from the passing row each.
#[tokio::test]
async fn a_tui_that_fails_one_check_is_no_seat() {
    let elsewhere = ["codex", "resume", "--remote", "unix:///fixture/b", THREAD];
    let cases = [
        (
            "a queue process",
            process(TUI, &["codex", "queue", "--thread", THREAD]),
        ),
        (
            "the id inside another thread's prompt",
            process(TUI, &["codex", "resume", OTHER_THREAD, THREAD]),
        ),
        (
            "its own app-server",
            process(TUI, &["codex", "resume", "--no-daemon", THREAD]),
        ),
        ("another host", process(TUI, &elsewhere)),
        (
            "a child of codex",
            CodexProcess {
                codex_parent: true,
                ..resumes(TUI)
            },
        ),
        (
            "another user",
            CodexProcess {
                own_user: Some(false),
                ..resumes(TUI)
            },
        ),
    ];
    for (case, tui) in cases {
        let facts = Facts::of([tui]);
        let decision = decide(&facts, SeatHook::Start, None).await;
        assert_eq!(decision, UNPROVEN, "{case}");
    }
}

/// R2 (FAIL at RED on the match). A listening host is reached only through its own socket path,
/// and a managed host is ambiguous when two run.
#[tokio::test]
async fn a_seat_reaches_the_threads_own_host() {
    let listening = |path: &str| {
        let host = ["codex", "app-server", "--listen", "unix:///fixture/a"];
        let tui = ["codex", "resume", "--remote", path, THREAD];
        Facts::new(Some(vec![process(HOST, &host), process(TUI, &tui)]))
    };
    let same = listening("unix:///fixture/a");
    assert_eq!(decide(&same, SeatHook::Start, None).await, proven(TUI));
    let other = listening("unix:///fixture/b");
    assert_eq!(decide(&other, SeatHook::Start, None).await, UNPROVEN);

    let two = Facts::of([resumes(TUI), managed_host(11)]);
    assert_eq!(decide(&two, SeatHook::Start, None).await, UNPROVEN);
}

/// Q1 (PASS at RED, guards). A TUI that another Codex row records, or may own, is not taken. A
/// failed owner read counts as one that may own it.
#[tokio::test]
async fn a_tui_another_row_may_own_is_not_taken() {
    for owner in [Some(SeatOwner::Recorded), Some(SeatOwner::Possible), None] {
        let facts = Facts::of([resumes(TUI)]).owned(owner);
        let decision = decide(&facts, SeatHook::Start, None).await;
        assert_eq!(decision, UNPROVEN, "{owner:?}");
    }
}

/// Q4 (PASS at RED, guard). An unreadable process of this user could be the second TUI that
/// names the thread, wherever it runs. So could anything in a table that cannot be read whole.
#[tokio::test]
async fn an_unreadable_codex_process_refuses_in_any_directory() {
    let hidden = CodexProcess {
        argv: None,
        cwd: "/fixture/elsewhere".into(),
        ..process(SECOND, &[])
    };
    let facts = Facts::of([resumes(TUI), hidden]);
    assert_eq!(decide(&facts, SeatHook::Start, None).await, UNPROVEN);

    let unread = Facts::new(None);
    assert_eq!(decide(&unread, SeatHook::Start, None).await, UNPROVEN);
}

/// K1 (PASS at RED, guard). A process whose user cannot be read could be this user's second TUI.
#[tokio::test]
async fn a_codex_process_of_an_unknown_user_refuses() {
    let named_too = CodexProcess {
        own_user: None,
        ..resumes(SECOND)
    };
    let hidden = CodexProcess {
        argv: None,
        ..named_too.clone()
    };
    for second in [named_too, hidden] {
        let facts = Facts::of([resumes(TUI), second.clone()]);
        let decision = decide(&facts, SeatHook::Start, None).await;
        assert_eq!(decision, UNPROVEN, "{second:?}");
    }
}

/// K1 (FAIL at RED). Another user's process cannot block a seat by hiding its arguments.
#[tokio::test]
async fn another_users_unreadable_codex_process_blocks_no_seat() {
    let foreign = CodexProcess {
        argv: None,
        own_user: Some(false),
        ..process(SECOND, &[])
    };
    let facts = Facts::of([resumes(TUI), foreign]);
    assert_eq!(decide(&facts, SeatHook::Start, None).await, proven(TUI));
}

/// Q5 (PASS at RED, guard). Two TUIs name the thread and its row records one of them. The
/// refusal is final, so the recorded one is not used.
#[tokio::test]
async fn an_ambiguous_name_never_falls_back_to_the_recorded_tui() {
    let facts = Facts::of([resumes(TUI), resumes(SECOND)]);
    for hook in [SeatHook::Start, SeatHook::Prompt] {
        let decision = decide(&facts, hook, Some(seat(TUI))).await;
        assert_eq!(decision, UNPROVEN, "{hook:?}");
    }
}

/// Rule 1 (FAIL at RED on the recorded seat). A live recorded TUI stands, with no scan on a hook
/// that is neither a start nor a prompt. One that exited, or whose pid was reused, does not.
#[tokio::test]
async fn a_live_recorded_tui_is_the_seat() {
    let facts = Facts::of([process(TUI, &["codex"])]);
    let recorded = Some(seat(TUI));
    assert_eq!(decide(&facts, SeatHook::Other, recorded).await, proven(TUI));
    assert_eq!(facts.scans.load(Ordering::Relaxed), 0, "no scan");
    assert_eq!(
        decide(&facts, SeatHook::Prompt, recorded).await,
        proven(TUI)
    );

    let reused = Seat {
        create_time: 1.0,
        ..seat(TUI)
    };
    for gone in [seat(SECOND), reused] {
        let decision = decide(&facts, SeatHook::Other, Some(gone)).await;
        assert_eq!(decision, UNPROVEN, "{gone:?}");
    }
}

/// M1 (FAIL at RED). The owner check is only for a TUI the thread's row does not record yet. After
/// a clear the old row still records the TUI, and that must not cost the thread its own seat.
#[tokio::test]
async fn another_owner_never_costs_a_thread_its_recorded_seat() {
    let unnamed = || process(TUI, &["codex"]);
    for owner in [SeatOwner::Recorded, SeatOwner::Possible] {
        for (hook, tui) in [
            (SeatHook::Other, unnamed()),
            (SeatHook::Prompt, unnamed()),
            (SeatHook::Prompt, resumes(TUI)),
            (SeatHook::Start, resumes(TUI)),
        ] {
            let facts = Facts::of([tui]).owned(Some(owner));
            let decision = decide(&facts, hook, Some(seat(TUI))).await;
            assert_eq!(decision, proven(TUI), "{owner:?} {hook:?}");
        }
    }
}

/// Rule 1 against rule 2 (FAIL at RED on the moved seat). A start moves the seat to the TUI that
/// names the thread; a prompt only reports that the two differ.
#[tokio::test]
async fn a_start_moves_the_seat_and_a_prompt_reports_the_mismatch() {
    let facts = Facts::of([process(TUI, &["codex"]), resumes(SECOND)]);
    let recorded = Some(seat(TUI));
    assert_eq!(
        decide(&facts, SeatHook::Start, recorded).await,
        proven(SECOND)
    );
    assert_eq!(
        decide(&facts, SeatHook::Prompt, recorded).await,
        Some(ThreadSeat::Mismatch)
    );
}

/// Q3 (FAIL at RED on the cleared seat). The clear proof's TUI passes the same checks as a named
/// one, so a TUI with its own app-server or on another host is refused. The owner check is left to
/// the proof (K2): the cleared thread's row still records the TUI.
#[tokio::test]
async fn a_clear_takes_only_a_tui_on_the_threads_host() {
    let facts = Facts::of([process(TUI, &["codex"])])
        .owned(Some(SeatOwner::Recorded))
        .cleared(seat(TUI));
    assert_eq!(decide(&facts, SeatHook::Clear, None).await, proven(TUI));
    let started = decide(&facts, SeatHook::Start, None).await;
    assert_eq!(started, UNPROVEN, "only a clear uses the clear proof");

    let refused: [&[&str]; 2] = [
        &["codex", "--no-daemon"],
        &["codex", "--remote", "unix:///fixture/b"],
    ];
    for argv in refused {
        let facts = Facts::of([process(TUI, argv)]).cleared(seat(TUI));
        let decision = decide(&facts, SeatHook::Clear, None).await;
        assert_eq!(decision, UNPROVEN, "{argv:?}");
    }
}

/// R1 (PASS at RED, guard through the owner). The TUI resumed the thread, moved to another one
/// with `/new` and was bound to it. The command line still names the first thread.
#[tokio::test]
async fn a_tui_that_moved_to_another_thread_is_no_seat_of_its_first() {
    let facts = Facts::of([resumes(TUI)])
        .owned(Some(SeatOwner::Recorded))
        .bound(LastBound::Another, -60.0, 5.0);
    for hook in [SeatHook::Start, SeatHook::Prompt] {
        assert_eq!(decide(&facts, hook, None).await, UNPROVEN, "{hook:?}");
    }
}

/// R2 (FAIL at RED: proven). The other thread has ended or records another TUI, so no row owns
/// this one. The pane's own record still says that the TUI moved on after it started. A change at
/// the very start time is unclear and refuses too.
#[tokio::test]
async fn a_pane_bound_elsewhere_since_the_tui_started_is_no_seat() {
    for changed in [5.0, 0.0] {
        let facts = Facts::of([resumes(TUI)]).bound(LastBound::Another, -60.0, changed);
        let decision = decide(&facts, SeatHook::Prompt, None).await;
        assert_eq!(decision, UNPROVEN, "changed {changed} s after the start");
    }
}

/// R3 (PASS at RED, guard). Two TUIs that name the thread prove neither, whatever their panes say.
#[tokio::test]
async fn two_tuis_that_resume_one_thread_are_both_refused() {
    let facts = Facts::of([resumes(TUI), resumes(SECOND)]).bound(LastBound::ThisThread, -60.0, 5.0);
    let decision = decide(&facts, SeatHook::Prompt, None).await;
    assert_eq!(decision, UNPROVEN);
}

/// R4 (PASS at RED, guard). The pane was last bound to the thread itself, or to another session
/// only before the TUI started, or never while it existed before the TUI. A TUI outside every
/// pane has no record that could speak against it.
#[tokio::test]
async fn a_pane_record_that_fits_the_command_line_keeps_the_seat() {
    let fitting = [
        (LastBound::ThisThread, -60.0, 5.0),
        (LastBound::Another, -60.0, -5.0),
        (LastBound::Nobody, -60.0, 5.0),
    ];
    for (last, created, changed) in fitting {
        let facts = Facts::of([resumes(TUI)]).bound(last, created, changed);
        let decision = decide(&facts, SeatHook::Prompt, None).await;
        assert_eq!(decision, proven(TUI), "{last:?}");
    }
    let outside = Facts::of([resumes(TUI)]);
    let decision = decide(&outside, SeatHook::Prompt, None).await;
    assert_eq!(decision, proven(TUI), "outside every pane");
}

/// R5 (FAIL at RED: proven). A record that cannot be read may name another session.
#[tokio::test]
async fn an_unreadable_pane_record_refuses() {
    let facts = Facts {
        panes: None,
        ..Facts::of([resumes(TUI)])
    };
    let decision = decide(&facts, SeatHook::Prompt, None).await;
    assert_eq!(decision, UNPROVEN);
}

/// R7 (FAIL at RED: proven). A pane row made after the TUI started and never bound since cannot
/// say what the TUI did before. The same start time is unclear and refuses too.
#[tokio::test]
async fn a_pane_record_younger_than_its_tui_refuses() {
    for created in [5.0, 0.0] {
        let facts = Facts::of([resumes(TUI)]).bound(LastBound::Nobody, created, created);
        let decision = decide(&facts, SeatHook::Prompt, None).await;
        assert_eq!(decision, UNPROVEN, "created {created} s after the start");
    }
}
