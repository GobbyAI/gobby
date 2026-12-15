//! A restart with no worker alive ends the lifetime and re-executes gdaemon.
//!
//! The two process tests re-execute this test binary: `restart_role` is the child, which runs a
//! real childless lifetime and the real restart row.

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::process::ExitStatus;

use futures_util::future::BoxFuture;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::*;
use crate::admin_lifecycle::tests::support::context;
use crate::front_door::proxy::client_for;
use crate::lease::{ActiveDaemonLease, NamedLock};
use crate::lifecycle::reexec::{ReexecTarget, reexec_self};
use crate::serve::ServeExit;
use crate::startup::StartForm;
use crate::startup::gate::tests::hub::hub_case;
use crate::startup::gate::{GateError, StartGate};

/// Names the child's directory. Only this file reads it.
const ROLE_DIR: &str = "R6_REEXEC_ROLE_DIR";

/// The child test's name, as libtest's `--exact` takes it.
fn role_name() -> String {
    let (_, module) = module_path!().split_once("::").expect("a module path");
    format!("{module}::restart_role")
}

/// Every image the child ran as: its pid and its executable.
fn images(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("images"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Starts `exe` as the restart child in `dir`.
fn start_role(exe: &Path, dir: &Path) -> tokio::process::Child {
    tokio::process::Command::new(exe)
        .args([&role_name(), "--exact", "--nocapture"])
        .env(ROLE_DIR, dir)
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("the restart child starts")
}

async fn ended(child: &mut tokio::process::Child) -> ExitStatus {
    timeout(SPAWN_WAIT, child.wait())
        .await
        .expect("the restart child ends")
        .expect("the restart child is waited for")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_role() {
    let Some(dir) = std::env::var_os(ROLE_DIR).map(PathBuf::from) else {
        return;
    };
    let exe = std::env::current_exe().expect("the child's executable");
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("images"))
        .expect("the image log opens");
    writeln!(log, "{} {}", std::process::id(), exe.display()).expect("the image is logged");
    if images(&dir).len() > 1 {
        return;
    }
    let target = ReexecTarget::capture().expect("the child's target");
    std::fs::write(dir.join("captured"), "").expect("the capture is reported");
    assert!(
        wait_until(SPAWN_WAIT, || dir.join("go").exists()).await,
        "the parent lets the restart run"
    );
    let home = dir.join("home");
    std::fs::create_dir(&home).expect("the child's home");
    let mut supervisor = stop_supervisor(&home, &json!({})).without_child();
    let control = supervisor.stop_control();
    let mut front_state = state(
        peer(),
        context(
            &home,
            RunnerMode::Rust,
            Some(ports(Arc::new(Script::default()), control.clone())),
        ),
    );
    front_state.client = client_for(StartForm::NoWorker);
    let door = native_door(front_state, FAMILIES);
    let life = Lifetime::new();
    let (exit, reply) = life
        .run(&mut supervisor, async {
            let reply = door
                .handle(
                    request(RESTART_PATH)
                        .header(AUTHORIZATION, format!("Bearer {}", key()))
                        .body(Body::empty())
                        .expect("the restart request"),
                    peer(),
                    false,
                )
                .await;
            let status = reply.status();
            let body = to_bytes(reply.into_body(), usize::MAX).await;
            life.wait(SPAWN_WAIT, || life.exited()).await;
            (status, body)
        })
        .await;
    assert_eq!(reply.0, StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&reply.1.expect("the reply's body")).expect("a JSON reply");
    assert_eq!(body["status"], "restarting");
    assert_eq!(body.get("backend_pid"), Some(&Value::Null));
    assert_eq!(exit.expect("a clean end"), SupervisorExit::Stopped);
    drop(supervisor);
    if ServeExit::of(Some(&control), false) == ServeExit::ReExec {
        panic!("the re-exec returned: {:#}", reexec_self(&target));
    }
}

#[tokio::test]
async fn no_worker_restart_reexecs_with_null_backend_pid() {
    let dir = tempfile::tempdir().expect("the child's directory");
    std::fs::write(dir.path().join("go"), "").expect("the child may run");
    let exe = std::env::current_exe().expect("the test binary");
    let mut child = start_role(&exe, dir.path());
    let pid = child.id().expect("the child's pid");
    let status = ended(&mut child).await;
    assert!(status.success(), "the restart child failed: {status}");
    let image = format!("{pid} {}", exe.display());
    assert_eq!(
        images(dir.path()),
        [image.clone(), image],
        "the restart ran the same binary again under the same pid"
    );
}

#[tokio::test]
async fn reexec_uses_path_captured_at_start() {
    let dir = tempfile::tempdir().expect("the child's directory");
    let installed = dir.path().join("installed");
    std::fs::copy(
        std::env::current_exe().expect("the test binary"),
        &installed,
    )
    .expect("the installed copy");
    let mut child = start_role(&installed, dir.path());
    let pid = child.id().expect("the child's pid");
    assert!(
        wait_until(SPAWN_WAIT, || dir.path().join("captured").exists()).await,
        "the child captured its target"
    );
    // A promotion: a new inode renamed over the installed name.
    let staged = dir.path().join("staged");
    let ran = dir.path().join("ran");
    std::fs::write(
        &staged,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$$\" \"$@\" > '{}'\n",
            ran.display()
        ),
    )
    .expect("the promoted file");
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
        .expect("the promoted file is executable");
    std::fs::rename(&staged, &installed).expect("the promotion");
    std::fs::write(dir.path().join("go"), "").expect("the child may run");
    let status = ended(&mut child).await;
    assert!(status.success(), "the restart child failed: {status}");
    assert_eq!(
        std::fs::read_to_string(&ran).unwrap_or_default(),
        format!("{pid}\n{}\n--exact\n--nocapture\n", role_name()),
        "the re-exec ran the promoted file with the same pid and arguments"
    );
}

/// One childless lifetime ended by `request`, and how serve ends after it.
async fn childless_end(
    publish: Option<Arc<TestPublish>>,
    stop: StopRequest,
) -> (SupervisorExit, StopControl) {
    let home = tempfile::tempdir().expect("a temporary home");
    let mut supervisor = stop_supervisor(home.path(), &json!({})).without_child();
    if let Some(publish) = &publish {
        supervisor = supervisor.with_marker_publish(Arc::clone(publish) as _);
    }
    let control = supervisor.stop_control();
    let mut status = supervisor.subscribe();
    let life = Lifetime::new();
    let (exit, ()) = life
        .run(&mut supervisor, async {
            let held = status.wait_for(|status| matches!(status, BackendStatus::Stopped));
            let held = timeout(SPAWN_WAIT, held).await;
            assert!(held.is_ok_and(|seen| seen.is_ok()), "the lifetime holds");
            commit(&control, stop);
            life.wait(SPAWN_WAIT, || life.exited()).await;
        })
        .await;
    if let Some(publish) = publish {
        publish.release();
    }
    (exit.expect("the lifetime ends cleanly"), control)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn childless_restart_reexecs_and_keeps_its_terminal_drain() {
    for (terminals, expected) in [
        (false, SupervisorExit::Stopped),
        (true, SupervisorExit::StopTerminals),
    ] {
        let (exit, control) = childless_end(None, http_restart(terminals)).await;
        assert_eq!(
            (exit, ServeExit::of(Some(&control), false)),
            (expected, ServeExit::ReExec),
            "terminals {terminals}"
        );
        assert_eq!(
            ServeExit::of(Some(&control), true),
            ServeExit::Exit,
            "a signal after the restart still ends the process"
        );
    }
}

/// Passes at red: nothing re-executes yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_stop_does_not_reexec() {
    let (exit, control) = childless_end(None, http_stop()).await;
    assert_eq!(
        (exit, ServeExit::of(Some(&control), false)),
        (SupervisorExit::Stopped, ServeExit::Exit)
    );
    assert_eq!(ServeExit::of(None, false), ServeExit::Exit);
}

/// Passes at red: nothing re-executes yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_marker_restart_does_not_reexec() {
    let publish = TestPublish::new(Write::HoldLock);
    let (exit, control) = childless_end(Some(publish), http_restart(false)).await;
    assert_eq!(
        (exit, ServeExit::of(Some(&control), false)),
        (SupervisorExit::Stopped, ServeExit::Exit)
    );
}

