//! Unclaimed found-work facts on an admitted turn end (workflows/hooks.py:774-795): the
//! admitted session's open unclaimed refs reach the first pass as protected facts, and an
//! explicit deferral prompt latches the exact open refs into session state.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::git_child::{GitChildError, GitOutput};
use gobby_core::route_family::BoxFut;
use gobby_runtime::classifier::ValidationDetectionConfig;
use gobby_workflows::definitions::StoredRule;
use gobby_workflows::engine::driver::{
    DriverInput, DriverOutcome, PassProject, RuleDriver, StopAnalysisHost,
};
use gobby_workflows::engine::eval_context::RuleConfig;
use gobby_workflows::engine::observers::Read;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::engine::{
    CheckoutChanges, ClaimedTaskCarriers, FactReads, FoundWorkAssistantRow, FoundWorkLinkedTask,
    OwnershipReadError, PathOwners, StopSessionRow, UnclaimedFoundWorkRow, git_changed_paths,
    git_conflicted_paths,
};
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use gobby_workflows::evidence::{TranscriptEvidenceReads, TranscriptScope};
use gobby_workflows::seams::PathKind;
use serde_json::{Map, Value, json};
use time::{Date, Month, OffsetDateTime};
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, note_row, subject};
use crate::lifecycle_rewrite::{Seams, subject as lifecycle};
use crate::ownership_release::fixture_fact_reads;

const SESSION: Uuid = Uuid::from_u128(0x0c0_0811);
const PROJECT: Uuid = Uuid::from_u128(0x0c0_0812);
const ARMED: &str = "2026-01-01T00:00:00+00:00";
const REASON: &str = "Fixture turn end saw open unclaimed work";
const CLEAR_WITNESS: &str = "fixture_saw_clear_unclaimed_work";
const REFS_WITNESS: &str = "fixture_saw_unclaimed_refs";
const DEFERRED: &str = "_found_work_deferred_tasks";
const DEFERRAL_PROMPT: &str = "Review only, and just file them for later.";
const ORDINARY_PROMPT: &str = "Continue with the current task.";
const TURN_ENDS: [HookEventType; 2] = [HookEventType::Stop, HookEventType::AfterAgent];

/// The candidates read answers only for the admitted session and records every call.
struct Candidates {
    inner: Box<dyn FactReads>,
    rows: Mutex<Vec<(Option<i64>, Value)>>,
    calls: Mutex<Vec<(String, OffsetDateTime)>>,
}

