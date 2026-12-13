use super::*;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::process::{ExitStatus, Stdio};

pub(super) const FIXTURE_EXIT_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) async fn wait_for_fixture_exit(
    child: &mut Child,
    deadline: Duration,
) -> io::Result<ExitStatus> {
    match timeout(deadline, child.wait()).await {
        Ok(status) => status,
        Err(_) => {
            kill_and_reap_fixture(child).await?;
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "fixture child did not exit before the deadline",
            ))
        }
    }
}

pub(super) async fn kill_and_reap_fixture(child: &mut Child) -> io::Result<()> {
    timeout(FIXTURE_EXIT_TIMEOUT, child.kill())
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "fixture child did not reap after kill",
            )
        })?
}

#[tokio::test]
async fn fixture_exit_deadline_reaps_the_waited_child() {
    let mut child = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn blocked fixture");
    // Keep the write end open independently of Child::wait, which closes stdin.
    let _stdin = child.stdin.take().expect("fixture stdin");
    let result = timeout(
        FIXTURE_EXIT_TIMEOUT,
        wait_for_fixture_exit(&mut child, Duration::ZERO),
    )
    .await;
    let reaped = child.id().is_none();
    if !reaped {
        kill_and_reap_fixture(&mut child)
            .await
            .expect("reap fixture after the watchdog");
    }

    let error_kind = result.ok().and_then(Result::err).map(|error| error.kind());
    assert_eq!(error_kind, Some(io::ErrorKind::TimedOut));
    assert!(
        reaped,
        "the deadline wait reaps its fixture before returning"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn host_command_inherits_home_and_path() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().expect("host fixture");
    let binary_path = root.path().join("gterm-fixture");
    std::fs::write(
        &binary_path,
        "#!/bin/sh\nprintf '%s\\n%s\\n' \"$HOME\" \"$PATH\"\n",
    )
    .expect("write host fixture");
    std::fs::set_permissions(&binary_path, std::fs::Permissions::from_mode(0o700))
        .expect("executable host fixture");
    let options = HostOptions {
        binary_path,
        socket_dir: root.path().join("sockets"),
        ..HostOptions::default()
    };
    let stdout_path = root.path().join("stdout");
    let mut child = host_command(
        &options,
        std::fs::File::create(&stdout_path).expect("stdout"),
        tempfile::tempfile().expect("stderr"),
    )
    .kill_on_drop(true)
    .spawn()
    .expect("spawn host fixture");
    let status = wait_for_fixture_exit(&mut child, FIXTURE_EXIT_TIMEOUT)
        .await
        .expect("wait for host fixture");

    assert!(status.success());
    assert_eq!(
        std::fs::read_to_string(stdout_path).expect("host environment"),
        format!(
            "{}\n{}\n",
            std::env::var("HOME").expect("test HOME"),
            std::env::var("PATH").expect("test PATH"),
        )
    );
}

#[test]
fn host_command_keeps_the_daemon_environment() {
    let root = tempfile::tempdir().expect("host fixture");
    for with_home in [false, true] {
        let options = HostOptions {
            socket_dir: root.path().join("sockets"),
            binary_path: root.path().join("gterm-fixture"),
            gobby_home: with_home.then(|| root.path().join("home")),
            spawn_args: vec!["fixture-extra".to_owned()],
            ..HostOptions::default()
        };
        let command = host_command(
            &options,
            tempfile::tempfile().expect("stdout"),
            tempfile::tempfile().expect("stderr"),
        );
        let environment: BTreeMap<_, _> = command
            .as_std()
            .get_envs()
            .map(|(key, value)| (key.to_owned(), value.map(|value| value.to_owned())))
            .collect();
        let mut expected = BTreeMap::from([(
            OsString::from("GTERM_LOG_FILE"),
            Some(
                options
                    .socket_dir
                    .join("logs")
                    .join("gterm.log")
                    .into_os_string(),
            ),
        )]);
        expected.insert(OsString::from("GOBBY_PANE_ID"), None);
        expected.insert(OsString::from("GOBBY_PANE_REF"), None);
        if let Some(home) = &options.gobby_home {
            expected.insert(
                OsString::from("GOBBY_HOME"),
                Some(home.as_os_str().to_owned()),
            );
        }
        assert_eq!(
            environment, expected,
            "host configuration is added and the launching seat's identity is removed"
        );
        assert_eq!(
            command.as_std().get_program(),
            options.binary_path.as_os_str()
        );
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                OsString::from("host"),
                OsString::from("--socket-dir"),
                options.socket_dir.as_os_str().to_owned(),
                OsString::from("fixture-extra"),
            ]
        );
    }
}
