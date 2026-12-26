use serde_json::{Value, json};

use super::tests::fake;
use super::{CodexThreadOptions, SessionId};
use crate::acp::ClientError;

fn options() -> CodexThreadOptions {
    CodexThreadOptions {
        cwd: Some("/fixture".into()),
        approval_policy: Some("on-request".into()),
        approvals_reviewer: Some("user".into()),
        sandbox: Some("workspace-write".into()),
        ..CodexThreadOptions::default()
    }
}

fn standard_reply() -> Value {
    json!({
        "thread": {"id": "thread-a"},
        "cwd": "/fixture",
        "approvalPolicy": "on-request",
        "approvalsReviewer": "user",
        "sandbox": {"type": "workspaceWrite", "networkAccess": false, "writableRoots": []},
    })
}

async fn fixture(operation: &str, result: &Value) -> super::CodexClient {
    let script = format!(
        r#"IFS= read -r frame
case "$frame" in
  *'"method":"{operation}"'*) ;;
  *) echo '{{"id":2,"error":{{"code":-32601,"message":"unexpected fixture request"}}}}'; exit 1 ;;
esac
for field in '"cwd":"/fixture"' '"approvalPolicy":"on-request"' '"approvalsReviewer":"user"' '"sandbox":"workspace-write"'; do
  case "$frame" in
    *"$field"*) ;;
    *) echo '{{"id":2,"error":{{"code":-32602,"message":"missing authority field"}}}}'; exit 1 ;;
  esac
done
printf '%s\n' '{{"id":2,"result":{result}}}'"#,
    );
    fake(&script, &[]).await
}

#[tokio::test]
async fn checked_start_sends_and_verifies_thread_authority() {
    let client = fixture("thread/start", &standard_reply()).await;
    let started = client.start_thread(options()).await.unwrap();
    assert_eq!(started.id, SessionId("thread-a".into()));
    client.stop().await.unwrap();
}

#[tokio::test]
async fn checked_resume_sends_and_verifies_thread_authority() {
    let client = fixture("thread/resume", &standard_reply()).await;
    let id = SessionId("thread-a".into());
    let resumed = client
        .resume_thread_with_options(&id, options())
        .await
        .unwrap();
    assert_eq!(resumed.id, id);
    client.stop().await.unwrap();
}

#[tokio::test]
async fn checked_start_and_resume_refuse_conflicting_or_missing_authority() {
    let cases = [
        ("cwd", Some(json!("/other"))),
        ("approvalPolicy", Some(json!("never"))),
        ("approvalPolicy", Some(json!("untrusted"))),
        ("approvalsReviewer", Some(json!("auto_review"))),
        ("approvalsReviewer", Some(json!("guardian_subagent"))),
        ("approvalsReviewer", None),
        ("approvalsReviewer", Some(Value::Null)),
        ("sandbox", Some(json!({"type": "dangerFullAccess"}))),
        ("sandbox", Some(json!({"type": "readOnly"}))),
        (
            "sandbox",
            Some(json!({"type": "workspaceWrite", "networkAccess": true})),
        ),
        (
            "sandbox",
            Some(json!({"type": "workspaceWrite", "writableRoots": ["/other"]})),
        ),
    ];
    for (field, replacement) in cases {
        let mut notification = standard_reply();
        let fields = notification.as_object_mut().unwrap();
        match replacement {
            Some(value) => fields.insert(field.into(), value),
            None => fields.remove(field),
        };
        let client = fixture("thread/start", &notification).await;
        assert!(
            matches!(
                client.start_thread(options()).await,
                Err(ClientError::Refused(_))
            ),
            "start {field}"
        );
        client.stop().await.unwrap();

        let client = fixture("thread/resume", &notification).await;
        let id = SessionId("thread-a".into());
        assert!(
            matches!(
                client.resume_thread_with_options(&id, options()).await,
                Err(ClientError::Refused(_))
            ),
            "resume {field}"
        );
        client.stop().await.unwrap();
    }
}

#[tokio::test]
async fn checked_resume_refuses_a_different_thread_id() {
    let mut reply = standard_reply();
    reply["thread"]["id"] = json!("foreign");
    let client = fixture("thread/resume", &reply).await;
    let id = SessionId("thread-a".into());
    let result = client.resume_thread_with_options(&id, options()).await;
    assert!(matches!(result, Err(ClientError::Refused(_))));
    client.stop().await.unwrap();
}
