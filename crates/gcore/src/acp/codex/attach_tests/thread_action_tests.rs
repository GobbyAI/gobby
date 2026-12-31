use super::*;

mod security;

const THREAD: &str = "fixture-thread";
const MESSAGE: &str = "fixture-message";
const SUBMISSION: &str = "fixture-submission";
const WAKE: &str = "[Gobby] Check messages";

// Keep the tests-only commit buildable without adding a production action method.
#[derive(Debug)]
struct QueuedSubmission {
    id: String,
    client_user_message_id: String,
}

impl QueuedSubmission {
    fn is_exact_text(&self, _text: &str) -> bool {
        false
    }
}

#[derive(Debug)]
struct QueuePage {
    data: Vec<QueuedSubmission>,
    next_cursor: Option<String>,
}

#[derive(Debug)]
struct RecentTurn {
    id: String,
}

impl RecentTurn {
    fn has_client_user_message(&self, _message_id: &str) -> bool {
        false
    }
}

// The real action error replaces this stand-in when the wire methods are implemented.
#[allow(dead_code)]
#[derive(Debug, thiserror::Error)]
enum CodexThreadActionError {
    #[error("{0}")]
    Unavailable(&'static str),
    #[error("Invalid Codex reply")]
    InvalidReply,
    #[error("Codex action outcome is unknown")]
    UnknownOutcome,
    #[error("Codex refused the action with code {code}")]
    Refused { code: i64 },
}

impl CodexClient {
    async fn queue_add_text(
        &self,
        _thread_id: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<QueuedSubmission, CodexThreadActionError> {
        Err(CodexThreadActionError::Unavailable(
            "Codex queue add is unavailable",
        ))
    }

    async fn queue_list(
        &self,
        _thread_id: &str,
        _cursor: Option<&str>,
        _limit: u32,
    ) -> Result<QueuePage, CodexThreadActionError> {
        Err(CodexThreadActionError::Unavailable(
            "Codex queue list is unavailable",
        ))
    }

    async fn queue_delete(
        &self,
        _thread_id: &str,
        _submission_id: &str,
    ) -> Result<bool, CodexThreadActionError> {
        Err(CodexThreadActionError::Unavailable(
            "Codex queue delete is unavailable",
        ))
    }

    async fn recent_turns(
        &self,
        _thread_id: &str,
        _limit: u32,
    ) -> Result<Vec<RecentTurn>, CodexThreadActionError> {
        Err(CodexThreadActionError::Unavailable(
            "Codex full turn history is unavailable",
        ))
    }
}

async fn attached_for_thread_actions(daemon: &mut Daemon) -> (CodexClient, Peer) {
    let options = CodexLaunchOptions {
        experimental_api: true,
        ..attach(&daemon.socket, daemon.dir.path())
    };
    let connecting = tokio::spawn(CodexClient::connect_passive(
        options,
        std::process::id(),
        own_birth(),
    ));
    let mut peer = daemon.peer().await;
    let initialize = frame(&mut peer).await;
    assert_eq!(initialize["method"], "initialize");
    assert_eq!(
        initialize["params"]["capabilities"],
        json!({"experimentalApi": true})
    );
    send(&mut peer, json!({"id": initialize["id"], "result": {}})).await;
    assert_eq!(frame(&mut peer).await["method"], "initialized");
    let client = timeout(WAIT, connecting).await.unwrap().unwrap().unwrap();
    (client, peer)
}

async fn exchange(peer: &mut Peer, method: &str, params: Value, result: Value) {
    let request = frame(peer).await;
    assert_eq!(request["method"], method);
    assert_eq!(request["params"], params);
    send(peer, json!({"id": request["id"], "result": result})).await;
}

fn input() -> Value {
    json!([{"type": "text", "text": WAKE, "textElements": []}])
}

fn queued() -> Value {
    json!({
        "id": SUBMISSION,
        "clientUserMessageId": MESSAGE,
        "input": input(),
        "responsesapiClientMetadata": null,
    })
}

#[tokio::test]
async fn queue_add_sends_only_the_exact_thread_message_and_text() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached_for_thread_actions(&mut daemon).await;
    let mut request = Box::pin(client.queue_add_text(THREAD, MESSAGE, WAKE));
    tokio::select! {
        () = exchange(
            &mut peer,
            "thread/queue/add",
            json!({"threadId": THREAD, "clientUserMessageId": MESSAGE, "input": input()}),
            json!({"queuedSubmission": queued()}),
        ) => {},
        result = &mut request => panic!("queue add returned before the server replied: {result:?}"),
    }
    let submission = request.await.unwrap();
    assert_eq!(submission.id, SUBMISSION);
    assert_eq!(submission.client_user_message_id, MESSAGE);
    assert!(submission.is_exact_text(WAKE));
    assert!(!submission.is_exact_text("another message"));
    client.stop().await.unwrap();
}

#[tokio::test]
async fn queue_list_preserves_the_cursor_and_message() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached_for_thread_actions(&mut daemon).await;
    let mut request = Box::pin(client.queue_list(THREAD, Some("page-1"), 10));
    tokio::select! {
        () = exchange(
            &mut peer,
            "thread/queue/list",
            json!({"threadId": THREAD, "cursor": "page-1", "limit": 10}),
            json!({"data": [queued()], "nextCursor": "page-2"}),
        ) => {},
        result = &mut request => {
            panic!("queue list returned before the server replied: {result:?}");
        }
    }
    let page = request.await.unwrap();
    assert_eq!(page.next_cursor.as_deref(), Some("page-2"));
    assert_eq!(page.data[0].client_user_message_id, MESSAGE);
    assert!(page.data[0].is_exact_text(WAKE));
    client.stop().await.unwrap();
}

#[tokio::test]
async fn queue_delete_reports_false_for_the_exact_submission() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached_for_thread_actions(&mut daemon).await;
    let mut request = Box::pin(client.queue_delete(THREAD, SUBMISSION));
    tokio::select! {
        () = exchange(
            &mut peer,
            "thread/queue/delete",
            json!({"threadId": THREAD, "queuedSubmissionId": SUBMISSION}),
            json!({"deleted": false}),
        ) => {},
        result = &mut request => {
            panic!("queue delete returned before the server replied: {result:?}");
        }
    }
    assert!(!request.await.unwrap());
    client.stop().await.unwrap();
}

#[tokio::test]
async fn turn_list_requests_newest_full_turns_and_proves_the_exact_client_id() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached_for_thread_actions(&mut daemon).await;
    let mut request = Box::pin(client.recent_turns(THREAD, 8));
    tokio::select! {
        () = exchange(
            &mut peer,
            "thread/turns/list",
            json!({"threadId": THREAD, "sortDirection": "desc", "itemsView": "full", "limit": 8}),
            json!({
                "data": [{
                    "id": "fixture-turn",
                    "status": "completed",
                    "items": [
                        {"type": "agentMessage", "id": "assistant", "text": "fixture"},
                        {"type": "userMessage", "id": "user-item", "clientId": MESSAGE, "content": input()},
                    ],
                }],
                "nextCursor": null,
                "backwardsCursor": null,
            }),
        ) => {},
        result = &mut request => {
            panic!("turn list returned before the server replied: {result:?}");
        }
    }
    let turns = request.await.unwrap();
    assert_eq!(turns[0].id, "fixture-turn");
    assert!(turns[0].has_client_user_message(MESSAGE));
    assert!(!turns[0].has_client_user_message("user-item"));
    client.stop().await.unwrap();
}
