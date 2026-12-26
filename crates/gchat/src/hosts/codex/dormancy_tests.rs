use std::process::Command;

use super::*;

const MARKER_PATH: &str = "GOBBY_CODEX_TEST_DORMANCY_MARKER";

#[tokio::test]
async fn default_registry_and_empty_executable_refuse_without_launching_codex() {
    let Some(marker_path) = std::env::var_os(MARKER_PATH) else {
        let fixture = Fixture::new(":", None);
        let fake_codex = fixture.root.join("codex");
        fs::copy(fixture.root.join("codex-fixture"), fake_codex).unwrap();
        let path = std::env::join_paths([
            fixture.root.as_path(),
            std::path::Path::new("/usr/bin"),
            std::path::Path::new("/bin"),
        ])
        .unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let test = format!(
            "{module}::default_registry_and_empty_executable_refuse_without_launching_codex"
        );
        let child = Command::new(std::env::current_exe().unwrap())
            .env("PATH", path)
            .env(MARKER_PATH, fixture.root.join("codex.wire"))
            .args(["--exact", &test, "--nocapture"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(stdout.contains("1 passed"), "{stdout}");
        return;
    };

    let marker_path = PathBuf::from(marker_path);
    for use_default_registry in [true, false] {
        let mut fixture = Fixture::new(":", Some("thread-a"));
        let ports = fixture.output.ports.clone();
        let hosts = if use_default_registry {
            ChatHosts::new(ports.clone())
        } else {
            ChatHosts::with_providers(
                ports.clone(),
                HashMap::from([("codex", Arc::new(Host::default()) as Arc<dyn ProviderHost>)]),
            )
        };
        fixture.runtime = ChatRuntime::default()
            .with_turn_host(Arc::new(hosts))
            .with_lifecycle(ports);
        finished(fixture.turn()).await;
        assert!(!marker_path.exists(), "the PATH fixture was started");
        let frames = fixture.output.frames.lock().unwrap();
        assert_eq!(
            frames
                .iter()
                .filter(|frame| frame["type"] == "error")
                .count(),
            1
        );
        assert_eq!(*fixture.output.ports.acknowledgements.lock().unwrap(), 0);
    }
}
