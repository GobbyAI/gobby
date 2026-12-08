use std::ffi::OsString;
use std::io;
use std::os::windows::io::OwnedHandle;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{OneShot, attach_to_job, batch_command_line, command_line, environment_block};
use crate::child::run::{Capture, ChildError, ChildSpec, LeaderExit, RunSpec};
use crate::child::{EnvPolicy, ProviderEnvironment};

fn refuse(_job: &OwnedHandle, _process: &OwnedHandle) -> io::Result<()> {
    Err(io::Error::other("attachment refused"))
}

/// `cmd.exe /c` writing `marker` in `dir`, resolved through a PATH naming only System32.
fn marker_spec(dir: &Path) -> RunSpec<'static> {
    let root = std::env::var_os("SystemRoot").expect("SystemRoot");
    let mut base = ProviderEnvironment::new();
    base.insert(
        "PATH".into(),
        PathBuf::from(root).join("System32").into_os_string(),
    );
    let child = ChildSpec::new("cmd.exe", dir)
        .args(["/d", "/c", "echo ran>marker"])
        .env(
            base,
            EnvPolicy::Clear {
                allow: &["PATH"],
                overlay: ProviderEnvironment::new(),
            },
        );
    RunSpec {
        child,
        stdin: None,
        stdout: Capture::Uncapped,
        stderr: Capture::Uncapped,
        leader_exit: LeaderExit::AwaitEof,
    }
}

#[test]
fn windows_job_attachment_failure_never_runs_child() {
    let control = tempfile::tempdir().expect("control directory");
    let (tree, _streams) = OneShot::spawn_with(&marker_spec(control.path()), attach_to_job)
        .unwrap_or_else(|error| panic!("control launch failed: {error}"));
    assert!(tree.exit_waiter().wait(), "the control child never exited");
    assert!(
        control.path().join("marker").exists(),
        "control: a contained child did not run"
    );

    let refused = tempfile::tempdir().expect("refused directory");
    let outcome = OneShot::spawn_with(&marker_spec(refused.path()), refuse);
    assert!(
        matches!(outcome, Err(ChildError::ContainmentFailed)),
        "a failed job attachment did not refuse the launch"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !refused.path().join("marker").exists(),
        "the suspended root ran after its attachment failed"
    );
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

#[test]
fn command_line_quotes_by_the_c_runtime_rules() {
    let args: Vec<OsString> = [
        "plain",
        "",
        "a b",
        r#"say "hi""#,
        r"tail\",
        r#"back\"quote"#,
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    let line = command_line(Path::new(r"C:\Tools\app.exe"), &args).expect("valid line");
    let expected = wide(concat!(
        r#""C:\Tools\app.exe" plain "" "a b" "say \"hi\"" tail\ "back\\\"quote""#,
        "\0"
    ));
    assert_eq!(line, expected);
    assert_eq!(
        command_line(Path::new("app.exe"), &[OsString::from("nul\0byte")]),
        Err(ChildError::InvalidSpec)
    );
}

#[test]
fn batch_command_line_quotes_like_std_and_refuses_an_expandable_script() {
    let args: Vec<OsString> = ["plain", "", "a b", "100%", r#"say "hi""#, r"tail\"]
        .into_iter()
        .map(OsString::from)
        .collect();
    let script = Path::new(r"C:\Program Files (x86)\run & go.cmd");
    let line = batch_command_line(script, &args).expect("valid line");
    let expected = wide(concat!(
        r#"cmd.exe /e:ON /v:OFF /d /c ""C:\Program Files (x86)\run & go.cmd" plain "" "a b" "#,
        r#""100%%cd:~,%" "say ""hi""" "tail\\"""#,
        "\0"
    ));
    assert_eq!(line, expected);

    for refused in [
        r"C:\Tools\a%PATH%.cmd",
        r"C:\Tools\a!x!.cmd",
        "C:\\Tools\\a\tb.cmd",
        r#"C:\Tools\a"b.cmd"#,
        r"C:\Tools\",
        r"\\?\C:\Tools\a.cmd",
    ] {
        assert_eq!(
            batch_command_line(Path::new(refused), &[]),
            Err(ChildError::InvalidSpec),
            "{refused}"
        );
    }
    assert_eq!(
        batch_command_line(script, &[OsString::from("first\nsecond")]),
        Err(ChildError::InvalidSpec)
    );
}

#[test]
fn environment_block_is_sorted_without_case_and_double_terminated() {
    let mut env = ProviderEnvironment::new();
    env.insert("path".into(), "C:\\bin".into());
    env.insert("Alpha".into(), "1".into());
    env.insert("=C:".into(), "C:\\".into());
    let block = environment_block(&env).expect("valid block");
    assert_eq!(block, wide("=C:=C:\\\0Alpha=1\0path=C:\\bin\0\0"));
    assert_eq!(
        environment_block(&ProviderEnvironment::new()),
        Ok(vec![0, 0])
    );
    let mut bad = ProviderEnvironment::new();
    bad.insert("A=B".into(), "1".into());
    assert_eq!(environment_block(&bad), Err(ChildError::InvalidSpec));
}
