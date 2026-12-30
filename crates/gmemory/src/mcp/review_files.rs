//! Dormant recall of confirmed review lessons for touched files.
//!
//! Paths are normalized as Python's review learning does. An absolute path is resolved
//! by Python's non-strict `realpath`, which only lstats and reads links, then made
//! relative to the nearest ancestor holding `.gobby/project.json`, or dropped.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    sync::{Arc, LazyLock},
};

use futures_util::{TryStreamExt, pin_mut};
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;
use tokio_postgres::types::ToSql;

use super::{
    descriptors::MemoryToolDescriptor,
    review_tools::{
        Advice, bounded_limit, error, guidance, python_line_break, python_space, tag_value, text,
    },
};
use crate::{
    graph::prompts::python_repr,
    model::normalize_timestamps,
    store::{self, MemoryStore, RECORD},
};

pub(crate) const RECALL_FOR_FILES: &str = "recall_review_lessons_for_files";
/// Python reads four candidate rows of each kind per wanted lesson.
const OVERFETCH: usize = 4;
/// Python's `ValueError` text for a NUL inside a path it lstats.
const NUL_IN_PATH: &str = "lstat: embedded null character in path";
/// The path normalizations and lstat, readlink and existence calls one request may make,
/// counted together. Python sets no bound.
const PROBE_BUDGET: usize = 4096;
const BUDGET_SPENT: &str = "path resolution budget exceeded";
/// Requests whose path work may run on the blocking pool at once.
const CONCURRENT_RESOLUTIONS: usize = 4;
const PATH_FIELDS: [&str; 13] = [
    "path",
    "paths",
    "file",
    "files",
    "file_path",
    "file_paths",
    "filename",
    "filenames",
    "changed_file",
    "changed_files",
    "evidence_path",
    "line_ref",
    "line_refs",
];

pub fn recall_for_files_descriptor() -> MemoryToolDescriptor {
    MemoryToolDescriptor {
        name: RECALL_FOR_FILES,
        brief: "Recall compact confirmed review lessons relevant to touched files.",
        description: "Recall compact confirmed review lessons relevant to touched files.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "file_paths": {"type": "array"},
                "file_paths_json": {"type": "string"},
                "project_id": {"type": "string"},
                "session_id": {"type": "string"},
                "limit": {"type": "integer", "default": 3}
            },
            "required": []
        }),
    }
}

pub(crate) async fn recall_for_files(
    store: &MemoryStore,
    project_id: &str,
    arguments: &Value,
) -> Value {
    let given = arguments.clone();
    // Python coerces the paths before the limit, so a path refusal wins.
    let resolved = off_executor(move || {
        let mut resolver = Resolver::new(PROBE_BUDGET);
        touched_paths(&given, &mut resolver).map(|touched| (touched, resolver))
    })
    .await;
    let (touched, resolver) = match resolved {
        Some(Ok(resolved)) => resolved,
        Some(Err(refusal)) => return error(&refusal),
        None => return error("Internal server error"),
    };
    let limit = match file_limit(arguments.get("limit")) {
        Ok(limit) => limit,
        Err(refusal) => return error(&refusal),
    };
    if touched.is_empty() {
        return json!({"success": true, "count": 0, "lessons": [], "message": ""});
    }
    let candidates = match candidates(store, project_id, &touched, limit).await {
        Ok(candidates) => candidates,
        Err(failure) => {
            tracing::warn!(
                error_class = super::surface::class(&failure),
                "Review-learning file recall failed"
            );
            return error("Internal server error");
        }
    };
    let lessons = match off_executor(move || lessons(&candidates, &touched, limit, resolver)).await
    {
        Some(Ok(lessons)) => lessons,
        Some(Err(refusal)) => return error(&refusal),
        None => return error("Internal server error"),
    };
    json!({
        "success": true,
        "count": lessons.len(),
        "lessons": lessons.iter().map(FileLesson::to_json).collect::<Vec<_>>(),
        "message": guidance(lessons.iter().map(|lesson| (lesson.path.as_str(), &lesson.advice))),
    })
}

