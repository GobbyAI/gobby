//! The shared fake child driver, launched as a consumer launches its CLI (ruling 0cec43b0): a
//! per-case owner-only directory holds a link to the driver, which is both the provider and its
//! watchdog host. The driver plays the script `.fake-child-script` beside its `argv[0]` and
//! records each launch, numbered from 1, beside it in an owner-only file.
//!
//! `records` covers what a launch received and what its script plays. `bounds` covers the
//! scripts that would outlive a test without a stop (a hang, an ignored TERM, a grandchild,
//! unbounded output), each ended by the tree's stop.
//!
//! A recorded value is compared with `assert!` and fixed text, so no recorded argument,
//! variable or input reaches a failure message.

use std::ffi::OsString;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use super::adapter::fake::{Record, driver};
use super::adapter::owned::{ChildSpec, OwnedChild, OwnerLoss, StdioSpec, Watchdog};
use super::adapter::{EnvPolicy, ProviderEnvironment};
use super::one_shot::Reports;

#[path = "staged.rs"]
mod staged;

/// A synthetic secret the driver receives through its environment and must never print.
const SENTINEL_KEY: &str = "GOBBY_S13_FAKE_SENTINEL";
const SENTINEL: &str = "s13-fake-sentinel-7f3a";

/// One case: an owner-only directory holding the link `fake-cli` to the driver, and a separate
/// working directory, as a consumer's adapter makes its own.
struct Case {
    reports: Reports,
    link: PathBuf,
    cwd: PathBuf,
}

impl Case {
    fn new(script: &str) -> Self {
        let reports = Reports::new();
        let home = reports.path().join("cli");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&home)
            .expect("the case directory");
        let link = home.join("fake-cli");
        std::os::unix::fs::symlink(driver(), &link).expect("link the driver");
        std::fs::write(home.join(".fake-child-script"), script).expect("write the script");
        let cwd = reports.path().join("cwd");
        std::fs::create_dir(&cwd).expect("the working directory");
        Self { reports, link, cwd }
    }

    fn home(&self) -> &Path {
        self.link.parent().expect("the case directory")
    }

    /// The link launched from the case's working directory with `args`, only the sentinel in its
    /// environment, and the link as its watchdog host.
    fn spec<const N: usize>(&self, args: [OsString; N]) -> ChildSpec<'static> {
        let overlay: ProviderEnvironment =
            [(OsString::from(SENTINEL_KEY), OsString::from(SENTINEL))]
                .into_iter()
                .collect();
        ChildSpec::new(&self.link, &self.cwd).args(args).env(
            ProviderEnvironment::new(),
            EnvPolicy::Clear {
                allow: &[],
                overlay,
            },
        )
    }

    fn reap_tree(&self) -> OwnerLoss {
        OwnerLoss::ReapTree {
            watchdog: Watchdog::new(&self.link),
        }
    }

    /// The file holding launch `launch`'s record.
    fn record_file(&self, launch: usize) -> PathBuf {
        self.home().join(format!(".fake-child-record.{launch}"))
    }

    /// Asserts launch `launch` left a record readable by its owner only, and reads it.
    fn record(&self, launch: usize) -> Record {
        let metadata = std::fs::metadata(self.record_file(launch));
        assert!(metadata.is_ok(), "launch {launch} left no record");
        let mode = metadata.map_or(0, |metadata| metadata.mode() & 0o777);
        assert!(
            mode == 0o600,
            "launch {launch}'s record has mode {mode:o}, not 600"
        );
        Record::read(self.home(), launch).expect("a readable record")
    }
}

async fn read_all(mut stream: impl tokio::io::AsyncRead + Unpin) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    stream
        .read_to_end(&mut bytes)
        .await
        .expect("read a piped stream");
    bytes
}

fn holds(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|window| window == text.as_bytes())
}

mod records {
    use tokio::io::AsyncWriteExt;

    use super::*;