/// A gate that reports its entry and never finishes.
#[derive(Default)]
struct HeldGate {
    entered: Notify,
}

impl StartGate for HeldGate {
    fn run<'a>(&'a self, _: &'a mut ActiveDaemonLease) -> BoxFuture<'a, Result<(), GateError>> {
        Box::pin(async {
            self.entered.notify_one();
            std::future::pending().await
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_at_the_startup_gate_reexecs() -> anyhow::Result<()> {
    hub_case(async |hub| {
        let mut lease = hub.lease()?;
        anyhow::ensure!(lease.try_acquire().await?, "the case acquires the lease");
        let home = tempfile::tempdir()?;
        let gate = Arc::new(HeldGate::default());
        let mut supervisor = stop_supervisor(home.path(), &json!({}))
            .without_child()
            .with_gate(gate.clone());
        supervisor.lease = Some(Arc::new(NamedLock::new(lease)));
        let control = supervisor.stop_control();
        let life = Lifetime::new();
        let (exit, ()) = life
            .run(&mut supervisor, async {
                let entered = timeout(SPAWN_WAIT, gate.entered.notified()).await;
                assert!(entered.is_ok(), "the gate runs");
                commit(&control, http_restart(false));
                life.wait(SPAWN_WAIT, || life.exited()).await;
            })
            .await;
        assert_eq!(
            (exit?, ServeExit::of(Some(&control), false)),
            (SupervisorExit::Stopped, ServeExit::ReExec)
        );
        Ok(())
    })
    .await
}