/// The paths Python's `build_tags` tags a new lesson with: those of the finding and the
/// evidence, deduplicated, each normalized once more as `path_tag` does. `None` when the
/// blocking pool could not run the work.
pub(super) async fn lesson_paths(
    finding: Map<String, Value>,
    evidence: Map<String, Value>,
) -> Option<Result<Vec<String>, String>> {
    off_executor(move || {
        let mut resolver = Resolver::new(PROBE_BUDGET);
        let mut paths = Vec::new();
        for payload in [&finding, &evidence] {
            if !payload.is_empty() {
                paths.extend(mapping_paths(payload, &mut resolver)?);
            }
        }
        let mut tagged = Vec::new();
        for path in dedupe(paths, &mut resolver)? {
            let path = normalize(&path, &mut resolver)?;
            if !path.is_empty() {
                tagged.push(path);
            }
        }
        Ok(tagged)
    })
    .await
}

/// The first `limit` lessons the candidates yield, in candidate order.
fn lessons(
    candidates: &[(Value, Option<String>)],
    touched: &[String],
    limit: usize,
    mut resolver: Resolver,
) -> Result<Vec<FileLesson>, String> {
    let mut lessons = Vec::new();
    for (record, tagged) in candidates {
        if let Some(lesson) = FileLesson::build(record, touched, tagged.as_deref(), &mut resolver)?
        {
            lessons.push(lesson);
        }
        if lessons.len() >= limit {
            break;
        }
    }
    Ok(lessons)
}

/// Run path work on the blocking pool. The permit moves into the work, so the bound on
/// concurrent resolutions holds until the work ends, even after the caller is cancelled.
async fn off_executor<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    static PERMITS: LazyLock<Arc<Semaphore>> =
        LazyLock::new(|| Arc::new(Semaphore::new(CONCURRENT_RESOLUTIONS)));
    let permit = Arc::clone(&PERMITS).acquire_owned().await.ok()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .ok()
}

/// The path work one request may still do: each normalization and each metadata call
/// spends one probe.
struct Resolver {
    probes_left: usize,
}

impl Resolver {
    fn new(budget: usize) -> Self {
        Self {
            probes_left: budget,
        }
    }

    /// Spend one unit of path work, or refuse once the request's budget is gone.
    fn probe(&mut self) -> Result<(), String> {
        self.probes_left = self
            .probes_left
            .checked_sub(1)
            .ok_or_else(|| BUDGET_SPENT.to_owned())?;
        Ok(())
    }
}

/// Python's truth test, which decides whether a limit or JSON field counts as given.
pub(super) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(items) => !items.is_empty(),
    }
}

/// Python's `int(limit or 3)` clamped to 1-10, with its refusal texts.
fn file_limit(limit: Option<&Value>) -> Result<usize, String> {
    let Some(limit) = limit.filter(|limit| truthy(limit)) else {
        return Ok(3);
    };
    bounded_limit(limit, 10).ok_or_else(|| match limit {
        // Python quotes at most 200 characters of the refused text.
        Value::String(_) => format!(
            "invalid literal for int() with base 10: {}",
            python_repr(limit).chars().take(200).collect::<String>()
        ),
        other => format!(
            "int() argument must be a string, a bytes-like object or a real number, not '{}'",
            if other.is_array() { "list" } else { "dict" }
        ),
    })
}

fn touched_paths(arguments: &Value, resolver: &mut Resolver) -> Result<Vec<String>, String> {
    let mut values = Vec::new();
    if let Some(given) = arguments.get("file_paths").filter(|given| !given.is_null()) {
        path_input(given, &mut values);
    }
    if let Some(given) = arguments
        .get("file_paths_json")
        .filter(|given| truthy(given))
    {
        path_input(given, &mut values);
    }
    let mut touched: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for value in &values {
        let path = match value {
            Value::Null => String::new(),
            Value::String(text) => normalize(text, resolver)?,
            // Python's `str` of any other value is its `repr`.
            other => normalize(&python_repr(other), resolver)?,
        };
        if !path.is_empty() && seen.insert(path.clone()) {
            touched.push(path);
        }
    }
    Ok(touched)
}

/// A list gives its items, JSON text gives its parsed value, other text splits on commas.
fn path_input(value: &Value, values: &mut Vec<Value>) {
    match value {
        Value::Array(items) => values.extend(items.iter().cloned()),
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(parsed) => path_input(&parsed, values),
            Err(_) => values.extend(
                text.split(',')
                    .map(|item| item.trim_matches(python_space))
                    .filter(|item| !item.is_empty())
                    .map(|item| Value::String(item.to_owned())),
            ),
        },
        other => values.push(other.clone()),
    }
}

