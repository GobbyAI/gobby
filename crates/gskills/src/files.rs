//! Skill companion projections and writes, ported from Python's
//! `storage/skills/_files.py` with the `get_skill` manifest and `get_skill_files`
//! page projections. A skill is selected by id alone, as Python does; a
//! cross-project restriction is a Gobby rule over the tool call.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::registry::{Failure, Registry};
use crate::repo;

/// Python `MAX_MANIFEST_FILE_ENTRIES`.
const MAX_FILE_ENTRIES: i64 = 100;
/// Python `MAX_MANIFEST_DIRECTORY_ENTRIES`.
const MAX_DIRECTORY_ENTRIES: i64 = 20;
/// Python `MAX_MANIFEST_RESPONSE_BYTES`.
const MAX_PAGE_BYTES: usize = 15_000;
/// Python `MAX_EMBEDDED_MANIFEST_BYTES`.
const MAX_MANIFEST_BYTES: usize = 6_000;
/// Python `MAX_BRIEF_REFERENCES_BYTES`.
const MAX_REFERENCE_BYTES: usize = 4_000;
const SCRIPTS_NOTE: &str =
    "Use materialize_skill_scripts for execution and get_skill_file for individual reads.";

/// The live skill `$1`, selected by id alone as Python does. A cross-project
/// restriction is a Gobby rule over the tool call, never a clause here.
const LIVE_SKILL: &str = "s.id = $1 AND s.deleted_at IS NULL";

/// One listed file as Python projects it. The SQL below writes Python's
/// `MAX_SKILL_FILE_PATH_BYTES` (1024) inline.
const ENTRY: &str =
    "json_build_object('path', path, 'file_type', file_type, 'size_bytes', size_bytes)";

#[derive(Debug, Default)]
pub struct FileQuery<'a> {
    pub path_prefix: Option<&'a str>,
    pub after_path: Option<&'a str>,
    pub file_type: Option<&'a str>,
}

/// One revision of a skill: its content with the `files` manifest and brief
/// `references` projections, read by a single statement.
#[derive(Debug, PartialEq)]
pub struct FileSnapshot {
    pub content: String,
    pub manifest: Value,
    pub references: Value,
}

