use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::{SecondsFormat, Utc};
use gobby_core::{
    bootstrap::{BOOTSTRAP_PATH_ENV, read_files_home_view_at},
    child::{CancelSignal, ProviderEnvironment},
};
use gobby_maintenance::{
    files_archive::{HomeClaim, KEY_FILE_NAMES, maintenance_claim},
    hub_backup::volumes::ColdServiceLimits,
    pack::{
        ArchiveSummary, DockerVolumes, Locations, PackArchive, PackBootstrap, UnpackPlan,
        VolumeNames, VolumeRole,
    },
    postgres_backup::{
        DUMP_NAME, HubDatabase, METADATA_NAME, PostgresBackup, RestoreOptions, SUMS_NAME,
    },
};
use serde_json::{Value, json};

use super::{ArchiveCommand, Options, UnpackOptions};
use crate::logging::raw_stderr;
use crate::oneshot::hub_backup::local_cold_limits;
use crate::oneshot::managed_services::cancel_on_signal;

const FILES: [&str; 3] = ["machine_id", KEY_FILE_NAMES[0], KEY_FILE_NAMES[1]];
const DIRECTORIES: [&str; 6] = [
    "session_transcripts",
    "session_summaries",
    "services",
    "hooks",
    "certs",
    "scripts",
];
const OVERWRITE_REFUSAL: i32 = 3;
// The client leaves the daemon stopped when unpack may have modified it.
const UNPACK_MAY_HAVE_WRITTEN: i32 = 4;
const NO_POSTGRES_BACKUP: &str = "No PostgreSQL backup: no database is configured.";

pub(super) fn run(action: ArchiveCommand) -> i32 {
    match perform(action) {
        Ok(code) => code,
        Err(error) => {
            raw_stderr(&format!("Error: {}.", error.trim_end_matches('.')));
            1
        }
    }
}

fn perform(action: ArchiveCommand) -> Result<i32, String> {
    let home = gobby_core::gobby_home().map_err(|error| error.to_string())?;
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    // Signal listeners need to run while the archive code is writing a member.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|error| format!("could not start the archive runtime: {error}"))?;
    let preflight = std::env::var_os("GOBBY_ARCHIVE_PREFLIGHT").is_some();
    runtime.block_on(async {
        let cancel = CancelSignal::new();
        cancel_on_signal(cancel.clone());
        match action {
            ArchiveCommand::Pack(options) => pack(options, &home, &cwd, preflight, &cancel).await,
            ArchiveCommand::Unpack(options) => {
                unpack(options, &home, &cwd, preflight, &cancel).await
            }
        }
    })
}

fn destination_files(home: &Path) -> Result<PathBuf, String> {
    let view = read_files_home_view_at(&gobby_core::bootstrap::runtime_bootstrap_path(home))
        .map_err(|error| error.to_string())?;
    Ok(view.files_home.unwrap_or_else(|| home.join("files")))
}

