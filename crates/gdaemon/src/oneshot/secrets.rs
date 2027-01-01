use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::{Args, Subcommand};
use gobby_core::bootstrap::postgres_database_url_from_bootstrap_file;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::project::{GLOBAL_PROJECT_ID, parse_project_id};
use gobby_runtime::secret_write::normalize_secret_name;
use gobby_runtime::secrets::{KekPosture, SecretStore};
use gobby_runtime::{OfflineSecretDeletion, delete_offline_secret, save_offline_secret};
use uuid::Uuid;

use crate::logging::raw_stderr;

#[derive(Args, Debug)]
pub struct Options {
    #[arg(long, hide = true)]
    passphrase_stdin: bool,
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Args, Debug)]
struct ScopeOptions {
    #[arg(long)]
    global: bool,
    #[arg(long)]
    project: Option<String>,
}

#[derive(Subcommand, Debug)]
enum Operation {
    /// Store a secret.
    Set {
        name: String,
        #[arg(long)]
        stdin: bool,
        #[arg(long, hide = true)]
        prompted_stdin: bool,
        #[arg(long, default_value = "general", ignore_case = true,
            value_parser = ["general", "integration", "llm", "mcp_server", "memory"])]
        category: String,
        #[arg(short, long)]
        description: Option<String>,
        #[command(flatten)]
        scope: ScopeOptions,
    },
    /// List stored secret metadata.
    List {
        #[command(flatten)]
        scope: ScopeOptions,
    },
    /// Check whether a secret exists.
    Get {
        name: String,
        #[command(flatten)]
        scope: ScopeOptions,
    },
    /// Delete a secret by name.
    Delete {
        name: String,
        #[arg(short, long)]
        yes: bool,
        #[command(flatten)]
        scope: ScopeOptions,
    },
    /// Re-wrap the data encryption key.
    Rekey(RekeyOptions),
}

#[derive(Args, Debug)]
struct RekeyOptions {
    #[arg(long, default_value = "key-file", value_parser = ["key-file", "passphrase"])]
    posture: String,
    #[arg(long, hide = true, conflicts_with = "expect_posture")]
    current_posture: bool,
    #[arg(long, hide = true, required_unless_present = "current_posture",
        value_parser = ["uninitialized", "key-file", "passphrase"])]
    expect_posture: Option<String>,
}

struct Scope {
    project_id: Option<Uuid>,
    label: String,
}

impl Scope {
    fn global() -> Self {
        Self {
            project_id: None,
            label: "global".into(),
        }
    }
}

pub fn run(options: Options) -> i32 {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    match runtime
        .map_err(anyhow::Error::from)
        .and_then(|runtime| runtime.block_on(execute(options)))
    {
        Ok(exit) => exit,
        Err(_) => refuse("Error: Offline secret operation failed."),
    }
}

async fn execute(options: Options) -> Result<i32> {
    let scope_options = match &options.operation {
        Operation::Set { scope, .. }
        | Operation::List { scope }
        | Operation::Get { scope, .. }
        | Operation::Delete { scope, .. } => scope,
        Operation::Rekey(rekey) => {
            anyhow::ensure!(!options.passphrase_stdin, "unexpected set input flag");
            return run_rekey(rekey).await;
        }
    };
    let (passphrase, value) = if let Operation::Set {
        stdin,
        prompted_stdin,
        ..
    } = &options.operation
    {
        if !stdin && !prompted_stdin {
            return Ok(refuse("Error: Secret input requires --stdin."));
        }
        let passphrase = options
            .passphrase_stdin
            .then(|| read_passphrase(&mut io::stdin().lock()))
            .transpose()?;
        let mut value = String::new();
        io::stdin().read_to_string(&mut value)?;
        if *stdin {
            value.truncate(value.trim_end().len());
            let leading = value.len() - value.trim_start().len();
            drop(value.drain(..leading));
        }
        if value.trim().is_empty() {
            return Ok(refuse("Error: Secret value cannot be empty."));
        }
        writeln!(
            io::stdout(),
            "Received {} characters.",
            value.chars().count()
        )?;
        (passphrase, Some(value))
    } else {
        (None, None)
    };
    if scope_options.global && scope_options.project.is_some() {
        return Ok(refuse("Choose either --project or --global."));
    }
    let home = gobby_core::gobby_home()?;
    let pool = Arc::new(open_pool(&home)?);
    let Some(scope) = resolve_scope(&pool, scope_options).await? else {
        return Ok(refuse(&format!(
            "Project not found: {}",
            scope_options.project.as_deref().unwrap_or_default()
        )));
    };
    match options.operation {
        Operation::Set {
            name,
            category,
            description,
            ..
        } => {
            let mut store = SecretStore::new(pool.clone(), home);
            if let Some(passphrase) = passphrase {
                store = store.with_kek_passphrase(passphrase);
            }
            save_offline_secret(
                &pool,
                &store,
                &name,
                value.ok_or_else(|| anyhow::anyhow!("set input missing"))?,
                category.to_ascii_lowercase(),
                description,
                scope.project_id,
            )
            .await?;
            writeln!(
                io::stdout(),
                "Stored secret '{}' (scope: {}).",
                normalize_secret_name(&name),
                scope.label
            )?;
        }
        Operation::List { .. } => list(&pool, scope.project_id).await?,
        Operation::Get { name, .. } => {
            if !exists(&pool, &name, scope.project_id).await? {
                return Ok(not_found(&name));
            }
            writeln!(io::stdout(), "Secret '{name}' exists.")?;
        }
        Operation::Delete { name, yes, .. } => return delete(&pool, &scope, &name, yes).await,
        Operation::Rekey(_) => unreachable!("rekey is handled without project scope"),
    }
    Ok(0)
}

