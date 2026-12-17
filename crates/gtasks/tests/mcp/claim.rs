//! `claim_task` confirms the calling session's activity before it claims (RED 4385, #26666).
//!
//! The cases follow `claim_task` (`mcp_proxy/tools/tasks/_lifecycle_claim.py:51-202`) and
//! `confirm_claiming_session_activity` (`_claim_activity.py:15-37`): once the task is found in
//! the session's project, the session is marked active, which revives a paused, handed-off or
//! expired one, and only then is the task claimed. Coordinator rulings 32194f9f: the write
//! comes through an injected [`SessionActivity`], and the claimed-task skill variables stay the
//! hook observer's to write. The answers for a closed, foreign or already claimed task are
//! orders 4464 and 4465.

use gobby_tasks::write::claims::SessionActivity;

use super::*;

const PROJECT: &str = "da000000-0000-4000-8000-000000000001";
const PEER: &str = "da000000-0000-4000-8000-000000000002";
/// A session of [`PROJECT`] per status, `#1` to `#4`, and the task it claims, `#1` to `#4`.
const CLAIMS: [(&str, &str, &str); 4] = [
    (
        "active",
        "da000000-0000-4000-8000-000000000011",
        "da000000-0000-4000-8000-000000000021",
    ),
    (
        "paused",
        "da000000-0000-4000-8000-000000000012",
        "da000000-0000-4000-8000-000000000022",
    ),
    (
        "awaiting_handoff",
        "da000000-0000-4000-8000-000000000013",
        "da000000-0000-4000-8000-000000000023",
    ),
    (
        "expired",
        "da000000-0000-4000-8000-000000000014",
        "da000000-0000-4000-8000-000000000024",
    ),
];
/// An open task of [`PEER`].
const PEER_TASK: &str = "da000000-0000-4000-8000-000000000025";

/// Stands in for the sessions crate's writer: records each session it is asked to confirm and,
/// unless it refuses, commits that session as active on its own connection.
pub(super) struct Activity {
    pool: Arc<Pool>,
    marks: bool,
    asked: Mutex<Vec<String>>,
}

impl Activity {
    pub(super) fn new(url: &str, marks: bool) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            pool: pool(url)?,
            marks,
            asked: Mutex::default(),
        }))
    }

    /// The sessions asked about since the last call, in order.
    pub(super) fn take_asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock().expect("asked sessions"))
    }
}

impl SessionActivity for Activity {
    fn confirm(&self, session: uuid::Uuid, project: uuid::Uuid) -> BoxFut<'_, bool> {
        Box::pin(async move {
            self.asked
                .lock()
                .expect("asked sessions")
                .push(session.to_string());
            if !self.marks {
                return false;
            }
            let client = self.pool.get().await.expect("the activity connection");
            let marked = client
                .execute(
                    "UPDATE sessions SET status = 'active' WHERE id = $1 AND project_id = $2",
                    &[&session, &project],
                )
                .await
                .expect("the activity write");
            marked == 1
        })
    }
}

/// The claimed-task skill variables, at values no refresh of the fixture's tasks would write.
pub(super) fn stale_skill_variables() -> Value {
    json!({
        "claimed_task_extra_skills": ["synthetic-stale"],
        "unresolvable_claimed_task_extra_skills": ["synthetic-stale"],
        "claimed_task_requires_tdd": true,
        "claimed_task_is_source_work": true,
    })
}

pub(super) async fn seed_variables(
    client: &Client,
    session: &str,
    variables: &Value,
) -> Result<()> {
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
            &[&session, &variables],
        )
        .await?;
    Ok(())
}

pub(super) async fn variables_of(client: &Client, session: &str) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
            &[&session],
        )
        .await?
        .get(0))
}

pub(super) async fn status_of(client: &Client, session: &str) -> Result<String> {
    Ok(client
        .query_one(
            "SELECT status FROM sessions WHERE id = $1::text::uuid",
            &[&session],
        )
        .await?
        .get(0))
}

