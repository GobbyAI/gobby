//! `gdaemon content-sync`: publishes the compiled-in content, then the user's own templates.
//!
//! The reports of the publishers carry only a server message or the pool's own error, and are
//! printed as they are. Every other failure here is a fixed text.

use std::collections::BTreeSet;
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::bootstrap::{is_loopback_host, postgres_database_url_from_bootstrap_file};
use gobby_core::daemon_url::daemon_url_at;
use gobby_core::local_token::read_daemon_auth_headers;
use gobby_core::pid_file::read_checked_daemon;
use gobby_core::postgres_pool::Pool;
use gobby_core::process_identity::table::listening_on;
use gobby_core::project::{find_project_root, read_project_id};
use gobby_skills::registry::Registry;
use gobby_templates::sync::mcp_templates::{
    McpTemplateScan, collect_yaml, sync_bundled_mcp_templates, sync_embedded_mcp_templates,
};
use gobby_templates::sync::pipelines::sync_embedded_pipelines;
use gobby_templates::sync::reinstall::{ReinstallKind, reinstall_embedded};
use gobby_templates::sync::rules::{
    RuleFile, RuleScan, sync_bundled_rules_with_extractor, sync_embedded_rules_with_extractor,
};
use gobby_templates::sync::startup::{
    sync_embedded_agents, sync_embedded_detection, sync_embedded_prompts,
};
use gobby_templates::sync::variables::{sync_embedded_variables, sync_user_variables};
use gobby_templates::{bundled_skill_files, in_source_tree};
use gobby_workflows::condition::regex_specs::cap_patterns;
use serde_json::json;
use uuid::Uuid;

use super::{Caller, managed_services};
use crate::hook_agent_prompts::bundled_max_content_size;
use crate::logging::raw_stderr;
use crate::mcp::registry::management::files::{self, Stored};
use crate::native_pools;

const USER_TAG: &str = "user";
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, clap::Args)]
pub struct Options {
    /// Reinstall without asking first.
    #[arg(long)]
    pub force: bool,
    /// Report on the content's integrity and publish nothing.
    #[arg(long)]
    pub verify_only: bool,
    /// With --verify-only, fail when the check fails.
    #[arg(long)]
    pub fail_on_verify: bool,
    /// Publish only this content type. Repeatable.
    #[arg(long = "type", value_enum, ignore_case = true)]
    pub types: Vec<ContentType>,
    /// Show the count of each kind.
    #[arg(long)]
    pub verbose: bool,
    /// Delete the bundled definitions of this domain and publish them again.
    #[arg(long, value_enum, ignore_case = true)]
    pub reinstall: Option<Reinstall>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ContentType {
    Agents,
    Prompts,
    Rules,
    Skills,
    Workflows,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Reinstall {
    Rules,
    Agents,
    Pipelines,
    Variables,
    All,
}

impl Reinstall {
    fn label(self) -> &'static str {
        self.kind().map_or("all", ReinstallKind::name)
    }

    /// The one kind, or nothing for all of them.
    fn kind(self) -> Option<ReinstallKind> {
        match self {
            Self::Rules => Some(ReinstallKind::Rules),
            Self::Agents => Some(ReinstallKind::Agents),
            Self::Pipelines => Some(ReinstallKind::Pipelines),
            Self::Variables => Some(ReinstallKind::Variables),
            Self::All => None,
        }
    }
}

/// The published counts per kind, and what went wrong.
#[derive(Default)]
struct Outcome {
    counts: Vec<(&'static str, usize)>,
    errors: Vec<String>,
    warnings: Vec<String>,
}

impl Outcome {
    fn add(&mut self, kind: &'static str, count: usize, errors: Vec<String>) {
        self.counts.push((kind, count));
        self.errors
            .extend(errors.into_iter().map(|error| format!("{kind}: {error}")));
    }