impl Registry {
    /// The skill's content with its manifest and references, all from one statement.
    /// The skill is selected by id; the caller's project does not narrow it.
    pub async fn file_snapshot(
        &self,
        _project: Option<Uuid>,
        skill_id: Uuid,
    ) -> Result<Option<FileSnapshot>, DomainError> {
        let sql = format!(
            "WITH skill AS (SELECT s.id, s.content FROM skills s WHERE {LIVE_SKILL}),
             live AS (
                 SELECT sf.path, sf.file_type, sf.size_bytes
                   FROM skill_files sf JOIN skill ON sf.skill_id = skill.id
                  WHERE sf.deleted_at IS NULL AND sf.file_type <> 'license'),
             listed AS (SELECT * FROM live WHERE file_type <> 'script' AND octet_length(path) <= 1024),
             scripts AS (SELECT * FROM live WHERE file_type = 'script' AND octet_length(path) <= 1024),
             dirs AS (
                 SELECT split_part(substr(path, length('scripts/') + 1), '/', 1) AS name,
                        count(*) AS file_count
                   FROM scripts GROUP BY 1)
             SELECT skill.content,
                    (SELECT count(*) FROM listed),
                    (SELECT COALESCE(json_agg({ENTRY} ORDER BY path), '[]'::json)::text
                       FROM (SELECT * FROM listed ORDER BY path LIMIT $2) page),
                    (SELECT count(*) FROM scripts),
                    (SELECT COALESCE(sum(size_bytes), 0)::bigint FROM scripts),
                    (SELECT count(*) FROM dirs),
                    (SELECT COALESCE(json_agg(json_build_array(name, file_count) ORDER BY name), '[]'::json)::text
                       FROM (SELECT * FROM dirs ORDER BY name LIMIT $3) page),
                    (SELECT count(*) FROM live WHERE octet_length(path) > 1024)
               FROM skill"
        );
        let rows = self
            .pool()
            .transaction(None, async |tx| -> Result<_, Failure> {
                Ok(tx
                    .query(
                        &sql,
                        &[&skill_id, &MAX_FILE_ENTRIES, &MAX_DIRECTORY_ENTRIES],
                    )
                    .await?)
            })
            .await?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        let entries = json_array(&row.get::<_, String>(2))?;
        let directories = json_array(&row.get::<_, String>(6))?
            .into_iter()
            .map(|pair| match pair {
                Value::Array(mut pair) if pair.len() == 2 => {
                    let count = pair.pop().and_then(|count| count.as_i64());
                    let name = pair.pop().and_then(|name| name.as_str().map(str::to_owned));
                    name.zip(count).ok_or_else(malformed)
                }
                _ => Err(malformed()),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let total: i64 = row.get(1);
        let references = brief_references(&entries, total)?;
        let scripts = Scripts {
            total: row.get(3),
            bytes: row.get(4),
            directory_total: row.get(5),
            directories,
        };
        let manifest = manifest(skill_id, entries, total, scripts, row.get(7))?;
        Ok(Some(FileSnapshot {
            content: row.get(0),
            manifest,
            references,
        }))
    }

    /// Python `get_skill_files`: one page of the skill's files under a path prefix,
    /// after a path, of one type, within the response byte budget.
    pub async fn file_page(
        &self,
        project: Option<Uuid>,
        skill_id: Uuid,
        query: FileQuery<'_>,
    ) -> Result<Option<Value>, DomainError> {
        self.file_page_for_lookup(project, Some(skill_id), None, query)
            .await
    }

    pub(crate) async fn file_page_for_lookup(
        &self,
        project: Option<Uuid>,
        skill_id: Option<Uuid>,
        name: Option<&str>,
        query: FileQuery<'_>,
    ) -> Result<Option<Value>, DomainError> {
        let pattern = format!("{}%", like_escape(query.path_prefix.unwrap_or("")));
        let sql = format!(
            r"WITH skill AS (SELECT s.id, s.name FROM skills s WHERE {LIVE_SKILL}),
             filtered AS (
                 SELECT sf.path, sf.file_type, sf.size_bytes
                   FROM skill_files sf JOIN skill ON sf.skill_id = skill.id
                  WHERE sf.deleted_at IS NULL AND sf.file_type <> 'license'
                    AND sf.path LIKE $2 ESCAPE '\'
                    AND ($3::text IS NULL OR sf.file_type = $3::text)),
             eligible AS (
                 SELECT * FROM filtered
                  WHERE octet_length(path) <= 1024 AND ($4::text IS NULL OR path > $4::text))
             SELECT skill.name,
                    (SELECT count(*) FROM eligible),
                    (SELECT count(*) FROM filtered WHERE octet_length(path) > 1024),
                    (SELECT COALESCE(json_agg({ENTRY} ORDER BY path), '[]'::json)::text
                       FROM (SELECT * FROM eligible ORDER BY path LIMIT $5) page)
               FROM skill"
        );
        let resolved = self
            .pool()
            .read_snapshot(async |tx| -> Result<_, Failure> {
                let page = async |id: Uuid| {
                    tx.query_opt(
                        &sql,
                        &[
                            &id,
                            &pattern,
                            &query.file_type,
                            &query.after_path,
                            &MAX_FILE_ENTRIES,
                        ],
                    )
                    .await
                };
                if let Some(id) = skill_id
                    && let Some(row) = page(id).await?
                {
                    return Ok(Some((id, row)));
                }
                if let Some(name) = name
                    && let Some(skill) = repo::by_name(tx, project, name).await?
                {
                    return Ok(page(skill.id).await?.map(|row| (skill.id, row)));
                }
                Ok(None)
            })
            .await?;
        let Some((skill_id, row)) = resolved else {
            return Ok(None);
        };
        let oversized: i64 = row.get(2);
        let mut page = json!({
            "success": true,
            "skill_id": skill_id,
            "name": row.get::<_, String>(0),
            "files": json_array(&row.get::<_, String>(3))?,
            "total_files": row.get::<_, i64>(1),
            "remaining_file_count": 0,
            "next_after_path": null,
            "omitted_oversized_path_count": oversized,
        });
        if oversized > 0 {
            page["warning"] = json!(oversized_warning(oversized));
        }
        fit_page(page).map(Some)
    }

    /// Python `update_skill_file`: replace a live companion file's content in the live
    /// skill selected by id. A missing skill or file reads as absent. The caller's
    /// project is accepted for the call's context and does not narrow the selection.
    pub async fn write_file(
        &self,
        _project: Option<Uuid>,
        skill_id: Uuid,
        path: &str,
        content: &str,
    ) -> Result<Option<Value>, DomainError> {
        if path.is_empty() {
            return Err(DomainError::new(
                DomainErrorClass::Validation,
                "Skill file path is required",
            ));
        }
        let size = i32::try_from(content.len()).map_err(DomainError::internal)?;
        let hash = sha256_hex(content);
        let sql = format!(
            "UPDATE skill_files sf
                SET content = $2, content_hash = $3, size_bytes = $4, updated_at = now()
               FROM skills s
              WHERE sf.skill_id = s.id AND {LIVE_SKILL}
                AND sf.path = $5 AND sf.deleted_at IS NULL
          RETURNING sf.path, sf.file_type, sf.size_bytes, sf.content_hash, sf.content"
        );
        let rows = self
            .pool()
            .transaction(None, async |tx| -> Result<_, Failure> {
                Ok(tx
                    .query(&sql, &[&skill_id, &content, &hash, &size, &path])
                    .await?)
            })
            .await?;
        Ok(rows.into_iter().next().map(|row| {
            json!({
                "path": row.get::<_, String>(0),
                "file_type": row.get::<_, String>(1),
                "size_bytes": row.get::<_, i32>(2),
                "content_hash": row.get::<_, String>(3),
                "content": row.get::<_, String>(4),
            })
        }))
    }
}

pub(crate) struct ReferenceMetadata {
    pub(crate) file_type: String,
    pub(crate) size_bytes: i32,
    pub(crate) content_hash: String,
}

pub(crate) async fn delivery_companion(
    tx: &Transaction<'_>,
    skill_id: Uuid,
    path: &str,
) -> Result<Option<(String, ReferenceMetadata)>, TransactionError> {
    let row = tx
        .query_opt(
            "SELECT content, file_type, size_bytes, content_hash FROM skill_files
          WHERE skill_id = $1 AND path = $2 AND deleted_at IS NULL",
            &[&skill_id, &path],
        )
        .await?;
    Ok(row.map(|row| {
        (
            row.get(0),
            ReferenceMetadata {
                file_type: row.get(1),
                size_bytes: row.get(2),
                content_hash: row.get(3),
            },
        )
    }))
}

/// Read complete companion bytes for an owner selected in this snapshot.
pub(crate) async fn delivery_companions(
    tx: &Transaction<'_>,
    skill_id: Uuid,
) -> Result<Vec<(String, String)>, TransactionError> {
    let rows = tx
        .query(
            "SELECT path, content FROM skill_files
              WHERE skill_id = $1 AND deleted_at IS NULL ORDER BY path",
            &[&skill_id],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

/// The `file_snapshot` manifest and brief references over companion files
/// already in hand as `(path, size in bytes)`, selected as its query selects.
pub(crate) fn document_projection(
    skill_id: Uuid,
    files: &[(&str, usize)],
) -> Result<(Value, Value), DomainError> {
    let within = |path: &str| path.len() <= 1024;
    let live: Vec<(&str, &'static str, usize)> = files
        .iter()
        .map(|&(path, size)| (path, file_type(path), size))
        .filter(|&(_, kind, _)| kind != "license")
        .collect();
    let mut listed: Vec<(&str, &'static str, usize)> = live
        .iter()
        .copied()
        .filter(|&(path, kind, _)| kind != "script" && within(path))
        .collect();
    listed.sort_by_key(|&(path, _, _)| path);
    let limit = usize::try_from(MAX_FILE_ENTRIES).map_err(DomainError::internal)?;
    let entries: Vec<Value> = listed
        .iter()
        .take(limit)
        .map(|&(path, kind, size)| json!({"path": path, "file_type": kind, "size_bytes": size}))
        .collect();
    let scripts: Vec<(&str, &'static str, usize)> = live
        .iter()
        .copied()
        .filter(|&(path, kind, _)| kind == "script" && within(path))
        .collect();
    let mut directories = BTreeMap::<String, i64>::new();
    for &(path, _, _) in &scripts {
        // `split_part(substr(path, length('scripts/') + 1), '/', 1)`.
        let rest: String = path.chars().skip("scripts/".len()).collect();
        let name = rest.split('/').next().unwrap_or_default().to_owned();
        *directories.entry(name).or_default() += 1;
    }
    let directory_limit = usize::try_from(MAX_DIRECTORY_ENTRIES).map_err(DomainError::internal)?;
    let script_bytes: usize = scripts.iter().map(|&(_, _, size)| size).sum();
    let summary = Scripts {
        total: count(scripts.len())?,
        bytes: i64::try_from(script_bytes).map_err(DomainError::internal)?,
        directory_total: count(directories.len())?,
        directories: directories.into_iter().take(directory_limit).collect(),
    };
    let oversized = count(live.iter().filter(|&&(path, _, _)| !within(path)).count())?;
    let total = count(listed.len())?;
    let references = brief_references(&entries, total)?;
    let manifest = manifest(skill_id, entries, total, summary, oversized)?;
    Ok((manifest, references))
}

/// Python `_classify_file` (`src/gobby/skills/_loader_files.py:81-96`).
pub(crate) fn file_type(path: &str) -> &'static str {
    const LICENSE_FILES: [&str; 6] = [
        "LICENSE",
        "LICENSE.txt",
        "LICENSE.md",
        "LICENCE",
        "LICENCE.txt",
        "LICENCE.md",
    ];
    let filename = path.rsplit('/').next().unwrap_or_default();
    if LICENSE_FILES.contains(&filename) {
        return "license";
    }
    match path.split_once('/') {
        Some((top, _)) => match top.to_lowercase().as_str() {
            "scripts" => "script",
            "references" | "reference" => "reference",
            "assets" => "asset",
            _ => "resource",
        },
        None => "resource",
    }
}

struct Scripts {
    total: i64,
    bytes: i64,
    directory_total: i64,
    directories: Vec<(String, i64)>,
}

/// Python `_build_manifest`: drop trailing entries, then the greatest directory, until
/// the projection fits its budget.
fn manifest(
    skill_id: Uuid,
    entries: Vec<Value>,
    total: i64,
    scripts: Scripts,
    oversized: i64,
) -> Result<Value, DomainError> {
    let listed = count(entries.len())?;
    let page_files: i64 = scripts.directories.iter().map(|(_, files)| files).sum();
    let shown_directories = count(scripts.directories.len())?;
    let per_directory: Map<String, Value> = scripts
        .directories
        .into_iter()
        .map(|(name, files)| (name, json!(files)))
        .collect();
    let mut manifest = json!({
        "entries": entries,
        "total_files": total,
        "remaining_file_count": total - listed,
        "scripts": {
            "total_files": scripts.total,
            "total_bytes": scripts.bytes,
            "per_top_level_dir": per_directory,
            "remaining_directory_count": scripts.directory_total - shown_directories,
            "remaining_file_count": scripts.total - page_files,
            "note": SCRIPTS_NOTE,
        },
        "omitted_oversized_path_count": oversized,
        "overflow_note": format!(
            "Use get_skill_files(skill_id='{skill_id}') with path_prefix and after_path to discover omitted entries."
        ),
    });
    if oversized > 0 {
        manifest["warning"] = json!(oversized_warning(oversized));
    }
    while encoded_size(&manifest)? > MAX_MANIFEST_BYTES {
        if array_mut(&mut manifest["entries"])?.pop().is_some() {
            add(&mut manifest["remaining_file_count"], 1)?;
            continue;
        }
        let directories = manifest["scripts"]["per_top_level_dir"]
            .as_object_mut()
            .ok_or_else(malformed)?;
        let Some(greatest) = directories.keys().max().cloned() else {
            return Err(budget(
                "Skill manifest metadata exceeds the response byte budget",
            ));
        };
        let files = directories
            .remove(&greatest)
            .and_then(|files| files.as_i64())
            .ok_or_else(malformed)?;
        add(&mut manifest["scripts"]["remaining_directory_count"], 1)?;
        add(&mut manifest["scripts"]["remaining_file_count"], files)?;
    }
    Ok(manifest)
}

/// Python `_brief_references`: reference entries in order while they fit the budget.
fn brief_references(entries: &[Value], total: i64) -> Result<Value, DomainError> {
    let candidates: Vec<Value> = entries
        .iter()
        .filter(|entry| entry["file_type"] == "reference")
        .map(|entry| json!({"path": entry["path"], "size_bytes": entry["size_bytes"]}))
        .collect();
    // `{"entries":[]}` and one comma between entries.
    let mut size = encoded_size(&json!({"entries": []}))?;
    let mut chosen = Vec::new();
    for candidate in &candidates {
        let added = encoded_size(candidate)? + usize::from(!chosen.is_empty());
        if size + added > MAX_REFERENCE_BYTES {
            break;
        }
        size += added;
        chosen.push(candidate.clone());
    }
    let remaining =
        count(candidates.len())? - count(chosen.len())? + (total - count(entries.len())?).max(0);
    let next = match chosen.last() {
        Some(last) if remaining > 0 => last["path"].clone(),
        _ => Value::Null,
    };
    Ok(json!({"entries": chosen, "remaining_count": remaining, "next_after_path": next}))
}

/// Python's page loop: recompute the continuation, then drop the last entry while the
/// page is over its budget.
fn fit_page(mut page: Value) -> Result<Value, DomainError> {
    let total = page["total_files"].as_i64().ok_or_else(malformed)?;
    loop {
        let files = page["files"].as_array().ok_or_else(malformed)?;
        let remaining = total - count(files.len())?;
        let next = match files.last() {
            Some(last) if remaining > 0 => last["path"].clone(),
            _ => Value::Null,
        };
        page["remaining_file_count"] = json!(remaining);
        page["next_after_path"] = next;
        if encoded_size(&page)? <= MAX_PAGE_BYTES {
            return Ok(page);
        }
        if array_mut(&mut page["files"])?.pop().is_none() {
            return Err(budget(
                "Skill file page metadata exceeds the response byte budget",
            ));
        }
    }
}

fn oversized_warning(count: i64) -> String {
    format!("{count} legacy file path(s) exceeded 1024 UTF-8 bytes and were omitted")
}

/// Python `_encoded_size`: compact JSON without ASCII escaping, in UTF-8 bytes.
fn encoded_size(value: &Value) -> Result<usize, DomainError> {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .map_err(DomainError::internal)
}

/// Python's LIKE escape for a literal prefix.
pub(crate) fn like_escape(prefix: &str) -> String {
    prefix
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

pub(crate) fn sha256_hex(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        // Writing into a String cannot fail.
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn json_array(text: &str) -> Result<Vec<Value>, DomainError> {
    match serde_json::from_str(text).map_err(DomainError::internal)? {
        Value::Array(items) => Ok(items),
        _ => Err(malformed()),
    }
}

fn array_mut(value: &mut Value) -> Result<&mut Vec<Value>, DomainError> {
    value.as_array_mut().ok_or_else(malformed)
}

fn add(value: &mut Value, by: i64) -> Result<(), DomainError> {
    let current = value.as_i64().ok_or_else(malformed)?;
    *value = json!(current + by);
    Ok(())
}

fn count(len: usize) -> Result<i64, DomainError> {
    i64::try_from(len).map_err(DomainError::internal)
}

fn budget(message: &'static str) -> DomainError {
    DomainError::new(DomainErrorClass::Internal, message)
}

fn malformed() -> DomainError {
    DomainError::new(
        DomainErrorClass::Internal,
        "the skill file projection is malformed",
    )
}
