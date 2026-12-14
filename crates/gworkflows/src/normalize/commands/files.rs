//! Mutation scope for file-management shell commands (`_normalization_file_commands.py`).

use super::super::archives::{classify_archive_command, classify_ditto_command};
use super::super::operands::{
    SORT_VALUE_OPTIONS, file_command_operands, file_transfer_paths, resolve_long_option,
    shell_positional_args_after, sort_output_paths, truncate_positional_paths,
};
use super::super::paths::{rebase_shell_paths, unique};
use super::super::perl::perl_inplace_operands;
use super::super::segments::{SegmentKind, ShellSegmentMetadata};
use super::super::shell::{looks_path_target, shell_positional_args};
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};
use std::collections::BTreeSet;
use std::path::Path;

const UNIQ_VALUE_OPTIONS: [&str; 6] = [
    "-f",
    "--skip-fields",
    "-s",
    "--skip-chars",
    "-w",
    "--check-chars",
];

fn option_name(part: &str) -> &str {
    part.split_once('=').map_or(part, |(name, _)| name)
}

fn write(paths: Vec<String>, write_paths: bool) -> ShellSegmentMetadata {
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
    if write_paths {
        metadata.write_paths = paths.clone();
    }
    metadata.paths = paths;
    metadata.repo_mutation = true;
    metadata
}

fn path_targets<S: AsRef<str>>(candidates: &[S]) -> Vec<&str> {
    candidates
        .iter()
        .map(AsRef::as_ref)
        .filter(|candidate| looks_path_target(candidate))
        .collect()
}

pub(crate) fn classify_file_command<B: NodeCheckoutBackend>(
    cmd: &str,
    parts: &[String],
    cwd: Option<&str>,
    base_cwd: Option<&Path>,
    reads: &mut CheckoutReads<'_, B>,
) -> Result<ShellSegmentMetadata, CheckoutReadError> {
    if cmd == "ditto" {
        return Ok(classify_ditto_command(parts, cwd));
    }
    if let Some(archive) = classify_archive_command(cmd, parts, cwd) {
        return Ok(archive);
    }
    let rest = parts.get(1..).unwrap_or_default();
    Ok(match cmd {
        "uniq" => {
            let mut option_args: BTreeSet<String> = UNIQ_VALUE_OPTIONS
                .iter()
                .map(|&option| option.to_owned())
                .collect();
            option_args.extend(
                rest.iter()
                    .map(|part| option_name(part))
                    .filter(|name| resolve_long_option(name, &UNIQ_VALUE_OPTIONS).is_some())
                    .map(str::to_owned),
            );
            let operands = shell_positional_args_after(parts, 1, "", Some(&option_args), None);
            if operands.len() > 1 && operands[1] != "-" {
                write(rebase_shell_paths(&operands[1..2], cwd), true)
            } else {
                let first: Vec<&String> = operands
                    .iter()
                    .take(1)
                    .filter(|path| *path != "-")
                    .collect();
                let mut metadata = ShellSegmentMetadata::new(SegmentKind::Read);
                metadata.paths = rebase_shell_paths(&first, cwd);
                metadata
            }
        }
        "sort" => {
            let (writes, paths) = sort_output_paths(parts);
            if writes {
                write(rebase_shell_paths(&paths, cwd), true)
            } else {
                let mut metadata = ShellSegmentMetadata::new(SegmentKind::Execute);
                metadata.read_only = Some(!rest.iter().any(|part| {
                    resolve_long_option(option_name(part), SORT_VALUE_OPTIONS)
                        == Some("--compress-program")
                }));
                metadata
            }
        }
        "cut" | "jq" | "tr" => {
            let mut metadata = ShellSegmentMetadata::new(SegmentKind::Execute);
            metadata.read_only = Some(true);
            metadata
        }
        "perl" => match perl_inplace_operands(parts) {
            Some(inplace) => write(
                unique(rebase_shell_paths(&path_targets(&inplace), cwd)),
                true,
            ),
            None => ShellSegmentMetadata::new(SegmentKind::Execute),
        },
        "tee" => {
            let positional = shell_positional_args(parts);
            write(rebase_shell_paths(&path_targets(&positional), cwd), true)
        }
        "touch" => {
            let (operands, _, _) = file_command_operands(cmd, parts);
            write(rebase_shell_paths(&path_targets(&operands), cwd), true)
        }
        "rm" | "mkdir" | "rmdir" => {
            let (operands, _, _) = file_command_operands(cmd, parts);
            write(rebase_shell_paths(&path_targets(&operands), cwd), false)
        }
        "cp" | "mv" | "install" | "ln" => {
            let paths = file_transfer_paths(cmd, parts, cwd, base_cwd, reads)?;
            write(paths, !matches!(cmd, "mv" | "ln"))
        }
        "truncate" => write(
            rebase_shell_paths(&truncate_positional_paths(parts), cwd),
            true,
        ),
        _ => ShellSegmentMetadata::new(SegmentKind::Execute),
    })
}