async fn pack(
    options: Options,
    home: &Path,
    cwd: &Path,
    preflight: bool,
    cancel: &CancelSignal,
) -> Result<i32, String> {
    let output = cwd.join(options.output.unwrap_or_else(|| {
        format!("gobby-pack-{}.tar.gz", Utc::now().format("%Y%m%d-%H%M%S")).into()
    }));
    let project = cwd.join(".gobby");
    let selected = std::env::var_os(BOOTSTRAP_PATH_ENV);
    let capture = |home: &Path| {
        PackBootstrap::capture(home, selected.as_deref().map(Path::new))
            .map_err(|error| error.to_string())
    };
    let environment: ProviderEnvironment = std::env::vars_os().collect();
    if options.dry_run {
        if preflight {
            check_pack_output(&output)?;
        }
        let bootstrap = capture(home)?;
        let names = pack_volume_names(home, options.no_docker)?;
        if preflight {
            if let Some(database_url) = bootstrap.database_url() {
                PostgresBackup::new(home.to_path_buf(), std::env::vars_os().collect())
                    .hub_backup_target(database_url.to_owned())
                    .await?;
            }
        } else {
            let mut volumes = Vec::new();
            if let Some(names) = &names
                && let Some(docker) =
                    DockerVolumes::connect(home, names, &environment, cancel).await?
            {
                let roles = docker.existing().await?;
                volumes.extend(roles.into_iter().map(|role| names.get(role)));
            }
            pack_preview(home, &bootstrap, &project, options.no_transcripts, &volumes)?;
        }
        return Ok(0);
    }

    println!("Packing Gobby data to {}...", output.display());
    let claim = maintenance_claim(home).map_err(|error| error.to_string())?;
    let home = claim.gobby_home();
    check_pack_output(&output)?;
    let bootstrap = capture(home)?;
    let files_home = bootstrap.files_home();
    let default_files = home.join("files");
    let locations = Locations {
        home,
        files_home: files_home.unwrap_or(&default_files),
        project_gobby: &project,
    };
    let names = pack_volume_names(home, options.no_docker)?;
    let postgres_configured = bootstrap.database_url().is_some();
    check_pack_cancel(cancel)?;
    let mut archive =
        PackArchive::create(&locations, &output, &claim).map_err(|error| error.to_string())?;

    let (volumes, restarted) = match &names {
        Some(names) => pack_volumes(&mut archive, home, names, &environment, cancel).await?,
        None => (Vec::new(), true),
    };
    check_pack_cancel(cancel)?;
    let mut items: Vec<_> = volumes.iter().map(|role| role.member()).collect();
    if postgres_configured {
        let postgres = PostgresBackup::new(home.to_path_buf(), std::env::vars_os().collect());
        println!("  Creating PostgreSQL logical backup...");
        archive
            .append_postgres(&postgres, &bootstrap, &HubDatabase, cancel)
            .await
            .map_err(|error| error.to_string())?;
        items.extend(
            [DUMP_NAME, METADATA_NAME, SUMS_NAME].map(|name| format!("gobby/postgres/{name}")),
        );
    } else {
        println!("  {NO_POSTGRES_BACKUP}");
    }
    check_pack_cancel(cancel)?;
    if archive
        .append_bootstrap(&bootstrap)
        .map_err(|error| error.to_string())?
    {
        items.push("gobby/bootstrap.yaml".into());
    }
    for item in FILES
        .into_iter()
        .chain(pack_directories(options.no_transcripts))
    {
        check_pack_cancel(cancel)?;
        if exists(&home.join(item))? {
            archive
                .append_home(Path::new(item))
                .map_err(|error| error.to_string())?;
            items.push(format!("gobby/{item}"));
        }
    }
    check_pack_cancel(cancel)?;
    if files_home.map(exists).transpose()?.unwrap_or(false) {
        archive
            .append_files_home()
            .map_err(|error| error.to_string())?;
        items.push("gobby/files".into());
    }
    check_pack_cancel(cancel)?;
    if archive
        .append_project()
        .map_err(|error| error.to_string())?
    {
        items.push("project-gobby".into());
    }
    check_pack_cancel(cancel)?;
    let volumes: Vec<_> = volumes.iter().map(|role| role.archived_name()).collect();
    let manifest = json!({
        "version": 1,
        "created_at": Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false),
        "hostname": std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_owned()),
        "items": items,
        "docker_volumes": volumes,
        "postgres_backup": postgres_configured,
    });
    archive
        .append_manifest(manifest.to_string().as_bytes())
        .map_err(|error| error.to_string())?;
    archive
        .publish_with_cancel(cancel)
        .map_err(|error| error.to_string())?;
    let size = fs::metadata(&output)
        .map_err(|error| error.to_string())?
        .len();
    println!("\nPacked: {} ({})", output.display(), human_size(size));
    println!("Warning: pack archives contain secrets; keep this file private.");
    // The archive is good, but the caller has services to repair.
    Ok(i32::from(!restarted))
}

fn pack_volume_names(home: &Path, no_docker: bool) -> Result<Option<VolumeNames>, String> {
    (!no_docker)
        .then(|| VolumeNames::installed(home))
        .transpose()
}

