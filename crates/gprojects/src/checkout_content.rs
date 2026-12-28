//! What the checkout routes answer once the checkout's root is known.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{self, Read as _};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::header::{CONTENT_SECURITY_POLICY, X_CONTENT_TYPE_OPTIONS};
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use futures_util::future::join;
use gobby_core::checkout_paths::{Child, FileEntry, PathError, Target, children};
use gobby_core::domain_error::DomainErrorClass;
use serde_json::{Value, json};

use super::{Query, Wanted};
use crate::attachments::content::{Content, respond};
use crate::attachments::{guessed_type, split_extension};
use crate::checkout_git;
use crate::errors::refused;
use crate::user_document::{Refused, blocking, reply};

const IMAGE_EXTENSIONS: [&str; 8] = [
    ".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".ico", ".bmp",
];

/// The files `read` describes and does not open, beside the images.
const BINARY_EXTENSIONS: [&str; 36] = [
    ".exe", ".dll", ".so", ".dylib", ".bin", ".o", ".a", ".zip", ".tar", ".gz", ".bz2", ".xz",
    ".7z", ".rar", ".woff", ".woff2", ".ttf", ".otf", ".eot", ".pdf", ".doc", ".docx", ".xls",
    ".xlsx", ".ppt", ".pptx", ".mp3", ".mp4", ".wav", ".avi", ".mov", ".mkv", ".flac", ".pyc",
    ".class", ".wasm",
];

pub(super) async fn answer(
    root: String,
    query: Query,
    headers: &HeaderMap,
) -> Result<Response<Body>, Refused> {
    read(PathBuf::from(root), None, query, headers).await
}

pub(super) async fn read(
    root: PathBuf,
    held: Option<OwnedFd>,
    query: Query,
    headers: &HeaderMap,
) -> Result<Response<Body>, Refused> {
    let Query { path, wanted, .. } = query;
    if path.contains('\0') {
        // Python raises on it.
        return Err(Refused::Internal("the path holds a NUL".into()));
    }
    let body = match wanted {
        Wanted::Tree => tree(root, held, path).await?,
        Wanted::Text { max_size } => {
            blocking(move || text(&root, held.as_ref(), &path, max_size)).await?
        }
        Wanted::Image => return image(root, held, path, headers).await,
        Wanted::GitStatus => checkout_git::status(root).await?,
        Wanted::GitDiff => checkout_git::diff(root, path).await?,
    };
    Ok(reply(StatusCode::OK, &body))
}

fn outside() -> Refused {
    refused(DomainErrorClass::Forbidden, "Path traversal not allowed")
}

fn denied() -> Refused {
    refused(DomainErrorClass::Forbidden, "Permission denied")
}

async fn tree(root: PathBuf, held: Option<OwnedFd>, path: String) -> Result<Value, Refused> {
    let listing = blocking(move || Listing::hold(&root, held.as_ref(), &path)).await?;
    listing.read().await
}

/// A directory to list and the checkout's root, both held open, so Git reads the checkout that is
/// listed.
struct Listing {
    root: OwnedFd,
    directory: OwnedFd,
    /// The directory's path below the root.
    relative: PathBuf,
}

impl Listing {
    fn hold(root: &Path, held: Option<&OwnedFd>, path: &str) -> Result<Self, Refused> {
        let open = |target: Target| {
            Ok(Self {
                root: target.root()?,
                relative: target.relative.clone(),
                directory: target.directory()?,
            })
        };
        resolve(root, held, path)
            .and_then(open)
            .map_err(|error| match error {
                PathError::Outside => outside(),
                PathError::Denied => denied(),
                PathError::Missing => {
                    refused(DomainErrorClass::Validation, "Path is not a directory")
                }
                PathError::Unopened(error) => Refused::Internal(error.to_string()),
            })
    }

