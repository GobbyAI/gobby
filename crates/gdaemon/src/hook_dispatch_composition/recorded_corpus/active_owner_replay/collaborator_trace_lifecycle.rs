use super::collaborator_trace::{Evidence, Provenance, RecordedCall};
use super::*;

const CASES: &[&str] = &[
    "claude-session-start-system-message",
    "claude-setup",
    "claude-subagent-start",
    "claude-subagent-stop",
    "claude-notification",
    "claude-message-display",
    "claude-directory-added",
    "claude-task-created",
    "claude-task-completed",
    "claude-teammate-idle",
    "claude-instructions-loaded",
    "claude-config-change",
    "claude-cwd-changed",
    "claude-file-changed",
    "claude-worktree-create",
    "claude-worktree-remove",
    "claude-elicitation",
    "claude-elicitation-result",
    "codex-interrupt",
    "claude-session-start-resumed",
    "codex-session-start-compacted",
];

pub(super) fn tracks(row: &Value) -> bool {
    row["id"].as_str().is_some_and(|id| CASES.contains(&id))
}

#[test]
fn lifecycle_collaborator_receipts_witness_native_broadcaster_returns() -> Result<()> {
    let manifest: Value = serde_json::from_str(corpus_file!("manifest.json"))?;
    let mut witnessed = Vec::new();
    let mut ordered_calls = 0;
    let mut seen = Vec::new();
    for source in [
        corpus_file!("cases/edge.json"),
        corpus_file!("cases/handlers.json"),
        corpus_file!("cases/session_start.json"),
    ] {
        let corpus: Value = serde_json::from_str(source)?;
        for row in corpus["cases"].as_array().context("recorded cases")? {
            let id = row["id"].as_str().context("recorded case ID")?;
            if !tracks(row) {
                continue;
            }
            seen.push(id.to_owned());
            let report = replay_with_trace(row, &manifest, false)
                .with_context(|| format!("{id}: replay"))?;
            let receipt = report
                .collaborator_trace
                .with_context(|| format!("{id}: collaborator receipt"))?;
            let expected = row.get("correct").unwrap_or(&row["expect"]);
            let raw = &expected["collaborator_calls"];
            let calls: Vec<RecordedCall> = serde_json::from_value(raw.clone())?;
            assert_eq!(receipt.expected, calls, "{id}: ordered Python calls");
            assert_eq!(
                receipt.evidence.len(),
                calls.len(),
                "{id}: evidence alignment"
            );
            ordered_calls += calls.len();
            assert!(
                matches!(
                    receipt.first_gap().map(|index| &receipt.evidence[index]),
                    Some(Evidence::Unmapped(_) | Evidence::Missing)
                ),
                "{id}: retain the explicit first unverified expected call"
            );
            let expected_broadcast = calls
                .iter()
                .position(|call| {
                    call.collaborator == "broadcaster" && call.method == "broadcast_event"
                })
                .with_context(|| format!("{id}: recorded broadcast"))?;
            let mut observed = receipt.observed.iter().enumerate().filter(|(_, call)| {
                call.provenance == Provenance::Native
                    && call.collaborator == "broadcaster"
                    && call.method == "broadcast_event"
                    && call.outcome == "ok"
            });
            if let (Some((index, _)), None) = (observed.next(), observed.next()) {
                assert_eq!(
                    receipt.evidence[expected_broadcast],
                    Evidence::Matched(index),
                    "{id}: ordered broadcaster evidence"
                );
                witnessed.push(id.to_owned());
            }
        }
    }
    assert!(
        seen.iter().map(String::as_str).eq(CASES.iter().copied()),
        "assigned cases must occur once in fixture order: {seen:?}"
    );
    assert_eq!(ordered_calls, 241);
    assert_eq!(
        witnessed, seen,
        "each lifecycle delivery must return through the native broadcaster port"
    );
    Ok(())
}
