//! Project-root discovery and project-id reading.
//!
//! Shared helpers for crates that read Gobby project metadata without mutating it.

use anyhow::Context;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Canonical personal-project id. Matches the Python `PERSONAL_PROJECT_ID`.
pub const PERSONAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000060887";

/// Canonical global-project id. Matches the Python `GLOBAL_PROJECT_ID`.
pub const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";

/// Stable namespace for deterministic code-index UUIDs (symbols and overlay
/// project ids). Must match Python `CODE_INDEX_UUID_NAMESPACE` and the SQL
/// `gobby_agent_auth.code_index_project_id` helper:
/// `uuid.UUID("c0de1de0-0000-4000-8000-000000000000")`.
pub const CODE_INDEX_UUID_NAMESPACE: Uuid = Uuid::from_bytes([
    0xc0, 0xde, 0x1d, 0xe0, 0x00, 0x00, 0x40, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
]);

/// Parent linkage and pin provenance written into a worktree's or clone's
/// `.gobby/isolation.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolationMarker {
    pub parent_project_path: Option<String>,
    pub parent_project_id: Option<String>,
    pub pin: Option<IsolationPin>,
}

/// Complete pin provenance: the ancestor commit and where the ancestor checkout lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolationPin {
    pub base_commit: String,
    pub ancestor_checkout_path: String,
    pub ancestor_checkout_identity: String,
}