/// Python's `normalize_lesson_file_path`: a safe repo-relative path, or empty.
fn normalize(value: &str, resolver: &mut Resolver) -> Result<String, String> {
    resolver.probe()?;
    let text = value.trim_matches(python_space).trim_matches(['"', '\'']);
    if text.is_empty() {
        return Ok(String::new());
    }
    let text = text
        .strip_prefix("file://")
        .unwrap_or(text)
        .replace('\\', "/");
    let mut text = line_path(&text).unwrap_or(&text);
    while let Some(rest) = text.strip_prefix("./") {
        text = rest;
    }
    let relative;
    if text.starts_with('/') {
        match project_relative(text, resolver)? {
            Some(path) => relative = path,
            None => return Ok(String::new()),
        }
        text = &relative;
    }
    let parts: Vec<&str> = text
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.contains(&"..") {
        return Ok(String::new());
    }
    Ok(parts.join("/"))
}

/// The path before a `:line` or `:line:column` suffix, as Python's lazy line-reference
/// pattern finds it: `$` may stand before one final newline, and `.` crosses no newline.
/// The suffix holds at most two colons, so only the last two can start it: checking just
/// those, earlier first, keeps the scan linear.
fn line_path(text: &str) -> Option<&str> {
    let body = text.strip_suffix('\n').unwrap_or(text);
    if body.contains('\n') {
        return None;
    }
    let digits = |group: &str| !group.is_empty() && group.chars().all(decimal);
    let mut last_two: Vec<usize> = body.rmatch_indices(':').map(|(at, _)| at).take(2).collect();
    last_two.reverse();
    last_two
        .into_iter()
        .filter(|&at| at > 0)
        .find(|&at| {
            let mut groups = body[at + 1..].split(':');
            groups.next().is_some_and(digits)
                && groups.next().is_none_or(digits)
                && groups.next().is_none()
        })
        .map(|at| &text[..at])
}

/// Python's regular-expression `\d`: a Unicode decimal digit, as its `int` reads them.
fn decimal(character: char) -> bool {
    let mut buffer = [0; 4];
    gobby_core::session_ref::py_int(character.encode_utf8(&mut buffer)).is_ok()
}

/// The absolute path relative to the nearest project root above it, if any.
fn project_relative(text: &str, resolver: &mut Resolver) -> Result<Option<String>, String> {
    let absolute = realpath(text, resolver)?;
    // Python's root search resolves its start once more.
    let current = realpath(&absolute, resolver)?;
    let mut root = None;
    for dir in Path::new(&current).ancestors() {
        resolver.probe()?;
        if dir.join(".gobby").join("project.json").exists() {
            root = dir.to_str();
            break;
        }
    }
    let Some(root) = root else {
        return Ok(None);
    };
    let root = realpath(root, resolver)?;
    Ok(Path::new(&absolute)
        .strip_prefix(&root)
        .ok()
        .and_then(Path::to_str)
        .map(str::to_owned))
}

/// Python 3.14's non-strict `posixpath.realpath` for an absolute path: lstat and readlink
/// only, errors ignored, and a link met again before it resolves left as is.
fn realpath(filename: &str, resolver: &mut Resolver) -> Result<String, String> {
    // `None` marks that the link pushed beneath it has resolved.
    let mut rest: Vec<Option<String>> = filename
        .split('/')
        .rev()
        .map(|part| Some(part.to_owned()))
        .collect();
    let mut part_count = rest.len();
    let mut path = String::from("/");
    let mut seen: HashMap<String, Option<String>> = HashMap::new();
    while part_count > 0 {
        let Some(entry) = rest.pop() else { break };
        let Some(name) = entry else {
            if let Some(Some(link)) = rest.pop() {
                seen.insert(link, Some(path.clone()));
            }
            continue;
        };
        part_count -= 1;
        if name.is_empty() || name == "." {
            continue;
        }
        if name == ".." {
            path.truncate(path.rfind('/').unwrap_or(0));
            if path.is_empty() {
                path.push('/');
            }
            continue;
        }
        if name.contains('\0') {
            return Err(NUL_IN_PATH.to_owned());
        }
        let newpath = if path == "/" {
            format!("/{name}")
        } else {
            format!("{path}/{name}")
        };
        resolver.probe()?;
        let is_link =
            fs::symlink_metadata(&newpath).is_ok_and(|meta| meta.file_type().is_symlink());
        if !is_link {
            path = newpath;
            continue;
        }
        if let Some(resolved) = seen.get(&newpath) {
            // An unresolved entry means a loop; Python keeps the link's own path.
            path = resolved.clone().unwrap_or(newpath);
            continue;
        }
        // A target Python could only hold with escaped bytes is left unresolved.
        resolver.probe()?;
        let Some(target) = fs::read_link(&newpath)
            .ok()
            .and_then(|target| target.into_os_string().into_string().ok())
        else {
            path = newpath;
            continue;
        };
        if target.starts_with('/') {
            path = String::from("/");
        }
        seen.insert(newpath.clone(), None);
        rest.push(Some(newpath));
        rest.push(None);
        let before = rest.len();
        rest.extend(target.split('/').rev().map(|part| Some(part.to_owned())));
        part_count += rest.len() - before;
    }
    Ok(path)
}

