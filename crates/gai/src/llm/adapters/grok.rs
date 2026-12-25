use std::ffi::OsString;
use std::path::Path;

use super::{GenerationError, Invocation, Output, model_arg};

const PROMPT_FILE: &str = "prompt.txt";

pub(super) fn prepare(cwd: &Path, model: Option<&str>, effort: Option<&str>) -> Invocation {
    let mut args = vec![OsString::from("--output-format"), OsString::from("plain")];
    model_arg(&mut args, model);
    if let Some(effort) = effort {
        args.extend(["--reasoning-effort".into(), effort.into()]);
    }
    args.extend([
        OsString::from("--prompt-file"),
        cwd.join(PROMPT_FILE).into_os_string(),
    ]);
    Invocation {
        args,
        stdin: None,
        stage: None,
        output: Output::Stdout,
    }
}

#[cfg(unix)]
pub(in crate::llm) fn write_prompt(cwd: &Path, prompt: &str) -> Result<(), GenerationError> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(cwd.join(PROMPT_FILE))
        .and_then(|mut file| file.write_all(prompt.as_bytes()))
        .map_err(|_| GenerationError::Failed("Could not write the private Grok prompt file".into()))
}

#[cfg(not(unix))]
pub(in crate::llm) fn write_prompt(_: &Path, _: &str) -> Result<(), GenerationError> {
    Err(GenerationError::Failed(
        "Private Grok prompt files are unavailable on this platform".into(),
    ))
}

#[cfg(all(test, not(unix)))]
mod tests {
    use super::*;

    #[test]
    fn refuses_before_writing_a_prompt_on_non_unix() {
        let cwd = tempfile::tempdir().expect("temporary directory");
        assert!(write_prompt(cwd.path(), "synthetic prompt").is_err());
        assert!(!cwd.path().join(PROMPT_FILE).exists());
    }
}
