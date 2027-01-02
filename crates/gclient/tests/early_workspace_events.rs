//! Workspace events that overtake the attach reply they belong to (#27712).
//!
//! The daemon reads a snapshot, publishes a change, then sends the reply, so the
//! event of a workspace can reach the live loop before its model. Each test ends
//! the loop only after a request that proves what the loop did with the event.

use super::mock_daemon;

use std::time::Duration;

use crossterm::event::{KeyCode, KeyModifiers};
use gobby_client::app::run_loop::RENDER_TICK;
use gobby_client::app::{run_live_loop, ContextMenuKind, ContextMenuState, MenuAction, MenuItem};
use gobby_client::daemon::{LiveDaemon, BROADCAST_CAPACITY};
use gobby_client::frame_source::FrameDelivery;
use gobby_client::teardown::TerminalGuard;
use gobby_client::ui::{Chrome, Mode};
use gobby_client::Workspace;
use gobby_terminal::input::TerminalKey;
use gobby_terminal::raw_input::RawInputEvent;
use mock_daemon::MockDaemon;
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

const DEADLINE: Duration = Duration::from_secs(10);
const SEEDED_WORKSPACE: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
/// More events than the client keeps for one pending attach.
const TOO_MANY_EVENTS: u64 = 1_100;

/// Another client opens a tab with one running terminal in `workspace_id`.
fn tab_created(workspace_id: &str, project_id: &str, seq: u64) -> Value {
    let mut event: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/terminal_ws_golden/workspace_event.json"
    ))
    .expect("workspace event fixture");
    event["kind"] = json!("tab.created");
    event["workspace_id"] = json!(workspace_id);
    event["project_id"] = json!(project_id);
    event["seq"] = json!(seq);
    event["panes"][0]["id"] = json!("early-pane");
    event["panes"][0]["tab_id"] = json!("early-tab");
    event["panes"][0]["terminal_id"] = json!("early-terminal");
    let tab = &mut event["tabs"][0];
    tab["id"] = json!("early-tab");
    tab["workspace_id"] = json!(workspace_id);
    tab["project_id"] = json!(project_id);
    tab["ref"] = json!(9);
    tab["position"] = json!(9);
    tab["focused_pane_id"] = json!("early-pane");
    tab["layout"] = json!({"kind": "pane", "pane_id": "early-pane"});
    event
}

fn serve_early_terminal(mock: &MockDaemon) {
    mock.enqueue(
        "GET",
        "/api/terminals/early-terminal",
        200,
        json!({"terminal_id": "early-terminal", "backend": "native", "state": "live"}),
    );
}

fn attaches(mock: &MockDaemon) -> usize {
    mock.requests()
        .iter()
        .filter(|request| {
            request
                .body
                .as_ref()
                .is_some_and(|body| body["type"] == "workspace_attach")
        })
        .count()
}

