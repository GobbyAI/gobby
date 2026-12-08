//! Sed program, file operand, and mutation-scope classification (`_normalization_sed.py`).

mod arguments;
pub(super) mod expansion;
mod program;

use super::commands::CommandInputs;
use super::execution::{SCRIPT_READ_BUDGET, read_script_body};
use super::navigation::{ReadScope, SourceRead};
use super::paths::{rebase_shell_paths, unique};
use super::segments::{SegmentKind, ShellSegmentMetadata};
use super::shell::{
    contains_unexpanded_shell_reference, looks_file_like, looks_path_target, shell_positional_args,
};
use crate::seams::{CheckoutReadError, NodeCheckoutBackend};
use arguments::{SedOperands, sed_file_operands};
pub(crate) use program::sed_write_paths;
use program::sed_execution_reads_pattern;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

const SCOPE_UNKNOWN: &str = "_canonical_repo_mutation_scope_unknown";

/// Whether a sed invocation executes its input lines as shell commands, so it consumes
/// piped text as a shell does.
pub(crate) fn sed_executes_input(words: &[String]) -> bool {
    sed_file_operands(words, None, &BTreeMap::new(), false)
        .programs
        .iter()
        .any(|program| sed_execution_reads_pattern(program))
}

fn scope_unknown(metadata: &ShellSegmentMetadata) -> bool {
    metadata.extra_flag(SCOPE_UNKNOWN)
}

/// Classify `sed`, keeping the GNU and BSD readings of a bare `-i` together.
pub(crate) fn classify_sed_segment<B: NodeCheckoutBackend>(
    parts: &[String],
    cwd: Option<&str>,
    raw_parts: Option<&[String]>,
    base_cwd: Option<&Path>,
    inputs: &mut CommandInputs<'_, '_, B>,
) -> Result<ShellSegmentMetadata, CheckoutReadError> {
    let operands = sed_file_operands(parts, raw_parts, inputs.bindings, false);
    let primary = classify_sed_operands(parts, cwd, &operands, base_cwd, false, inputs)?;
    let bsd_operands = sed_file_operands(parts, raw_parts, inputs.bindings, true);
    if operands == bsd_operands {
        return Ok(primary);
    }
    let alternate = classify_sed_operands(parts, cwd, &bsd_operands, base_cwd, true, inputs)?;
    // A bare -i may consume any following word as its extension on BSD.
    // Keep both readings: a known scratch target must not hide the other's writes.
    let writes = unique(
        primary
            .write_paths
            .iter()
            .chain(&alternate.write_paths)
            .cloned(),
    );
    let unknown = operands.unresolved
        || bsd_operands.unresolved
        || scope_unknown(&primary)
        || scope_unknown(&alternate);
    let mut extra = Map::new();
    if unknown {
        extra.insert(SCOPE_UNKNOWN.into(), Value::Bool(true));
    }
    if bsd_operands.unresolved
        && !operands.unresolved
        && !scope_unknown(&primary)
        && bsd_operands.script_files.is_empty()
        && let [program] = bsd_operands.programs.as_slice()
    {
        extra.insert(
            "_canonical_sed_bsd_program".into(),
            Value::String(program.clone()),
        );
    }
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
    metadata.paths = writes.clone();
    metadata.write_paths = writes;
    metadata.repo_mutation = true;
    metadata.extra = (!extra.is_empty()).then_some(extra);
    Ok(metadata)
}

fn classify_sed_operands<B: NodeCheckoutBackend>(
    parts: &[String],
    cwd: Option<&str>,
    operands: &SedOperands,
    base_cwd: Option<&Path>,
    bsd: bool,
    inputs: &mut CommandInputs<'_, '_, B>,
) -> Result<ShellSegmentMetadata, CheckoutReadError> {
    let positional: Vec<String> = shell_positional_args(parts)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let read_operands: Vec<String> = operands
        .script_files
        .iter()
        .chain(&operands.inputs)
        .filter(|item| looks_file_like(item) || contains_unexpanded_shell_reference(item))
        .cloned()
        .collect();
    let paths = inputs.navigation.rebase_paths(&read_operands, cwd);
    let line_count =
        if operands.unresolved || !operands.script_files.is_empty() || operands.expanded {
            None
        } else {
            inputs.navigation.sed_line_count(parts, &positional)
        };
    let navigation = if operands.inplace {
        Map::new()
    } else {
        inputs.navigation.source_read(
            &paths,
            SourceRead {
                line_count,
                byte_count: None,
                read_scope: if line_count.is_some() {
                    ReadScope::LineRange
                } else {
                    ReadScope::FullFile
                },
                defer_unresolved: true,
            },
        )
    };
    let navigation_paths = if navigation.is_empty() {
        Vec::new()
    } else {
        paths.clone()
    };
    if operands.unresolved {
        // Expanded sed programs can contain file-writing commands.
        let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
        metadata.repo_mutation = true;
        metadata.extra = (!navigation.is_empty()).then_some(navigation);
        metadata.navigation_paths = navigation_paths;
        return Ok(metadata);
    }
    let mut programs = operands.programs.clone();
    let mut unresolved = operands.script_files.len() > SCRIPT_READ_BUDGET;
    let script_base = match cwd {
        None => base_cwd.map(Path::to_path_buf),
        Some(cwd) if cwd.starts_with('/') => Some(Path::new(cwd).to_path_buf()),
        Some(_) => None,
    };
    for word in operands.script_files.iter().take(SCRIPT_READ_BUDGET) {
        let script = if word == "-" {
            None
        } else {
            read_script_body(inputs.reads, word, script_base.as_deref())?
        };
        match script {
            Some((_, body)) => programs.push(body),
            None => unresolved = true,
        }
    }
    let mut writes: Vec<String> = Vec::new();
    for program in &programs {
        let (destinations, unknown) = sed_write_paths(program, bsd);
        writes.extend(destinations);
        unresolved |= unknown;
    }
    // Write commands that arrive through an expansion keep no trusted scope.
    unresolved |= operands.expanded && !writes.is_empty();
    if operands.inplace {
        writes = operands
            .inputs
            .iter()
            .filter(|item| looks_path_target(item))
            .cloned()
            .chain(writes)
            .collect();
    }
    if operands.inplace || !writes.is_empty() || unresolved {
        let write_paths = unique(rebase_shell_paths(&writes, cwd));
        let mut extra = navigation.clone();
        if unresolved {
            extra.insert(SCOPE_UNKNOWN.into(), Value::Bool(true));
        }
        let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
        metadata.paths = write_paths.clone();
        metadata.write_paths = write_paths;
        metadata.repo_mutation = true;
        metadata.extra = (!extra.is_empty()).then_some(extra);
        metadata.navigation_paths = navigation_paths;
        return Ok(metadata);
    }
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Read);
    metadata.paths = paths;
    metadata.extra = Some(navigation);
    Ok(metadata)
}
