//! Files migration entry points for the operator and cutover owners.

use std::fmt;
use std::path::Path;

use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
mod offline;
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub use offline::OfflineMigration;

/// The caller's held daemon maintenance singleton.
pub trait SingletonClaim: Sync {}

/// The files migrated, skipped, seeded, and reconciled.
#[derive(Debug)]
pub struct MigrationReport {
    pub status: String,
    pub published: Vec<String>,
    pub skipped: Vec<String>,
    pub seeded: Vec<String>,
    pub rewritten_attachments: usize,
    pub unrewritten_attachments: Vec<String>,
}

impl MigrationReport {
    /// The operator command's report envelope.
    pub fn to_json(&self) -> Value {
        json!({
            "status": self.status,
            "published": self.published,
            "skipped": self.skipped,
            "seeded": self.seeded,
            "rewritten_attachments": self.rewritten_attachments,
            "unrewritten_attachments": self.unrewritten_attachments,
        })
    }
}

/// A refusal or failure while migrating files.
#[derive(Debug, PartialEq, Eq)]
pub enum MigrationError {
    Refused {
        code: &'static str,
        detail: String,
    },
    Partial {
        cause: Box<Self>,
        published: Vec<String>,
    },
}

impl MigrationError {
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    pub(crate) fn refusal(code: &'static str, detail: impl fmt::Display) -> Self {
        Self::Refused {
            code,
            detail: detail.to_string(),
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Refused { code, .. } => code,
            Self::Partial { .. } => "partial",
        }
    }

    pub fn published(&self) -> &[String] {
        match self {
            Self::Refused { .. } => &[],
            Self::Partial { published, .. } => published,
        }
    }
}

impl fmt::Display for MigrationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { detail, .. } => formatter.write_str(detail),
            Self::Partial { cause, published } => {
                write!(
                    formatter,
                    "migration interrupted after publishing {published:?}: {cause}"
                )
            }
        }
    }
}

impl std::error::Error for MigrationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused { .. } => None,
            Self::Partial { cause, .. } => Some(cause),
        }
    }
}

/// Imports legacy owner files under the maintenance claim.
pub async fn migrate(
    home: &Path,
    claim: &dyn SingletonClaim,
    pool: Option<&Pool>,
) -> Result<MigrationReport, MigrationError> {
    run(home, claim, pool, true).await
}