/// Walk up from `start` looking for a `.gobby` directory containing either
/// `project.json` or `gcode.json`. Returns the project root (the directory
/// containing `.gobby`) or `None` if no project is found before hitting the
/// filesystem root.
pub fn find_project_root(start: &Path) -> Option<PathBuf> {
    let mut dir = start;
    loop {
        let gobby_dir = dir.join(".gobby");
        if gobby_dir.join("project.json").exists() || gobby_dir.join("gcode.json").exists() {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
    }
}

/// Read the project id from `.gobby/project.json`, falling back to
/// `.gobby/gcode.json` for standalone code-index roots.
pub fn read_project_id(project_root: &Path) -> anyhow::Result<String> {
    let project_json = project_root.join(".gobby").join("project.json");
    if project_json.exists() {
        match read_project_id_from(&project_json) {
            Ok(project_id) => return Ok(project_id),
            Err(project_error) => {
                let gcode_json = project_root.join(".gobby").join("gcode.json");
                if !gcode_json.exists() {
                    return Err(project_error);
                }
                return read_project_id_from(&gcode_json).with_context(|| {
                    format!(
                        "failed to read project id from {} and fallback {}",
                        project_json.display(),
                        gcode_json.display()
                    )
                });
            }
        }
    }

    let gcode_json = project_root.join(".gobby").join("gcode.json");
    read_project_id_from(&gcode_json)
}

/// Generate a deterministic code-index ID from the canonical project root path.
/// Uses UUID5 with the same namespace as symbol IDs — key format (bare path)
/// differs from symbol keys so there's no collision risk.
pub fn code_index_id_for_root(root: &Path) -> String {
    let canonical = root
        .canonicalize()
        .unwrap_or_else(|_| absolute_fallback(root));
    code_index_id_for_canonical_root(&canonical)
}

/// The code-index ID of a root already in canonical form. The path is only hashed as a name;
/// nothing on disk is consulted.
pub fn code_index_id_for_canonical_root(canonical: &Path) -> String {
    Uuid::new_v5(
        &CODE_INDEX_UUID_NAMESPACE,
        canonical.to_string_lossy().as_bytes(),
    )
    .to_string()
}

/// Read the isolated-root marker from `.gobby/isolation.json`, if present.
///
/// Pin provenance is all-or-nothing: a marker that carries some but not all of
/// `base_commit`, `ancestor_checkout_path` and `ancestor_checkout_identity` is
/// rejected as a whole. A marker with none of them is a legacy overlay with no pin.
pub fn read_isolation_marker(project_root: &Path) -> Option<IsolationMarker> {
    let path = project_root.join(".gobby").join("isolation.json");
    parse_isolation_marker(&std::fs::read_to_string(path).ok()?)
}

/// The isolated-root marker the `contents` of a `.gobby/isolation.json` describe, by the same
/// rules as [`read_isolation_marker`].
pub fn parse_isolation_marker(contents: &str) -> Option<IsolationMarker> {
    let json: serde_json::Value = serde_json::from_str(contents).ok()?;
    let parent_project_path = string_field(&json, "parent_project_path");
    let parent_project_id = string_field(&json, "parent_project_id");
    let pin = match (
        string_field(&json, "base_commit"),
        string_field(&json, "ancestor_checkout_path"),
        string_field(&json, "ancestor_checkout_identity"),
    ) {
        (None, None, None) => None,
        (Some(base_commit), Some(ancestor_checkout_path), Some(ancestor_checkout_identity)) => {
            Some(IsolationPin {
                base_commit,
                ancestor_checkout_path,
                ancestor_checkout_identity,
            })
        }
        _ => return None,
    };

    if parent_project_path.is_some() || parent_project_id.is_some() {
        Some(IsolationMarker {
            parent_project_path,
            parent_project_id,
            pin,
        })
    } else {
        None
    }
}

/// A non-empty string field of the isolation marker, or `None` when absent or empty.
fn string_field(json: &serde_json::Value, key: &str) -> Option<String> {
    json.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Resolve a marker's `parent_project_path` relative to the isolated root.
pub fn resolve_parent_project_root(root: &Path, parent_project_path: &str) -> PathBuf {
    let parent = PathBuf::from(parent_project_path);
    let parent = if parent.is_absolute() {
        parent
    } else {
        root.join(parent)
    };
    parent.canonicalize().unwrap_or(parent)
}

/// A marker whose parent resolves to the root itself describes a main checkout
/// that was once registered as its own parent, not an overlay.
pub fn is_self_referential_isolation_marker(marker: &IsolationMarker, root: &Path) -> bool {
    let Some(parent_project_path) = marker.parent_project_path.as_deref() else {
        return false;
    };
    resolve_parent_project_root(root, parent_project_path) == root
}

/// The code-index overlay id a caller working in `project_root` must bind to.
///
/// `Some` only when the root carries a complete, non-self-referential isolation
/// marker; the main checkout and malformed markers yield `None`, so the caller
/// falls back to the parent project scope. The value is the same
/// `code_index_id_for_root` the indexer uses for `ProjectIndexScope::Overlay`.
pub fn code_overlay_project_id(project_root: &Path) -> Option<String> {
    let root = project_root
        .canonicalize()
        .unwrap_or_else(|_| absolute_fallback(project_root));
    let marker = read_isolation_marker(&root)?;
    if marker.parent_project_path.is_none() || marker.parent_project_id.is_none() {
        return None;
    }
    if is_self_referential_isolation_marker(&marker, &root) {
        return None;
    }
    Some(code_index_id_for_root(&root))
}

/// Absolute form of `path` for identity hashing when canonicalization fails.
pub fn absolute_fallback(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(path)
    }
}

fn read_project_id_from(path: &Path) -> anyhow::Result<String> {
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let json: serde_json::Value = serde_json::from_str(&contents)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    project_id_field(&json).with_context(|| format!("'id' field not found in {}", path.display()))
}

/// The project id in the `contents` of a `.gobby/project.json` or `.gobby/gcode.json`.
pub fn parse_project_id(contents: &str) -> anyhow::Result<String> {
    let json: serde_json::Value = serde_json::from_str(contents).context("failed to parse")?;
    project_id_field(&json).context("'id' field not found")
}

fn project_id_field(json: &serde_json::Value) -> Option<String> {
    json.get("id").and_then(|v| v.as_str()).map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn read_project_id_is_non_destructive() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let gobby_dir = tmp.path().join(".gobby");
        fs::create_dir(&gobby_dir).expect("create .gobby");
        let project_json = gobby_dir.join("project.json");
        let contents = r#"{
  "id": "project-id",
  "name": "example"
}
"#;
        fs::write(&project_json, contents).expect("write project json");

        let project_id = read_project_id(tmp.path()).expect("read project id");

        assert_eq!(project_id, "project-id");
        assert_eq!(
            fs::read_to_string(&project_json).expect("read project json"),
            contents
        );
    }

    #[test]
    fn read_project_id_falls_back_to_gcode_json_root_marker() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let nested = tmp.path().join("src").join("bin");
        let gobby_dir = tmp.path().join(".gobby");
        fs::create_dir(&gobby_dir).expect("create .gobby");
        fs::create_dir_all(&nested).expect("create nested");
        fs::write(
            gobby_dir.join("gcode.json"),
            r#"{
  "id": "standalone-code-index",
  "name": "example"
}
"#,
        )
        .expect("write gcode json");

        assert_eq!(find_project_root(&nested).as_deref(), Some(tmp.path()));
        assert_eq!(
            read_project_id(tmp.path()).expect("read gcode project id"),
            "standalone-code-index"
        );
    }

    #[test]
    fn overlay_requires_a_complete_foreign_isolation_marker() {
        let parent = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let gobby = dir.path().join(".gobby");
        fs::create_dir_all(&gobby).unwrap();
        let project_json = gobby.join("project.json");
        let marker = gobby.join("isolation.json");

        fs::write(&project_json, r#"{"id": "parent-id"}"#).unwrap();
        assert_eq!(code_overlay_project_id(dir.path()), None);

        fs::write(&marker, r#"{"parent_project_id": "parent-id"}"#).unwrap();
        assert_eq!(code_overlay_project_id(dir.path()), None, "half marker");

        fs::write(
            &marker,
            format!(
                r#"{{"parent_project_path": "{}", "parent_project_id": "parent-id"}}"#,
                dir.path().display()
            ),
        )
        .unwrap();
        assert_eq!(
            code_overlay_project_id(dir.path()),
            None,
            "self-referential marker"
        );

        fs::write(
            &marker,
            format!(
                r#"{{"parent_project_path": "{}", "parent_project_id": "parent-id"}}"#,
                parent.path().display()
            ),
        )
        .unwrap();
        assert_eq!(
            code_overlay_project_id(dir.path()),
            Some(code_index_id_for_root(dir.path()))
        );
        assert_eq!(read_project_id(dir.path()).unwrap(), "parent-id");
    }

    #[test]
    fn isolation_marker_exposes_complete_pin_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let gobby = dir.path().join(".gobby");
        fs::create_dir_all(&gobby).unwrap();
        fs::write(
            gobby.join("isolation.json"),
            r#"{
  "parent_project_path": "/parent",
  "parent_project_id": "parent-id",
  "base_commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "ancestor_checkout_path": "/parent",
  "ancestor_checkout_identity": "parent-id"
}"#,
        )
        .unwrap();

        let marker = read_isolation_marker(dir.path()).expect("complete marker");

        assert_eq!(
            marker.pin,
            Some(IsolationPin {
                base_commit: "a".repeat(40),
                ancestor_checkout_path: "/parent".to_string(),
                ancestor_checkout_identity: "parent-id".to_string(),
            })
        );
    }

    #[test]
    fn isolation_marker_rejects_partial_pin_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let gobby = dir.path().join(".gobby");
        fs::create_dir_all(&gobby).unwrap();
        fs::write(
            gobby.join("isolation.json"),
            r#"{"parent_project_path": "/parent", "parent_project_id": "parent-id", "base_commit": "aaaa"}"#,
        )
        .unwrap();

        assert_eq!(
            read_isolation_marker(dir.path()),
            None,
            "partial pin provenance"
        );
        assert_eq!(
            code_overlay_project_id(dir.path()),
            None,
            "partial pin provenance"
        );
    }

    #[test]
    fn missing_project_id_error_mentions_id_key() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let gobby_dir = tmp.path().join(".gobby");
        fs::create_dir(&gobby_dir).expect("create .gobby");
        fs::write(gobby_dir.join("project.json"), r#"{"name":"example"}"#)
            .expect("write project json");

        let error = read_project_id(tmp.path()).expect_err("project id is missing");

        assert!(error.to_string().contains("'id' field not found"));
    }

    #[test]
    fn read_project_id_falls_back_to_gcode_json_when_project_json_is_bad() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let gobby_dir = tmp.path().join(".gobby");
        fs::create_dir(&gobby_dir).expect("create .gobby");
        fs::write(gobby_dir.join("project.json"), r#"{"name":"example"}"#)
            .expect("write project json");
        fs::write(
            gobby_dir.join("gcode.json"),
            r#"{"id":"standalone-fallback"}"#,
        )
        .expect("write gcode json");

        assert_eq!(
            read_project_id(tmp.path()).expect("read fallback project id"),
            "standalone-fallback"
        );
    }

    #[test]
    fn read_project_id_falls_back_to_gcode_json_when_project_json_is_malformed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let gobby_dir = tmp.path().join(".gobby");
        fs::create_dir(&gobby_dir).expect("create .gobby");
        fs::write(gobby_dir.join("project.json"), r#"{"id":"broken""#)
            .expect("write malformed project json");
        fs::write(
            gobby_dir.join("gcode.json"),
            r#"{"id":"standalone-fallback"}"#,
        )
        .expect("write gcode json");

        assert_eq!(
            read_project_id(tmp.path()).expect("read fallback project id"),
            "standalone-fallback"
        );
    }
}