    async fn read(self) -> Result<Value, Refused> {
        let git = git_files(&self.root).await;
        blocking(move || list(&self.directory, &self.relative, git.as_ref())).await
    }
}

/// The files Git tracks or would track, as raw paths below `root`. `None` when Git cannot say.
async fn git_files(root: &OwnedFd) -> Option<HashSet<Vec<u8>>> {
    let (tracked, untracked) = join(
        checkout_git::run(root, &["ls-files", "-z"]),
        checkout_git::run(root, &["ls-files", "--others", "--exclude-standard", "-z"]),
    )
    .await;
    let mut files = HashSet::new();
    for output in [tracked, untracked] {
        let output = output
            .inspect_err(|_| tracing::warn!("git ls-files did not run"))
            .ok()?;
        if !output.status.success() {
            return None;
        }
        files.extend(records(&output.stdout));
    }
    Some(files)
}

fn records(output: &[u8]) -> impl Iterator<Item = Vec<u8>> {
    output
        .split(|&byte| byte == 0)
        .filter(|record| !record.is_empty())
        .map(<[u8]>::to_vec)
}

/// The visible entries of the held directory, directories first, each group by lowercase name.
fn list(
    directory: &OwnedFd,
    relative: &Path,
    git: Option<&HashSet<Vec<u8>>>,
) -> Result<Value, Refused> {
    let failed = |error: io::Error| match error.kind() {
        io::ErrorKind::PermissionDenied => denied(),
        _ => Refused::Internal(format!("a directory was not listed: {error}")),
    };
    let mut found = children(directory).map_err(failed)?;
    found.sort_by_cached_key(|child| child.name.to_string_lossy().to_lowercase());
    let (mut directories, mut files) = (Vec::new(), Vec::new());
    for child in &found {
        let path = relative.join(&child.name);
        if !is_visible(&path, child, git) {
            continue;
        }
        let (Some(name), Some(path)) = (child.name.to_str(), path.to_str()) else {
            return Err(Refused::detail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Filename is not valid UTF-8",
            ));
        };
        if child.is_dir() {
            directories.push(json!({"name": name, "path": path, "is_dir": true}));
        } else {
            files.push(json!({
                "name": name,
                "path": path,
                "is_dir": false,
                "size": child.size().map_err(failed)?,
                "extension": extension(name),
            }));
        }
    }
    directories.append(&mut files);
    Ok(Value::Array(directories))
}

/// Whether the tree shows `path`. Nothing named or below `.git` is shown. With Git's files, a file
/// must be one of them and a directory must hold one.
fn is_visible(path: &Path, child: &Child, git: Option<&HashSet<Vec<u8>>>) -> bool {
    if path.iter().any(|name| name == ".git") {
        return false;
    }
    let Some(git) = git else {
        return true;
    };
    let path = path.as_os_str().as_bytes();
    if child.is_dir() {
        git.iter()
            .filter_map(|file| file.strip_prefix(path))
            .any(|rest| rest.starts_with(b"/"))
    } else {
        git.contains(path)
    }
}

/// The last extension of `name`, in lowercase.
fn extension(name: &str) -> String {
    split_extension(name).1.to_lowercase()
}

/// The regular file `path` names.
fn resolve(root: &Path, held: Option<&OwnedFd>, path: &str) -> Result<Target, PathError> {
    match held {
        Some(held) => Target::resolve_held(held, root, path),
        None => Target::resolve(root, path),
    }
}

fn file(root: &Path, held: Option<&OwnedFd>, path: &str) -> Result<FileEntry, Refused> {
    resolve(root, held, path)
        .and_then(Target::file)
        .map_err(|error| match error {
            PathError::Outside => outside(),
            PathError::Missing | PathError::Denied => {
                refused(DomainErrorClass::Missing, "File not found")
            }
            PathError::Unopened(error) => Refused::Internal(error.to_string()),
        })
}

