//! Stateless delivery projections over already-resolved skill snapshots,
//! ported from Python's `get_skill` and `get_skill_file` tools
//! (`src/gobby/mcp_proxy/tools/skills/get_skill.py`). Every page answers as the
//! REST tool envelope: `{"success":true,"result":...}` or a flat error.

mod batch;
mod cursor;
mod page;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::mcp::ToolContext;
use gobby_core::session_skills::record_skills_used;
use gobby_core::session_variables::{
    SessionVariableError, SessionVariableMutation, append_to_set_variable_in, merge_variables_in,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::files::{
    ReferenceMetadata, delivery_companion, delivery_companions, document_projection, file_type,
    sha256_hex,
};
use crate::model::SkillSummary;
use crate::registry::Failure;
use crate::repo;
use crate::scanner::{ScanFile, Scanner, ServeMode};
use cursor::{BATCH_PREFIX, CursorState, Fail, Kind, View, decode_batch_cursor, decode_cursor};
use page::build_content_page;

const RESTART_ENTRY: &str = "Call get_skill again without cursor to restart.";
const RESTART_FILE: &str = "Call get_skill_file again without cursor to restart.";
const CONTINUATION_WITH_LOOKUP: &str =
    "Cursor continuation cannot include initial lookup arguments";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeliveryRequest {
    name: Option<String>,
    skill_id: Option<String>,
    cursor: Option<String>,
    level: Option<String>,
    names: Option<Vec<String>>,
    levels: Option<BTreeMap<String, String>>,
    #[serde(rename = "brief")]
    _brief: Option<bool>,
    // Completion credit uses the gateway's verified ToolContext.
    #[serde(rename = "session_id")]
    _session_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReferenceRequest {
    name: Option<String>,
    skill_id: Option<String>,
    path: Option<String>,
    cursor: Option<String>,
    #[serde(rename = "brief")]
    _brief: Option<bool>,
}

#[derive(Clone, Copy, Debug)]
pub enum DeliveryTool {
    Entry,
    Reference,
}

/// Documents already admitted by the scoped registry. The delivery projection
/// performs no side effects or package lookup by itself.
#[derive(Clone, Debug)]
pub struct DeliveryDocument {
    pub id: uuid::Uuid,
    pub name: String,
    pub path: Option<String>,
    pub content: String,
    pub description: String,
    pub version: Option<String>,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub allowed_tools: Vec<String>,
    pub metadata: Value,
    pub enabled: bool,
    pub source_scope: String,
    /// The skill's `source_type`, as Python's skill row stores it.
    pub source_type: Option<String>,
    pub source_path: Option<String>,
    pub source_ref: Option<String>,
}

impl DeliveryDocument {
    fn companion(&self, path: String, content: String) -> Self {
        // The entry supplies package metadata and provenance for serve scans.
        Self {
            id: self.id,
            name: self.name.clone(),
            path: Some(path),
            content,
            description: String::new(),
            version: None,
            license: None,
            compatibility: None,
            allowed_tools: Vec::new(),
            metadata: Value::Null,
            enabled: self.enabled,
            source_scope: self.source_scope.clone(),
            source_type: self.source_type.clone(),
            source_path: None,
            source_ref: None,
        }
    }
}

type Tracker<'a> = &'a mut dyn FnMut(&[Completion<'_>]);

/// An instruction completed by a delivery page.
pub struct Completion<'a> {
    pub identity: &'a str,
    pub level: Option<&'a str>,
}

/// The owner row and companion files selected together for delivery.
#[derive(Default)]
pub struct DeliverySnapshot {
    documents: Vec<DeliveryDocument>,
    reference_metadata: Option<ReferenceMetadata>,
}

impl DeliverySnapshot {
    /// Serve a page using the embedded scanner over the captured owner and bytes.
    pub fn deliver(
        &self,
        tool: DeliveryTool,
        request: &Value,
        track: impl FnMut(&[Completion<'_>]) -> Result<(), DomainError>,
        diagnose_tracking_failure: impl FnMut(&DomainError),
    ) -> Value {
        deliver_snapshot(
            &self.documents,
            self.reference_metadata.as_ref(),
            tool,
            request,
            &mut Scanner::embedded(),
            track,
            diagnose_tracking_failure,
        )
    }
}

/// Answer one `get_skill` (`Entry`) or `get_skill_file` (`Reference`) request.
/// `track` attempts one ordered batch of instructions a page completes. On
/// failure, only `diagnose_tracking_failure` receives the error.
pub fn deliver(
    documents: &[DeliveryDocument],
    tool: DeliveryTool,
    request: &Value,
    scanner: &mut Scanner,
    track: impl FnMut(&[Completion<'_>]) -> Result<(), DomainError>,
    diagnose_tracking_failure: impl FnMut(&DomainError),
) -> Value {
    deliver_snapshot(
        documents,
        None,
        tool,
        request,
        scanner,
        track,
        diagnose_tracking_failure,
    )
}

fn deliver_snapshot(
    documents: &[DeliveryDocument],
    reference_metadata: Option<&ReferenceMetadata>,
    tool: DeliveryTool,
    request: &Value,
    scanner: &mut Scanner,
    mut track: impl FnMut(&[Completion<'_>]) -> Result<(), DomainError>,
    mut diagnose_tracking_failure: impl FnMut(&DomainError),
) -> Value {
    let mut track_page = |completed: &[Completion<'_>]| {
        if let Err(error) = track(completed) {
            diagnose_tracking_failure(&error);
        }
    };
    let outcome = match tool {
        DeliveryTool::Entry => entry(documents, request, scanner, &mut track_page),
        DeliveryTool::Reference => reference(
            documents,
            reference_metadata,
            request,
            scanner,
            &mut track_page,
        ),
    };
    match outcome {
        Ok(page) | Err(page) => page,
    }
}

/// Python `is_external_source`: the untrusted source tier.
pub(crate) fn is_external_source(source_type: Option<&str>) -> bool {
    matches!(source_type, Some("hub" | "github" | "zip" | "url"))
}

fn serve_scan_error(
    scanner: &mut Scanner,
    skill: &DeliveryDocument,
    path: Option<&str>,
    content: &str,
) -> Option<String> {
    let source = skill.source_type.as_deref()?;
    if !is_external_source(Some(source)) {
        return None;
    }
    let (mode, path) = match path {
        Some(path) => (ServeMode::Companion, path),
        None => (ServeMode::Entry, "SKILL.md"),
    };
    // The cache also keys on mode, path and the digest of the complete content.
    match scanner.scan_served(&skill.id.to_string(), mode, ScanFile { path, content }) {
        Ok(report) if report.is_safe => None,
        Ok(report) => Some(format!(
            "Skill '{}' content at {path} failed security scan (max severity: {}); refusing to serve",
            skill.name, report.max_severity,
        )),
        Err(_) => Some(format!(
            "clawcare is not installed; refusing to serve skill '{}' from external source ({source}) without a security scan",
            skill.name,
        )),
    }
}

impl crate::registry::Registry {
    /// Persist the ordered completions from one page for an admitted session.
    pub async fn record_delivery_completion(
        &self,
        session_id: Uuid,
        completed: &[Completion<'_>],
    ) -> Result<(), DomainError> {
        if completed.is_empty() {
            return Ok(());
        }
        let mut skills = Vec::new();
        let mut references = Vec::new();
        let mut levels = Map::new();
        for Completion { identity, level } in completed {
            // Delivered reference identities use the validated `skill:path` form.
            if identity.contains(':') {
                references.push((*identity).to_owned());
            } else {
                skills.push((*identity).to_owned());
                if let Some(level) = level {
                    let key = format!("{}_level", identity.replace('-', "_"));
                    levels.insert(key, Value::String((*level).to_owned()));
                }
            }
        }
        let lock = SessionVariableMutation { session_id };
        self.pool()
            .transaction(Some(&lock), async |tx| {
                record_skills_used(tx, session_id, &skills).await?;
                append_to_set_variable_in(tx, session_id, "loaded_skills", &skills, true).await?;
                append_to_set_variable_in(
                    tx,
                    session_id,
                    "loaded_skill_references",
                    &references,
                    true,
                )
                .await?;
                merge_variables_in(tx, session_id, &levels).await
            })
            .await
            .map_err(|error| match error {
                SessionVariableError::Transaction(error) => Failure::from(error).into(),
                error => DomainError::internal(error),
            })
    }

    /// Capture one live skill by name using the gateway's project context.
    pub async fn delivery_snapshot(
        &self,
        context: &ToolContext,
        name: &str,
    ) -> Result<Option<DeliverySnapshot>, DomainError> {
        let snapshot = self
            .delivery_snapshot_for_owners(context, None, &[name])
            .await?;
        Ok((!snapshot.documents.is_empty()).then_some(snapshot))
    }

    /// Resolve every owner used by an entry page in the same dispatch-project snapshot.
    pub(crate) async fn delivery_entry_snapshot(
        &self,
        context: &ToolContext,
        request: &DeliveryRequest,
    ) -> Result<DeliverySnapshot, DomainError> {
        let cursor = request.cursor.as_deref();
        let has_lookup =
            request.name.is_some() || request.skill_id.is_some() || request.level.is_some();
        if request.names.is_some()
            || request.levels.is_some()
            || cursor.is_some_and(|cursor| cursor.starts_with(BATCH_PREFIX))
        {
            if has_lookup {
                return Ok(DeliverySnapshot::default());
            }
            let identities = match cursor {
                Some(cursor) if request.names.is_none() && request.levels.is_none() => {
                    decode_batch_cursor(cursor)
                        .ok()
                        .map(|state| Cow::Owned(state.names))
                }
                Some(_) => None,
                None => request.names.as_deref().map(Cow::Borrowed),
            };
            let Some(identities) = identities.filter(|names| names.len() <= batch::MAX_BATCH_NAMES)
            else {
                return Ok(DeliverySnapshot::default());
            };
            let mut seen = HashSet::new();
            let owners: Vec<&str> = identities
                .iter()
                .filter_map(|identity| batch::parse_requirement(identity).ok())
                .map(|requirement| requirement.skill)
                .filter(|name| seen.insert(*name))
                .collect();
            return self
                .delivery_snapshot_for_owners(context, None, &owners)
                .await;
        }
        let continuation;
        let (id, name) = match cursor {
            Some(_) if has_lookup => return Ok(DeliverySnapshot::default()),
            Some(cursor) => {
                let Ok(state) = decode_cursor(cursor, Kind::Skill) else {
                    return Ok(DeliverySnapshot::default());
                };
                continuation = state.skill_id;
                (Some(continuation.as_str()), None)
            }
            None => (request.skill_id.as_deref(), request.name.as_deref()),
        };
        // Match the stored ID's exact text while keeping the indexed UUID lookup.
        let id = id.and_then(|text| {
            Uuid::parse_str(text)
                .ok()
                .filter(|id| id.to_string() == text)
        });
        self.delivery_snapshot_for_owners(context, id, name.as_slice())
            .await
    }

    async fn delivery_snapshot_for_owners(
        &self,
        context: &ToolContext,
        id: Option<Uuid>,
        names: &[&str],
    ) -> Result<DeliverySnapshot, DomainError> {
        if id.is_none() && names.is_empty() {
            return Ok(DeliverySnapshot::default());
        }
        let project = delivery_project(context)?;
        let snapshot = self
            .pool()
            .read_snapshot(async |tx| -> Result<_, Failure> {
                let mut owners = Vec::new();
                if let Some(id) = id
                    && let Some(owner) = repo::delivery_owner(tx, id).await?
                {
                    owners.push(owner);
                }
                if owners.is_empty() {
                    for name in names {
                        if let Some(skill) = repo::by_name(tx, project, name).await?
                            && let Some(owner) = repo::delivery_owner(tx, skill.id).await?
                        {
                            owners.push(owner);
                        }
                    }
                }
                let mut documents = Vec::new();
                for owner in owners {
                    let files = delivery_companions(tx, owner.id).await?;
                    let owner_index = documents.len();
                    documents.push(owner);
                    for (path, content) in files {
                        documents.push(documents[owner_index].companion(path, content));
                    }
                }
                Ok(DeliverySnapshot {
                    documents,
                    reference_metadata: None,
                })
            })
            .await?;
        Ok(snapshot)
    }

    pub(crate) async fn delivery_reference_snapshot(
        &self,
        context: &ToolContext,
        request: &ReferenceRequest,
    ) -> Result<DeliverySnapshot, DomainError> {
        let continuation;
        let (id, name, path) = if let Some(cursor) = request.cursor.as_deref() {
            if request.name.is_some() || request.skill_id.is_some() || request.path.is_some() {
                return Ok(DeliverySnapshot::default());
            }
            let Ok(state) = decode_cursor(cursor, Kind::File) else {
                return Ok(DeliverySnapshot::default());
            };
            continuation = state;
            (
                Some(continuation.skill_id.as_str()),
                None,
                continuation.path.as_deref(),
            )
        } else {
            (
                request.skill_id.as_deref(),
                request.name.as_deref(),
                request.path.as_deref(),
            )
        };
        let Some(path) = path.filter(|path| !path.is_empty()) else {
            return Ok(DeliverySnapshot::default());
        };
        let id = id.and_then(|id| Uuid::parse_str(id).ok());
        let project = delivery_project(context)?;
        let snapshot = self
            .pool()
            .read_snapshot(async |tx| -> Result<_, Failure> {
                let mut owner = match id {
                    Some(id) => repo::delivery_owner(tx, id).await?,
                    None => None,
                };
                if owner.is_none()
                    && let Some(name) = name
                    && let Some(skill) = repo::by_name(tx, project, name).await?
                {
                    owner = repo::delivery_owner(tx, skill.id).await?;
                }
                let Some(owner) = owner else {
                    return Ok(DeliverySnapshot::default());
                };
                let mut snapshot = DeliverySnapshot::default();
                if let Some((content, metadata)) = delivery_companion(tx, owner.id, path).await? {
                    snapshot
                        .documents
                        .push(owner.companion(path.to_owned(), content));
                    snapshot.reference_metadata = Some(metadata);
                }
                snapshot.documents.push(owner);
                Ok(snapshot)
            })
            .await?;
        Ok(snapshot)
    }

    /// Python `get_by_name` for the caller's scope
    /// (`src/gobby/storage/skills/_metadata.py:293-362`): the live project row
    /// precedes the live global row of the same name.
    pub async fn delivery_lookup(
        &self,
        project: Option<Uuid>,
        name: &str,
    ) -> Result<Option<SkillSummary>, DomainError> {
        let found = self
            .pool()
            .transaction(None, async |tx| -> Result<_, Failure> {
                Ok(repo::by_name(tx, project, name).await?)
            })
            .await?;
        Ok(found)
    }
}

pub(crate) fn delivery_project(context: &ToolContext) -> Result<Option<Uuid>, DomainError> {
    // Name lookup uses the dispatch project authorized by the gateway.
    context
        .project_id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| DomainError::new(DomainErrorClass::Validation, "Invalid project ID"))
}

/// Python `get_skill` (`get_skill.py:410-556`), batch requests included.
fn entry(
    documents: &[DeliveryDocument],
    request: &Value,
    scanner: &mut Scanner,
    track: Tracker<'_>,
) -> Result<Value, Value> {
    let cursor = text(request, "cursor")?;
    let names = present(request, "names");
    let levels = present(request, "levels");
    if names.is_some()
        || levels.is_some()
        || cursor.is_some_and(|cursor| cursor.starts_with(BATCH_PREFIX))
    {
        if ["name", "skill_id", "level"]
            .iter()
            .any(|key| present(request, key).is_some())
        {
            return Err(error(
                "invalid_request",
                "names and levels cannot be combined with name, skill_id or level",
                None,
            ));
        }
        return batch::deliver_batch(documents, names, levels, cursor, scanner, track);
    }
    let name = text(request, "name")?;
    let mut skill_id = text(request, "skill_id")?.map(str::to_owned);
    let level = text(request, "level")?;
    let mut state = None;
    if let Some(cursor) = cursor {
        if name.is_some() || skill_id.is_some() || level.is_some() {
            return Err(error(
                "invalid_cursor",
                CONTINUATION_WITH_LOOKUP,
                Some(RESTART_ENTRY),
            ));
        }
        let decoded =
            decode_cursor(cursor, Kind::Skill).map_err(|failure| fail(failure, RESTART_ENTRY))?;
        skill_id = Some(decoded.skill_id.clone());
        state = Some(decoded);
    } else if blank(skill_id.as_deref()) && blank(name) {
        return Err(error(
            "invalid_request",
            "Either name or skill_id is required",
            None,
        ));
    }
    // Python's resolver selects by id first, then by name.
    let by_id = skill_id.as_deref().and_then(|skill_id| {
        documents
            .iter()
            .find(|document| document.path.is_none() && document.id.to_string() == skill_id)
    });
    let found = by_id.or_else(|| {
        name.and_then(|name| {
            documents
                .iter()
                .find(|document| document.path.is_none() && document.name == name)
        })
    });
    let Some(skill) = found else {
        if state.is_some() {
            return Err(error(
                "stale_cursor",
                "Cursor skill no longer exists",
                Some(RESTART_ENTRY),
            ));
        }
        return Err(not_found("Skill", skill_id.as_deref(), name));
    };
    let (effective_level, view) = match &state {
        None => {
            let effective = resolve_level(skill, level)
                .map_err(|message| error("invalid_level", &message, None))?;
            (effective, requested_view(request))
        }
        Some(state) => (state.level.clone(), state.view),
    };
    let content = match &effective_level {
        Some(level) => format!("Active level: {level}\n\n{}", skill.content),
        None => skill.content.clone(),
    };
    let hash = sha256_hex(&content);
    if state
        .as_ref()
        .is_some_and(|state| state.content_hash != hash)
    {
        return Err(error(
            "stale_cursor",
            "Skill content changed after the cursor was issued",
            Some(RESTART_ENTRY),
        ));
    }
    if let Some(message) = serve_scan_error(scanner, skill, None, &content) {
        return Err(error("security_scan_failed", &message, None));
    }
    let state = state.unwrap_or_else(|| CursorState {
        kind: Kind::Skill,
        view,
        skill_id: skill.id.to_string(),
        path: None,
        level: effective_level,
        content_hash: hash.clone(),
        offset: 0,
    });
    let companions: Vec<(&str, usize)> = documents
        .iter()
        .filter(|document| document.id == skill.id)
        .filter_map(|document| {
            document
                .path
                .as_deref()
                .map(|path| (path, document.content.len()))
        })
        .collect();
    let (files, references) = document_projection(skill.id, &companions)
        .map_err(|failure| error("internal_error", failure.message(), None))?;
    let total = content.len();
    let metadata = if skill.metadata.is_null() {
        json!({})
    } else {
        skill.metadata.clone()
    };
    let result = build_content_page(
        &content,
        &state,
        |chunk, start, end, complete, next| match view {
            View::Brief => json!({
                "view": view.as_str(),
                "skill": brief_skill(skill, chunk),
                "page": {"complete": complete, "next_cursor": next},
                "references": references,
            }),
            View::Full => json!({
                "view": view.as_str(),
                "skill": {
                    "id": skill.id.to_string(),
                    "name": skill.name,
                    "description": skill.description,
                    "content": chunk,
                    "version": skill.version,
                    "license": skill.license,
                    "compatibility": skill.compatibility,
                    "allowed_tools": skill.allowed_tools,
                    "metadata": metadata,
                    "enabled": skill.enabled,
                    "source": {
                        "scope": skill.source_scope,
                        "type": skill.source_type,
                        "path": skill.source_path,
                        "ref": skill.source_ref,
                    },
                },
                "page": {
                    "start_byte": start,
                    "end_byte": end,
                    "total_bytes": total,
                    "complete": complete,
                    "next_cursor": next,
                    "content_hash": hash,
                },
                "files": files,
            }),
        },
    )
    .map_err(|failure| fail(failure, RESTART_ENTRY))?;
    if result["page"]["complete"] == true {
        track(&[Completion {
            identity: &skill.name,
            level: state.level.as_deref(),
        }]);
    }
    Ok(success(result))
}

/// Python `_brief_skill` omits empty compatibility and tool fields independently.
fn brief_skill(skill: &DeliveryDocument, content: &str) -> Value {
    let mut projected = json!({"name": skill.name, "content": content});
    if let Some(compatibility) = skill
        .compatibility
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        projected["compatibility"] = json!(compatibility);
    }
    if !skill.allowed_tools.is_empty() {
        projected["allowed_tools"] = json!(skill.allowed_tools);
    }
    projected
}

/// Python `get_skill_file` (`get_skill.py:592-730`).
fn reference(
    documents: &[DeliveryDocument],
    metadata: Option<&ReferenceMetadata>,
    request: &Value,
    scanner: &mut Scanner,
    track: Tracker<'_>,
) -> Result<Value, Value> {
    let cursor = text(request, "cursor")?;
    let mut path = text(request, "path")?.map(str::to_owned);
    let name = text(request, "name")?;
    let mut skill_id = text(request, "skill_id")?.map(str::to_owned);
    let mut state = None;
    if let Some(cursor) = cursor {
        if path.is_some() || name.is_some() || skill_id.is_some() {
            return Err(error(
                "invalid_cursor",
                CONTINUATION_WITH_LOOKUP,
                Some(RESTART_FILE),
            ));
        }
        let decoded =
            decode_cursor(cursor, Kind::File).map_err(|failure| fail(failure, RESTART_FILE))?;
        skill_id = Some(decoded.skill_id.clone());
        path.clone_from(&decoded.path);
        state = Some(decoded);
    } else {
        if blank(path.as_deref()) {
            return Err(error("invalid_request", "path is required", None));
        }
        if blank(skill_id.as_deref()) && blank(name) {
            return Err(error(
                "invalid_request",
                "Either name or skill_id is required",
                None,
            ));
        }
    }
    // Any document of the skill names it; its entry need not be present. Python
    // selects `WHERE id = %s` (`_metadata.py:266-269`), so a non-canonical UUID
    // spelling resolves. An unparsable id finds nothing by id and falls to the name.
    let by_id = skill_id
        .as_deref()
        .and_then(|skill_id| Uuid::parse_str(skill_id).ok())
        .and_then(|skill_id| {
            documents
                .iter()
                .filter(|document| document.id == skill_id)
                .min_by_key(|document| document.path.is_some())
        });
    let found = by_id.or_else(|| {
        name.filter(|name| !name.is_empty()).and_then(|name| {
            documents
                .iter()
                .find(|document| document.name == name && document.path.is_none())
                .or_else(|| documents.iter().find(|document| document.name == name))
        })
    });
    let Some(skill) = found else {
        if state.is_some() {
            return Err(error(
                "stale_cursor",
                "Cursor skill no longer exists",
                Some(RESTART_FILE),
            ));
        }
        return Err(not_found("Skill", skill_id.as_deref(), name));
    };
    let wanted = path.as_deref().unwrap_or_default();
    let Some(file) = documents
        .iter()
        .find(|document| document.id == skill.id && document.path.as_deref() == Some(wanted))
    else {
        if state.is_some() {
            return Err(error(
                "stale_cursor",
                "Cursor file no longer exists",
                Some(RESTART_FILE),
            ));
        }
        return Err(error(
            "not_found",
            &format!("File not found: {wanted}"),
            None,
        ));
    };
    let hash = sha256_hex(&file.content);
    if state
        .as_ref()
        .is_some_and(|state| state.content_hash != hash)
    {
        return Err(error(
            "stale_cursor",
            "Skill file content changed after the cursor was issued",
            Some(RESTART_FILE),
        ));
    }
    if let Some(message) = serve_scan_error(scanner, skill, Some(wanted), &file.content) {
        return Err(error("security_scan_failed", &message, None));
    }
    let view = state
        .as_ref()
        .map_or_else(|| requested_view(request), |state| state.view);
    let state = state.unwrap_or_else(|| CursorState {
        kind: Kind::File,
        view,
        skill_id: skill.id.to_string(),
        path: Some(wanted.to_owned()),
        level: None,
        content_hash: hash.clone(),
        offset: 0,
    });
    let total = file.content.len();
    let result = build_content_page(
        &file.content,
        &state,
        |chunk, start, end, complete, next| match view {
            View::Brief => json!({
                "view": view.as_str(),
                "file": {"skill_name": skill.name, "path": wanted, "content": chunk},
                "page": {"complete": complete, "next_cursor": next},
            }),
            View::Full => json!({
                "view": view.as_str(),
                "file": {
                    "skill_id": skill.id.to_string(),
                    "skill_name": skill.name,
                    "path": wanted,
                    "file_type": metadata.map_or_else(|| file_type(wanted), |file| file.file_type.as_str()),
                    "size_bytes": metadata.map_or_else(|| json!(total), |file| json!(file.size_bytes)),
                    "content_hash": metadata.map_or(hash.as_str(), |file| file.content_hash.as_str()),
                    "content": chunk,
                },
                "page": {
                    "start_byte": start,
                    "end_byte": end,
                    "total_bytes": total,
                    "complete": complete,
                    "next_cursor": next,
                    "content_hash": hash,
                },
            }),
        },
    )
    .map_err(|failure| fail(failure, RESTART_FILE))?;
    if result["page"]["complete"] == true {
        let identity = format!("{}:{wanted}", skill.name);
        // An identity Python cannot parse is not tracked.
        if batch::parse_requirement(&identity).is_ok() {
            track(&[Completion {
                identity: &identity,
                level: None,
            }]);
        }
    }
    Ok(success(result))
}

/// Python `_resolve_level` (`get_skill.py:238-250`).
fn resolve_level(
    skill: &DeliveryDocument,
    requested: Option<&str>,
) -> Result<Option<String>, String> {
    let gobby = skill.metadata.get("gobby").filter(|meta| meta.is_object());
    let levels = gobby
        .and_then(|meta| meta.get("levels"))
        .and_then(Value::as_array)
        .filter(|levels| !levels.is_empty());
    let Some(levels) = levels else {
        return match requested {
            Some(_) => Err(format!("Skill '{}' does not declare levels", skill.name)),
            None => Ok(None),
        };
    };
    let level_text = |level: &Value| {
        level
            .as_str()
            .map_or_else(|| level.to_string(), str::to_owned)
    };
    if let Some(requested) = requested
        && !levels.iter().any(|level| level.as_str() == Some(requested))
    {
        let valid: Vec<String> = levels.iter().map(level_text).collect();
        return Err(format!(
            "Invalid level '{requested}' for skill '{}'. Valid levels: {}",
            skill.name,
            valid.join(", ")
        ));
    }
    let default = gobby
        .and_then(|meta| meta.get("default_level"))
        .and_then(Value::as_str)
        .filter(|level| !level.is_empty());
    Ok(requested
        .filter(|level| !level.is_empty())
        .or(default)
        .map(str::to_owned)
        .or_else(|| levels.first().map(level_text)))
}

/// A request argument that is present and not null, as Python's `is not None`.
fn present<'a>(request: &'a Value, key: &str) -> Option<&'a Value> {
    request.get(key).filter(|value| !value.is_null())
}

fn text<'a>(request: &'a Value, key: &str) -> Result<Option<&'a str>, Value> {
    match present(request, key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(error(
            "invalid_request",
            &format!("{key} must be a string"),
            None,
        )),
    }
}

/// Python's falsy string: absent or empty.
fn blank(value: Option<&str>) -> bool {
    value.is_none_or(str::is_empty)
}

/// Python's `brief: bool = True`; an explicit null is falsy.
fn requested_view(request: &Value) -> View {
    if matches!(request.get("brief"), Some(Value::Null | Value::Bool(false))) {
        View::Full
    } else {
        View::Brief
    }
}

/// Python's `f"{what} not found: {skill_id or name}"`.
fn not_found(what: &str, skill_id: Option<&str>, name: Option<&str>) -> Value {
    let subject = skill_id
        .filter(|skill_id| !skill_id.is_empty())
        .or(name)
        .unwrap_or_default();
    error("not_found", &format!("{what} not found: {subject}"), None)
}

fn success(result: Value) -> Value {
    json!({"success": true, "result": result})
}

/// Python `_error` (`get_skill.py:164-172`).
fn error(error_code: &str, message: &str, restart: Option<&str>) -> Value {
    let mut response = json!({"success": false, "error_code": error_code, "message": message});
    if let Some(restart) = restart {
        response["restart"] = json!(restart);
    }
    response
}

fn fail(failure: Fail, restart: &str) -> Value {
    match failure {
        Fail::Cursor(message) => error("invalid_cursor", &message, Some(restart)),
        Fail::Internal(message) => error("internal_error", &message, None),
    }
}