fn read_passphrase(stdin: &mut impl Read) -> Result<String> {
    let mut length = [0; 4];
    stdin.read_exact(&mut length)?;
    let length = usize::try_from(u32::from_be_bytes(length))?;
    anyhow::ensure!(length <= 1024 * 1024, "oversized input frame");
    let mut bytes = vec![0; length];
    stdin.read_exact(&mut bytes)?;
    Ok(String::from_utf8(bytes)?)
}

async fn run_rekey(options: &RekeyOptions) -> Result<i32> {
    let home = gobby_core::gobby_home()?;
    if options.current_posture {
        let store = SecretStore::new(Arc::new(open_pool(&home)?), home);
        let posture = match store.kek_posture().await? {
            None => "uninitialized",
            Some(KekPosture::KeyFile) => "key-file",
            Some(KekPosture::Passphrase) => "passphrase",
        };
        writeln!(io::stdout(), "{posture}")?;
        return Ok(0);
    }
    let expected = match options.expect_posture.as_deref() {
        Some("uninitialized") => None,
        Some(posture) => Some(rekey_posture(posture)?),
        None => return Err(anyhow::anyhow!("expected posture required")),
    };
    let target = rekey_posture(&options.posture)?;
    let (current, next) = {
        let mut stdin = io::stdin().lock();
        let current = read_passphrase(&mut stdin)?;
        let next = read_passphrase(&mut stdin)?;
        anyhow::ensure!(stdin.read(&mut [0; 1])? == 0, "trailing rekey input");
        (
            (!current.is_empty()).then_some(current),
            (!next.is_empty()).then_some(next),
        )
    };
    anyhow::ensure!(
        current.is_some() == (expected == Some(KekPosture::Passphrase))
            && next.is_some() == (target == KekPosture::Passphrase),
        "invalid passphrase input for posture"
    );
    let mut store = SecretStore::new(Arc::new(open_pool(&home)?), home);
    if let Some(current) = current {
        store = store.with_kek_passphrase(current);
    }
    store.rekey(expected, target, next).await?;
    writeln!(
        io::stdout(),
        "Re-wrapped secret DEK: {} -> {}",
        displayed_posture(expected.unwrap_or(KekPosture::KeyFile)),
        displayed_posture(target)
    )?;
    Ok(0)
}

fn rekey_posture(value: &str) -> Result<KekPosture> {
    match value {
        "key-file" => Ok(KekPosture::KeyFile),
        "passphrase" => Ok(KekPosture::Passphrase),
        _ => Err(anyhow::anyhow!("unknown key posture")),
    }
}

fn displayed_posture(posture: KekPosture) -> &'static str {
    match posture {
        KekPosture::KeyFile => "key-file",
        KekPosture::Passphrase => "scrypt-passphrase",
    }
}

fn open_pool(home: &Path) -> Result<Pool> {
    let url = match std::env::var("GOBBY_DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => url,
        _ => postgres_database_url_from_bootstrap_file(
            &gobby_core::bootstrap::runtime_bootstrap_path(home),
        )?
        .ok_or_else(|| anyhow::anyhow!("database URL unavailable"))?,
    };
    Ok(Pool::build(
        &url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-secrets".into(),
            acquire_timeout: Duration::from_secs(10),
        },
    )?)
}

fn current_project() -> Option<Uuid> {
    let cwd = std::env::current_dir().ok()?;
    let path: PathBuf = cwd
        .ancestors()
        .map(|path| path.join(".gobby/project.json"))
        .find(|path| path.is_file())?;
    parse_project_id(&std::fs::read_to_string(path).ok()?)
        .ok()?
        .parse()
        .ok()
}

