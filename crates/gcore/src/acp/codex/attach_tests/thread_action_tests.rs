use super::*;

mod security;

const THREAD: &str = "fixture-thread";
const MESSAGE: &str = "fixture-message";
const SUBMISSION: &str = "fixture-submission";
const WAKE: &str = "[Gobby] Check messages";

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
    json!([{"type": "text", "text": WAKE, "text_elements": []}])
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

async fn quiesce_exchange<T: std::fmt::Debug>(
    peer: &mut Peer,
    request: impl std::future::Future<Output = Result<T, CodexThreadActionError>>,
    method: &str,
    params: Value,
    reply: Value,
) -> Result<T, CodexThreadActionError> {
    tokio::pin!(request);
    tokio::select! {
        () = exchange(peer, method, params, reply) => {},
        result = &mut request => panic!("{method} returned without the expected RPC: {result:?}"),
    }
    timeout(WAIT, request).await.expect("quiesce RPC reply")
}

#[tokio::test]
async fn quiesce_lists_only_spawned_descendants_of_the_named_root() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached_for_thread_actions(&mut daemon).await;
    let page = quiesce_exchange(
        &mut peer,
        client.list_spawned_descendants(THREAD, Some("page-one"), 20),
        "thread/list",
        json!({"ancestorThreadId": THREAD, "cursor": "page-one", "limit": 20}),
        json!({
            "data": [{"id": "fixture-child", "ephemeral": false}],
            "nextCursor": "page-two"
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        page,
        (
            vec!["fixture-child".to_owned()],
            Some("page-two".to_owned())
        )
    );

    let missing_cursor = quiesce_exchange(
        &mut peer,
        client.list_spawned_descendants(THREAD, None, 20),
        "thread/list",
        json!({"ancestorThreadId": THREAD, "limit": 20}),
        json!({"data": []}),
    )
    .await;
    assert!(matches!(
        missing_cursor,
        Err(CodexThreadActionError::InvalidReply)
    ));
    client.stop().await.unwrap();
}

#[tokio::test]
async fn quiesce_reads_parent_only_for_the_exact_stored_thread() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached_for_thread_actions(&mut daemon).await;
    let params = json!({"threadId": "fixture-child", "includeTurns": false});
    let parent = quiesce_exchange(
        &mut peer,
        client.read_spawn_parent("fixture-child"),
        "thread/read",
        params.clone(),
        json!({"thread": {"id": "fixture-child", "ephemeral": false, "parentThreadId": THREAD}}),
    )
    .await
    .unwrap();
    assert_eq!(parent.as_deref(), Some(THREAD));

    let mismatched = quiesce_exchange(
        &mut peer,
        client.read_spawn_parent("fixture-child"),
        "thread/read",
        params,
        json!({"thread": {"id": "different-child", "ephemeral": false, "parentThreadId": THREAD}}),
    )
    .await;
    assert!(matches!(
        mismatched,
        Err(CodexThreadActionError::InvalidReply)
    ));
    client.stop().await.unwrap();
}

#[tokio::test]
async fn quiesce_cleans_background_terminals_only_for_the_named_thread() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached_for_thread_actions(&mut daemon).await;
    quiesce_exchange(
        &mut peer,
        client.clean_background_terminals(THREAD),
        "thread/backgroundTerminals/clean",
        json!({"threadId": THREAD}),
        json!({}),
    )
    .await
    .unwrap();

    let malformed = quiesce_exchange(
        &mut peer,
        client.clean_background_terminals(THREAD),
        "thread/backgroundTerminals/clean",
        json!({"threadId": THREAD}),
        json!(false),
    )
    .await;
    assert!(matches!(
        malformed,
        Err(CodexThreadActionError::InvalidReply)
    ));
    client.stop().await.unwrap();
}