    #[tokio::test]
    async fn reply_json_correlates_one_synthetic_line() {
        let case = Case::new(
            "launch *\nreply-json {\"type\":\"reply\",\"request_id\":\"$request_id\",\"payload\":\"fixture\"}\nread-stdin\nexit 0\n",
        );
        let spec = case
            .spec([OsString::from("run")])
            .stdin(StdioSpec::Piped)
            .stdout(StdioSpec::Piped)
            .stderr(StdioSpec::Piped);
        let mut child = OwnedChild::spawn(spec, case.reap_tree())
            .await
            .expect("synthetic driver launch");
        let mut stdin = child.take_stdin().expect("piped stdin");
        let written = stdin
            .write_all(b"{\"request_id\":\"fixture-\\\"id\",\"payload\":\"hello\"}\nremaining synthetic input\n")
            .await;
        drop(stdin);
        let stdout = child.take_stdout().expect("piped stdout");
        let stderr = child.take_stderr().expect("piped stderr");
        let (out, err) = tokio::join!(read_all(stdout), read_all(stderr));
        let status = child.wait().await.expect("driver status");
        assert_eq!(status.code(), Some(0), "generic reply step should succeed");
        written.expect("write synthetic input");
        let reply = serde_json::from_slice::<serde_json::Value>(&out).expect("one JSON reply");
        assert_eq!(
            reply,
            serde_json::json!({"type":"reply","request_id":"fixture-\"id","payload":"fixture"})
        );
        assert_eq!(out.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert!(err.is_empty());
        let record = case.record(1);
        assert!(record.stdin.as_deref() == Some(b"remaining synthetic input\n"));
    }

    /// One launch records its arguments, working directory, environment and input, and plays its
    /// script: lines on each stream (the rest of the line verbatim, spaces kept), a file written
    /// in its working directory, the size of a file its arguments name, and its exit code.
    #[tokio::test]
    async fn a_launch_records_what_it_received_and_plays_its_script() {
        let case = Case::new(
            "launch *\nread-stdin\nstdout {\"type\": \"one\"}\nsleep 50\nstdout two\n\
             stderr warn  twice\nwrite reply.json {\"text\": \"done\"}\nsize 2\nexit 3\n",
        );
        let sized = case.reports.path().join("sized");
        std::fs::write(&sized, b"12345").expect("the sized file");
        let spec = case
            .spec([OsString::from("--print"), sized.clone().into_os_string()])
            .stdin(StdioSpec::Piped)
            .stdout(StdioSpec::Piped)
            .stderr(StdioSpec::Piped);
        let mut child = OwnedChild::spawn(spec, case.reap_tree())
            .await
            .unwrap_or_else(|error| panic!("the driver did not launch: {error}"));
        let mut stdin = child.take_stdin().expect("a piped stdin");
        let stdout = child.take_stdout().expect("a piped stdout");
        let stderr = child.take_stderr().expect("a piped stderr");
        stdin.write_all(b"the prompt").await.expect("write stdin");
        drop(stdin);
        let (out, err) = tokio::join!(read_all(stdout), read_all(stderr));
        let status = child.wait().await.expect("the driver's status");

        let record = case.record(1);
        assert!(
            !case.record_file(2).exists(),
            "one launch left a second record"
        );
        let argv = [
            case.link.clone().into_os_string(),
            OsString::from("--print"),
            sized.into_os_string(),
        ];
        assert!(
            record.argv == argv,
            "the recorded arguments differ from the launch's"
        );
        let cwd = std::fs::canonicalize(&case.cwd).expect("the working directory");
        assert!(
            std::fs::canonicalize(&record.cwd).is_ok_and(|recorded| recorded == cwd),
            "the recorded working directory differs from the launch's"
        );
        assert!(
            record
                .env
                .iter()
                .any(|(key, value)| key == SENTINEL_KEY && value == SENTINEL),
            "the recorded environment lacks the launch's variable"
        );
        assert!(
            record.stdin.as_deref() == Some(b"the prompt".as_slice()),
            "the recorded input differs from what was written"
        );
        assert!(
            record
                .cwd_files
                .as_ref()
                .is_some_and(|names| names.iter().any(|name| name == "reply.json")),
            "the recorded working directory lacks the file the script wrote"
        );
        assert!(
            std::fs::read(case.cwd.join("reply.json"))
                .is_ok_and(|text| text == b"{\"text\": \"done\"}"),
            "the written file does not hold the scripted text"
        );

        assert!(
            status.code() == Some(3),
            "the scripted exit code: {status:?}"
        );
        assert!(
            out == b"{\"type\": \"one\"}\ntwo\n5\n",
            "the scripted stdout"
        );
        assert!(err == b"warn  twice\n", "the scripted stderr");
        assert!(
            !holds(&out, SENTINEL) && !holds(&err, SENTINEL),
            "the driver printed a recorded value"
        );
    }

    /// Each launch of one link is numbered and plays its own section, so a test can fail the
    /// first launch and let a retry succeed; a launch whose script reads no input records none.
    #[tokio::test]
    async fn launches_are_numbered_and_play_their_own_section() {
        let case = Case::new("launch 1\nstderr transient\nexit 1\nlaunch 2\nstdout ok\nexit 0\n");
        let mut outputs = Vec::new();
        for _ in 0..2 {
            let spec = case
                .spec([OsString::from("run")])
                .stdin(StdioSpec::Piped)
                .stdout(StdioSpec::Piped)
                .stderr(StdioSpec::Piped);
            let mut child = OwnedChild::spawn(spec, case.reap_tree())
                .await
                .unwrap_or_else(|error| panic!("the driver did not launch: {error}"));
            let stdout = child.take_stdout().expect("a piped stdout");
            let stderr = child.take_stderr().expect("a piped stderr");
            let (out, err) = tokio::join!(read_all(stdout), read_all(stderr));
            let status = child.wait().await.expect("the driver's status");
            outputs.push((status.code(), out, err));
        }

        for launch in 1..=2 {
            let record = case.record(launch);
            assert!(
                record.argv.first() == Some(&case.link.clone().into_os_string()),
                "launch {launch}'s record is not the provider's"
            );
            assert!(
                record.stdin.is_none(),
                "launch {launch} recorded input it never read"
            );
        }
        assert!(
            !case.record_file(3).exists(),
            "two launches left a third record"
        );
        assert!(
            outputs[0] == (Some(1), Vec::new(), b"transient\n".to_vec()),
            "the first launch did not play its own section"
        );
        assert!(
            outputs[1] == (Some(0), b"ok\n".to_vec(), Vec::new()),
            "the second launch did not play its own section"
        );
    }
}

mod bounds {
    use std::os::unix::process::ExitStatusExt;
    use std::time::Duration;

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    use super::super::adapter::owned::StopLadder;
    use super::super::one_shot::{GONE_LIMIT, READY_LIMIT, REAP_BUDGET, alive, within};
    use super::*;