impl Candidates {
    fn new(rows: &[(Option<i64>, Value)]) -> Self {
        Self {
            inner: Box::new(fixture_fact_reads(None, false)),
            rows: Mutex::new(rows.to_vec()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn open(seqs: &[i64]) -> Self {
        Self::new(
            &seqs
                .iter()
                .map(|seq| (Some(*seq), json!([])))
                .collect::<Vec<_>>(),
        )
    }

    fn set_open(&self, seqs: &[i64]) {
        *self.rows.lock().unwrap() = seqs.iter().map(|seq| (Some(*seq), json!([]))).collect();
    }

    fn calls(&self) -> Vec<(String, OffsetDateTime)> {
        self.calls.lock().unwrap().clone()
    }

    fn host(&self) -> StopAnalysisHost<'_> {
        StopAnalysisHost {
            reads: self,
            project_path: None,
            execution_home: None,
            boot_at: OffsetDateTime::UNIX_EPOCH,
        }
    }
}

fn rule(id: u128, name: &str, definition: Value) -> StoredRule {
    StoredRule {
        id: Uuid::from_u128(id),
        name: name.into(),
        definition: Some(definition),
        ..note_row()
    }
}

/// A blocking rule over the fact, which an unknown fact also trips.
fn block_rule() -> StoredRule {
    rule(
        0x0c0_0821,
        "fixture-unclaimed-block",
        json!({
            "event": "turn_end",
            "mandatory": true,
            "when": "unclaimed_found_work",
            "effects": [{"type": "block", "reason": REASON}],
        }),
    )
}

/// Non-blocking witnesses: an unknown fact sets neither.
fn witness_rules() -> Vec<StoredRule> {
    vec![
        rule(
            0x0c0_0822,
            "fixture-unclaimed-clear",
            json!({
                "event": "turn_end",
                "mandatory": true,
                "when": "not unclaimed_found_work",
                "effects": [{"type": "set_variable", "variable": CLEAR_WITNESS, "value": true}],
            }),
        ),
        rule(
            0x0c0_0823,
            "fixture-unclaimed-refs",
            json!({
                "event": "turn_end",
                "mandatory": true,
                "when": "unclaimed_found_work",
                "effects": [{
                    "type": "set_variable",
                    "variable": REFS_WITNESS,
                    "value": "{{ unclaimed_found_work_tasks | join(',') }}",
                }],
            }),
        ),
    ]
}

fn probe(variables: Value) -> Arc<Probe> {
    let probe = Arc::new(Probe::default());
    let Value::Object(variables) = variables else {
        panic!("fixture variables are an object");
    };
    probe.persisted.lock().unwrap().extend(variables);
    probe
}

/// One delivery: `host` lends the reads through the Stop analysis binding; `None` uses the
/// public driver entry with nothing lent.
async fn deliver(
    rules: Vec<StoredRule>,
    probe: Arc<Probe>,
    kind: HookEventType,
    session: Option<Uuid>,
    host: Option<StopAnalysisHost<'_>>,
) -> DriverOutcome {
    deliver_with(rules, probe, kind, session, host, RuleConfig::default()).await
}

async fn deliver_with(
    mut rules: Vec<StoredRule>,
    probe: Arc<Probe>,
    kind: HookEventType,
    session: Option<Uuid>,
    host: Option<StopAnalysisHost<'_>>,
    config: RuleConfig,
) -> DriverOutcome {
    if kind == HookEventType::AfterAgent {
        for rule in &mut rules {
            if let Some(definition) = rule.definition.as_mut()
                && definition["event"] == "turn_end"
            {
                definition["event"] = json!("after_agent");
            }
        }
    }
    let driver = subject(rules, probe, Arc::new(lifecycle(Seams::default())))
        .with_rule_config(move || config);
    let mut hook = event(SessionSource::Claude);
    hook.event_type = kind;
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let input = DriverInput {
        project: PassProject::Project(PROJECT),
        ..input(&mut hook, session, &classes, &mut admission)
    };
    let outcome = match host {
        Some(host) => driver.evaluate_with_stop_analysis(input, host).await,
        None => driver.evaluate(input).await,
    }
    .expect("complete the admitted fixture delivery");
    assert_eq!(admission.0, 1, "the driver releases the admission slot");
    outcome
}

fn armed_at() -> OffsetDateTime {
    Date::from_calendar_date(2026, Month::January, 1)
        .expect("valid fixture date")
        .midnight()
        .assume_utc()
}

fn armed(extra: Value) -> Value {
    let mut variables = Map::from_iter([("_found_work_gate_armed_at".into(), json!(ARMED))]);
    if let Value::Object(extra) = extra {
        variables.extend(extra);
    }
    Value::Object(variables)
}

#[tokio::test]
async fn admitted_clear_turn_end_supplies_false_unclaimed_facts() {
    for kind in TURN_ENDS {
        let reads = Candidates::open(&[]);
        let mut rules = witness_rules();
        rules.push(block_rule());
        let outcome = deliver(
            rules,
            probe(armed(json!({}))),
            kind,
            Some(SESSION),
            Some(reads.host()),
        )
        .await;
        assert_eq!(
            outcome.eager_changes.get(CLEAR_WITNESS),
            Some(&json!(true)),
            "{kind:?}: the pass must read a known false fact for a clear admitted turn",
        );
        assert_eq!(outcome.response.decision, HookDecision::Allow, "{kind:?}");
        assert_eq!(
            reads.calls(),
            vec![(SESSION.to_string(), armed_at())],
            "{kind:?}: one read for the canonical session at its post-observer arm",
        );
    }
}

#[tokio::test]
async fn admitted_open_work_projects_exact_unlabeled_refs() {
    for kind in TURN_ENDS {
        let reads = Candidates::new(&[
            (Some(11), json!([])),
            (Some(12), json!(["needs-decision"])),
            (None, json!([])),
            (Some(13), json!("[\"expansion-run:fixture\"]")),
            (Some(14), json!(["fixture-label"])),
            (Some(15), json!([])),
        ]);
        let outcome = deliver(
            witness_rules(),
            probe(armed(json!({ DEFERRED: ["#15", 7] }))),
            kind,
            Some(SESSION),
            Some(reads.host()),
        )
        .await;
        assert_eq!(
            outcome.eager_changes.get(REFS_WITNESS),
            Some(&json!("#11,#14")),
            "{kind:?}: the pass must read the open refs the admitted session left",
        );
        assert!(
            !outcome.eager_changes.contains_key(CLEAR_WITNESS),
            "{kind:?}"
        );
        assert!(!outcome.eager_changes.contains_key(DEFERRED), "{kind:?}");
    }
}

#[tokio::test]
async fn explicit_deferral_latches_open_refs_and_survives_a_changed_prompt() {
    let reads = Candidates::open(&[21, 22]);
    let probe = probe(armed(json!({
        DEFERRED: ["#5"],
        "_current_user_prompt": DEFERRAL_PROMPT,
    })));
    let rules = || {
        let mut rules = witness_rules();
        rules.push(block_rule());
        rules
    };

    let deferral = deliver(
        rules(),
        probe.clone(),
        HookEventType::Stop,
        Some(SESSION),
        Some(reads.host()),
    )
    .await;
    assert_eq!(
        deferral.eager_changes.get(DEFERRED),
        Some(&json!(["#21", "#22", "#5"])),
        "the deferral latches exactly the refs open when it was given",
    );
    assert_eq!(
        deferral.eager_changes.get(CLEAR_WITNESS),
        Some(&json!(true))
    );
    assert_eq!(deferral.response.decision, HookDecision::Allow);

    // A later turn carries other words; the latch, not the prompt, keeps those refs deferred.
    {
        let mut persisted = probe.persisted.lock().unwrap();
        persisted.insert("_current_user_prompt".into(), json!(ORDINARY_PROMPT));
        persisted.remove(CLEAR_WITNESS);
    }
    let replay = deliver(
        rules(),
        probe.clone(),
        HookEventType::AfterAgent,
        Some(SESSION),
        Some(reads.host()),
    )
    .await;
    assert_eq!(replay.eager_changes.get(CLEAR_WITNESS), Some(&json!(true)));
    assert_eq!(replay.response.decision, HookDecision::Allow);
    assert!(!replay.eager_changes.contains_key(DEFERRED));

    // New work after the deferral surfaces alone.
    reads.set_open(&[21, 22, 23]);
    let later = deliver(
        witness_rules(),
        probe.clone(),
        HookEventType::Stop,
        Some(SESSION),
        Some(reads.host()),
    )
    .await;
    assert_eq!(later.eager_changes.get(REFS_WITNESS), Some(&json!("#23")));
    assert_eq!(
        probe.variables().get(DEFERRED),
        Some(&json!(["#21", "#22", "#5"]))
    );
}

/// hooks.py latches before `rule_engine.evaluate`, so a turn end the rule pass skips still
/// keeps the deferral; an unbound turn end reads nothing and latches nothing.
#[tokio::test]
async fn deferral_latches_on_an_admitted_turn_end_without_a_rule_pass() {
    let disabled = RuleConfig {
        enforcement_enabled: false,
        ..RuleConfig::default()
    };
    for kind in TURN_ENDS {
        let reads = Candidates::open(&[61, 62]);
        let probe = probe(armed(json!({"_current_user_prompt": DEFERRAL_PROMPT})));
        let outcome = deliver_with(
            witness_rules(),
            probe.clone(),
            kind,
            Some(SESSION),
            Some(reads.host()),
            disabled,
        )
        .await;
        assert_eq!(
            outcome.eager_changes.get(DEFERRED),
            Some(&json!(["#61", "#62"])),
            "{kind:?}: the latch precedes the skipped rule pass",
        );
        assert_eq!(outcome.response.decision, HookDecision::Allow, "{kind:?}");
        assert_eq!(
            probe.variables().get(DEFERRED),
            Some(&json!(["#61", "#62"]))
        );
        assert_eq!(reads.calls().len(), 1, "{kind:?}");

        let reads = Candidates::open(&[61, 62]);
        let unbound = deliver_with(
            witness_rules(),
            Arc::new(Probe::default()),
            kind,
            None,
            Some(reads.host()),
            disabled,
        )
        .await;
        assert!(!unbound.eager_changes.contains_key(DEFERRED), "{kind:?}");
        assert!(reads.calls().is_empty(), "{kind:?}");
    }
}

#[tokio::test]
async fn stored_fact_names_cannot_answer_for_the_projection() {
    let spoofed_open = probe(armed(json!({
        "unclaimed_found_work": true,
        "unclaimed_found_work_tasks": ["#999"],
    })));
    let reads = Candidates::open(&[]);
    let clear = deliver(
        witness_rules(),
        spoofed_open,
        HookEventType::Stop,
        Some(SESSION),
        Some(reads.host()),
    )
    .await;
    assert_eq!(clear.eager_changes.get(CLEAR_WITNESS), Some(&json!(true)));
    assert!(!clear.eager_changes.contains_key(REFS_WITNESS));

    let spoofed_clear = probe(armed(json!({
        "unclaimed_found_work": false,
        "unclaimed_found_work_tasks": [],
    })));
    let reads = Candidates::open(&[31]);
    let open = deliver(
        witness_rules(),
        spoofed_clear,
        HookEventType::Stop,
        Some(SESSION),
        Some(reads.host()),
    )
    .await;
    assert_eq!(open.eager_changes.get(REFS_WITNESS), Some(&json!("#31")));
    assert!(!open.eager_changes.contains_key(CLEAR_WITNESS));
}

#[tokio::test]
async fn unarmed_or_exempt_sessions_follow_the_unclaimed_gate() {
    // An absent or invalid arm reads nothing and answers clear (found_work_gate.py:403-410).
    for variables in [
        json!({}),
        json!({"_found_work_gate_armed_at": "not a time"}),
    ] {
        let reads = Candidates::open(&[41]);
        let outcome = deliver(
            witness_rules(),
            probe(variables.clone()),
            HookEventType::Stop,
            Some(SESSION),
            Some(reads.host()),
        )
        .await;
        assert_eq!(
            outcome.eager_changes.get(CLEAR_WITNESS),
            Some(&json!(true)),
            "{variables}",
        );
        assert!(reads.calls().is_empty(), "{variables}");
    }
    // Plan mode and spawned sessions are not exempt from this gate (hooks.py:774).
    for exempt in ["plan_mode", "is_spawned_agent"] {
        let reads = Candidates::open(&[42]);
        let outcome = deliver(
            witness_rules(),
            probe(armed(json!({ exempt: true }))),
            HookEventType::Stop,
            Some(SESSION),
            Some(reads.host()),
        )
        .await;
        assert_eq!(
            outcome.eager_changes.get(REFS_WITNESS),
            Some(&json!("#42")),
            "{exempt}",
        );
    }
}

#[tokio::test]
async fn non_turn_end_events_answer_defaults_without_reading() {
    let reads = Candidates::open(&[51]);
    let clear = rule(
        0x0c0_0824,
        "fixture-unclaimed-turn-start",
        json!({
            "event": "turn_start",
            "mandatory": true,
            "when": "not unclaimed_found_work",
            "effects": [{"type": "set_variable", "variable": CLEAR_WITNESS, "value": true}],
        }),
    );
    let outcome = deliver(
        vec![clear],
        probe(armed(json!({}))),
        HookEventType::BeforeAgent,
        Some(SESSION),
        Some(reads.host()),
    )
    .await;
    assert_eq!(outcome.eager_changes.get(CLEAR_WITNESS), Some(&json!(true)));
    assert!(reads.calls().is_empty());
}

#[tokio::test]
async fn unlent_stop_is_conservative_and_other_boundaries_read_the_defaults() {
    let reads = Candidates::open(&[]);
    let mut rules = witness_rules();
    rules.push(block_rule());
    let unbound = deliver(
        rules.clone(),
        probe(armed(json!({}))),
        HookEventType::Stop,
        None,
        Some(reads.host()),
    )
    .await;
    // A turn end with no session reads the found-work defaults (hooks.py:747-752): the
    // bound False fires the clear witness, and no session means no read.
    assert_eq!(
        unbound.response.decision,
        HookDecision::Allow,
        "an unbound turn end reads the defaults (hooks.py:747-752)",
    );
    assert_eq!(
        unbound.eager_changes.get(CLEAR_WITNESS),
        Some(&json!(true)),
        "the default unclaimed_found_work is a bound False (hooks.py:747-752)",
    );
    assert!(reads.calls().is_empty());

    let unlent_stop = deliver(
        rules.clone(),
        probe(armed(json!({}))),
        HookEventType::Stop,
        Some(SESSION),
        None,
    )
    .await;
    assert_eq!(unlent_stop.response.decision, HookDecision::Block);
    assert_eq!(
        unlent_stop
            .response
            .reason
            .as_deref()
            .and_then(|reason| reason.lines().last()),
        Some(REASON),
    );
    assert!(!unlent_stop.eager_changes.contains_key(CLEAR_WITNESS));

    let after_agent = deliver(
        rules,
        probe(armed(json!({}))),
        HookEventType::AfterAgent,
        Some(SESSION),
        None,
    )
    .await;
    assert_eq!(after_agent.response.decision, HookDecision::Allow);
    assert_eq!(
        after_agent.eager_changes.get(CLEAR_WITNESS),
        Some(&json!(true))
    );
}

impl FactReads for Candidates {
    fn unclaimed_found_work_candidates<'a>(
        &'a self,
        session_id: &'a str,
        armed_after: OffsetDateTime,
    ) -> BoxFut<'a, Read<Vec<UnclaimedFoundWorkRow>>> {
        self.calls
            .lock()
            .unwrap()
            .push((session_id.to_owned(), armed_after));
        let rows = if session_id == SESSION.to_string() {
            self.rows
                .lock()
                .unwrap()
                .iter()
                .map(|(seq_num, labels)| UnclaimedFoundWorkRow {
                    seq_num: *seq_num,
                    labels: labels.clone(),
                })
                .collect()
        } else {
            Vec::new()
        };
        Box::pin(async move { Read::Available(rows) })
    }

    fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, Read<String>> {
        self.inner.checkout_root(raw)
    }

    fn worktree_branch_owner<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        self.inner.worktree_branch_owner(project_id, branch)
    }

    fn clone_branch_owner<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        self.inner.clone_branch_owner(project_id, branch)
    }

    fn git<'a>(
        &'a self,
        cwd: &'a str,
        args: &'a [&'a str],
        timeout: Duration,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
        self.inner.git(cwd, args, timeout)
    }

    fn changed_paths<'a>(
        &'a self,
        cwd: &'a str,
        changes: CheckoutChanges<'a>,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
        Box::pin(git_changed_paths(self, cwd, changes))
    }

    fn conflicted_paths<'a>(
        &'a self,
        root: &'a str,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
        Box::pin(git_conflicted_paths(self, root))
    }

    fn main_checkout_target<'a>(
        &'a self,
        project_id: &'a str,
    ) -> BoxFut<'a, Read<(String, String)>> {
        self.inner.main_checkout_target(project_id)
    }

    fn session_has_capability<'a>(
        &'a self,
        session_id: &'a str,
        capability: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        self.inner.session_has_capability(session_id, capability)
    }

    fn active_coordination_wait_count<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<u64>> {
        self.inner.active_coordination_wait_count(session_id)
    }

    fn has_active_agent_wait<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        self.inner.has_active_agent_wait(session_id)
    }

    fn all_tasks_have_durable_stop_wait<'a>(
        &'a self,
        task_ids: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        self.inner.all_tasks_have_durable_stop_wait(task_ids)
    }

    fn path_kinds<'a>(
        &'a self,
        cwd: Option<&'a str>,
        paths: &'a [&'a str],
    ) -> BoxFut<'a, Result<Vec<PathKind>, OwnershipReadError>> {
        self.inner.path_kinds(cwd, paths)
    }

    fn live_path_owners<'a>(
        &'a self,
        root: &'a str,
        exclude_session_id: &'a str,
        paths: Option<&'a BTreeSet<String>>,
    ) -> BoxFut<'a, Result<PathOwners, OwnershipReadError>> {
        self.inner.live_path_owners(root, exclude_session_id, paths)
    }

    fn operation_identity<'a>(
        &'a self,
        root: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, OwnershipReadError>> {
        self.inner.operation_identity(root)
    }

    fn file_fingerprints<'a>(
        &'a self,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, BTreeMap<String, Read<Option<String>>>> {
        self.inner.file_fingerprints(root, paths)
    }

    fn resolve_edit_target<'a>(
        &'a self,
        raw: &'a str,
        cwd: Option<&'a str>,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<(String, String)>, OwnershipReadError>> {
        self.inner.resolve_edit_target(raw, cwd, project_id)
    }

    fn git_backed_targets<'a>(
        &'a self,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<BTreeSet<String>, OwnershipReadError>> {
        self.inner.git_backed_targets(root, paths)
    }

    fn claimed_task_carriers<'a>(
        &'a self,
        session_id: &'a str,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<ClaimedTaskCarriers, OwnershipReadError>> {
        self.inner.claimed_task_carriers(session_id, root, paths)
    }

    fn has_calls_in_flight<'a>(
        &'a self,
        root: &'a str,
        current_execution_id: Option<&'a str>,
    ) -> BoxFut<'a, Read<bool>> {
        self.inner.has_calls_in_flight(root, current_execution_id)
    }

    fn found_work_assistant_row<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<FoundWorkAssistantRow>> {
        self.inner.found_work_assistant_row(session_id)
    }

    fn found_work_linked_tasks<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<Vec<FoundWorkLinkedTask>>> {
        self.inner.found_work_linked_tasks(session_id)
    }

    fn found_work_stop_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<StopSessionRow>> {
        self.inner.found_work_stop_session(session_id)
    }

    fn found_work_validation_settings(&self) -> BoxFut<'_, Read<ValidationDetectionConfig>> {
        self.inner.found_work_validation_settings()
    }

    fn found_work_project_metadata<'a>(
        &'a self,
        project_path: &'a str,
    ) -> BoxFut<'a, Read<Map<String, Value>>> {
        self.inner.found_work_project_metadata(project_path)
    }

    fn found_work_transcript<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<(TranscriptScope, Box<dyn TranscriptEvidenceReads + Send>)>> {
        self.inner.found_work_transcript(session_id)
    }

    fn confirm_found_work_shirk<'a>(
        &'a self,
        message: &'a str,
        user_prompt: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        self.inner.confirm_found_work_shirk(message, user_prompt)
    }

    fn found_work_session_live<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        self.inner.found_work_session_live(session_id)
    }

    fn found_work_scratchpad_scope<'a>(
        &'a self,
        project_path: Option<&'a str>,
        paths: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        self.inner.found_work_scratchpad_scope(project_path, paths)
    }
}
