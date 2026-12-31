use super::*;

async fn observe_queue_add(
    peer: &mut Peer,
    request: impl std::future::Future<Output = Result<QueuedSubmission, CodexThreadActionError>>,
) -> Value {
    tokio::select! {
        frame = frame(peer) => {
            assert_eq!(frame["method"], "thread/queue/add");
            assert_eq!(
                frame["params"],
                json!({"threadId": THREAD, "clientUserMessageId": MESSAGE, "input": input()}),
            );
            frame["id"].clone()
        }
        result = request => panic!("queue add returned before the server replied: {result:?}"),
    }
}

#[tokio::test]
async fn queue_add_rejects_a_reply_with_a_different_message_id_or_text() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached_for_thread_actions(&mut daemon).await;
    for field in ["clientUserMessageId", "input"] {
        let mut reply = queued();
        reply[field] = match field {
            "clientUserMessageId" => json!("unrelated-message-id"),
            _ => json!([{"type": "text", "text": "unrelated text", "text_elements": []}]),
        };
        let mut request = Box::pin(client.queue_add_text(THREAD, MESSAGE, WAKE));
        let id = observe_queue_add(&mut peer, request.as_mut()).await;
        send(
            &mut peer,
            json!({"id": id, "result": {"queuedSubmission": reply}}),
        )
        .await;
        assert!(matches!(
            timeout(WAIT, request).await.unwrap(),
            Err(CodexThreadActionError::InvalidReply)
        ));
    }
    client.stop().await.unwrap();
}

#[tokio::test]
async fn queue_add_loss_after_the_peer_received_it_is_unknown() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached_for_thread_actions(&mut daemon).await;
    let mut request = Box::pin(client.queue_add_text(THREAD, MESSAGE, WAKE));
    observe_queue_add(&mut peer, request.as_mut()).await;
    drop(peer);
    assert!(matches!(
        timeout(WAIT, request).await.unwrap(),
        Err(CodexThreadActionError::UnknownOutcome)
    ));
    client.stop().await.unwrap();
}

#[tokio::test]
async fn queue_add_timeout_after_the_peer_received_it_is_unknown() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached_for_thread_actions(&mut daemon).await;
    let mut request = Box::pin(client.queue_add_text(THREAD, MESSAGE, WAKE));
    observe_queue_add(&mut peer, request.as_mut()).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    assert!(matches!(
        timeout(WAIT, request).await.unwrap(),
        Err(CodexThreadActionError::UnknownOutcome)
    ));
    tokio::time::resume();
    client.stop().await.unwrap();
}

#[tokio::test]
async fn a_queue_add_protocol_refusal_exposes_its_code_without_provider_text() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached_for_thread_actions(&mut daemon).await;
    let mut request = Box::pin(client.queue_add_text(THREAD, MESSAGE, WAKE));
    let id = observe_queue_add(&mut peer, request.as_mut()).await;
    send(
        &mut peer,
        json!({"id": id, "error": {"code": -32602, "message": WAKE}}),
    )
    .await;
    let error = timeout(WAIT, request).await.unwrap().unwrap_err();
    assert!(matches!(
        error,
        CodexThreadActionError::Refused { code: -32602 }
    ));
    assert!(!format!("{error:?} {error}").contains(WAKE));
    client.stop().await.unwrap();
}

async fn assert_invalid_thread_action_reply<T: std::fmt::Debug>(
    peer: &mut Peer,
    request: impl std::future::Future<Output = Result<T, CodexThreadActionError>>,
    method: &str,
    params: Value,
    reply: Value,
) {
    tokio::pin!(request);
    tokio::select! {
        () = exchange(peer, method, params, reply) => {},
        result = &mut request => panic!("{method} returned before the peer replied: {result:?}"),
    }
    assert!(matches!(
        timeout(WAIT, request).await.unwrap(),
        Err(CodexThreadActionError::InvalidReply)
    ));
}

#[tokio::test]
async fn malformed_queue_page_is_an_error() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached_for_thread_actions(&mut daemon).await;
    assert_invalid_thread_action_reply(
        &mut peer,
        client.queue_list(THREAD, None, 10),
        "thread/queue/list",
        json!({"threadId": THREAD, "limit": 10}),
        json!({"data": [], "nextCursor": false}),
    )
    .await;
    client.stop().await.unwrap();
}

#[tokio::test]
async fn malformed_queue_delete_is_an_error() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached_for_thread_actions(&mut daemon).await;
    assert_invalid_thread_action_reply(
        &mut peer,
        client.queue_delete(THREAD, SUBMISSION),
        "thread/queue/delete",
        json!({"threadId": THREAD, "queuedSubmissionId": SUBMISSION}),
        json!({"deleted": "false"}),
    )
    .await;
    client.stop().await.unwrap();
}

#[tokio::test]
async fn malformed_turn_items_are_an_error() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached_for_thread_actions(&mut daemon).await;
    assert_invalid_thread_action_reply(
        &mut peer,
        client.recent_turns(THREAD, 8),
        "thread/turns/list",
        json!({"threadId": THREAD, "sortDirection": "desc", "itemsView": "full", "limit": 8}),
        json!({"data": [{"id": "fixture-turn", "status": "completed", "items": false}]}),
    )
    .await;
    client.stop().await.unwrap();
}
