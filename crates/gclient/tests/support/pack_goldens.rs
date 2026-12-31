//! Names of the pack and unpack cases owned by each native test target.

use std::fs;
use std::path::Path;

pub const CLIENT_REFUSALS: [&str; 2] = [
    "cli_v1a_pack_unknown_option",
    "cli_v1a_unpack_missing_archive",
];

pub const ONE_SHOT_CASES: [&str; 5] = [
    "cli_v1a_pack_archive",
    "cli_v1a_pack_dry_run",
    "cli_v1a_unpack_dry_run",
    "cli_v1a_unpack_no_postgres",
    "cli_v1a_unpack_without_manifest",
];

pub fn assert_all_cases_assigned(manifest_dir: &Path) -> anyhow::Result<()> {
    let mut actual = Vec::new();
    for entry in fs::read_dir(manifest_dir.join("../../tests/contracts/v3"))? {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(stem) = filename
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
        else {
            continue;
        };
        if stem.starts_with("cli_v1a_pack_") || stem.starts_with("cli_v1a_unpack_") {
            actual.push(stem.to_owned());
        }
    }
    actual.sort_unstable();
    let mut assigned = CLIENT_REFUSALS
        .into_iter()
        .chain(ONE_SHOT_CASES)
        .collect::<Vec<_>>();
    assigned.sort_unstable();
    assert_eq!(
        actual, assigned,
        "each pack/unpack corpus case needs one test owner"
    );
    Ok(())
}
