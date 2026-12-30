//! Dormant recording of a confirmed or no-fix-policy review lesson.
//!
//! The project and session are the verified caller's (`scope.rs`): an explicit `session_id`
//! must name that same session. One transaction takes Python's pattern lock, looks for a
//! lesson of the same occurrence, and writes the new one. Identical content merges only into
//! a non-global row of the caller's project, where Python would also merge into a global
//! row; the target's scope is checked again under the row lock. A store fault is logged and
//! answered with "Internal server error", never with its message.

use gobby_core::{mcp::ToolContext, postgres_pool::LockTarget};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    descriptors::MemoryToolDescriptor,
    review_context::python_str,
    review_files::lesson_paths,
    review_lesson::{self, Call, Checked},
    review_tools::error,
    scope::ToolScope,
    write_tools::{FOREIGN_SESSION, resolve_session},
};
use crate::{
    graph::prompts::python_repr,
    mark_due::Scheduled,
    store::{MemoryStore, MemoryType, StoreError},
    write::{
        policy::over_content_cap,
        projection,
        store::{MergeReach, NewMemory},
    },
};

pub(crate) const RECORD_LESSON: &str = "record_review_lesson";
const CREATED_BY: &str = "review-learning";
const INVALID_ARGUMENTS: &str = "Invalid arguments";

pub fn record_lesson_descriptor() -> MemoryToolDescriptor {
    let text = json!({"type": "string"});
    let object = json!({"type": "object"});
    MemoryToolDescriptor {
        name: RECORD_LESSON,
        brief: "Record a confirmed or no-fix-policy review lesson for later recall.",
        description: "Record a confirmed or no-fix-policy review lesson for later recall. \
                      Finding requires non-empty title or message and non-empty principle \
                      or prevention.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "source_kind": text,
                "source": text,
                "source_review": text,
                "decision": text,
                "finding": object,
                "evidence": object,
                "session_id": text,
                "repo": text,
                "language": text,
                "risk": {"type": "string", "default": "medium"},
            },
            "required": ["source_kind", "source", "source_review", "decision", "finding", "evidence"],
        }),
    }
}

/// Python's `ReviewLearningPatternMutation`: one pattern's lessons, project-wide.
pub(super) struct PatternMutation(String);

impl LockTarget for PatternMutation {
    /// Python's `ReviewLearningPatternMutation.PRIORITY`.
    fn priority(&self) -> i32 {
        175
    }

    fn keys(&self) -> Vec<String> {
        vec![self.0.clone()]
    }
}

pub(super) enum Failure {
    Message(String),
    Store(StoreError),
}

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

pub(crate) async fn record_lesson(
    store: &MemoryStore,
    context: &ToolContext,
    arguments: &Value,
) -> Value {
    let scope = match ToolScope::of(context) {
        Ok(scope) => scope,
        Err(refusal) => return refusal,
    };
    match record(store, &scope, arguments).await {
        Ok(body) => body,
        Err(Failure::Message(message)) => error(&message),
        Err(Failure::Store(fault)) => {
            tracing::error!(
                error_class = super::surface::class(&fault),
                "Review lesson record failed"
            );
            error("Internal server error")
        }
    }
}

/// The call's arguments, typed as the descriptor declares them.
struct Arguments<'a> {
    source_kind: &'a Value,
    source: &'a str,
    source_review: &'a str,
    decision: &'a Value,
    finding: &'a Map<String, Value>,
    evidence: &'a Map<String, Value>,
    session_id: Option<&'a str>,
    repo: Option<&'a str>,
    language: Option<&'a str>,
    risk: Option<&'a Value>,
}

impl<'a> Arguments<'a> {
    fn parse(arguments: &'a Value) -> Option<Self> {
        let fields = arguments.as_object()?;
        let optional = |name: &str| match fields.get(name) {
            None | Some(Value::Null) => Some(None),
            Some(Value::String(text)) => Some(Some(text.as_str())),
            Some(_) => None,
        };
        Some(Self {
            source_kind: scalar(fields.get("source_kind")?)?,
            source: fields.get("source")?.as_str()?,
            source_review: fields.get("source_review")?.as_str()?,
            decision: scalar(fields.get("decision")?)?,
            finding: fields.get("finding")?.as_object()?,
            evidence: fields.get("evidence")?.as_object()?,
            session_id: optional("session_id")?,
            repo: optional("repo")?,
            language: optional("language")?,
            risk: match fields.get("risk") {
                None => None,
                Some(risk) => Some(scalar(risk)?),
            },
        })
    }
}