/// Adds the volumes that could be exported. Also tells whether their services run again.
async fn pack_volumes(
    archive: &mut PackArchive<'_>,
    home: &Path,
    names: &VolumeNames,
    environment: &ProviderEnvironment,
    cancel: &CancelSignal,
) -> Result<(Vec<VolumeRole>, bool), String> {
    let Some(docker) = DockerVolumes::connect(home, names, environment, cancel).await? else {
        return Ok((Vec::new(), true));
    };
    let roles = docker.existing().await?;
    if roles.is_empty() {
        return Ok((roles, true));
    }
    for role in &roles {
        println!("  Exporting Docker volume: {}...", names.get(*role));
    }
    let report = docker.export(&roles, local_cold_limits(home).await?).await;
    let mut packed = Vec::new();
    for (role, exported) in report.volumes {
        match exported {
            Ok(path) => {
                archive
                    .append_docker_volume(role, &path)
                    .map_err(|error| error.to_string())?;
                packed.push(role);
            }
            Err(reason) => raw_stderr(&format!(
                "    Warning: Failed to export {}: {}",
                names.get(role),
                terminal_text(&reason)
            )),
        }
    }
    Ok((packed, services_restarted(report.restart)))
}

fn services_restarted(restart: Result<(), String>) -> bool {
    restart
        .inspect_err(|reason| {
            raw_stderr(&format!(
                "  Warning: Failed to restart Docker services: {}",
                terminal_text(reason)
            ));
        })
        .is_ok()
}

fn check_pack_cancel(cancel: &CancelSignal) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err("Pack was interrupted before the archive was published".into());
    }
    Ok(())
}

fn check_pack_output(output: &Path) -> Result<(), String> {
    let parent = output
        .parent()
        .filter(|parent| output.file_name().is_some() && parent.is_dir())
        .ok_or("The archive output must have an existing parent directory")?;
    match fs::symlink_metadata(output) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err("The archive output must be a regular file, never a directory or link".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "Could not check the archive output in {}: {error}",
            parent.display()
        )),
    }
}

async fn unpack(
    options: UnpackOptions,
    home: &Path,
    cwd: &Path,
    preflight: bool,
    cancel: &CancelSignal,
) -> Result<i32, String> {
    // A dry-run never takes the singleton; the real run holds it through every write.
    let claim = (!options.dry_run)
        .then(|| maintenance_claim(home))
        .transpose()
        .map_err(|error| error.to_string())?;
    let home = claim.as_ref().map_or(home, |claim| claim.gobby_home());
    let files_home = destination_files(home)?;
    let project = cwd.join(".gobby");
    let locations = Locations {
        home,
        files_home: &files_home,
        project_gobby: &project,
    };
    let plan = UnpackPlan::prepare(&locations, &options.archive, options.restore_identity)
        .map_err(|error| error.to_string())?;
    let summary = plan.summary().map_err(|error| error.to_string())?;
    if options.dry_run && !preflight {
        let size = fs::metadata(&options.archive)
            .map_err(|error| error.to_string())?
            .len();
        println!(
            "Archive: {} ({})\n",
            options.archive.display(),
            human_size(size)
        );
        show_manifest(&summary, true);
        println!("Contents:");
        for (name, size) in &summary.members {
            let name = terminal_text(name);
            match size {
                Some(size) => println!("  {name} ({})", human_size(*size)),
                None => println!("  {}/", name.trim_end_matches('/')),
            }
        }
        return Ok(0);
    }
    let volumes = if plan.has_docker_volumes() && !options.no_docker {
        let roles = plan
            .check_docker_volumes()
            .map_err(|error| error.to_string())?;
        let names = VolumeNames::restored(home, &plan)?;
        let environment: ProviderEnvironment = std::env::vars_os().collect();
        if names.has_foreign()
            && let Some(docker) = DockerVolumes::connect(home, &names, &environment, cancel).await?
        {
            docker.refuse_foreign(&roles).await?;
        }
        Some((roles, names))
    } else {
        None
    };
    if !options.force && plan.would_overwrite().map_err(|error| error.to_string())? {
        raw_stderr(
            "Error: Archive members would overwrite existing files. Use --force to grant overwrite consent.",
        );
        return Ok(OVERWRITE_REFUSAL);
    }
    let Some(claim) = claim else {
        return Ok(0);
    };
    if cancel.is_cancelled() {
        return Err("Unpack was interrupted before restore began".into());
    }

    println!("Unpacking {}...", options.archive.display());
    show_manifest(&summary, false);
    match apply_unpack(&options, &claim, &plan, &summary, volumes, cancel).await {
        Ok(true) => {}
        Ok(false) => {
            raw_stderr("Error: The unpack is incomplete, see the warnings above.");
            return Ok(UNPACK_MAY_HAVE_WRITTEN);
        }
        Err(error) => {
            raw_stderr(&format!("Error: {}.", error.trim_end_matches('.')));
            return Ok(UNPACK_MAY_HAVE_WRITTEN);
        }
    }
    if !preflight {
        refresh_git_hooks(cwd);
    }
    println!("\nUnpack complete.");
    Ok(0)
}