#[derive(Default)]
struct Fields {
    pattern_id: String,
    principle: String,
    prevention: String,
    path: String,
}

impl Fields {
    /// Python's `^-\s+(?P<key>[a-zA-Z_]+):\s*(?P<value>.*)$` over each stripped line.
    fn of(content: &str) -> Self {
        let mut fields = Self::default();
        for line in content.split(python_line_break) {
            let Some(rest) = line.trim_matches(python_space).strip_prefix('-') else {
                continue;
            };
            let after = rest.trim_start_matches(python_space);
            if after.len() == rest.len() {
                continue;
            }
            let key_end = after
                .find(|c: char| !(c.is_ascii_alphabetic() || c == '_'))
                .unwrap_or(after.len());
            let (key, tail) = after.split_at(key_end);
            let Some(value) = tail.strip_prefix(':') else {
                continue;
            };
            let field = match key {
                "pattern_id" => &mut fields.pattern_id,
                "principle" => &mut fields.principle,
                "prevention" => &mut fields.prevention,
                "path" => &mut fields.path,
                _ => continue,
            };
            value.trim_matches(python_space).clone_into(field);
        }
        fields
    }
}

/// The JSON after the last `## Evidence` heading line, as Python reads it.
fn evidence(content: &str) -> Option<Value> {
    let end = std::iter::once(0)
        .chain(content.match_indices('\n').map(|(at, _)| at + 1))
        .filter_map(|start| {
            let rest = content[start..]
                .strip_prefix("## Evidence")?
                .trim_start_matches([' ', '\t']);
            let rest = rest.strip_prefix('\r').unwrap_or(rest);
            (rest.is_empty() || rest.starts_with('\n')).then(|| content.len() - rest.len())
        })
        .next_back()?;
    let raw = content[end..].trim_matches(python_space);
    if raw.is_empty() {
        return None;
    }
    serde_json::from_str(raw).ok()
}

fn path_field(key: &str) -> bool {
    let key = key.trim_matches(python_space).to_lowercase();
    PATH_FIELDS.contains(&key.as_str())
        || ["_path", "_paths", "_file", "_files"]
            .iter()
            .any(|suffix| key.ends_with(suffix))
}

/// Python's `extract_file_paths_from_mapping`, deduplicating at every level as it does.
fn mapping_paths(
    payload: &Map<String, Value>,
    resolver: &mut Resolver,
) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    for (key, value) in payload {
        if path_field(key) {
            paths.extend(path_values(value, resolver)?);
        } else if let Value::Object(inner) = value {
            paths.extend(mapping_paths(inner, resolver)?);
        } else if let Value::Array(items) = value {
            for item in items {
                if let Value::Object(inner) = item {
                    paths.extend(mapping_paths(inner, resolver)?);
                }
            }
        }
    }
    dedupe(paths, resolver)
}

fn path_values(value: &Value, resolver: &mut Resolver) -> Result<Vec<String>, String> {
    Ok(match value {
        Value::String(text) => Some(normalize(text, resolver)?)
            .filter(|path| !path.is_empty())
            .into_iter()
            .collect(),
        Value::Object(inner) => mapping_paths(inner, resolver)?,
        Value::Array(items) => {
            let mut paths = Vec::new();
            for item in items {
                paths.extend(path_values(item, resolver)?);
            }
            paths
        }
        _ => Vec::new(),
    })
}

fn dedupe(paths: Vec<String>, resolver: &mut Resolver) -> Result<Vec<String>, String> {
    let mut unique: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for path in paths {
        let path = normalize(&path, resolver)?;
        if !path.is_empty() && seen.insert(path.clone()) {
            unique.push(path);
        }
    }
    Ok(unique)
}