    fn warn(&mut self, kind: &str, warnings: Vec<String>) {
        self.warnings.extend(
            warnings
                .into_iter()
                .map(|warning| format!("{kind}: {warning}")),
        );
    }
}

pub fn run(options: Options, _caller: Caller) -> i32 {
    if options.verify_only {
        // The content is compiled into this binary, so there is nothing to compare it with.
        println!("No integrity check performed (dev mode or --force)");
        return 0;
    }
    sync(&options).unwrap_or_else(|reason| {
        raw_stderr(&format!("Database unavailable: {reason}"));
        1
    })
}

fn sync(options: &Options) -> Result<i32, String> {
    let home = gobby_core::gobby_home().map_err(|_| "the Gobby home cannot be found")?;
    let url = prepared_hub(&home)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "the runtime could not start")?;
    runtime.block_on(async {
        let pool = open_hub(&url).await?;
        let mut outcome = Outcome::default();
        if let Some(reinstall) = options.reinstall {
            if !options.force && !confirmed(reinstall.label()) {
                raw_stderr("Aborted!");
                return Ok(1);
            }
            println!("Syncing bundled content to database...");
            let deleted = replace(&pool, reinstall, &mut outcome).await;
            println!("Deleted {deleted} existing definitions");
        } else {
            println!("Syncing bundled content to database...");
            publish(&pool, &home, &options.types, &mut outcome).await;
            publish_user_templates(&pool, &home, &mut outcome).await;
        }
        Ok(report(&outcome, options.verbose))
    })
}

/// Applies the schema, unless a running daemon owns it, and returns the hub's address. The
/// step has a blocking client, so call it outside a runtime.
pub(super) fn prepared_hub(home: &Path) -> Result<String, String> {
    let url = database_url(home)?;
    managed_services::apply(url.clone(), &home.join("gobby.pid"), false)?;
    Ok(url)
}

/// Opens a hub that has a schema.
pub(super) async fn open_hub(url: &str) -> Result<Arc<Pool>, String> {
    let pool = native_pools::build_serve(url)
        .map(Arc::new)
        .map_err(|_| "the hub's database_url cannot be used")?;
    require_schema(&pool).await?;
    Ok(pool)
}

pub(super) fn database_url(home: &Path) -> Result<String, String> {
    if let Ok(url) = std::env::var("GOBBY_DATABASE_URL")
        && !url.trim().is_empty()
    {
        return Ok(url);
    }
    // The error could quote the file, which holds the password.
    postgres_database_url_from_bootstrap_file(&gobby_core::bootstrap::runtime_bootstrap_path(home))
        .map_err(|_| "bootstrap.yaml cannot be read")?
        .ok_or_else(|| "bootstrap.yaml has no database_url".into())
}

/// A running daemon owns the schema, so the schema step can leave an empty hub as it is.
async fn require_schema(pool: &Pool) -> Result<(), String> {
    let client = pool.get().await.map_err(|_| "the hub is unavailable")?;
    let ready = client
        .query_one("SELECT to_regclass('projects') IS NOT NULL", &[])
        .await
        .and_then(|row| row.try_get::<_, bool>(0))
        .map_err(|_| "the hub cannot be read")?;
    ready.then_some(()).ok_or_else(|| {
        "the hub has no schema, and a running daemon holds the right to create it".into()
    })
}

/// Asks until the answer is yes or no. An empty answer and the end of input are a no.
fn confirmed(label: &str) -> bool {
    loop {
        print!(
            "This will delete and reinstall only bundled {label} definitions. User and project \
             definitions will be preserved. Continue? [y/N]: "
        );
        let mut answer = String::new();
        if std::io::stdout().flush().is_err()
            || !matches!(std::io::stdin().lock().read_line(&mut answer), Ok(1..))
        {
            println!();
            return false;
        }
        match answer.trim().to_lowercase().as_str() {
            "y" | "yes" => return true,
            "" | "n" | "no" => return false,
            _ => println!("Error: invalid input"),
        }
    }
}

async fn replace(pool: &Pool, reinstall: Reinstall, outcome: &mut Outcome) -> u64 {
    let kinds = match reinstall.kind() {
        Some(kind) => BTreeSet::from([kind]),
        None => BTreeSet::from([
            ReinstallKind::Agents,
            ReinstallKind::Pipelines,
            ReinstallKind::Rules,
            ReinstallKind::Variables,
        ]),
    };
    let mut deleted = 0;
    for kind in kinds {
        let name = kind.name();
        match reinstall_embedded(pool, kind, cap_patterns).await {
            Ok(done) => {
                deleted += done.deleted;
                outcome.add(name, done.published, Vec::new());
                outcome.warn(name, done.warnings);
            }
            Err(error) => outcome
                .errors
                .push(format!("Failed to reinstall bundled {name}: {error}")),
        }
    }
    deleted
}

async fn publish(pool: &Arc<Pool>, home: &Path, types: &[ContentType], outcome: &mut Outcome) {
    let wanted = |kind| types.is_empty() || types.contains(&kind);
    let shared_root = shared_root(home);
    if wanted(ContentType::Skills) {
        publish_skills(pool, outcome).await;
    }
    if wanted(ContentType::Prompts) {
        let report = sync_embedded_prompts(pool, &shared_root).await;
        outcome.add("prompts", report.synced + report.updated, report.errors);
    }
    if wanted(ContentType::Agents) {
        let report = sync_embedded_agents(pool, cap_patterns).await;
        outcome.add("agents", report.synced + report.updated, report.errors);
    }
    if wanted(ContentType::Workflows) {
        let report = sync_embedded_pipelines(pool).await;
        outcome.add("pipelines", report.synced + report.updated, report.errors);
    }
    if wanted(ContentType::Rules) {
        let report = sync_embedded_rules_with_extractor(pool, cap_patterns).await;
        outcome.add("rules", report.synced + report.updated, report.errors);
        outcome.warn("rules", report.warnings);
    }
    if wanted(ContentType::Workflows) {
        let report = sync_embedded_variables(pool).await;
        outcome.add("variables", report.synced + report.updated, report.errors);
    }
    if types.is_empty() {
        match sync_embedded_detection(pool).await {
            Ok(report) => outcome.add(
                "detection_manifests",
                report.synced + report.updated,
                report.errors,
            ),
            Err(error) => outcome.add("detection_manifests", 0, vec![error]),
        }
        let report = sync_embedded_mcp_templates(pool, &shared_root).await;
        outcome.add(
            "mcp_templates",
            report.synced + report.updated,
            report.errors,
        );
    }
}

/// The same provenance that a daemon without a worker stores.
fn shared_root(home: &Path) -> PathBuf {
    home.join("embedded").join("shared")
}

async fn publish_skills(pool: &Arc<Pool>, outcome: &mut Outcome) {
    let Ok(limit) = bundled_max_content_size(pool).await else {
        outcome.add("skills", 0, vec!["the size limit cannot be read".into()]);
        return;
    };
    let registry = Registry::with_shared_pool(Arc::clone(pool), |_| {});
    match registry
        .reconcile_bundled_skills(bundled_skill_files(), Some(limit))
        .await
    {
        Ok(report) => {
            outcome.add("skills", report.synced + report.updated, Vec::new());
            outcome.warn("skills", report.warnings);
        }
        Err(error) => outcome.add("skills", 0, vec![error.to_string()]),
    }
}

/// Publishes the templates of the project folder and of the Gobby home. Their errors are
/// warnings: a mistake in a user's file does not fail the bundled content.
async fn publish_user_templates(pool: &Pool, home: &Path, outcome: &mut Outcome) {
    let Ok(folder) = std::env::current_dir() else {
        outcome.warn(
            "user_templates",
            vec!["the current folder is unknown".into()],
        );
        return;
    };
    if in_source_tree(&folder) {
        return;
    }
    let project_home = folder.join(".gobby");
    // An unanswered lookup must not publish a project's templates for every project.
    let Ok(project) = registered_project(pool, &folder, outcome).await else {
        outcome.warn("user_templates", vec!["the hub cannot be read".into()]);
        return;
    };
    let roots = |path: &str| [project_home.join(path), home.join(path)];
    let mut published = 0;

    let rules = roots("workflows/rules");
    if rules.iter().any(|root| root.exists()) {
        published += publish_user_rules(pool, &rules, project, outcome).await;
    }
    let report = sync_user_variables(pool, &roots("workflows/variables")).await;
    published += report.synced + report.updated;
    outcome.warn("user variables", report.errors);

    let templates = roots("mcp/templates");
    if templates.iter().any(|root| root.exists()) {
        let project = project.map(|project| project.to_string());
        let report = sync_bundled_mcp_templates(
            pool,
            McpTemplateScan {
                roots: &templates,
                tag: USER_TAG,
                project_id: project.as_deref(),
                project_root: Some(&templates[0]),
            },
        )
        .await;
        published += report.synced + report.updated;
        outcome.warn("user mcp_templates", report.errors);
        if report.orphaned_global > 0 {
            // A bundled template can take the freed name again.
            let report = sync_embedded_mcp_templates(pool, &shared_root(home)).await;
            published += report.synced + report.updated;
            outcome.warn("mcp_templates", report.errors);
        }
    }

    let servers = roots("mcp/servers");
    let report = files::publish(pool, &[(&servers[0], project), (&servers[1], None)]).await;
    published += report.synced + report.updated;
    outcome.warn("user mcp_servers", report.errors);
    refresh_daemon(home, &report.stored).await;

    if published > 0 {
        outcome.add("user_templates", published, Vec::new());
    }
}

/// The project of `folder`. Without a row in this hub its templates are published for every
/// project, because their rows refer to it.
async fn registered_project(
    pool: &Pool,
    folder: &Path,
    outcome: &mut Outcome,
) -> Result<Option<Uuid>, ()> {
    let Some(id) = find_project_root(folder)
        .and_then(|root| read_project_id(&root).ok())
        .and_then(|id| Uuid::parse_str(&id).ok())
    else {
        return Ok(None);
    };
    let client = pool.get().await.map_err(drop)?;
    let found = client
        .query_opt("SELECT 1 FROM projects WHERE id = $1", &[&id])
        .await
        .map_err(drop)?;
    if found.is_none() {
        outcome.warnings.push(format!(
            "Project {id} at {} is not registered; its .gobby templates sync as global",
            folder.display()
        ));
    }
    Ok(found.map(|_| id))
}

async fn publish_user_rules(
    pool: &Pool,
    roots: &[PathBuf; 2],
    project: Option<Uuid>,
    outcome: &mut Outcome,
) -> usize {
    let project = project.map(|project| project.to_string());
    let mut errors = Vec::new();
    let mut texts = Vec::new();
    for (root, project) in roots.iter().zip([project.as_deref(), None]) {
        if !root.exists() {
            continue;
        }
        let mut paths = Vec::new();
        if let Err(error) = collect_yaml(root, &mut paths) {
            errors.push(format!("Failed to read '{}': {error}", root.display()));
            continue;
        }
        paths.sort();
        for path in paths {
            match std::fs::read_to_string(&path) {
                Ok(text) => texts.push((root, path, text, project)),
                Err(error) => {
                    errors.push(format!("Failed to read '{}': {error}", path.display()));
                }
            }
        }
    }
    let files: Vec<_> = texts
        .iter()
        .map(|(root, path, text, project_id)| RuleFile {
            relative_path: path.strip_prefix(root).unwrap_or(path),
            text,
            project_id: *project_id,
        })
        .collect();
    let scan = RuleScan {
        files: &files,
        tag: USER_TAG,
        project_id: project.as_deref(),
        // An unread file must not look like a deleted one.
        authoritative: errors.is_empty(),
    };
    let report = sync_bundled_rules_with_extractor(pool, scan, cap_patterns).await;
    errors.extend(report.errors);
    outcome.warn("user rules", errors);
    outcome.warn("user rules", report.warnings);
    report.synced + report.updated
}

/// Whether the daemon that holds this home's lock is the only listener on `port`. The second read
/// proves that the listed PID still belongs to that daemon.
fn daemon_serves(home: &Path, port: u16) -> bool {
    let daemon = || read_checked_daemon(&home.join("gobby.pid")).ok().flatten();
    daemon().is_some_and(|before| {
        listening_on(port) == [before.pid] && daemon().is_some_and(|after| after == before)
    })
}

/// Tells a running daemon to reconnect each published server.
///
/// The operator key goes only to a proven receiver. Over HTTPS the certificate proves it. Over
/// plain HTTP it must be this home's own daemon, which is checked before the key is read and
/// again before each request, because another process can take the port meanwhile.
async fn refresh_daemon(home: &Path, stored: &[Stored]) {
    if stored.is_empty() {
        return;
    }
    let bootstrap = gobby_core::bootstrap::runtime_bootstrap_path(home);
    let Some(url) = daemon_url_at(&bootstrap)
        .ok()
        .and_then(|base| reqwest::Url::parse(&format!("{base}/api/mcp/refresh")).ok())
    else {
        println!("MCP live reconcile skipped: daemon client unavailable");
        return;
    };
    let plain_port = match url.scheme() {
        "https" => None,
        "http" if url.host_str().is_some_and(is_loopback_host) => Some(url.port().unwrap_or(80)),
        _ => {
            println!(
                "MCP live reconcile skipped: the configured daemon address is on another \
                 machine and does not use HTTPS"
            );
            return;
        }
    };
    let proven = || plain_port.is_none_or(|port| daemon_serves(home, port));
    if !proven() {
        println!("MCP live reconcile skipped: daemon not running");
        return;
    }
    let (Ok(headers), Ok(client)) = (
        read_daemon_auth_headers(&bootstrap),
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REFRESH_TIMEOUT)
            .build(),
    ) else {
        println!("MCP live reconcile skipped: daemon client unavailable");
        return;
    };
    for server in stored {
        let body = match server.project {
            Some(project) => json!({"server_id": server.id, "project_id": project}),
            None => json!({"server_id": server.id, "scope": "global"}),
        };
        let mut request = client
            .post(url.clone())
            .header("Content-Type", "application/json")
            .header("X-Gobby-CLI-Internal", "1");
        for (name, value) in &headers {
            request = request.header(*name, value);
        }
        if !proven() {
            println!("MCP live reconcile skipped: daemon not running");
            return;
        }
        match request.body(body.to_string()).send().await {
            Ok(response) if response.status().is_success() => {}
            Err(error) if error.is_connect() => {
                println!("MCP live reconcile skipped: daemon not running");
                return;
            }
            Ok(_) | Err(_) => {
                println!("MCP live reconcile skipped: daemon not reachable");
                return;
            }
        }
    }
}

fn report(outcome: &Outcome, verbose: bool) -> i32 {
    for warning in &outcome.warnings {
        raw_stderr(&format!("  Warning: {warning}"));
    }
    let total: usize = outcome.counts.iter().map(|(_, count)| count).sum();
    if total > 0 {
        println!("Synced {total} bundled items to database");
    } else {
        println!("No changes to sync");
    }
    if verbose {
        for (kind, count) in outcome.counts.iter().filter(|(_, count)| *count > 0) {
            println!("  {kind}: {count} items");
        }
    }
    if outcome.errors.is_empty() {
        return 0;
    }
    if outcome
        .errors
        .iter()
        .any(|error| error.contains("delivery disposition:"))
    {
        raw_stderr(&format!("Error: {}", outcome.errors.join("\n")));
    } else {
        for error in &outcome.errors {
            raw_stderr(&format!("  Warning: {error}"));
        }
    }
    1
}