/// A value Python can test for set membership: anything but a list or a dict.
fn scalar(value: &Value) -> Option<&Value> {
    (!value.is_array() && !value.is_object()).then_some(value)
}

/// A call that passed every check Python makes before it resolves the session.
struct Accepted<'a> {
    arguments: Arguments<'a>,
    source_kind: String,
    domain: &'static str,
    decision: String,
    risk: String,
}

enum Opened<'a> {
    /// A stale or invalid decision: answered without storing anything.
    Skipped(Value),
    Accepted(Accepted<'a>),
}

fn open(arguments: &Value) -> Result<Opened<'_>, Failure> {
    let arguments =
        Arguments::parse(arguments).ok_or_else(|| Failure::Message(INVALID_ARGUMENTS.into()))?;
    let source_kind = python_str(arguments.source_kind);
    let domain = review_lesson::source_kind_domain(&source_kind).map_err(Failure::Message)?;
    let decision = python_str(arguments.decision);
    review_lesson::validate_decision(&decision).map_err(Failure::Message)?;
    if decision == "stale" || decision == "invalid" {
        return Ok(Opened::Skipped(json!({
            "success": true, "decision": decision, "skipped_reason": decision, "promotable": false,
        })));
    }
    review_lesson::validate_finding(arguments.finding).map_err(Failure::Message)?;
    let risk = arguments
        .risk
        .map_or_else(|| "medium".to_owned(), python_str);
    Ok(Opened::Accepted(Accepted {
        arguments,
        source_kind,
        domain,
        decision,
        risk,
    }))
}

/// What Python derives after the session: identity, file paths and the lesson itself.
struct Draft {
    checked: Checked,
    fingerprint: String,
    occurrence_key: String,
    lesson: review_lesson::Lesson,
}

impl Accepted<'_> {
    fn call(&self) -> Call<'_> {
        Call {
            source_kind: &self.source_kind,
            domain: self.domain,
            source: self.arguments.source,
            source_review: self.arguments.source_review,
            decision: &self.decision,
            finding: self.arguments.finding,
            evidence: self.arguments.evidence,
            repo: self.arguments.repo,
            language: self.arguments.language,
            risk: &self.risk,
        }
    }

    async fn draft(&self) -> Result<Draft, Failure> {
        let finding = self.arguments.finding;
        let fingerprint = review_lesson::fingerprint(finding);
        let occurrence_key =
            review_lesson::occurrence_key(self.arguments.source_review, &fingerprint);
        let call = self.call();
        let checked = review_lesson::check(&call).map_err(Failure::Message)?;
        let paths = lesson_paths(finding.clone(), self.arguments.evidence.clone())
            .await
            .ok_or_else(|| Failure::Store(StoreError::Rejected("path work did not run".into())))?
            .map_err(Failure::Message)?;
        let lesson = review_lesson::lesson(&call, &checked, &fingerprint, &occurrence_key, &paths);
        Ok(Draft {
            checked,
            fingerprint,
            occurrence_key,
            lesson,
        })
    }

    /// A confirmed CI lesson that carries no verified fix is answered, never stored.
    fn unfixed_ci(&self) -> bool {
        review_lesson::is_ci(&self.source_kind)
            && self.decision == "confirmed"
            && !review_lesson::has_verified_fix(self.arguments.evidence)
    }
}

pub(super) fn pattern_lock(project: Uuid, pattern_key: &str) -> PatternMutation {
    PatternMutation(format!("review_learning_pattern:{project}:{pattern_key}"))
}

