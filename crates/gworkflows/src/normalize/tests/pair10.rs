//! Checked apply cases and the pair 10 Python corpus.

#[cfg(unix)]
use super::normalize_pair6::{self, replay_pair6};
#[cfg(unix)]
use super::normalize_support::fixture::{self, Call};
#[cfg(unix)]
use super::pair6::metadata_json;
#[cfg(unix)]
use crate::event::SessionSource;
#[cfg(unix)]
use crate::normalize::git::rewrite;
use crate::normalize::git::{self, apply};
use crate::normalize::segments::SegmentKind;
use crate::seams::memory::ScriptedCheckout;
use crate::seams::{CheckoutReads, LocalCheckout, LocalProof, TestProofs};
use gobby_core::hook_ledger::EpochScope;
#[cfg(unix)]
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
#[cfg(unix)]
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use uuid::Uuid;

const PATCH: &str = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1 +1 @@\n-old\n+new\n";
#[cfg(unix)]
const DELIMITER: &str = "PATCH_LITERAL";

fn words(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

#[test]
fn validated_apply_never_reads_untrusted_paths() -> std::io::Result<()> {
    use apply::ApplyRewriteScope::{Denied, Granted};
    static READS: AtomicUsize = AtomicUsize::new(0);
    let temp = tempfile::tempdir()?;
    let root = fs::canonicalize(temp.path())?;
    let cwd = root.to_string_lossy();
    let local = LocalCheckout::with_test_proofs(TestProofs {
        _patch: |_, _| {
            READS.fetch_add(1, Ordering::SeqCst);
            LocalProof::Proven(PATCH.as_bytes().to_vec())
        },
        _uv: |_| LocalProof::Unproven,
    });
    let check = |origin,
                 root: Option<&Path>,
                 scope,
                 operands: &[&str],
                 arguments: &[&str],
                 git_cwd: Option<&str>| {
        READS.store(0, Ordering::SeqCst);
        let mut backend = ScriptedCheckout::default();
        let result = {
            let reads = CheckoutReads::new(origin, &cwd, &local, &mut backend);
            apply::validated_patch_text(
                &words(operands),
                &words(arguments),
                git_cwd,
                root,
                scope,
                &reads,
            )
        };
        (result, READS.load(Ordering::SeqCst), backend.is_complete())
    };
    let local_origin = EpochScope::Local;
    let remote = EpochScope::Remote(Uuid::from_u128(19));
    let patch = &["sample.patch"];
    for result in [
        check(remote, Some(&root), Granted, patch, patch, Some(&cwd)),
        check(local_origin, None, Granted, patch, patch, Some(&cwd)),
        check(local_origin, Some(&root), Denied, patch, patch, Some(&cwd)),
        check(local_origin, Some(&root), Granted, &[], &[], Some(&cwd)),
        check(
            local_origin,
            Some(&root),
            Granted,
            &["one.patch", "two.patch"],
            &["one.patch", "two.patch"],
            Some(&cwd),
        ),
        check(
            local_origin,
            Some(&root),
            Granted,
            patch,
            &["sample.patch", "--index"],
            Some(&cwd),
        ),
        check(local_origin, Some(&root), Granted, patch, patch, None),
        check(
            local_origin,
            Some(&root),
            Granted,
            patch,
            patch,
            Some("project"),
        ),
        check(
            local_origin,
            Some(&root),
            Granted,
            &["-"],
            &["-"],
            Some(&cwd),
        ),
        check(
            local_origin,
            Some(&root),
            Granted,
            &["~sample.patch"],
            &["~sample.patch"],
            Some(&cwd),
        ),
        check(
            local_origin,
            Some(&root),
            Granted,
            &["$PATCH"],
            &["$PATCH"],
            Some(&cwd),
        ),
    ] {
        assert_eq!(result, (None, 0, true));
    }
    assert_eq!(
        check(local_origin, Some(&root), Granted, patch, patch, Some(&cwd)),
        (Some((PATCH.to_owned(), root.join("sample.patch"))), 1, true),
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn validated_apply_rewrite_embeds_checked_bytes() -> std::io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = fs::canonicalize(temp.path())?;
    let patch = root.join("sample.patch");
    let body = format!("{PATCH}+literal $value\n");
    fs::write(&patch, &body)?;
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let cwd = root.to_string_lossy();
    let reads = CheckoutReads::new(EpochScope::Local, &cwd, &local, &mut backend);
    let checked = rewrite::read_validated_patch(&root, &patch, &reads);
    // Only the stored checked text belongs in the rewrite. A later ordinary edit is
    // deliberately different; no shell command is executed by this test.
    fs::write(&patch, PATCH)?;
    let command = words(&["git", "apply", "--index", "sample.patch"]);
    let rewritten = checked
        .as_deref()
        .and_then(|text| rewrite::build_apply_rewrite(&command, text, || DELIMITER.to_owned()));
    let collision =
        rewrite::build_apply_rewrite(&command, &format!("{DELIMITER}\n"), || DELIMITER.to_owned());
    assert_eq!(checked.as_deref(), Some(body.as_str()));
    assert_eq!(
        rewritten,
        Some(format!(
            "git apply --index - <<'{DELIMITER}'\n{body}{DELIMITER}\n"
        ))
    );
    assert_eq!(collision, None);
    Ok(())
}

#[test]
fn git_apply_options_preserve_inspection_and_cached_semantics() -> std::io::Result<()> {
    use apply::ApplyRewriteScope::{Denied, Granted};
    let temp = tempfile::tempdir()?;
    let root = fs::canonicalize(temp.path())?;
    fs::create_dir(root.join(".git"))?;
    let cwd = root.to_string_lossy();
    let local = LocalCheckout::with_test_proofs(TestProofs {
        _patch: |_, _| LocalProof::Proven(PATCH.as_bytes().to_vec()),
        _uv: |_| LocalProof::Unproven,
    });
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, &cwd, &local, &mut backend);
    let classify = |parts: &[&str], scope| {
        apply::classify_git_apply(&words(parts), false, Some(&cwd), Some(&root), scope, &reads)
    };
    let cached = classify(&["--cached", "sample.patch"], Granted);
    let plain = classify(&["sample.patch"], Granted);
    let denied = classify(&["--cached", "sample.patch"], Denied);
    let inspecting = classify(&["--check", "sample.patch"], Denied);
    let applying = classify(&["--check", "--apply", "sample.patch"], Denied);
    let hand: Vec<(Vec<String>, Value)> =
        serde_json::from_str(include_str!("pair10_hand.json")).expect("Python apply rows");
    assert_eq!(hand.len(), 8);
    let mut results = Vec::new();
    for (parts, expected) in hand {
        let observed = git::classify_git_mutation(&parts, Some(&cwd), Some(&root), Denied, &mut reads)
            .ok().flatten().map(|m| json!({"kind": m.kind.as_str(), "paths": m.paths, "write_paths": m.write_paths, "repo_mutation": m.repo_mutation, "extra": m.extra, "navigation_paths": m.navigation_paths}));
        results.push((parts, observed, expected));
    }
    assert!(
        results
            .iter()
            .all(|(_, actual, expected)| actual.as_ref() == Some(expected)),
        "{results:?}"
    );
    assert_eq!(inspecting.kind, SegmentKind::Execute);
    assert!(!inspecting.repo_mutation);
    for metadata in [denied, applying] {
        assert_eq!(metadata.kind, SegmentKind::Write);
        assert!(metadata.repo_mutation && metadata.paths.is_empty() && metadata.extra.is_none());
    }
    assert_eq!(cached.kind, SegmentKind::Execute);
    assert!(cached.repo_mutation && cached.paths.is_empty());
    assert_eq!(plain.kind, SegmentKind::Write);
    assert_eq!(plain.paths, [root.join("sample.txt").to_string_lossy()]);
    let checked = json!({"_validated_apply_text": PATCH, "canonical_read_file_paths": [root.join("sample.patch")]});
    assert_eq!(json!(cached.extra), checked);
    assert_eq!(json!(plain.extra), checked);
    assert_eq!(
        plain.navigation_paths,
        [root.join("sample.patch").to_string_lossy()]
    );
    Ok(())
}

#[test]
fn git_apply_patch_targets_use_python_splitlines() {
    let expected = Some(BTreeSet::from(["sample.txt".to_owned()]));
    for separator in ["\n", "\r", "\u{2028}"] {
        let text = ["--- a/sample.txt", "+++ b/sample.txt", ""].join(separator);
        assert_eq!(
            apply::patch_targets_from_text(&text),
            expected,
            "separator {separator:?}"
        );
    }
}

#[cfg(unix)]
fn arg<T: DeserializeOwned>(call: &Call, index: usize) -> Result<T, String> {
    let value = call
        .args
        .get(index)
        .ok_or_else(|| format!("missing argument {index}"))?;
    serde_json::from_value(value.clone()).map_err(|err| err.to_string())
}

#[cfg(unix)]
fn with_reads<T>(body: impl FnOnce(&CheckoutReads<'_, ScriptedCheckout>) -> T) -> T {
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let reads = CheckoutReads::new(EpochScope::Local, "/", &local, &mut backend);
    body(&reads)
}

#[cfg(unix)]
fn dispatch(entry: &str, call: &Call) -> Result<Value, String> {
    if !call.kwargs.is_empty() {
        return Err("unexpected apply keyword arguments".into());
    }
    let entry = entry
        .strip_prefix("gobby.hooks._normalization_")
        .ok_or("unknown apply entry")?;
    let expected_arity = match entry {
        "apply_rewrite.build_apply_rewrite" | "apply_rewrite.read_validated_patch" => 2,
        "git_apply.classify_git_apply" => 4,
        _ => 1,
    };
    if call.args.len() != expected_arity {
        return Err(format!("{entry}: expected {expected_arity} arguments"));
    }
    Ok(match entry {
        "apply_rewrite.applies_rewritten_input" => {
            let source = arg::<Option<String>>(call, 0)?;
            let source = source
                .as_deref()
                .map(|name| SessionSource::from_wire(name).ok_or("unknown source"))
                .transpose()?;
            json!(rewrite::applies_rewritten_input(source))
        }
        "apply_rewrite.build_apply_rewrite" => {
            let words: Vec<String> = arg(call, 0)?;
            let text: String = arg(call, 1)?;
            json!(rewrite::build_apply_rewrite(&words, &text, || "<token>".into()))
        }
        "apply_rewrite.read_validated_patch" => {
            let root: String = arg(call, 0)?;
            let patch: String = arg(call, 1)?;
            json!(with_reads(|reads| rewrite::read_validated_patch(
                Path::new(&root),
                Path::new(&patch),
                reads
            )))
        }
        "apply_rewrite.simple_apply_words" => {
            json!(rewrite::simple_apply_words(&arg::<String>(call, 0)?))
        }
        "git_apply.classify_git_apply" => {
            let arguments: Vec<String> = arg(call, 0)?;
            let unknown = arg::<Option<bool>>(call, 1)?.unwrap_or(false);
            let cwd: Option<String> = arg(call, 2)?;
            let root: Option<String> = arg(call, 3)?;
            let metadata = with_reads(|reads| {
                apply::classify_git_apply(
                    &arguments,
                    unknown,
                    cwd.as_deref(),
                    root.as_deref().map(Path::new),
                    apply::ApplyRewriteScope::Denied,
                    reads,
                )
            });
            metadata_json(&metadata)
        }
        "git_apply._git_apply_options" => {
            json!(apply::git_apply_options(&arg::<Vec<String>>(call, 0)?))
        }
        "git_apply._is_literal" => json!(apply::is_literal(&arg::<String>(call, 0)?)),
        "git_apply._may_become_option" => json!(apply::may_become_option(&arg::<String>(call, 0)?)),
        "git_apply._patch_targets_from_text" => {
            json!(apply::patch_targets_from_text(&arg::<String>(call, 0)?))
        }
        "git_apply._safe_path" => json!(apply::safe_path(&arg::<String>(call, 0)?)),
        "git_apply._same_sides" => json!(apply::same_sides(&arg::<String>(call, 0)?)),
        "git_apply._strip_prefix" => json!(apply::strip_prefix(&arg::<String>(call, 0)?)),
        other => return Err(format!("unrouted apply entry {other}")),
    })
}

#[cfg(unix)]
#[test]
fn git_apply_vectors_replay_equal() {
    let corpus = fixture::load();
    normalize_pair6::verify_pair6_inventory(&corpus);
    let mut ids = BTreeSet::new();
    let mut counts = BTreeMap::new();
    let mut differences = Vec::new();
    for vector in &corpus.vectors {
        let Some(name) = vector.entry.strip_prefix("gobby.hooks._normalization_") else {
            continue;
        };
        if !name.starts_with("git_apply.") && !name.starts_with("apply_rewrite.") {
            continue;
        }
        assert!(ids.insert(&vector.id), "duplicate apply row {}", vector.id);
        *counts.entry(name).or_insert(0) += 1;
        match replay_pair6(vector, &dispatch) {
            Ok(true) => {}
            Ok(false) => differences.push(format!("{}: result differs from Python", vector.id)),
            Err(error) => differences.push(format!("{}: {error}", vector.id)),
        }
    }
    assert_eq!(ids.len(), 25);
    assert_eq!(
        counts,
        BTreeMap::from([
            ("apply_rewrite.applies_rewritten_input", 2),
            ("apply_rewrite.build_apply_rewrite", 2),
            ("apply_rewrite.read_validated_patch", 3),
            ("apply_rewrite.simple_apply_words", 2),
            ("git_apply.classify_git_apply", 2),
            ("git_apply._git_apply_options", 2),
            ("git_apply._is_literal", 2),
            ("git_apply._may_become_option", 2),
            ("git_apply._patch_targets_from_text", 2),
            ("git_apply._safe_path", 2),
            ("git_apply._same_sides", 2),
            ("git_apply._strip_prefix", 2),
        ])
    );
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

#[test]
fn node_git_apply_makes_no_root_lookup() {
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let observed = {
        let mut reads = CheckoutReads::new(
            EpochScope::Remote(Uuid::from_u128(19)),
            "/project",
            &local,
            &mut backend,
        );
        git::classify_git_mutation(
            &words(&["git", "apply", "sample.patch"]),
            Some("/project"),
            None,
            apply::ApplyRewriteScope::Denied,
            &mut reads,
        )
    };
    let metadata = observed
        .expect("no backend read")
        .expect("git apply metadata");
    assert_eq!(metadata.kind, SegmentKind::Write);
    assert!(metadata.repo_mutation && metadata.paths.is_empty() && metadata.extra.is_none());
    assert!(backend.is_complete(), "{backend:?}");
}

#[test]
fn apply_rewrite_delimiter_is_fresh_lowercase_hex() {
    use crate::normalize::git::rewrite::new_delimiter;
    let delimiters: BTreeSet<String> = (0..16).map(|_| new_delimiter()).collect();
    // 64 random bits each: a repeat among 16 draws is a broken source, not chance.
    assert_eq!(delimiters.len(), 16);
    for delimiter in &delimiters {
        assert_eq!(delimiter.len(), 16, "{delimiter}");
        assert!(
            delimiter
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "{delimiter}"
        );
    }
}
