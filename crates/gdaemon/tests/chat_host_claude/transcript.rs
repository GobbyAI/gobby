//! Which transcript paths the port stores.
use std::os::unix::fs::symlink;

use gobby_chat::hosts::claude::ports::ClaudePort;
use gobby_daemon::chat_hosts::claude::TRANSCRIPT_REFUSED;

use super::*;

const PROVIDER_SESSION: &str = "33333333-0000-4000-8000-000000000001";
const FILE: &str = "33333333-0000-4000-8000-000000000001.jsonl";

impl Hub {
    /// The allowed folder, under the home that the CLI gets.
    fn projects(&self) -> PathBuf {
        self.folder().join("home/.claude/projects")
    }

    async fn report(&self, path: &Path) -> Result<(), String> {
        self.port
            .transcript(&self.target, PROVIDER_SESSION, path)
            .await
    }

    async fn transcript(&self, target: &TurnIdentity) -> Result<Option<String>> {
        let session: Uuid = target.session_id.parse()?;
        let row = self
            .pool()
            .get()
            .await?
            .query_one(
                "SELECT transcript_path FROM sessions WHERE id = $1",
                &[&session],
            )
            .await?;
        Ok(row.get(0))
    }

    async fn refuses(&self, path: &Path) -> Result<()> {
        let error = self.report(path).await.err();
        assert_eq!(error.as_deref(), Some(TRANSCRIPT_REFUSED), "{path:?}");
        assert_eq!(self.transcript(&self.target).await?, None, "{path:?}");
        Ok(())
    }

    async fn accepts(&self, path: &Path) -> Result<()> {
        self.report(path).await.map_err(anyhow::Error::msg)?;
        let stored = self.transcript(&self.target).await?;
        assert_eq!(stored.as_deref(), path.to_str());
        Ok(())
    }
}

#[tokio::test]
async fn the_row_gets_the_path() -> Result<()> {
    let hub = Hub::open().await?;
    let path = hub.projects().join("workspace").join(FILE);
    fs::create_dir_all(path.parent().context("a folder")?)?;
    fs::write(&path, "")?;
    hub.accepts(&path).await?;
    assert_eq!(hub.transcript(&hub.other).await?, None);
    // The next hook names the same file.
    hub.accepts(&path).await
}

#[tokio::test]
async fn a_file_that_does_not_exist_yet_is_accepted() -> Result<()> {
    for folder_exists in [true, false] {
        let hub = Hub::open().await?;
        let path = hub.projects().join("workspace").join(FILE);
        fs::create_dir_all(hub.projects())?;
        if folder_exists {
            fs::create_dir(path.parent().context("a folder")?)?;
        }
        hub.accepts(&path).await?;
        assert!(!path.exists());
    }
    Ok(())
}

#[tokio::test]
async fn the_allowed_folder_follows_the_environment_of_the_cli() -> Result<()> {
    let mut hub = Hub::open().await?;
    let configured = hub.folder().join("configured");
    fs::create_dir_all(configured.join("projects"))?;
    fs::create_dir_all(hub.projects())?;
    let folder = configured.display().to_string();
    hub.port.ambient.insert("CLAUDE_CONFIG_DIR".into(), folder);
    hub.refuses(&hub.projects().join(FILE)).await?;
    hub.accepts(&configured.join("projects").join(FILE)).await
}

#[tokio::test]
async fn a_missing_allowed_folder_stores_nothing_until_it_exists() -> Result<()> {
    let hub = Hub::open().await?;
    let path = hub.projects().join("workspace").join(FILE);
    hub.refuses(&path).await?;
    fs::create_dir_all(hub.projects())?;
    hub.accepts(&path).await
}

#[tokio::test]
async fn paths_outside_the_folder_are_refused() -> Result<()> {
    let hub = Hub::open().await?;
    let projects = hub.projects();
    let foreign = hub.folder().join("foreign");
    fs::create_dir_all(projects.join("workspace"))?;
    fs::create_dir_all(&foreign)?;
    fs::write(foreign.join(FILE), "")?;
    symlink(&foreign, projects.join("linked"))?;
    fs::create_dir(projects.join("file-link"))?;
    symlink(foreign.join(FILE), projects.join("file-link").join(FILE))?;
    fs::create_dir(projects.join("dangling"))?;
    symlink(
        foreign.join("missing"),
        projects.join("dangling").join(FILE),
    )?;

    for path in [
        foreign.join(FILE),
        projects.join("workspace/../../..").join(FILE),
        projects.join("workspace/../workspace").join(FILE),
        projects.join("missing/../workspace").join(FILE),
        projects.join("linked").join(FILE),
        projects.join("linked/missing").join(FILE),
        projects.join("file-link").join(FILE),
        projects.join("dangling").join(FILE),
        projects.join("workspace/other.jsonl"),
        projects.join("workspace").join(PROVIDER_SESSION),
        projects.join("workspace").join(format!("x{FILE}")),
        projects.join("workspace"),
        PathBuf::from("workspace").join(FILE),
        PathBuf::new(),
    ] {
        hub.refuses(&path).await?;
    }
    hub.accepts(&projects.join("workspace").join(FILE)).await
}

#[tokio::test]
async fn a_provider_session_that_is_no_uuid_is_refused() -> Result<()> {
    let hub = Hub::open().await?;
    fs::create_dir_all(hub.projects())?;
    for session in ["", "session", "..", "a/b"] {
        let path = hub.projects().join(format!("{session}.jsonl"));
        let report = hub.port.transcript(&hub.target, session, &path).await;
        assert_eq!(report.err().as_deref(), Some(TRANSCRIPT_REFUSED));
        assert_eq!(hub.transcript(&hub.target).await?, None);
    }
    Ok(())
}

#[tokio::test]
async fn a_foreign_row_is_unchanged() -> Result<()> {
    let mut hub = Hub::open().await?;
    fs::create_dir_all(hub.projects())?;
    let path = hub.projects().join(FILE);
    let foreign = TurnIdentity {
        conversation_id: hub.target.conversation_id.clone(),
        project_id: hub.other.project_id.clone(),
        session_id: hub.target.session_id.clone(),
    };
    let report = hub.port.transcript(&foreign, PROVIDER_SESSION, &path).await;
    assert_eq!(report.err().as_deref(), Some(TRANSCRIPT_REFUSED));
    assert_eq!(hub.transcript(&hub.target).await?, None);

    let machine = std::mem::replace(&mut hub.port.machine_id, Uuid::new_v4());
    hub.refuses(&path).await?;
    hub.port.machine_id = machine;
    hub.accepts(&path).await
}

#[tokio::test]
async fn a_daemon_without_its_lease_stores_nothing() -> Result<()> {
    let mut hub = Hub::open().await?;
    fs::create_dir_all(hub.projects())?;
    let path = hub.projects().join(FILE);
    hub.lose_lease(2).await?;
    hub.refuses(&path).await?;
    // Never armed, so a write would not be fenced at all.
    hub.port.pool = pool(hub._database.url())?;
    hub.refuses(&path).await?;
    hub.take_lease(2).await?;
    hub.accepts(&path).await
}
