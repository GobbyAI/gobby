use super::{Result, Value, recorded_case, replay};

#[test]
fn pre_compact_corpus_targets_reach_the_native_rule_pass() -> Result<()> {
    let manifest: Value = serde_json::from_str(corpus_file!("manifest.json"))?;
    let handlers: Value = serde_json::from_str(corpus_file!("cases/handlers.json"))?;
    let failures: Value = serde_json::from_str(corpus_file!("cases/failures.json"))?;
    let cases = [
        (&handlers, "claude-pre-compact"),
        (&failures, "failing-memory-manager"),
        (&failures, "failing-attention-metadata-store"),
    ];

    let mut missed = Vec::new();
    for (corpus, id) in cases {
        let (owner, _, details) = replay(recorded_case(corpus, id)?, &manifest)?;
        if owner != "native rule driver" {
            missed.push(format!("{id}: {owner}: {details}"));
        }
    }

    assert!(missed.is_empty(), "{}", missed.join("\n"));
    Ok(())
}