fn mime(name: &OsStr) -> &'static str {
    guessed_type(&name.to_string_lossy()).unwrap_or("application/octet-stream")
}

/// A file's description, with at most `max_size` bytes of its text. A binary is never opened.
fn text(root: &Path, held: Option<&OwnedFd>, path: &str, max_size: u64) -> Result<Value, Refused> {
    let entry = file(root, held, path)?;
    // Python cannot encode such a name either.
    let name = entry
        .name
        .to_str()
        .ok_or_else(|| Refused::Internal("a file's name is not UTF-8".into()))?;
    let extension = extension(name);
    let is_image = IMAGE_EXTENSIONS.contains(&extension.as_str());
    let is_binary = is_image || BINARY_EXTENSIONS.contains(&extension.as_str());
    let (content, is_truncated) = if is_binary {
        (None, false)
    } else {
        let mut bytes = prefix(&entry, max_size + 1)?;
        let is_truncated = bytes.len() as u64 > max_size;
        if is_truncated {
            bytes.pop();
        }
        (
            Some(String::from_utf8_lossy(&bytes).into_owned()),
            is_truncated,
        )
    };
    Ok(json!({
        "size": entry.size,
        "truncated": is_truncated,
        "binary": is_binary,
        "image": is_image,
        "mime_type": mime(&entry.name),
        "extension": extension,
        "name": name,
        "content": content,
    }))
}

/// The first `limit` bytes of the file. The answer names no host error, so the log does.
fn prefix(entry: &FileEntry, limit: u64) -> Result<Vec<u8>, Refused> {
    let failed = |error: io::Error| {
        tracing::warn!(error_kind = ?error.kind(), "a checkout file was not read");
        refused(DomainErrorClass::Internal, "Failed to read file")
    };
    let file = entry.open().map_err(|error| match error {
        PathError::Outside => outside(),
        PathError::Unopened(error) => failed(error.into()),
        PathError::Missing | PathError::Denied => failed(io::ErrorKind::NotFound.into()),
    })?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).map_err(failed)?;
    Ok(bytes)
}