fn refresh_git_hooks(cwd: &Path) {
    if !cwd.join(".git").exists() {
        return;
    }
    println!("  Installing git hooks...");
    let report = gobby_core::install::git_hooks::install_git_hooks_with_options(cwd, true, false);
    if let Some(error) = report.error {
        raw_stderr(&format!("    Warning: {}", terminal_text(&error)));
    } else {
        println!("    Installed: {}", report.installed.join(", "));
    }
}

/// Returns whether everything was restored. A Docker volume that failed leaves the rest usable.
async fn apply_unpack(
    options: &UnpackOptions,
    claim: &HomeClaim,
    plan: &UnpackPlan,
    summary: &ArchiveSummary,
    volumes: Option<(Vec<VolumeRole>, VolumeNames)>,
    cancel: &CancelSignal,
) -> Result<bool, String> {
    let limits = match &volumes {
        Some(_) => Some(local_cold_limits(claim.gobby_home()).await?),
        None => None,
    };
    if !options.no_postgres {
        let postgres = PostgresBackup::new(
            claim.gobby_home().to_path_buf(),
            std::env::vars_os().collect(),
        );
        plan.restore_postgres(
            claim,
            &postgres,
            &HubDatabase,
            RestoreOptions {
                clean: true,
                allow_unverified: false,
            },
            cancel,
        )
        .await
        .map_err(|error| error.to_string())?;
        if cancel.is_cancelled() {
            return Err("Unpack was interrupted after PostgreSQL restore was attempted".into());
        }
    }
    plan.apply(claim).map_err(|error| error.to_string())?;
    for member in plan.restored_home_files() {
        println!("  Restored: {}", terminal_text(member));
    }
    let mut complete = true;
    if let (Some((roles, names)), Some(limits)) = (volumes, limits) {
        complete = unpack_volumes(claim.gobby_home(), plan, &roles, &names, limits, cancel).await?;
    } else {
        for (name, _) in summary
            .members
            .iter()
            .filter(|(name, _)| name.starts_with("gobby/docker-volumes/"))
        {
            println!("  Skipped Docker volume member: {}", terminal_text(name));
        }
    }
    if plan
        .restore_bootstrap(claim, Duration::from_secs(30), cancel)
        .await
        .map_err(|error| error.to_string())?
    {
        println!("  The remote hub API key must be enrolled before this installation can connect.");
    }
    Ok(complete)
}

/// Returns whether every volume holds the archived data and its service runs as before.
async fn unpack_volumes(
    home: &Path,
    plan: &UnpackPlan,
    roles: &[VolumeRole],
    names: &VolumeNames,
    limits: ColdServiceLimits,
    cancel: &CancelSignal,
) -> Result<bool, String> {
    let environment: ProviderEnvironment = std::env::vars_os().collect();
    let Some(docker) = DockerVolumes::connect(home, names, &environment, cancel).await? else {
        raw_stderr("  Warning: Docker not available, skipping volume import.");
        return Ok(true);
    };
    for role in roles {
        println!("  Importing Docker volume: {}...", names.get(*role));
    }
    let report = docker.import(plan, roles, limits).await;
    let mut complete = services_restarted(report.restart);
    for (role, imported) in report.volumes {
        if let Err(reason) = imported {
            complete = false;
            raw_stderr(&format!(
                "    Warning: Failed to import {}: {}",
                names.get(role),
                terminal_text(&reason)
            ));
        }
    }
    Ok(complete)
}