/// The session a review-learning write is attributed to: the verified caller's own. An
/// explicit `session_id` must resolve, in the caller's project, to that same session; one
/// that resolves nowhere or to any other session is refused before anything is written.
pub(super) async fn calling_session(
    store: &MemoryStore,
    scope: &ToolScope,
    explicit: Option<&str>,
) -> Result<Option<Uuid>, Failure> {
    let Some(reference) = explicit else {
        return Ok(scope.session_id);
    };
    match resolve_session(store, reference, scope.project()).await? {
        None => Err(Failure::Message(format!(
            "Review-learning could not resolve explicit session {}",
            python_repr(&Value::String(reference.to_owned()))
        ))),
        Some(named) if Some(named) == scope.session_id => Ok(Some(named)),
        Some(_) => Err(Failure::Message(FOREIGN_SESSION.to_owned())),
    }
}

async fn record(
    store: &MemoryStore,
    scope: &ToolScope,
    arguments: &Value,
) -> Result<Value, Failure> {
    let accepted = match open(arguments)? {
        Opened::Skipped(reply) => return Ok(reply),
        Opened::Accepted(accepted) => accepted,
    };
    let project = scope.project();
    let session = calling_session(store, scope, accepted.arguments.session_id).await?;

    let Draft {
        checked,
        fingerprint,
        occurrence_key,
        lesson,
    } = accepted.draft().await?;
    let new = NewMemory {
        content: lesson.content,
        project_id: project.to_string(),
        is_global: false,
        memory_type: MemoryType::Pattern,
        source_type: "agent".to_owned(),
        source_session_id: session.map(|id| id.to_string()),
        rationale: lesson.rationale,
        source_task_id: match session {
            Some(session) => claimed_task(store, session, project).await?,
            None => None,
        },
        created_by_agent: Some(CREATED_BY.to_owned()),
        tags: lesson.tags,
        supersedes: Vec::new(),
    };
    let outcome = Outcome {
        checked: &checked,
        fingerprint: &fingerprint,
        occurrence_key: &occurrence_key,
        decision: &accepted.decision,
    };
    let lock = pattern_lock(project, &checked.identity.pattern_key);
    let occurrence = [
        "review-lesson".to_owned(),
        review_lesson::occurrence_tag(&occurrence_key),
    ];
    let unfixed_ci = accepted.unfixed_ci();
    let written = store
        .create_guarded(&new, MergeReach::OwnScope, Some(&lock), async |tx| {
            let existing = tx
                .query_opt(
                    "SELECT m.id::text FROM memories AS m
                     WHERE (m.project_id = $1::text::uuid OR m.is_global IS TRUE)
                       AND m.deleted_at IS NULL AND m.memory_type = 'pattern'
                       AND COALESCE(m.tags, '[]'::jsonb) ?& $2::text[]
                     ORDER BY m.is_global, m.updated_at DESC LIMIT 1",
                    &[&new.project_id, &occurrence.as_slice()],
                )
                .await?;
            if let Some(row) = existing {
                let id: String = row.try_get(0)?;
                return Ok(Some(outcome.reply(Some(&id), Some("duplicate_occurrence"))));
            }
            if unfixed_ci {
                return Ok(Some(outcome.reply(None, Some("missing_verified_fix"))));
            }
            Ok(over_content_cap(&new.content).map(|message| error(&message)))
        })
        .await?;
    match written {
        Err(reply) => Ok(reply),
        Ok(created) => {
            let wake = store.mark_due_wake(&created.record, created.wake_outcome());
            let mut record = created.record;
            if !created.deduped {
                projection::reconcile(store, &mut record, None, false).await;
            }
            wake.and_then(Scheduled::start);
            let id = record["id"].as_str().map(str::to_owned);
            Ok(outcome.reply(id.as_deref(), None))
        }
    }
}

/// The fields every reply past the duplicate check carries, in Python's order.
struct Outcome<'a> {
    checked: &'a Checked,
    fingerprint: &'a str,
    occurrence_key: &'a str,
    decision: &'a str,
}