/// Python's `_match_evidence_path`: the first touched path equal to an evidence path once
/// both are normalized again, with that evidence path normalized. Python normalizes per
/// pair; normalizing each input once gives the same answer, because the result depends
/// only on the input.
fn matched_path(
    touched: &[String],
    evidence_paths: &[String],
    resolver: &mut Resolver,
) -> Result<Option<(String, String)>, String> {
    if evidence_paths.is_empty() {
        return Ok(None);
    }
    let mut lessons = HashSet::new();
    for (position, path) in touched.iter().enumerate() {
        let wanted = normalize(path, resolver)?;
        if position == 0 {
            // Python meets every evidence path, in order, while comparing the first touched
            // path, so a refusal it would raise is raised at the same point.
            for evidence_path in evidence_paths {
                let lesson = normalize(evidence_path, resolver)?;
                if !wanted.is_empty() && wanted == lesson {
                    return Ok(Some((path.clone(), lesson)));
                }
                lessons.insert(lesson);
            }
        } else if !wanted.is_empty() && lessons.contains(&wanted) {
            return Ok(Some((path.clone(), wanted)));
        }
    }
    Ok(None)
}

struct FileLesson {
    memory_id: String,
    /// The touched path, as the request normalized it once.
    path: String,
    /// The lesson's own path, which may differ from `path` after Python's second pass.
    evidence_path: String,
    advice: Advice,
}

impl FileLesson {
    fn build(
        record: &Value,
        touched: &[String],
        tagged: Option<&str>,
        resolver: &mut Resolver,
    ) -> Result<Option<Self>, String> {
        let content = text(record, "content");
        let fields = Fields::of(content);
        // Python keeps the field raw; matching normalizes it once.
        let mut evidence_paths: Vec<String> = Some(fields.path)
            .filter(|path| !path.is_empty())
            .into_iter()
            .collect();
        if let Some(Value::Object(payload)) = evidence(content) {
            evidence_paths.extend(mapping_paths(&payload, resolver)?);
        }
        let Some((path, evidence_path)) = matched_path(touched, &evidence_paths, resolver)?
            .or_else(|| tagged.map(|tagged| (tagged.to_owned(), tagged.to_owned())))
        else {
            return Ok(None);
        };
        let pattern_id = if fields.pattern_id.is_empty() {
            tag_value(record, "pattern:").to_owned()
        } else {
            fields.pattern_id
        };
        Ok(
            Advice::new(pattern_id, fields.principle, fields.prevention).map(|advice| Self {
                memory_id: text(record, "id").to_owned(),
                path,
                evidence_path,
                advice,
            }),
        )
    }

    fn to_json(&self) -> Value {
        json!({
            "memory_id": self.memory_id,
            "pattern_id": self.advice.pattern_id,
            "matched_file_path": self.path,
            "evidence_path": self.evidence_path,
            "principle": self.advice.principle,
            "prevention": self.advice.prevention,
            "do": self.advice.do_text,
            "avoid": self.advice.avoid,
        })
    }
}

