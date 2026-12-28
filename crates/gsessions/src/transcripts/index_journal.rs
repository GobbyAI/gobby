use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;

use gobby_core::durable_file::durable_replace;
use serde::Deserialize;
use serde_json::json;

use super::index_sidecar_codec::{Checkpoint, Payload, append_suffix, encoding, invalid_data};

#[derive(Deserialize)]
struct Delta {
    from_size: u64,
    from_groups: usize,
    from_parsed_boundaries: usize,
    #[serde(flatten)]
    payload: Payload,
}

pub(super) fn load(sidecar: &Path) -> io::Result<(Payload, Checkpoint, u64)> {
    let file = File::open(sidecar)?;
    let base_size = file.metadata()?.len();
    let mut payload: Payload =
        serde_json::from_reader(BufReader::new(file)).map_err(invalid_data)?;
    let checkpoint = read_checkpoint(sidecar)?;
    if payload.identity.schema_version != checkpoint.identity.schema_version
        || payload.identity.generation != checkpoint.identity.generation
    {
        return Err(invalid_data("transcript index generation mismatch"));
    }
    replay(sidecar, &mut payload, checkpoint.journal_size)?;
    if !checkpoint.matches_payload(&payload) {
        return Err(invalid_data("transcript index checkpoint mismatch"));
    }
    Ok((payload, checkpoint, base_size))
}

fn replay(sidecar: &Path, payload: &mut Payload, expected: u64) -> io::Result<()> {
    let file = match File::open(append_suffix(sidecar, ".journal")) {
        Ok(file) => file,
        Err(error) if expected == 0 && error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if file.metadata()?.len() != expected {
        return Err(invalid_data("transcript index journal length mismatch"));
    }
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut consumed = 0;
    let mut adjustment_positions: HashMap<_, _> = payload
        .index
        .post_pass_adjustments
        .iter()
        .enumerate()
        .map(|(position, adjustment)| {
            ((adjustment.group_index, adjustment.field.clone()), position)
        })
        .collect();
    loop {
        line.clear();
        let count = reader.read_until(b'\n', &mut line)?;
        if count == 0 {
            break;
        }
        consumed += count as u64;
        if !line.ends_with(b"\n") || consumed > expected {
            return Err(invalid_data("incomplete transcript index journal entry"));
        }
        let delta: Delta = serde_json::from_slice(&line).map_err(invalid_data)?;
        let mut next = delta.payload;
        let prior = &mut payload.index;
        if next.identity.generation != payload.identity.generation
            || next.identity.schema_version != payload.identity.schema_version
            || delta.from_size != prior.size
            || next.index.size < prior.size
            || delta.from_groups != prior.boundaries.len()
            || delta.from_parsed_boundaries != prior.parsed_boundaries.len()
            || next.index.source != prior.source
            || next.index.session_id != prior.session_id
            || next.index.seek_mode != prior.seek_mode
        {
            return Err(invalid_data("non-contiguous transcript index journal"));
        }
        prior.boundaries.append(&mut next.index.boundaries);
        prior
            .parsed_boundaries
            .append(&mut next.index.parsed_boundaries);
        prior
            .tool_first_open
            .append(&mut next.index.tool_first_open);
        for adjustment in std::mem::take(&mut next.index.post_pass_adjustments) {
            let key = (adjustment.group_index, adjustment.field.clone());
            if let Some(position) = adjustment_positions.get(&key) {
                prior.post_pass_adjustments[*position] = adjustment;
            } else {
                adjustment_positions.insert(key, prior.post_pass_adjustments.len());
                prior.post_pass_adjustments.push(adjustment);
            }
        }
        next.index.boundaries = std::mem::take(&mut prior.boundaries);
        next.index.parsed_boundaries = std::mem::take(&mut prior.parsed_boundaries);
        next.index.tool_first_open = std::mem::take(&mut prior.tool_first_open);
        next.index.post_pass_adjustments = std::mem::take(&mut prior.post_pass_adjustments);
        *payload = next;
    }
    if consumed != expected {
        return Err(invalid_data("truncated transcript index journal"));
    }
    Ok(())
}

pub(super) fn publish_base(sidecar: &Path, payload: &Payload) -> io::Result<()> {
    durable_replace(sidecar, &encoding(payload)?, 0o600)?;
    durable_replace(&append_suffix(sidecar, ".journal"), b"", 0o600)?;
    write_checkpoint(sidecar, &payload.checkpoint(0))
}

pub(super) fn publish_append(
    sidecar: &Path,
    payload: &Payload,
    prior: &Checkpoint,
    from_parser_index: usize,
) -> io::Result<()> {
    let index = &payload.index;
    let tools: BTreeMap<_, _> = index
        .tool_first_open
        .iter()
        .filter(|(_, position)| **position >= from_parser_index)
        .collect();
    let boundaries = index
        .boundaries
        .get(prior.groups..)
        .ok_or_else(|| invalid_data("transcript index group count regressed"))?;
    let parsed = index
        .parsed_boundaries
        .get(prior.parsed_boundaries..)
        .ok_or_else(|| invalid_data("transcript index parsed boundary count regressed"))?;
    let mut delta = json!({
        "source_prefix_sha256": null,
        "from_size": prior.size, "from_groups": prior.groups, "from_parsed_boundaries": prior.parsed_boundaries,
        "source": index.source, "session_id": index.session_id, "seek_mode": index.seek_mode,
        "mtime_ns": index.mtime_ns, "size": index.size, "logical_size": index.logical_size,
        "raw_record_count": index.raw_record_count, "parsed_message_count": index.parsed_message_count,
        "total_groups": index.total_groups, "next_parser_index": index.next_parser_index,
        "next_raw_line_no": index.next_raw_line_no, "safe_to_start_event": index.safe_to_start_event,
        "last_group_closed": index.last_group_closed,
        "role_message_counts": index.role_message_counts, "session_stats": index.session_stats,
        "parser_state": index.parser_state, "post_pass_adjustments": index.post_pass_adjustments,
        "boundaries": boundaries, "parsed_boundaries": parsed, "tool_first_open": tools,
    });
    if let (Some(target), Some(identity)) = (
        delta.as_object_mut(),
        serde_json::to_value(&payload.identity)
            .map_err(invalid_data)?
            .as_object(),
    ) {
        target.extend(identity.clone());
    }
    let mut bytes = encoding(&delta)?;
    bytes.push(b'\n');
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut journal = options.open(append_suffix(sidecar, ".journal"))?;
    if journal.metadata()?.len() != prior.journal_size {
        return Err(invalid_data(
            "transcript index journal changed before append",
        ));
    }
    journal.write_all(&bytes)?;
    journal.sync_all()?;
    write_checkpoint(
        sidecar,
        &payload.checkpoint(prior.journal_size + bytes.len() as u64),
    )
}

fn read_checkpoint(sidecar: &Path) -> io::Result<Checkpoint> {
    let reader = BufReader::new(File::open(append_suffix(sidecar, ".checkpoint"))?);
    serde_json::from_reader(reader).map_err(invalid_data)
}

fn write_checkpoint(sidecar: &Path, checkpoint: &Checkpoint) -> io::Result<()> {
    durable_replace(
        &append_suffix(sidecar, ".checkpoint"),
        &encoding(checkpoint)?,
        0o600,
    )
}
