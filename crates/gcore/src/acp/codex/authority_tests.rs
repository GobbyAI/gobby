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
    fixture_for_sandbox(operation, result, "workspace-write").await
}

async fn fixture_for_sandbox(operation: &str, result: &Value, sandbox: &str) -> super::CodexClient {
    let script = format!(
        r#"IFS= read -r frame
case "$frame" in
  *'"method":"{operation}"'*) ;;
  *) echo '{{"id":2,"error":{{"code":-32601,"message":"unexpected fixture request"}}}}'; exit 1 ;;
esac
for field in '"cwd":"/fixture"' '"approvalPolicy":"on-request"' '"approvalsReviewer":"user"' '"sandbox":"{sandbox}"'; do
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

#[tokio::test]
async fn checked_threads_refuse_absent_null_and_unknown_authority() {
    for field in ["cwd", "approvalPolicy", "sandbox"] {
        let mut absent = standard_reply();
        absent.as_object_mut().unwrap().remove(field);
        let mut null = standard_reply();
        null[field] = Value::Null;
        for (shape, reply) in [("absent", absent), ("null", null)] {
            assert_refused_by_both(&reply, field, shape).await;
        }
    }
    let mut unknown = standard_reply();
    unknown["sandbox"]["type"] = json!("unknownPolicy");
    assert_refused_by_both(&unknown, "sandbox", "unknown type").await;
    for thread in [json!({}), json!({"id": ""})] {
        let mut reply = standard_reply();
        reply["thread"] = thread;
        assert_refused_by_both(&reply, "thread", "missing or empty id").await;
    }
}

async fn assert_refused_by_both(reply: &Value, field: &str, shape: &str) {
    let start = fixture("thread/start", reply).await;
    assert!(
        matches!(
            start.start_thread(options()).await,
            Err(ClientError::Refused(_))
        ),
        "start {field} {shape}"
    );
    start.stop().await.unwrap();
    let resume = fixture("thread/resume", reply).await;
    let id = SessionId("thread-a".into());
    assert!(
        matches!(
            resume.resume_thread_with_options(&id, options()).await,
            Err(ClientError::Refused(_))
        ),
        "resume {field} {shape}"
    );
    resume.stop().await.unwrap();
}

#[tokio::test]
async fn checked_threads_match_the_requested_sandbox_mode() {
    let id = SessionId("thread-a".into());
    for (mode, policy) in [
        ("read-only", "readOnly"),
        ("danger-full-access", "dangerFullAccess"),
    ] {
        for (matches_mode, sandbox) in [
            (true, json!({"type": policy})),
            (false, standard_reply()["sandbox"].clone()),
        ] {
            let mut reply = standard_reply();
            reply["sandbox"] = sandbox;
            let requested = || CodexThreadOptions {
                sandbox: Some(mode.into()),
                ..options()
            };
            let start = fixture_for_sandbox("thread/start", &reply, mode).await;
            let started = start.start_thread(requested()).await;
            assert!(
                if matches_mode {
                    started.is_ok()
                } else {
                    matches!(started, Err(ClientError::Refused(_)))
                },
                "start {mode} matching={matches_mode}: {started:?}"
            );
            start.stop().await.unwrap();
            let resume = fixture_for_sandbox("thread/resume", &reply, mode).await;
            let resumed = resume.resume_thread_with_options(&id, requested()).await;
            assert!(
                if matches_mode {
                    resumed.is_ok()
                } else {
                    matches!(resumed, Err(ClientError::Refused(_)))
                },
                "resume {mode} matching={matches_mode}: {resumed:?}"
            );
            resume.stop().await.unwrap();
        }
    }
}
