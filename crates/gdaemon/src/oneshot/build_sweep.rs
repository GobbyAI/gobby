//! Dormant operator command for sweeping Cargo output.

#[cfg(unix)]
mod cache;
#[cfg(unix)]
mod fs;
#[cfg(unix)]
mod hub;
#[cfg(unix)]
mod mounts;
#[cfg(unix)]
mod workspace;

use clap::Args;

use super::Caller;

const HELD: &str = "gdaemon build-sweep is not active yet. Use Python's build-sweep command.";

#[derive(Debug, Args)]
pub struct Options {
    #[arg(long)]
    pub apply: bool,
    #[arg(long)]
    pub json: bool,
}

pub fn run(_options: Options, caller: Caller) -> i32 {
    let reason = gobby_core::activation::refusal("build-sweep", caller.agent_token_present())
        .unwrap_or(HELD);
    crate::logging::raw_stderr(&format!("Error: {reason}"));
    1
}

/// The admitted implementation takes explicit inputs. The public command is still held.
#[cfg(unix)]
pub async fn run_admitted(
    options: Options,
    home: &std::path::Path,
    cwd: &std::path::Path,
    hub_url: &str,
) -> anyhow::Result<String> {
    let inputs = hub::read(home, cwd, hub_url).await?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    let now = (i64::try_from(now.as_secs())?, now.subsec_nanos());
    let mut findings = cache::sweep(&inputs.root, &inputs.checkouts, now, options.apply);
    if let Some(workspace) = inputs.workspace {
        findings.extend(workspace::sweep(&workspace, now, options.apply).await);
    }
    findings.extend(cache::legacy(home));
    if options.json {
        return Ok(format!("{}\n", render_json(&findings)?));
    }
    let mut text = String::new();
    use std::fmt::Write as _;
    for finding in findings {
        write!(
            text,
            "{:<13} {:>12} {}",
            finding.action, finding.size_bytes, finding.path
        )?;
        if let Some(session) = finding.session {
            let age = finding
                .age_seconds
                .flatten()
                .map_or_else(|| "unknown".into(), |age| format!("{age}s"));
            write!(text, "  session #{session} age {age}")?;
        }
        if !finding.detail.is_empty() {
            write!(text, "  {}", finding.detail)?;
        }
        text.push('\n');
        for file in finding.profile_files {
            writeln!(
                text,
                "  profile file {}",
                json_ascii(&serde_json::to_string(&file)?)
            )?;
        }
    }
    Ok(text)
}

#[cfg(unix)]
type Clock = (i64, u32);

#[cfg(unix)]
fn age(now: Clock, modified: Clock) -> i64 {
    now.0
        .saturating_sub(modified.0)
        .saturating_sub(i64::from(now.1 < modified.1))
        .max(0)
}

#[cfg(unix)]
#[derive(serde::Serialize)]
struct Finding {
    action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    age_seconds: Option<Option<i64>>,
    detail: String,
    path: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    profile_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<i64>,
    size_bytes: u64,
}

#[cfg(unix)]
impl Finding {
    fn new(
        path: &std::path::Path,
        action: &'static str,
        size_bytes: u64,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            action,
            age_seconds: None,
            detail: detail.into(),
            path: path.to_string_lossy().into_owned(),
            profile_files: Vec::new(),
            session: None,
            size_bytes,
        }
    }
}

#[cfg(unix)]
fn render_json(findings: &[Finding]) -> anyhow::Result<String> {
    use serde::Serialize as _;
    use serde_json::ser::{Formatter, Serializer};
    use std::io::{self, Write};

    struct Spaced;
    impl Formatter for Spaced {
        fn begin_array_value<W: Write + ?Sized>(
            &mut self,
            writer: &mut W,
            first: bool,
        ) -> io::Result<()> {
            if !first {
                writer.write_all(b", ")?;
            }
            Ok(())
        }
        fn begin_object_key<W: Write + ?Sized>(
            &mut self,
            writer: &mut W,
            first: bool,
        ) -> io::Result<()> {
            if !first {
                writer.write_all(b", ")?;
            }
            Ok(())
        }
        fn begin_object_value<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
            writer.write_all(b": ")
        }
    }
    let mut bytes = Vec::new();
    findings.serialize(&mut Serializer::with_formatter(&mut bytes, Spaced))?;
    Ok(json_ascii(&String::from_utf8(bytes)?))
}

#[cfg(unix)]
fn json_ascii(json: &str) -> String {
    use std::fmt::Write as _;
    let mut result = String::new();
    for unit in json.encode_utf16() {
        if unit < 0x7f {
            result.push(char::from(unit as u8));
        } else {
            write!(result, "\\u{unit:04x}").expect("writing to a String cannot fail");
        }
    }
    result
}