async fn attaches_reach(mock: &MockDaemon, count: usize) {
    timeout(DEADLINE, async {
        while attaches(mock) < count {
            sleep(RENDER_TICK).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{} of {count} workspace attaches", attaches(mock)));
}

async fn early_terminal_is_opened(mock: &MockDaemon) {
    timeout(
        DEADLINE,
        mock.wait_for_request(|request| {
            request.method == "GET" && request.target == "/api/terminals/early-terminal"
        }),
    )
    .await
    .expect("the terminal of the early event is opened");
}

/// Let the loop take the delivered events while the attach reply is still held.
async fn loop_takes_events() {
    sleep(RENDER_TICK * 10).await;
}

async fn run(
    workspace: &mut Workspace<LiveDaemon>,
    chrome: &mut Chrome,
    input: mpsc::Receiver<RawInputEvent>,
    driver: impl std::future::Future<Output = ()>,
) {
    let mut terminal = Terminal::new(TestBackend::new(96, 30)).expect("test terminal");
    let mut switch = TerminalGuard::recording().0;
    let (result, ()) = tokio::join!(
        run_live_loop(workspace, &mut terminal, chrome, input, &mut switch),
        driver
    );
    result.expect("closed input ends the loop");
}

async fn starting_workspace(mock: &MockDaemon) -> Workspace<LiveDaemon> {
    mock.seed_workspace("project-1", &[(&["terminal-a"], "terminal-a")]);
    let daemon = LiveDaemon::connect_or_wait(mock.url(), "local-token")
        .await
        .expect("connect");
    let mut workspace = Workspace::live(daemon);
    workspace.set_frame_delivery(FrameDelivery::Proxy);
    workspace.select_project("project-1");
    workspace
}

fn assert_early_tab(workspace: &Workspace<LiveDaemon>) {
    assert!(
        workspace
            .workspace_model()
            .expect("attached model")
            .tab("early-tab")
            .is_some(),
        "the model holds the tab of the early event"
    );
}

#[tokio::test]
async fn first_start_keeps_an_event_that_overtakes_its_snapshot() {
    let mock = MockDaemon::start("local-token").await;
    let mut workspace = starting_workspace(&mock).await;
    serve_early_terminal(&mock);
    let release = mock.hold_ws("workspace_attach", |_| true);
    let (input_tx, input_rx) = mpsc::channel(1);
    let driver = async {
        attaches_reach(&mock, 1).await;
        mock.send_event_and_wait(tab_created(SEEDED_WORKSPACE, "project-1", 1))
            .await;
        loop_takes_events().await;
        release.notify_one();
        early_terminal_is_opened(&mock).await;
        drop(input_tx);
    };
    run(&mut workspace, &mut Chrome::dark(), input_rx, driver).await;
    assert_early_tab(&workspace);
    mock.shutdown().await;
}

#[tokio::test]
async fn a_project_switch_keeps_an_event_that_overtakes_its_snapshot() {
    let mock = MockDaemon::start("local-token").await;
    let mut workspace = starting_workspace(&mock).await;
    let other = mock.seed_other_workspace("project-2", &[(&["terminal-b"], "terminal-b")]);
    workspace
        .reconcile_subscribe_first()
        .await
        .expect("first workspace");
    serve_early_terminal(&mock);
    let mut chrome = Chrome::dark();
    chrome.menu = Some(ContextMenuState {
        kind: ContextMenuKind::Global,
        anchor: (2, 2),
        selected: 0,
        item_rects: Vec::new(),
        parent: None,
        items: vec![MenuItem {
            label: "Focus next project".into(),
            action: MenuAction::FocusProject("project-2".into()),
            enabled: true,
        }],
    });
    chrome.mode = Mode::ContextMenu;
    let release = mock.hold_ws("workspace_attach", |body| body["project_id"] == "project-2");
    let (input_tx, input_rx) = mpsc::channel(1);
    let driver = async {
        input_tx
            .send(RawInputEvent::Key(TerminalKey::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            )))
            .await
            .expect("live loop input");
        attaches_reach(&mock, 2).await;
        mock.send_event_and_wait(tab_created(&other, "project-2", 1))
            .await;
        loop_takes_events().await;
        release.notify_one();
        early_terminal_is_opened(&mock).await;
        drop(input_tx);
    };
    run(&mut workspace, &mut chrome, input_rx, driver).await;
    assert_early_tab(&workspace);
    mock.shutdown().await;
}

#[tokio::test]
async fn more_early_events_than_the_client_keeps_attach_the_workspace_again() {
    let mock = MockDaemon::start("local-token").await;
    let mut workspace = starting_workspace(&mock).await;
    let release = mock.hold_ws("workspace_attach", |_| true);
    let (input_tx, input_rx) = mpsc::channel(1);
    let driver = async {
        attaches_reach(&mock, 1).await;
        for seq in 1..=TOO_MANY_EVENTS {
            mock.send_event_and_wait(tab_created(SEEDED_WORKSPACE, "project-1", seq))
                .await;
        }
        loop_takes_events().await;
        release.notify_one();
        attaches_reach(&mock, 2).await;
        drop(input_tx);
    };
    run(&mut workspace, &mut Chrome::dark(), input_rx, driver).await;
    mock.shutdown().await;
}

#[tokio::test]
async fn a_lagged_event_stream_attaches_the_workspace_again() {
    let mock = MockDaemon::start("local-token").await;
    let mut workspace = starting_workspace(&mock).await;
    workspace
        .reconcile_subscribe_first()
        .await
        .expect("first workspace");
    // Nobody reads the stream yet, so the oldest events fall out of it.
    for seq in 1..=(BROADCAST_CAPACITY as u64 + 50) {
        mock.send_event_and_wait(tab_created(SEEDED_WORKSPACE, "project-1", seq))
            .await;
    }
    let (input_tx, input_rx) = mpsc::channel(1);
    let driver = async {
        attaches_reach(&mock, 2).await;
        drop(input_tx);
    };
    run(&mut workspace, &mut Chrome::dark(), input_rx, driver).await;
    mock.shutdown().await;
}