async fn owner_of(client: &Client, task: &str) -> Result<Option<String>> {
    Ok(client
        .query_one(
            "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?
        .get(0))
}

async fn seed(client: &Client) -> Result<()> {
    seed_machine(client).await?;
    for (id, name) in [(PROJECT, "claim activity"), (PEER, "claim activity peer")] {
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                &[&id, &name],
            )
            .await?;
    }
    let task = async |id: &str, project: &str, seq: i32| {
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, path_cache)
                 VALUES ($1::text::uuid, $2::text::uuid, 'claim fixture', $3, $3::int::text)",
                &[&id, &project, &seq],
            )
            .await
    };
    for (seq, (status, session, claimed)) in (1i32..).zip(CLAIMS) {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                                       seq_num)
                 VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, $4, $5)",
                &[&session, &MACHINE, &PROJECT, &status, &seq],
            )
            .await?;
        seed_variables(client, session, &stale_skill_variables()).await?;
        task(claimed, PROJECT, seq).await?;
    }
    task(PEER_TASK, PEER, 1).await?;
    Ok(())
}

fn claim_registry(url: &str, activity: Option<Arc<dyn SessionActivity>>) -> Result<ToolRegistry> {
    Ok(registry(gobby_tasks::mcp::claim_candidate_fragments(
        pool(url)?,
        MACHINE.parse()?,
        None,
        None,
        activity,
    ))?)
}

/// Call `claim_task` and answer as the REST transport does; an error the registry raises
/// answers `{"raised": <its text>}`, so an assertion reports it.
async fn claim(registry: &ToolRegistry, session: &str, task: &str) -> Value {
    let context = session_context(session, PROJECT);
    match registry
        .call(TASKS, "claim_task", context, json!({"task_id": task}))
        .await
    {
        Ok(output) => rest_payload(output),
        Err(error) => json!({"raised": error.to_string()}),
    }
}

/// The claim transaction admits only an active session, so a claim by any other proves that the
/// activity was committed first.
#[test]
fn claim_task_marks_the_session_active_then_claims() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let activity = Activity::new(&url, true)?;
        let registry = claim_registry(&url, Some(Arc::clone(&activity) as _))?;
        for (seq, (status, session, task)) in (1..).zip(CLAIMS) {
            let reference = format!("#{seq}");
            assert_eq!(
                claim(&registry, session, &reference).await,
                json!({"success": true, "result": {
                    "task_id": task,
                    "ref": reference,
                    "title": "claim fixture",
                    "review_fail_count": 0,
                }}),
                "{status}"
            );
            assert_eq!(activity.take_asked(), [session], "{status}");
            assert_eq!(status_of(&client, session).await?, "active", "{status}");
            assert_eq!(
                owner_of(&client, task).await?.as_deref(),
                Some(session),
                "{status}"
            );
            let variables = variables_of(&client, session).await?;
            assert_eq!(variables["claimed_tasks"], json!({task: reference}));
            for (name, stale) in stale_skill_variables().as_object().expect("variables") {
                assert_eq!(&variables[name], stale, "{status}: {name}");
            }
        }
        Ok(())
    })
}

/// Python's recorded refusal (`tasks_mcp_claim_task_session_inactive`), its key order included.
/// With no writer bound no session can be marked active, so the claim is refused too.
#[test]
fn claim_task_refuses_a_session_it_cannot_mark_active() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let (_, session, task) = CLAIMS[0];
        let refusing = Activity::new(&url, false)?;
        // A task of another project refuses before the session is confirmed.
        let registry = claim_registry(&url, Some(Arc::clone(&refusing) as _))?;
        claim(&registry, session, PEER_TASK).await;
        assert_eq!(refusing.take_asked(), Vec::<String>::new());

        let expected = json!({
            "success": false,
            "status": "error",
            "error": "Current session could not be marked active; task was not claimed",
            "error_code": "SESSION_INACTIVE",
            "session_id": session,
        });
        for (name, registry) in [
            ("refused", registry),
            ("no writer bound", claim_registry(&url, None)?),
        ] {
            let answer = claim(&registry, session, "#1").await;
            assert_eq!(answer, expected, "{name}");
            assert_eq!(answer.to_string(), expected.to_string(), "{name}");
            assert_eq!(owner_of(&client, task).await?, None, "{name}");
        }
        assert_eq!(refusing.take_asked(), [session]);
        assert_eq!(owner_of(&client, PEER_TASK).await?, None);
        assert!(session_task_links(&client).await?.is_empty());
        assert_eq!(
            variables_of(&client, session).await?,
            stale_skill_variables()
        );
        Ok(())
    })
}
