use std::path::Path;

use super::{CheckoutRead, CheckoutReadReply, DeliveryStage, EffectFailure, HubNodes, Uuid};
use super::{failure, json, wire};
use crate::nodes::internal_api::dispatch;
use base64::{Engine, engine::general_purpose::STANDARD};
use gobby_agents::effects::{CheckoutQuery, EntryKind, FileEntry, GitResult};
use gobby_tasks::git::lexical_normal;

const FILES_TIMEOUT_MS: u64 = 5_000;
const GIT_REPLY_MARGIN_MS: u64 = 1_000;
const CONTENT_LIMIT: usize = 8 * 1024 * 1024;
const STDERR_LIMIT: usize = 64 * 1024;

pub(super) async fn send(
    nodes: Option<&HubNodes>,
    machine: Uuid,
    request: CheckoutRead,
) -> Result<CheckoutReadReply, EffectFailure> {
    let (query, wait) = match &request.query {
        CheckoutQuery::Files { paths, read_limit } => (
            json!({"kind": "files", "paths": paths, "read_limit": read_limit}),
            FILES_TIMEOUT_MS,
        ),
        CheckoutQuery::Git {
            args,
            stdin,
            timeout_ms,
        } => (
            json!({"kind": "git", "args": args, "stdin": stdin, "timeout_ms": timeout_ms}),
            timeout_ms.saturating_add(GIT_REPLY_MARGIN_MS),
        ),
    };
    let id = Uuid::new_v4();
    // Decode through the same typed frame as Python's internal HTTP command path. It owns
    // the request limits, including the file count and Git deadline, before any send.
    let frame = serde_json::from_value(json!({
        "type": "command", "v": wire::CONTRACT_VERSION, "request_id": id,
        "command": "checkout.read", "payload": {"cwd": request.cwd, "query": query},
    }))
    .map_err(|_| failure("invalid_payload", Some(DeliveryStage::None)))?;
    let reply = match dispatch(nodes, machine, id, frame, wait).await {
        wire::ReplyFrame::Ok(reply) if reply.v == wire::CONTRACT_VERSION => reply.result,
        wire::ReplyFrame::Err(reply) if reply.v == wire::CONTRACT_VERSION => {
            return Err(EffectFailure {
                code: reply.error.code,
                stage: reply.error.stage.map(|stage| match stage {
                    wire::Stage::None => DeliveryStage::None,
                    wire::Stage::Partial => DeliveryStage::Partial,
                }),
            });
        }
        _ => return Err(invalid_reply()),
    };
    let wire::ReplyResult::CheckoutRead(reply) = reply else {
        return Err(invalid_reply());
    };
    // Only the calling hook holds the admitted project and registration. This layer
    // checks that the returned root contains the requested working directory.
    if !contains(Path::new(&reply.root), Path::new(&request.cwd))
        || reply.project_id.parse::<Uuid>().is_err()
    {
        return Err(invalid_reply());
    }
    let (files, git) = match (request.query, reply.files, reply.git) {
        (CheckoutQuery::Files { paths, read_limit }, Some(files), None) => {
            (Some(file_facts(&paths, read_limit, files)?), None)
        }
        (CheckoutQuery::Git { .. }, None, Some(git)) => (None, Some(git_result(git)?)),
        _ => return Err(invalid_reply()),
    };
    Ok(CheckoutReadReply {
        root: reply.root,
        project_id: reply.project_id,
        home: reply.home,
        temp_dir: reply.temp_dir,
        files,
        git,
    })
}

fn contains(root: &Path, path: &Path) -> bool {
    root.is_absolute()
        && path.is_absolute()
        && lexical_normal(path).starts_with(lexical_normal(root))
}

fn invalid_reply() -> EffectFailure {
    failure("invalid_reply", Some(DeliveryStage::None))
}

fn file_facts(
    paths: &[String],
    read_limit: Option<u64>,
    files: Vec<wire::checkout_read::FileEntry>,
) -> Result<Vec<FileEntry>, EffectFailure> {
    if files.len() > paths.len() || (files.is_empty() && !paths.is_empty()) {
        return Err(invalid_reply());
    }
    let mut budget = CONTENT_LIMIT;
    files
        .into_iter()
        .zip(paths)
        .map(|(entry, path)| {
            if &entry.path != path {
                return Err(invalid_reply());
            }
            use wire::checkout_read::EntryKind as Kind;
            let kind = match entry.kind {
                Kind::File => EntryKind::File,
                Kind::Dir => EntryKind::Dir,
                Kind::Other => EntryKind::Other,
                Kind::Missing => EntryKind::Missing,
                Kind::Outside => EntryKind::Outside,
            };
            if let Some(data) = &entry.data {
                let limit = read_limit.unwrap_or_default() as usize;
                if kind != EntryKind::File || read_limit.is_none() {
                    return Err(invalid_reply());
                }
                budget -= checked_bytes(data, limit.min(budget))?;
            }
            Ok(FileEntry {
                path: entry.path,
                resolved: entry.resolved,
                kind,
                checkout_root: entry.checkout_root,
                git_common_dir: entry.git_common_dir,
                project_root: entry.project_root,
                project_id: entry.project_id,
                data: entry.data,
                truncated: entry.truncated,
            })
        })
        .collect()
}

fn git_result(git: wire::checkout_read::GitResult) -> Result<GitResult, EffectFailure> {
    checked_bytes(&git.stdout, CONTENT_LIMIT)?;
    if git.stderr.len() > STDERR_LIMIT {
        return Err(invalid_reply());
    }
    Ok(GitResult {
        exit_code: git.exit_code,
        timed_out: git.timed_out,
        stdout: git.stdout,
        stderr: git.stderr,
        truncated: git.truncated,
    })
}

fn checked_bytes(text: &str, limit: usize) -> Result<usize, EffectFailure> {
    if text.len() > limit.div_ceil(3) * 4 {
        return Err(invalid_reply());
    }
    let data = STANDARD.decode(text).map_err(|_| invalid_reply())?;
    if data.len() > limit {
        return Err(invalid_reply());
    }
    Ok(data.len())
}
