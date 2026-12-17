use super::*;

#[test]
fn replay_reports_native_collaborator_call_and_unmapped_python_accessor() -> Result<()> {
    let manifest: Value = serde_json::from_str(corpus_file!("manifest.json"))?;
    let corpus: Value = serde_json::from_str(corpus_file!("cases/handlers.json"))?;
    let case = corpus["cases"]
        .as_array()
        .context("recorded handler cases")?
        .iter()
        .find(|case| case["id"] == "claude-user-prompt-expansion")
        .context("recorded prompt expansion")?;
    let (_, _, details) = replay(case, &manifest, false)?;
    assert!(
        details.contains("native webhook_dispatcher.get_blocking_decision=ok"),
        "the recorded blocking check requires a native outcome witness: {details}"
    );
    assert!(
        details.contains("unmapped webhook_dispatcher.config"),
        "Python configuration access must remain visible without native call credit: {details}"
    );
    Ok(())
}