impl Outcome<'_> {
    fn reply(&self, lesson_id: Option<&str>, skipped_reason: Option<&str>) -> Value {
        let mut reply = Map::new();
        reply.insert("success".into(), json!(true));
        if let Some(id) = lesson_id {
            reply.insert("lesson_id".into(), json!(id));
        }
        reply.insert("pattern_id".into(), json!(self.checked.identity.pattern_id));
        reply.insert("finding_fingerprint".into(), json!(self.fingerprint));
        reply.insert("occurrence_key".into(), json!(self.occurrence_key));
        reply.insert("decision".into(), json!(self.decision));
        reply.insert("promotable".into(), json!(self.checked.identity.promotable));
        if let Some(reason) = skipped_reason {
            reply.insert("skipped_reason".into(), json!(reason));
        }
        Value::Object(reply)
    }
}

/// The open task the session has claimed in the caller's project, as Python's
/// `resolve_claimed_task_id` picks it.
async fn claimed_task(
    store: &MemoryStore,
    session: Uuid,
    project: Uuid,
) -> Result<Option<String>, StoreError> {
    let connection = store.pool().get().await?;
    let row = connection
        .query_opt(
            "SELECT id::text FROM tasks
             WHERE claimed_by_session_id = $1 AND project_id = $2 AND closed_at IS NULL
             ORDER BY updated_at DESC, priority ASC, created_at DESC, id ASC LIMIT 1",
            &[&session, &project],
        )
        .await?;
    Ok(row.map(|row| row.try_get::<_, String>(0)).transpose()?)
}

#[cfg(all(test, unix))]
mod tests {
    use gobby_core::postgres_pool::LockTarget;
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::{Draft, Failure, Opened, Outcome, open, pattern_lock};

    /// Every recorded case that needs no session lookup, through the handler's own pure
    /// steps: refusals, skips, the reply's fields, the lock key and the stored lesson.
    #[tokio::test]
    async fn pure_steps_match_python_recording() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/mem4/record_review_lesson.json"
        ))
        .expect("fixture parses");
        let project: Uuid = fixture["project"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .expect("fixture project");
        let mut replayed = 0;
        for case in fixture["cases"].as_array().expect("fixture cases") {
            let name = case["name"].as_str().expect("case name");
            let arguments = &case["arguments"];
            if arguments.get("session_id").is_some() {
                continue;
            }
            replayed += 1;
            let expected = &case["expected"];
            let accepted = match open(arguments) {
                Ok(Opened::Accepted(accepted)) => accepted,
                Ok(Opened::Skipped(reply)) => {
                    assert_eq!(&reply, expected, "{name}");
                    continue;
                }
                Err(Failure::Message(message)) => {
                    assert_eq!(expected["error"], json!(message), "{name}");
                    continue;
                }
                Err(Failure::Store(fault)) => panic!("{name}: {fault}"),
            };
            let Draft {
                checked,
                fingerprint,
                occurrence_key,
                lesson,
            } = match accepted.draft().await {
                Ok(draft) => draft,
                Err(Failure::Message(message)) => {
                    assert_eq!(expected["error"], json!(message), "{name}");
                    continue;
                }
                Err(Failure::Store(fault)) => panic!("{name}: {fault}"),
            };
            let outcome = Outcome {
                checked: &checked,
                fingerprint: &fingerprint,
                occurrence_key: &occurrence_key,
                decision: &accepted.decision,
            };
            let skipped = expected["skipped_reason"].as_str();
            assert_eq!(
                &outcome.reply(expected["lesson_id"].as_str(), skipped),
                expected,
                "{name}"
            );
            assert_eq!(
                accepted.unfixed_ci(),
                skipped == Some("missing_verified_fix"),
                "{name}"
            );
            assert_eq!(
                json!([pattern_lock(project, &checked.identity.pattern_key).keys()]),
                case["lock"],
                "{name}"
            );
            let row = &case["row"];
            if row.is_null() {
                continue;
            }
            assert_eq!(json!(lesson.content), row["content"], "{name}");
            assert_eq!(json!(lesson.tags), row["tags"], "{name}");
            assert_eq!(json!(lesson.rationale), row["rationale"], "{name}");
        }
        assert_eq!(replayed, 52);
    }
}