/// An image's bytes, read through the descriptor opened here. A script in an SVG does not run.
async fn image(
    root: PathBuf,
    held: Option<OwnedFd>,
    path: String,
    headers: &HeaderMap,
) -> Result<Response<Body>, Refused> {
    let (file, metadata, name) = blocking(move || {
        let entry = file(&root, held.as_ref(), &path)?;
        if !IMAGE_EXTENSIONS.contains(&extension(&entry.name.to_string_lossy()).as_str()) {
            return Err(refused(DomainErrorClass::Validation, "Not an image file"));
        }
        let unopened = |error: io::Error| {
            Refused::Internal(format!("a checkout image was not opened: {error}"))
        };
        let file = entry.open().map_err(|error| match error {
            PathError::Outside => outside(),
            PathError::Unopened(error) => unopened(error.into()),
            PathError::Missing | PathError::Denied => unopened(io::ErrorKind::NotFound.into()),
        })?;
        let metadata = file.metadata().map_err(unopened)?;
        Ok((file, metadata, entry.name))
    })
    .await?;
    let content = Content {
        size: metadata.len(),
        modified: metadata
            .modified()
            .map_err(|error| Refused::Internal(error.to_string()))?,
        mime: mime(&name),
        disposition: None,
    };
    let mut response = respond(content, headers, move |range| {
        // One chunk at a time, so the length fits.
        let mut bytes = vec![0; (range.end - range.start) as usize];
        file.read_exact_at(&mut bytes, range.start)?;
        Ok(bytes)
    })?;
    if response.status().is_success() && extension(&name.to_string_lossy()) == ".svg" {
        let fields = response.headers_mut();
        fields.insert(
            CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("sandbox; default-src 'none'"),
        );
        fields.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::*;

    /// A link's target outside the checkout is looked at for its size and is not opened.
    #[tokio::test]
    async fn a_link_that_leads_outside_keeps_its_size() {
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("target.txt");
        fs::write(&target, b"outside").unwrap();
        fs::set_permissions(&target, Permissions::from_mode(0o000)).unwrap();
        let root = tempfile::tempdir().unwrap();
        symlink(&target, root.path().join("link.md")).unwrap();
        let listed = tree(root.path().into(), None, String::new()).await;
        let link = json!({"name": "link.md", "path": "link.md", "is_dir": false, "size": 7, "extension": ".md"});
        assert_eq!(listed, Ok(json!([link])));
        let refused = Refused::detail(StatusCode::FORBIDDEN, "Path traversal not allowed");
        assert_eq!(text(root.path(), None, "link.md", 10), Err(refused));
    }

    /// A repository at `root` that holds `a.md` and `b.md` and ignores `ignored`.
    fn repository(root: &Path, ignored: &str) {
        let status = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .arg(root)
            .status()
            .unwrap();
        assert!(status.success());
        for (name, content) in [(".gitignore", ignored), ("a.md", ""), ("b.md", "")] {
            fs::write(root.join(name), content).unwrap();
        }
    }

    /// Both checkouts hold the same names, so only Git's answer tells them apart.
    #[tokio::test]
    async fn git_reads_the_checkout_that_is_listed() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("checkout");
        repository(&root, ".gitignore\nb.md\n");
        let held = Listing::hold(&root, None, "").unwrap();
        fs::rename(&root, parent.path().join("retired")).unwrap();
        repository(&root, ".gitignore\na.md\n");
        let listed = held.read().await;
        let local =
            json!({"name": "a.md", "path": "a.md", "is_dir": false, "size": 0, "extension": ".md"});
        assert_eq!(listed, Ok(json!([local])));
    }

    /// Python raises on the missing target.
    #[tokio::test]
    async fn a_dangling_link_fails_the_listing() {
        let root = tempfile::tempdir().unwrap();
        symlink("absent", root.path().join("link")).unwrap();
        let listed = tree(root.path().into(), None, String::new()).await;
        assert!(matches!(listed, Err(Refused::Internal(_))), "{listed:?}");
    }

    #[tokio::test]
    async fn an_image_that_cannot_be_opened_fails() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("locked.png");
        fs::write(&path, b"x").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o000)).unwrap();
        let answer = image(
            root.path().into(),
            None,
            "locked.png".into(),
            &HeaderMap::new(),
        )
        .await;
        assert!(
            matches!(answer, Err(Refused::Internal(_))),
            "{:?}",
            answer.map(|response| response.status())
        );
    }

    /// Such a directory cannot be held open, so what it holds reads as missing. Listing it is
    /// refused, as in Python.
    #[tokio::test]
    async fn a_directory_that_may_only_be_searched_hides_its_files() {
        let root = tempfile::tempdir().unwrap();
        let locked = root.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("file.txt"), b"x").unwrap();
        fs::set_permissions(&locked, Permissions::from_mode(0o311)).unwrap();
        let read = text(root.path(), None, "locked/file.txt", 10);
        let listed = tree(root.path().into(), None, "locked".into()).await;
        fs::set_permissions(&locked, Permissions::from_mode(0o755)).unwrap();
        let missing = Refused::detail(StatusCode::NOT_FOUND, "File not found");
        assert_eq!(read, Err(missing));
        let denied = Refused::detail(StatusCode::FORBIDDEN, "Permission denied");
        assert_eq!(listed, Err(denied));
    }

    /// File systems that refuse names that are not UTF-8 cannot show this through the route.
    #[test]
    fn git_records_are_raw_bytes() {
        let found: Vec<_> = records(b"a\nb\0\"c\\\0d\xff\0\0").collect();
        assert_eq!(found, [&b"a\nb"[..], b"\"c\\", b"d\xff"]);
        assert_eq!(records(b"").count(), 0);
    }
}