/// Relocates the existing files-home attachment tree under the maintenance claim.
pub async fn relocate_attachments(
    home: &Path,
    claim: &dyn SingletonClaim,
    pool: &Pool,
) -> Result<MigrationReport, MigrationError> {
    run(home, claim, Some(pool), false).await
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
async fn run(
    _home: &Path,
    _claim: &dyn SingletonClaim,
    _pool: Option<&Pool>,
    _import: bool,
) -> Result<MigrationReport, MigrationError> {
    Err(MigrationError::Refused {
        code: "unsupported",
        detail: "files migration requires descriptor-relative no-replace rename".into(),
    })
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
use supported::run;

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
mod compatibility_tests;

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
mod supported {
    use std::collections::BTreeMap;
    use std::io;
    use std::path::{Path, PathBuf};

    use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
    use gobby_core::bootstrap::{DatastoreMode, FilesHomeError, read_files_home_view_at};
    use gobby_core::files_home::{Cancel, Durability, FilesHome, RelPath};
    use gobby_core::postgres_pool::{Pool, TransactionError};
    use gobby_core::project::PERSONAL_PROJECT_ID;
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::{MigrationError, MigrationReport, SingletonClaim};
    use crate::attachments::{ChatAttachmentMutation, safe_name};
    use crate::migration_publish::{Directory, Node, seed_file};

    type Result<T> = std::result::Result<T, MigrationError>;

    const PERSONAL: &str = "_personal";
    const ATTACHMENTS: &str = "attachments";
    const MARKER: &str = "_personal/.gobby/project.json";

    impl From<io::Error> for MigrationError {
        fn from(error: io::Error) -> Self {
            Self::refusal("io", error)
        }
    }

    impl From<rustix::io::Errno> for MigrationError {
        fn from(error: rustix::io::Errno) -> Self {
            io::Error::from(error).into()
        }
    }

    impl From<TransactionError> for MigrationError {
        fn from(error: TransactionError) -> Self {
            Self::refusal("database", error)
        }
    }

    #[derive(Default)]
    pub(super) struct Progress {
        report: MigrationReport,
        started: bool,
    }

    impl Default for MigrationReport {
        fn default() -> Self {
            Self {
                status: "success".into(),
                published: Vec::new(),
                skipped: Vec::new(),
                seeded: Vec::new(),
                rewritten_attachments: 0,
                unrewritten_attachments: Vec::new(),
            }
        }
    }

    pub(super) async fn run(
        home: &Path,
        _claim: &dyn SingletonClaim,
        pool: Option<&Pool>,
        import: bool,
    ) -> Result<MigrationReport> {
        let (home, destination) = filesystem(|| -> Result<_> {
            // GOBBY_HOME is operator-selected and may be an alias. Pin the
            // resolved root for both bootstrap and legacy source discovery.
            let home = if import && !home.as_os_str().is_empty() {
                home.canonicalize()?
            } else {
                home.to_path_buf()
            };
            let destination = local_root(&home)?;
            Ok((home, destination))
        })?;
        let mut progress = Progress::default();
        let result = match pool {
            Some(pool) => {
                pool.transaction(None, async |tx| -> Result<()> {
                    // Hold the same transaction-scoped lock as upload and delete.
                    // Filesystem work can outlast a server's idle/transaction limit.
                    tx.execute("SET LOCAL idle_in_transaction_session_timeout = 0", &[])
                        .await?;
                    tx.query(
                        "SELECT set_config('transaction_timeout', '0', true) \
                     WHERE current_setting('transaction_timeout', true) IS NOT NULL",
                        &[],
                    )
                    .await?;
                    tx.acquire_lock(&ChatAttachmentMutation).await?;
                    tx.execute("SET LOCAL statement_timeout = 0", &[]).await?;
                    tx.execute("SET LOCAL lock_timeout = 0", &[]).await?;
                    let rows = tx
                        .query(
                            "SELECT id, project_id, filename, local_path \
                     FROM chat_attachments ORDER BY id",
                            &[],
                        )
                        .await?;
                    let root = filesystem(|| apply(&home, &destination, import, &mut progress))?;
                    for row in rows {
                        let id: Uuid = row.try_get(0).map_err(TransactionError::from)?;
                        let project: Uuid = row.try_get(1).map_err(TransactionError::from)?;
                        let filename: &str = row.try_get(2).map_err(TransactionError::from)?;
                        let stored: &str = row.try_get(3).map_err(TransactionError::from)?;
                        let id_text = id.to_string();
                        let locator = format!(
                            "{ATTACHMENTS}/{project}/{}/{id}/{name}",
                            &id_text[..2],
                            name = safe_name(filename)
                        );
                        let file = filesystem(|| -> Result<Option<Node>> {
                            let Some(node) = root.at(&locator)? else {
                                return Ok(None);
                            };
                            if node.len().is_none() {
                                return Ok(None);
                            }
                            node.durable()?;
                            Ok(Some(node))
                        })?;
                        let Some(file) = file else {
                            progress.report.unrewritten_attachments.push(id_text);
                            continue;
                        };
                        if stored != locator {
                            progress.started = true;
                            rewrite(tx, id, project, &locator).await?;
                        }
                        filesystem(|| file.verify())?;
                        progress.report.rewritten_attachments += 1;
                    }
                    Ok(())
                })
                .await
            }
            None => filesystem(|| apply(&home, &destination, import, &mut progress)).map(|_| ()),
        };
        finish(progress, result)
    }

    pub(super) fn finish(progress: Progress, result: Result<()>) -> Result<MigrationReport> {
        match result {
            Ok(()) => Ok(progress.report),
            Err(error) if progress.started => Err(MigrationError::Partial {
                cause: Box::new(error),
                published: progress.report.published,
            }),
            Err(error) => Err(error),
        }
    }

    fn local_root(home: &Path) -> Result<PathBuf> {
        if home.as_os_str().is_empty() {
            return Err(MigrationError::refusal(
                "bootstrap",
                "the daemon home is unconfigured",
            ));
        }
        let view = read_files_home_view_at(&home.join("bootstrap.yaml")).map_err(|error| {
            // The shared bootstrap view currently represents an unset root as
            // Invalid, and other Invalid details can quote bootstrap secrets.
            match error {
                FilesHomeError::Invalid(detail)
                    if detail == "files_home is required for datastore_mode: local" =>
                {
                    MigrationError::refusal(
                        "missing_files_home",
                        "files_home is not configured on this daemon",
                    )
                }
                FilesHomeError::Invalid(detail)
                    if detail == "files_home must not be a filesystem root" =>
                {
                    MigrationError::refusal("root", detail)
                }
                _ => MigrationError::refusal("bootstrap", "bootstrap.yaml names no files owner"),
            }
        })?;
        match view.datastore_mode {
            DatastoreMode::Remote => Err(MigrationError::refusal(
                "remote_target",
                "files_home is not on this remote-mode daemon",
            )),
            DatastoreMode::Local => view.files_home.ok_or_else(|| {
                MigrationError::refusal(
                    "missing_files_home",
                    "files_home is not configured on this daemon",
                )
            }),
        }
    }

    async fn rewrite(
        tx: &gobby_core::postgres_pool::Transaction<'_>,
        id: Uuid,
        project: Uuid,
        locator: &str,
    ) -> Result<()> {
        let changed = tx
            .execute(
                "UPDATE chat_attachments SET local_path = $3 WHERE id = $1 AND project_id = $2",
                &[&id, &project, &locator],
            )
            .await?;
        if changed != 1 {
            return Err(MigrationError::refusal(
                "database",
                format_args!("attachment {id} disappeared"),
            ));
        }
        Ok(())
    }

    fn filesystem<T>(work: impl FnOnce() -> T) -> T {
        // The work completes before this future can be cancelled, keeping the
        // borrowed singleton and database transaction alive through every write.
        match tokio::runtime::Handle::try_current().map(|handle| handle.runtime_flavor()) {
            Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
            _ => work(),
        }
    }

    struct Pair {
        class: &'static str,
        source: Node,
        target: String,
        existing: Option<Node>,
        duplicate: bool,
    }

    fn pair(class: &'static str, source: Node, target: String) -> Pair {
        Pair {
            class,
            source,
            target,
            existing: None,
            duplicate: false,
        }
    }

    pub(super) fn apply(
        home: &Path,
        destination: &Path,
        import: bool,
        progress: &mut Progress,
    ) -> Result<Directory> {
        let home = import.then(|| Directory::open(home)).transpose()?;
        apply_held(home.as_ref(), destination, progress)
    }

    pub(super) fn apply_held(
        home: Option<&Directory>,
        destination: &Path,
        progress: &mut Progress,
    ) -> Result<Directory> {
        let root = Directory::open(destination)?;
        let mut pairs = if let Some(home) = home {
            discover_import(home, &root)?
        } else {
            let mut pairs = Vec::new();
            if let Some(personal) = root.directory(PERSONAL)?
                && let Some(old) = personal.directory(ATTACHMENTS)?
            {
                attachment_leaves(&old, ATTACHMENTS, &mut pairs)?;
            }
            pairs
        };
        preflight(&root, home.is_some(), &mut pairs)?;
        // FilesHome performs the shared owner/mode check. Holding it can create
        // its capture directory, so it follows the entire read-only preflight.
        let owner = FilesHome::hold(root.path())
            .map_err(|error| MigrationError::refusal("files_home", error))?;
        root.check()?;
        if let Some(home) = home {
            home.check()?;
        }
        for pair in pairs {
            let entry = format!("{}:{}", pair.class, pair.target);
            progress.started = true;
            if let Some(existing) = pair.existing {
                pair.source.retire_existing(&existing)?;
                progress.report.skipped.push(entry);
            } else if pair.duplicate {
                let existing = root
                    .at(&pair.target)?
                    .ok_or_else(|| root.refuse("changed", &pair.target))?;
                pair.source.retire_existing(&existing)?;
                progress.report.skipped.push(entry);
            } else {
                pair.source.publish(&root, &pair.target, || {
                    progress.report.published.push(entry)
                })?;
            }
        }
        if home.is_some() {
            progress.started = true;
            seed(&root, &owner, &mut progress.report.seeded)?;
        }
        Ok(root)
    }

    fn discover_import(home: &Directory, destination: &Directory) -> Result<Vec<Pair>> {
        let mut pairs = Vec::new();
        if let Some(personal) = home.directory("personal")? {
            for (name, class, target) in [
                ("USER.md", "profile", "USER.md"),
                (".gobby", "personal_marker", "_personal/.gobby"),
            ] {
                if let Some(source) = personal.node(name)? {
                    pairs.push(pair(class, source, target.into()));
                }
            }
            for name in personal.names()? {
                if matches!(name.as_str(), "USER.md" | ".gobby" | "wiki" | ATTACHMENTS)
                    || personal.staged(&name)?
                {
                    continue;
                }
                let source = personal
                    .node(&name)?
                    .ok_or_else(|| personal.refuse("changed", &name))?;
                pairs.push(pair("leftover", source, format!("{PERSONAL}/{name}")));
            }
            if let Some(old) = personal.legacy_attachments()? {
                refuse_source_overlap(&old, destination)?;
                attachment_leaves(&old, ATTACHMENTS, &mut pairs)?;
            }
        }
        if let Some(projects) = home.projects()? {
            for project in projects.names()? {
                if let Some(old) = projects.project_attachments(&project)? {
                    refuse_source_overlap(&old, destination)?;
                    attachment_leaves(&old, &format!("{ATTACHMENTS}/{project}"), &mut pairs)?;
                }
            }
        }
        Ok(pairs)
    }

    fn overlap_error() -> MigrationError {
        MigrationError::refusal(
            "overlap",
            "files_home overlaps a legacy personal or project-attachment source",
        )
    }

    fn refuse_source_overlap(source: &Directory, destination: &Directory) -> Result<()> {
        if source.overlaps(destination)? {
            return Err(overlap_error());
        }
        Ok(())
    }

    fn attachment_leaves(directory: &Directory, target: &str, pairs: &mut Vec<Pair>) -> Result<()> {
        for name in directory.names()? {
            if directory.staged(&name)? {
                continue;
            }
            let target = format!("{target}/{name}");
            if let Some(child) = directory.subdirectory(&name)? {
                attachment_leaves(&child, &target, pairs)?;
            } else {
                let source = directory
                    .node(&name)?
                    .ok_or_else(|| directory.refuse("changed", &name))?;
                pairs.push(pair("attachments", source, target));
            }
        }
        Ok(())
    }

    fn preflight(root: &Directory, import: bool, pairs: &mut [Pair]) -> Result<()> {
        if import {
            root.directory(PERSONAL)?;
            if root.entry_type("USER.md")? == Some(rustix::fs::FileType::Directory) {
                return Err(root.refuse("unrecognized", "USER.md"));
            }
        }
        if let Some(attachments) = root.directory(ATTACHMENTS)? {
            attachments.check_tree_kinds()?;
        }
        let mut targets = BTreeMap::<String, usize>::new();
        let mut attachment_targets = BTreeMap::<String, usize>::new();
        for index in 0..pairs.len() {
            let pair = &pairs[index];
            if import && pair.source.overlaps(root)? {
                return Err(overlap_error());
            }
            if (pair.class == "profile" && pair.source.len().is_none())
                || (pair.class == "personal_marker"
                    && (pair.source.len().is_some()
                        || pair.source.child_is_directory("project.json")))
            {
                return Err(root.refuse("special", &pair.target));
            }
            if pair.class == "attachments" {
                let previous = *attachment_targets
                    .entry(pair.target.to_lowercase())
                    .or_insert(index);
                if pairs[previous].target != pair.target {
                    return Err(MigrationError::refusal(
                        "collision",
                        format_args!(
                            "attachment destinations differ only by case: {} and {}",
                            pairs[previous].target, pair.target
                        ),
                    ));
                }
            }
            if let Some(previous) = targets.get(&pair.target) {
                if pair.source.aliases(&pairs[*previous].source) {
                    return Err(root.refuse("overlap", &pair.target));
                }
                if pair.class != "attachments" || !pair.source.same(&pairs[*previous].source)? {
                    return Err(root.refuse("collision", &pair.target));
                }
                pairs[index].duplicate = true;
            } else {
                targets.insert(pair.target.clone(), index);
            }
        }
        for target in targets.keys() {
            let mut path = Path::new(target);
            while let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                if parent
                    .to_str()
                    .is_some_and(|parent| targets.contains_key(parent))
                {
                    return Err(root.refuse("prefix", target));
                }
                path = parent;
            }
        }
        for pair in pairs.iter_mut() {
            pair.source.verify()?;
            if let Some(existing) = root.at(&pair.target)? {
                if pair.source.aliases(&existing) {
                    return Err(root.refuse("overlap", &pair.target));
                }
                if !pair.source.same(&existing)? {
                    return Err(root.refuse("divergent", &pair.target));
                }
                pair.existing = Some(existing);
            }
        }
        if import {
            for name in root.names()? {
                if !matches!(name.as_str(), "USER.md" | PERSONAL | ATTACHMENTS)
                    && !root.staged(&name)?
                {
                    return Err(MigrationError::refusal(
                        "unrecognized",
                        format_args!("unrecognized destination content: {name}"),
                    ));
                }
            }
            if root
                .at(MARKER)?
                .is_some_and(|marker| marker.len().is_none())
            {
                return Err(root.refuse("special", MARKER));
            }
        }
        Ok(())
    }

    fn seed(root: &Directory, owner: &FilesHome, seeded: &mut Vec<String>) -> Result<()> {
        if root.entry_type("USER.md")?.is_none() {
            seed_file(root, "USER.md", b"")?;
            seeded.push("USER.md".into());
        }
        let personal = root.ensure_path(PERSONAL)?;
        for child in ["notes", "reminders"] {
            if personal.entry_type(child)?.is_none() {
                personal.ensure_path(child)?;
                seeded.push(format!("{PERSONAL}/{child}"));
            }
        }
        if root.kind(ATTACHMENTS)?.is_none() {
            root.ensure_path(ATTACHMENTS)?;
            seeded.push(ATTACHMENTS.into());
        }
        personal.restrict()?;
        let prior = root.at(MARKER)?;
        let data = prior
            .as_ref()
            .map(Node::read)
            .transpose()?
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        let created = data
            .as_ref()
            .and_then(|marker| marker["created_at"].as_str())
            .filter(|date| is_iso_date(date));
        if let Some(data) = &data
            && data["id"] == PERSONAL_PROJECT_ID
            && data["name"] == PERSONAL
            && created.is_some()
        {
            return Ok(());
        }
        let now = Utc::now();
        let bytes = marker_bytes(created, now);
        if let Some(prior) = prior {
            prior.verify()?;
            let path = RelPath::new(MARKER)
                .map_err(|error| MigrationError::refusal("files_home", error))?;
            let result = owner
                .write_stream(&path, bytes.as_slice(), bytes.len() as u64, &Cancel::new())
                .map_err(|error| MigrationError::refusal("files_home", error))?;
            if result.durability != Durability::Complete {
                return Err(root.refuse("durability", MARKER));
            }
        } else {
            seed_file(root, MARKER, &bytes)?;
        }
        Ok(())
    }

    fn marker_bytes(created: Option<&str>, now: DateTime<Utc>) -> Vec<u8> {
        let format = if now.timestamp_subsec_micros() == 0 {
            SecondsFormat::Secs
        } else {
            SecondsFormat::Micros
        };
        let now = now.to_rfc3339_opts(format, false);
        // A struct-free serialization keeps Python's field ordering.
        let created = json!(created.unwrap_or(&now));
        format!(
            "{{\n  \"id\": \"{PERSONAL_PROJECT_ID}\",\n  \"name\": \"{PERSONAL}\",\n  \"created_at\": {created}\n}}\n"
        ).into_bytes()
    }

    fn is_iso_date(value: &str) -> bool {
        DateTime::parse_from_rfc3339(value).is_ok()
            || NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f").is_ok()
            || NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f").is_ok()
            || NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        struct FixtureClaim;
        impl SingletonClaim for FixtureClaim {}

        #[tokio::test]
        async fn case_only_attachment_paths_refuse_before_publishing() {
            use std::os::unix::fs::PermissionsExt;

            let home = tempfile::tempdir().unwrap();
            let files = tempfile::tempdir().unwrap();
            std::fs::set_permissions(files.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::write(
                home.path().join("bootstrap.yaml"),
                format!(
                    "datastore_mode: local\nfiles_home: {}\n",
                    json!(files.path())
                ),
            )
            .unwrap();
            let first = "attachments/project/ab/id/A.png";
            let second = "attachments/project/ab/id/a.png";
            let distinct = "attachments/project/ab/id/b.png";
            let personal = home.path().join("personal").join(first);
            let project = home.path().join("projects/project/attachments/ab/id/a.png");
            for (path, bytes) in [(&personal, b"personal"), (&project, b"projects")] {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, bytes).unwrap();
            }
            let profile = home.path().join("personal/USER.md");
            std::fs::write(&profile, b"profile").unwrap();
            assert!(!files.path().join("attachments").exists());

            let result = super::super::migrate(home.path(), &FixtureClaim, None).await;
            assert!(!files.path().join("attachments").exists());
            assert!(!files.path().join("USER.md").exists());
            assert_eq!(std::fs::read(&profile).unwrap(), b"profile");
            assert_eq!(std::fs::read(&personal).unwrap(), b"personal");
            assert_eq!(std::fs::read(&project).unwrap(), b"projects");
            let error = result.unwrap_err();
            assert_eq!(error.code(), "collision");
            assert!(error.to_string().contains(first));
            assert!(error.to_string().contains(second));

            std::fs::rename(&project, project.with_file_name("b.png")).unwrap();
            let report = super::super::migrate(home.path(), &FixtureClaim, None)
                .await
                .unwrap();
            assert_eq!(
                report.published,
                [
                    "profile:USER.md".into(),
                    format!("attachments:{first}"),
                    format!("attachments:{distinct}")
                ],
            );
            assert_eq!(
                std::fs::read(files.path().join(first)).unwrap(),
                b"personal"
            );
            assert_eq!(
                std::fs::read(files.path().join(distinct)).unwrap(),
                b"projects"
            );
        }

        #[tokio::test]
        async fn filesystem_on_current_thread() {
            let data = tempfile::tempdir().unwrap();
            let root = Directory::open(data.path()).unwrap();
            filesystem(|| seed_file(&root, "sample", b"current thread")).unwrap();
            assert_eq!(
                std::fs::read(data.path().join("sample")).unwrap(),
                b"current thread"
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn filesystem_on_multi_thread() {
            let data = tempfile::tempdir().unwrap();
            let root = Directory::open(data.path()).unwrap();
            filesystem(|| seed_file(&root, "sample", b"multi thread")).unwrap();
            assert_eq!(
                std::fs::read(data.path().join("sample")).unwrap(),
                b"multi thread"
            );
        }

        #[test]
        fn marker_matches_python_isoformat_and_json() {
            let instant = "2026-12-04T04:05:06.000120+00:00".parse().unwrap();
            assert_eq!(
                marker_bytes(None, instant),
                b"{\n  \"id\": \"00000000-0000-0000-0000-000000060887\",\n  \"name\": \"_personal\",\n  \"created_at\": \"2026-12-04T04:05:06.000120+00:00\"\n}\n"
            );
            let instant = "2026-12-04T04:05:06+00:00".parse().unwrap();
            assert_eq!(
                marker_bytes(None, instant),
                b"{\n  \"id\": \"00000000-0000-0000-0000-000000060887\",\n  \"name\": \"_personal\",\n  \"created_at\": \"2026-12-04T04:05:06+00:00\"\n}\n"
            );
        }
    }
}
