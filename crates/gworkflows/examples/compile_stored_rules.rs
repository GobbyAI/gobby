//! Read the enabled stored-rule census from the hub named by `DATABASE_URL`.
//! On a refused row, `still_blocks: false` means it has no retained block gate.
//! A template refusal can retain the block with fallback text.

use std::io::Write;
use std::process::ExitCode;

use gobby_workflows::engine::compiled::census_stored_rules;
use serde_json::json;

pub fn run(url: Option<&str>, output: &mut impl Write, errors: &mut impl Write) -> ExitCode {
    let Some(url) = url else {
        let _ = writeln!(errors, "DATABASE_URL is required");
        return ExitCode::from(2);
    };
    let Ok(rows) = census_stored_rules(url) else {
        let _ = writeln!(errors, "Could not read the stored-rule census");
        return ExitCode::from(2);
    };
    let total = rows.len();
    let refused = rows
        .iter()
        .filter(|row| row.refusal_class.is_some())
        .count();
    let summary = json!({"total": total, "compiled": total - refused, "refused": refused});
    let write = || -> std::io::Result<()> {
        for row in rows {
            serde_json::to_writer(&mut *output, &row)?;
            writeln!(output)?;
        }
        serde_json::to_writer(&mut *output, &summary)?;
        writeln!(output)?;
        output.flush()
    };
    if write().is_err() {
        let _ = writeln!(errors, "Could not write the stored-rule census");
        return ExitCode::from(2);
    }
    ExitCode::from(u8::from(refused > 0))
}

#[cfg(not(test))]
fn main() -> ExitCode {
    let url = std::env::var("DATABASE_URL").ok();
    run(
        url.as_deref(),
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
    )
}