    /// A launch that ignores TERM, leaves a grandchild and hangs is recorded while it runs, and
    /// the tree's stop ends it with KILL and takes the grandchild with it.
    #[tokio::test]
    async fn a_hanging_launch_that_ignores_term_is_recorded_and_ends_with_its_tree() {
        let case = Case::new("launch *\nignore-term\ngrandchild\nstdout ready\nhang\n");
        let spec = case
            .spec([])
            .stdin(StdioSpec::Null)
            .stdout(StdioSpec::Piped);
        let mut child = OwnedChild::spawn(spec, case.reap_tree())
            .await
            .unwrap_or_else(|error| panic!("the driver did not launch: {error}"));
        let mut lines = BufReader::new(child.take_stdout().expect("a piped stdout")).lines();
        let ready = tokio::time::timeout(READY_LIMIT, lines.next_line()).await;
        assert!(
            matches!(&ready, Ok(Ok(Some(line))) if line == "ready"),
            "the driver never reported ready"
        );

        let record = case.record(1);
        let grandchild = record.grandchild.expect("the recorded grandchild");
        assert!(
            alive(grandchild),
            "the grandchild is not running before the stop"
        );
        assert!(
            record.cwd_files.is_none(),
            "a running launch recorded its exit"
        );

        let ladder = StopLadder::graceful(Duration::from_secs(1), REAP_BUDGET);
        child.stop(ladder).await.expect("the tree stops");
        let status = child.wait().await.expect("the driver's status");
        assert!(
            status.signal() == Some(libc::SIGKILL),
            "a driver ignoring TERM did not end by KILL: {status:?}"
        );
        assert!(
            within(GONE_LIMIT, || !alive(grandchild)),
            "the grandchild outlived its tree"
        );
    }

    /// A launch writing without end keeps writing while it is read, and the stop ends it.
    #[tokio::test]
    async fn unbounded_output_flows_until_the_stop() {
        let case = Case::new("launch *\nflood stderr\n");
        let spec = case
            .spec([])
            .stdin(StdioSpec::Null)
            .stdout(StdioSpec::Null)
            .stderr(StdioSpec::Piped);
        let mut child = OwnedChild::spawn(spec, case.reap_tree())
            .await
            .unwrap_or_else(|error| panic!("the driver did not launch: {error}"));
        let stderr = child.take_stderr().expect("a piped stderr");
        let mut taken = Vec::new();
        let mut limited = stderr.take(1 << 20);
        let read = limited.read_to_end(&mut taken);
        let read = tokio::time::timeout(READY_LIMIT, read).await;
        assert!(
            matches!(read, Ok(Ok(bytes)) if bytes == 1 << 20),
            "the driver stopped writing before a mebibyte"
        );
        case.record(1);
        child
            .stop(StopLadder::graceful(Duration::from_secs(1), REAP_BUDGET))
            .await
            .expect("the tree stops");
    }
}