async fn resolve_scope(pool: &Pool, options: &ScopeOptions) -> Result<Option<Scope>> {
    if options.global {
        return Ok(Some(Scope::global()));
    }
    let explicit = options.project.as_deref();
    let id = match explicit {
        Some(reference) => reference.parse::<Uuid>().ok(),
        None => current_project(),
    };
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "SELECT id, name FROM projects WHERE deleted_at IS NULL AND (id = $1 OR name = $2) \
             ORDER BY (id = $1) DESC NULLS LAST, id LIMIT 1",
            &[&id, &explicit],
        )
        .await?;
    if let Some(row) = row {
        let project_id: Uuid = row.try_get(0)?;
        if project_id.to_string() == GLOBAL_PROJECT_ID {
            return Ok(Some(Scope::global()));
        }
        let name: String = row.try_get(1)?;
        return Ok(Some(Scope {
            project_id: Some(project_id),
            label: format!("project {name}"),
        }));
    }
    Ok(explicit.is_none().then(Scope::global))
}

async fn exists(pool: &Pool, name: &str, project_id: Option<Uuid>) -> Result<bool> {
    let global = GLOBAL_PROJECT_ID.parse::<Uuid>()?;
    Ok(pool
        .get()
        .await?
        .query_opt(
            "SELECT 1 FROM secrets WHERE name = $1 AND project_id IN ($2, $3) LIMIT 1",
            &[&normalize_secret_name(name), &project_id, &global],
        )
        .await?
        .is_some())
}

async fn list(pool: &Pool, project_id: Option<Uuid>) -> Result<()> {
    let global = GLOBAL_PROJECT_ID.parse::<Uuid>()?;
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT DISTINCT ON (name) name, category, project_id = $2, description FROM secrets \
             WHERE project_id IN ($1, $2) ORDER BY name, (project_id = $1) DESC NULLS LAST",
            &[&project_id, &global],
        )
        .await?;
    let mut output = io::stdout().lock();
    if rows.is_empty() {
        writeln!(output, "No secrets stored.")?;
        return Ok(());
    }
    let mut values = Vec::with_capacity(rows.len());
    let (mut name_width, mut category_width, mut scope_width) = (0, 0, 5);
    for row in rows {
        let name: String = row.try_get(0)?;
        let category: String = row.try_get(1)?;
        let global: bool = row.try_get(2)?;
        let description: Option<String> = row.try_get(3)?;
        let scope = if global { "global" } else { "project" };
        name_width = name_width.max(name.chars().count());
        category_width = category_width.max(category.chars().count());
        scope_width = scope_width.max(scope.len());
        values.push((name, category, scope, description.unwrap_or_default()));
    }
    writeln!(
        output,
        "{:<name_width$}  {:<category_width$}  {:<scope_width$}  DESCRIPTION",
        "NAME", "CATEGORY", "SCOPE"
    )?;
    writeln!(
        output,
        "{}  {}  {}  -----------",
        "-".repeat(name_width),
        "-".repeat(category_width),
        "-".repeat(scope_width)
    )?;
    for (name, category, scope, description) in values {
        writeln!(
            output,
            "{name:<name_width$}  {category:<category_width$}  {scope:<scope_width$}  {description}"
        )?;
    }
    Ok(())
}

async fn delete(pool: &Pool, scope: &Scope, name: &str, yes: bool) -> Result<i32> {
    if !exists(pool, name, scope.project_id).await? {
        return Ok(not_found(name));
    }
    if !yes {
        loop {
            write!(io::stdout(), "Delete secret '{name}'? [y/N]: ")?;
            io::stdout().flush()?;
            let mut answer = String::new();
            io::stdin().read_line(&mut answer)?;
            match answer.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => break,
                "" | "n" | "no" => return Ok(refuse("Aborted!")),
                _ => writeln!(io::stdout(), "Error: invalid input")?,
            }
        }
    }
    Ok(
        match delete_offline_secret(pool, name, scope.project_id).await? {
            OfflineSecretDeletion::Deleted => {
                writeln!(io::stdout(), "Deleted secret '{name}'.")?;
                0
            }
            OfflineSecretDeletion::Referenced => refuse(&format!(
                "Secret '{name}' is still referenced by stored configuration; not deleted."
            )),
            OfflineSecretDeletion::Missing => not_found(name),
            OfflineSecretDeletion::MissingInScope => refuse(&format!(
                "Secret '{name}' not found in {} scope.",
                scope.label
            )),
        },
    )
}

fn not_found(name: &str) -> i32 {
    refuse(&format!("Secret '{name}' not found."))
}

fn refuse(message: &str) -> i32 {
    raw_stderr(message);
    1
}