/// Path-tagged rows, then unscoped rows, each the newest `OVERFETCH * limit`, each row
/// once, with the first touched path whose tag it carries.
async fn candidates(
    store: &MemoryStore,
    project_id: &str,
    touched: &[String],
    limit: usize,
) -> store::Result<Vec<(Value, Option<String>)>> {
    let sql = format!(
        "WITH touched AS (
            SELECT position, 'path:' || left(encode(sha256(path), 'hex'), 12) AS tag
            FROM unnest($2::bytea[]) WITH ORDINALITY AS given(path, position)
        ), eligible AS (
            SELECT m.* FROM memories AS m
            WHERE m.project_id = $1::text::uuid AND m.is_global IS FALSE
              AND m.deleted_at IS NULL AND m.memory_type = 'pattern'
              AND m.tags ?& ARRAY['review-lesson', 'confirmed']
              AND NOT (m.tags ? 'lesson-domain:plan')
        ), path_rows AS (
            SELECT e.*, 0 AS part FROM eligible AS e
            WHERE e.tags ?| (SELECT array_agg(tag) FROM touched)
            ORDER BY e.updated_at DESC, e.id LIMIT $3
        ), unscoped_rows AS (
            SELECT e.*, 1 AS part FROM eligible AS e
            WHERE e.tags ? 'scope:unscoped'
            ORDER BY e.updated_at DESC, e.id LIMIT $3
        )
        SELECT {RECORD}::text AS record,
            (SELECT min(t.position) FROM touched AS t WHERE m.tags ? t.tag) AS matched
        FROM (SELECT * FROM path_rows UNION ALL SELECT * FROM unscoped_rows) AS m
        ORDER BY m.part, m.updated_at DESC, m.id"
    );
    let paths: Vec<&[u8]> = touched.iter().map(String::as_bytes).collect();
    let fetch = i64::try_from(limit.saturating_mul(OVERFETCH)).unwrap_or(i64::MAX);
    let parameters: [&(dyn ToSql + Sync); 3] = [&project_id, &paths, &fetch];
    let connection = store.pool().get().await?;
    let rows = connection.query_raw(sql.as_str(), parameters).await?;
    pin_mut!(rows);
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    while let Some(row) = rows.try_next().await? {
        let mut record: Value = serde_json::from_str(row.try_get("record")?)?;
        normalize_timestamps(&mut record)?;
        if !seen.insert(text(&record, "id").to_owned()) {
            continue;
        }
        let matched: Option<i64> = row.try_get("matched")?;
        let tagged = matched
            .and_then(|position| usize::try_from(position - 1).ok())
            .and_then(|index| touched.get(index))
            .cloned();
        candidates.push((record, tagged));
    }
    Ok(candidates)
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::{BUDGET_SPENT, PROBE_BUDGET, Resolver, matched_path, normalize, touched_paths};

    fn owned(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    /// Python normalizes `foo:1:2:3` to `foo:1` on the request, then to `foo` when it
    /// compares, so the lesson path `foo` matches.
    #[test]
    fn matching_normalizes_both_paths_again() {
        let touched = [normalize("foo:1:2:3", &mut Resolver::new(1)).expect("relative path")];
        let found = matched_path(&touched, &owned(&["foo"]), &mut Resolver::new(2));
        assert_eq!(found, Ok(Some(("foo:1".to_owned(), "foo".to_owned()))));
    }

    /// The raw lesson field `foo:1:2:3` normalizes once to `foo:1`, which a touched `foo`
    /// does not match, as Python's `_match_evidence_path` returns no match.
    #[test]
    fn raw_lesson_field_normalizes_once() {
        let found = matched_path(
            &owned(&["foo"]),
            &owned(&["foo:1:2:3"]),
            &mut Resolver::new(2),
        );
        assert_eq!(found, Ok(None));
    }

    /// Matching normalizes each input once: three touched and three lesson paths cost six
    /// units, where per-pair normalization would cost eighteen. The first match in Python's
    /// order wins: touched paths outer, lesson paths inner.
    #[test]
    fn matching_normalizes_each_input_once() {
        let touched = owned(&["a.rs", "b.rs", "c.rs"]);
        let mut resolver = Resolver::new(6);
        let found = matched_path(&touched, &owned(&["x.rs", "c.rs", "b.rs"]), &mut resolver);
        assert_eq!(found, Ok(Some(("b.rs".to_owned(), "b.rs".to_owned()))));
        assert_eq!(resolver.probes_left, 1);

        let missing = matched_path(
            &touched,
            &owned(&["x.rs", "y.rs", "z.rs"]),
            &mut Resolver::new(5),
        );
        assert_eq!(missing, Err(BUDGET_SPENT.to_owned()));
    }

    /// Relative paths spend the shared budget too, so a long caller list stops at it.
    #[test]
    fn relative_paths_spend_the_budget() {
        let arguments = serde_json::json!({"file_paths": ["a.rs", "b.rs", "c.rs"]});
        let mut resolver = Resolver::new(2);
        assert_eq!(
            touched_paths(&arguments, &mut resolver),
            Err(BUDGET_SPENT.to_owned())
        );
    }

    /// Each distinct link costs an lstat and a readlink, so a long chain exhausts a small
    /// budget and stops there, while the request budget resolves it.
    #[test]
    fn link_chain_stops_at_the_probe_budget() {
        let dir = std::env::temp_dir().join(format!("gmemory-probe-budget-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch directory");
        for index in 0..64 {
            symlink(
                format!("link{}", index + 1),
                dir.join(format!("link{index}")),
            )
            .expect("chain link");
        }
        let start = dir.join("link0").join("lib.rs");
        let start = start.to_str().expect("UTF-8 scratch path");

        let mut small = Resolver::new(32);
        let refused = normalize(start, &mut small);
        let resolved = normalize(start, &mut Resolver::new(PROBE_BUDGET));
        fs::remove_dir_all(&dir).expect("scratch cleanup");

        assert_eq!(refused, Err(BUDGET_SPENT.to_owned()));
        assert_eq!(small.probes_left, 0);
        // No project root holds the scratch directory, so the resolved path is dropped.
        assert_eq!(resolved, Ok(String::new()));
    }
}
