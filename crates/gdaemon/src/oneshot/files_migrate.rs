//! Offline composition of the files-home migration engine.

use std::fmt::Write as _;

use gobby_projects::migration::MigrationReport;

pub(super) fn run() -> i32 {
    match migrate().and_then(|report| pretty_report(&report)) {
        Ok(report) => {
            println!("{report}");
            0
        }
        Err(error) => {
            crate::logging::raw_stderr(&format!("Error: {error}"));
            1
        }
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn migrate() -> anyhow::Result<MigrationReport> {
    use gobby_projects::migration::OfflineMigration;

    let home = gobby_core::gobby_home()?;
    Ok(OfflineMigration::prepare(&home)?.run()?)
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn migrate() -> anyhow::Result<MigrationReport> {
    anyhow::bail!("files migration requires descriptor-relative no-replace rename")
}

fn pretty_report(report: &MigrationReport) -> anyhow::Result<String> {
    let pretty = serde_json::to_string_pretty(&report.to_json())?;
    // After serialization, DEL and non-ASCII characters can only occur inside strings.
    // Escape them as Python's json.dumps(indent=2) does.
    let mut ascii = String::with_capacity(pretty.len());
    for character in pretty.chars() {
        if character < '\u{7f}' {
            ascii.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                write!(ascii, "\\u{unit:04x}")?;
            }
        }
    }
    Ok(ascii)
}