fn show_manifest(summary: &ArchiveSummary, dry_run: bool) {
    let Some(manifest) = &summary.manifest else {
        return;
    };
    let field = |name| {
        terminal_text(
            manifest
                .get(name)
                .and_then(Value::as_str)
                .unwrap_or("unknown"),
        )
    };
    if dry_run {
        println!("Created: {}", field("created_at"));
        println!("Source host: {}", field("hostname"));
        if let Some(volumes) = manifest.get("docker_volumes").and_then(Value::as_array) {
            let volumes: Vec<_> = volumes
                .iter()
                .filter_map(Value::as_str)
                .map(terminal_text)
                .collect();
            if !volumes.is_empty() {
                println!("Docker volumes: {}", volumes.join(", "));
            }
        }
        println!();
    } else {
        println!("  Source: {}", field("hostname"));
        println!("  Created: {}", field("created_at"));
    }
}

fn pack_directories(no_transcripts: bool) -> impl Iterator<Item = &'static str> {
    DIRECTORIES
        .into_iter()
        .filter(move |name| !no_transcripts || *name != "session_transcripts")
}

fn pack_preview(
    home: &Path,
    bootstrap: &PackBootstrap,
    project: &Path,
    no_transcripts: bool,
    volumes: &[&str],
) -> Result<(), String> {
    println!("Pack contents (dry run):\n");
    let mut total = 0_u64;
    let mut skipped = Vec::new();
    if let Some(size) = bootstrap.archived_size() {
        total = size;
        println!("  gobby/bootstrap.yaml ({})", human_size(size));
    }
    for file in FILES {
        let source = home.join(file);
        if exists(&source)? {
            let size = fs::symlink_metadata(source)
                .map_err(|error| error.to_string())?
                .len();
            total = total.saturating_add(size);
            println!("  gobby/{file} ({})", human_size(size));
        }
    }
    for directory in pack_directories(no_transcripts) {
        if exists(&home.join(directory))? {
            total = total.saturating_add(show_directory(
                &format!("gobby/{directory}"),
                &home.join(directory),
            )?);
        } else {
            skipped.push(format!("{directory}/"));
        }
    }
    if let Some(files_home) = bootstrap.files_home()
        && exists(files_home)?
    {
        total = total.saturating_add(show_directory("gobby/files", files_home)?);
    }
    if exists(project)? {
        let resolved = project.canonicalize().map_err(|error| error.to_string())?;
        total = total.saturating_add(show_directory("project-gobby", &resolved)?);
    }
    for volume in volumes {
        println!("  docker-volumes/{volume}.tar.gz (size unknown)");
    }
    if bootstrap.database_url().is_some() {
        for file in [DUMP_NAME, METADATA_NAME, SUMS_NAME] {
            println!("  gobby/postgres/{file} (created during pack)");
        }
    } else {
        println!("  {NO_POSTGRES_BACKUP}");
    }
    if !skipped.is_empty() {
        println!("\nSkipped (not found): {}", skipped.join(", "));
    }
    println!(
        "\nEstimated size: {} (before compression)",
        human_size(total)
    );
    Ok(())
}

fn show_directory(name: &str, root: &Path) -> Result<u64, String> {
    let mut directories = vec![root.to_path_buf()];
    let mut bytes = 0_u64;
    let mut count = 0;
    while let Some(directory) = directories.pop() {
        if !fs::symlink_metadata(&directory)
            .map_err(|error| error.to_string())?
            .is_dir()
        {
            return Err(format!(
                "archive directory is not a regular directory: {name}"
            ));
        }
        for entry in fs::read_dir(directory).map_err(|error| error.to_string())? {
            let entry = entry.map_err(|error| error.to_string())?;
            let metadata = fs::symlink_metadata(entry.path()).map_err(|error| error.to_string())?;
            if metadata.is_dir() {
                directories.push(entry.path());
            } else if metadata.is_file() {
                bytes = bytes.saturating_add(metadata.len());
                count += 1;
            } else {
                return Err(format!(
                    "archive directory contains an unsupported item: {name}"
                ));
            }
        }
    }
    println!("  {name}/ ({}, {count} files)", human_size(bytes));
    Ok(bytes)
}

fn exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

fn human_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    let mut size = bytes as f64 / 1024.0;
    for unit in ["KB", "MB", "GB"] {
        if size < 1024.0 {
            return format!("{size:.1}{unit}");
        }
        size /= 1024.0;
    }
    format!("{size:.1}TB")
}

fn terminal_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if character.is_control() {
            escaped.extend(character.escape_default());
        } else {
            escaped.push(character);
        }
    }
    escaped
}
