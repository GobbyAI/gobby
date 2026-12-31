//! `gdaemon project-init`: registers a checkout with the hub and indexes its code.
//!
//! A refusal of the registration is printed as it is, because it names only the project, its
//! root or its marker. A database failure is a fixed text.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use gobby_projects::projects::{CheckoutMutationError, InitializedProject, initialize_local};
use serde_json::Value;
use tokio::process::Command;
use uuid::Uuid;

use super::Caller;
use super::content_sync::{open_hub, prepared_hub};
use crate::logging::raw_stderr;
use crate::nodes::agents::executable::find_on_path;

const INDEX_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, clap::Args)]
pub struct Options {
    /// The new project's name. The default is the folder's name.
    #[arg(long)]
    pub name: Option<String>,
    /// The project's folder. The default is the current one.
    #[arg(long)]
    pub path: Option<PathBuf>,
}

pub fn run(options: Options, _caller: Caller) -> i32 {
    match init(&options) {
        Ok(()) => 0,
        Err(reason) => {
            raw_stderr(&format!("Failed to initialize project: {reason}"));
            1
        }
    }
}

fn init(options: &Options) -> Result<(), String> {
    let folder = match &options.path {
        Some(path) => path.canonicalize(),
        None => std::env::current_dir(),
    }
    .map_err(|_| "the project's folder cannot be read")?;
    let folder = folder
        .into_os_string()
        .into_string()
        .map_err(|_| "checkout root is not UTF-8")?;
    let home = gobby_core::gobby_home().map_err(|_| "the Gobby home cannot be found")?;
    let url = prepared_hub(&home)?;
    let session = std::env::var("GOBBY_SESSION_ID")
        .ok()
        .and_then(|session| Uuid::parse_str(session.trim()).ok());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "the runtime could not start")?;
    runtime.block_on(async {
        let pool = open_hub(&url).await?;
        let project = initialize_local(&pool, &home, session, folder, options.name.as_deref())
            .await
            .map_err(refusal)?;
        report(&project);
        index(&home, &project.root).await;
        if !project.already_existed {
            hints(&project);
        }
        Ok(())
    })
}

fn refusal(error: CheckoutMutationError) -> String {
    match error {
        CheckoutMutationError::ProjectNotFound => "Project not found".into(),
        CheckoutMutationError::Database(_) => "the hub could not register the project".into(),
        CheckoutMutationError::InvalidRoot(message)
        | CheckoutMutationError::Conflict(_, message)
        | CheckoutMutationError::Internal(message) => message,
    }
}

fn report(project: &InitializedProject) {
    let InitializedProject { id, name, .. } = project;
    if project.already_existed {
        println!("Project already initialized: {name}\n  Project ID: {id}");
        return;
    }
    let root = project.root.display();
    println!(
        "Initialized project '{name}' in {root}\n  Project ID: {id}\n  \
         Config: {root}/.gobby/project.json"
    );
}

/// Runs the first index. The project is initialized with or without it.
async fn index(home: &Path, root: &Path) {
    let managed = std::env::var_os("GOBBY_NATIVE_BIN_DIR")
        .filter(|directory| !directory.is_empty())
        .map_or_else(|| home.join("bin"), PathBuf::from);
    let Some(gcode) =
        find_on_path(&managed.to_string_lossy(), "gcode").or_else(|| on_path("gcode"))
    else {
        raw_stderr("gcode not installed — skipping initial index. Run `gobby install`.");
        return;
    };
    println!("Indexing codebase...");
    let command = Command::new(gcode)
        .args(["index", "--project"])
        .arg(root)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(INDEX_TIMEOUT, command).await {
        Ok(Ok(output)) if output.status.success() => {
            let printed = String::from_utf8_lossy(&output.stdout);
            if !printed.is_empty() {
                println!("{}", printed.trim_end());
            }
        }
        Ok(Ok(output)) => {
            let errors = String::from_utf8_lossy(&output.stderr);
            let detail = match errors.trim() {
                "" => "(no details)",
                detail => detail,
            };
            raw_stderr(&format!("Code indexing failed: {detail}"));
        }
        Ok(Err(error)) => raw_stderr(&format!("Code indexing skipped: {error}")),
        Err(_) => raw_stderr(&format!(
            "Code indexing skipped: gcode did not finish within {} seconds",
            INDEX_TIMEOUT.as_secs()
        )),
    }
}

fn on_path(program: &str) -> Option<PathBuf> {
    find_on_path(&std::env::var("PATH").ok()?, program)
}

/// What a new project is told once.
fn hints(project: &InitializedProject) {
    if on_path("clawhub").is_none() {
        println!("  Warning: clawhub CLI not found. Install: npm i -g clawhub");
    }
    let Some(commands) = project
        .verification
        .as_ref()
        .and_then(Value::as_object)
        .filter(|commands| !commands.is_empty())
    else {
        return;
    };
    println!("  Detected verification commands:");
    for (name, command) in commands {
        match command {
            Value::String(command) => println!("    {name}: {command}"),
            Value::Object(custom) if name == "custom" => {
                for (name, command) in custom {
                    if let Some(command) = command.as_str() {
                        println!("    {name}: {command}");
                    }
                }
            }
            _ => {}
        }
    }
}
