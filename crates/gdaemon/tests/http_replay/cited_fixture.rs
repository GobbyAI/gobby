//! Self-replay of a corpus over an explicit waiver manifest file.
//!
//! A case that cites a waiver can be committed into the v3 corpus only together with its waiver
//! entry, and both land with the activation commit that flips the surface. Until then a cited cli
//! golden lives in the fixture corpus under `tests/contracts/fixtures/cli_cited` beside a fixture
//! waiver manifest of its own, and this module replays that pair. The cases load through
//! [`super::corpus::load_manifest`] and the waivers through [`WaiverManifest::parse`] of the
//! fixture file, never the embedded manifest.
//!
//! A self-replay answers an uncited case from its recording, and a cited case from the native
//! answer its citation asserts; the recorded `db_delta` and side effects stand in for the
//! observation either way. The Python replay pins the same rule in
//! `tests/contracts/test_corpus_cli_cited.py`.
//!
//! [`WaiverManifest::parse`]: gobby_daemon::front_door::waivers::WaiverManifest::parse

use std::path::{Path, PathBuf};

use gobby_daemon::front_door::waivers::WaiverManifest;

use super::{
    DriverError, Replay, Transports, classify, contracts_dir, corpus, expanded, observe,
    open_window,
};

/// The fixture directory holding the cited corpus and its waiver manifest.
pub(super) fn fixture_dir() -> PathBuf {
    contracts_dir().join("fixtures").join("cli_cited")
}

/// Each case's self-replay outcome, with its name, in manifest order. A corpus that does not load
/// is a corpus error, and a waiver manifest that does not parse, an unknown waiver or a waiver for
/// another surface is a waiver error.
pub(super) async fn self_replay_corpus(
    manifest: &Path,
    waivers: &Path,
) -> Result<Vec<(String, Replay)>, DriverError> {
    let cases = corpus::load_manifest(manifest).map_err(DriverError::Corpus)?;
    let text = std::fs::read_to_string(waivers).map_err(DriverError::Io)?;
    let waivers =
        WaiverManifest::parse(&text).map_err(|error| DriverError::Waiver(format!("{error:#}")))?;
    let home = tempfile::tempdir().map_err(DriverError::Io)?;
    let window = open_window();
    let mut replayed = Vec::with_capacity(cases.len());
    for case in &cases {
        let mut observed = observe(case, home.path(), &window, &Transports::recorded()).await?;
        if let (Some(_), Some(native)) = (&case.waiver, &case.native_response) {
            observed.response = expanded(native.clone(), &window);
        }
        let replay = classify(case, &waivers, &observed, &window)?;
        replayed.push((case.name.clone(), replay));
    }
    Ok(replayed)
}
