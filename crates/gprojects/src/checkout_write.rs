//! Validates and publishes a checkout file write through its held parent directory.

#[cfg(unix)]
use std::ffi::OsStr;
#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::{self, Read as _, Write as _};
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
#[cfg(unix)]
use std::path::Path;

use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
#[cfg(unix)]
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Request, Response, StatusCode};
use futures_util::StreamExt as _;
#[cfg(unix)]
use gobby_core::admission::scoped_get;
use gobby_core::admission::{
    Admission, Caller, Refusal, json_decode_error, json_media_type, json_text, of,
};
#[cfg(unix)]
use gobby_core::checkout_paths::{PathError, Target};
#[cfg(unix)]
use gobby_core::route_family::ProxiedCheck;
use gobby_core::route_family::{PathMatch, RouteClaim};
#[cfg(unix)]
use rustix::fs::{
    Access, AtFlags, FileType, Mode, OFlags, Stat, accessat, fchmod, mkdirat, openat, renameat,
    statat, unlinkat,
};
#[cfg(unix)]
use rustix::io::Errno;
use serde_json::{Value, json};
#[cfg(unix)]
use uuid::Uuid;

use crate::checkout_files::checkout_root;
use crate::services::ProjectServices;
#[cfg(unix)]
use crate::user_document::{Refused, blocking};
use crate::user_document::{admitted, claim, reply};

pub(crate) const PATH: &str = "/api/files/write";
pub(crate) const CLAIMS: &[RouteClaim] = &[claim(Method::POST, PathMatch::Exact(PATH))];

type WriteRefusal = Box<Response<Body>>;

pub(crate) async fn serve(
    services: Option<&ProjectServices>,
    request: Request<Body>,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let answer = async {
        let services =
            admitted(services, &parts).map_err(|refusal| Box::new(refusal.into_response()))?;
        if matches!(of(&parts), Admission::Admitted(Caller::BrowserConfined(_))) {
            return Err(Box::new(
                Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden"))
                    .into_response(),
            ));
        }
        let [project, path, content] =
            read_fields(&parts.headers, body, ["project_id", "path", "content"]).await?;
        let root = checkout_root(services, &project).await?;
        let size = content.len();
        let path = write(root, path, content).await?;
        Ok(reply(
            StatusCode::OK,
            &json!({"success": true, "size": size, "path": path}),
        ))
    };
    answer.await.unwrap_or_else(|refused| *refused)
}

#[cfg(unix)]
pub(crate) async fn check_proxied(
    services: &ProjectServices,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    use ProxiedCheck::{Mismatch, Skipped, Verified};

    if !status.is_success() {
        return Skipped;
    }
    let Ok([project, path, content]) =
        parse_fields(&parts.headers, request, ["project_id", "path", "content"])
    else {
        return Mismatch("checkout write request fields".into());
    };
    let Ok(root) = scoped_get(parts, || async {
        checkout_root(services, &project)
            .await
            .map(|root| Some((root, Some(project))))
    })
    .await
    else {
        return Skipped;
    };
    if status != StatusCode::OK {
        return Mismatch("checkout write response status".into());
    }
    let Ok(answer) = serde_json::from_slice::<Value>(response) else {
        return Mismatch("checkout write response body".into());
    };
    if answer["success"] != true || answer["path"].as_str() != Some(&path) {
        return Mismatch("checkout write response outcome".into());
    }
    if answer["size"].as_u64() != Some(content.len() as u64) {
        return Mismatch("/size".into());
    }
    let root = root.into_inner();
    blocking(move || {
        let target = write_target(&root, &path)?;
        let file = target
            .file()
            .map_err(path_refused)?
            .open()
            .map_err(path_refused)?;
        let metadata = file.metadata().map_err(io_refused)?;
        if metadata.nlink() != 1 {
            return Ok(Skipped);
        }
        let size = content.len() as u64;
        if metadata.len() != size {
            return Ok(Mismatch("checkout file size".into()));
        }
        let mut stored = Vec::new();
        file.take(size.saturating_add(1))
            .read_to_end(&mut stored)
            .map_err(io_refused)?;
        Ok(if stored == content.as_bytes() {
            Verified
        } else {
            Mismatch("checkout file bytes".into())
        })
    })
    .await
    .unwrap_or(Skipped)
}

async fn read_fields<const N: usize>(
    headers: &HeaderMap,
    body: Body,
    names: [&str; N],
) -> Result<[String; N], Box<Response<Body>>> {
    let bytes = to_bytes(body, usize::MAX)
        .await
        .map_err(|_| body_read_error())?;
    parse_fields(headers, &bytes, names)
}

pub(crate) async fn read_bounded_fields<const N: usize>(
    headers: &HeaderMap,
    body: Body,
    names: [&str; N],
    limit: usize,
) -> Result<[String; N], WriteRefusal> {
    let bytes = read_bounded_body(body, limit).await?;
    parse_fields(headers, &bytes, names)
}

pub(crate) async fn read_bounded_object(
    headers: &HeaderMap,
    body: Body,
    limit: usize,
) -> Result<serde_json::Map<String, Value>, WriteRefusal> {
    let bytes = read_bounded_body(body, limit).await?;
    parse_object(headers, &bytes)
}

async fn read_bounded_body(body: Body, limit: usize) -> Result<Vec<u8>, WriteRefusal> {
    let mut chunks = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|_| body_read_error())?;
        if chunk.len() > limit - bytes.len() {
            return Err(Box::new(reply(
                StatusCode::PAYLOAD_TOO_LARGE,
                &json!({"detail": "Project mutation body exceeds wire limit"}),
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn body_read_error() -> WriteRefusal {
    Box::new(reply(
        StatusCode::BAD_REQUEST,
        &json!({"detail": "There was an error parsing the body"}),
    ))
}

pub(crate) fn parse_object(
    headers: &HeaderMap,
    bytes: &[u8],
) -> Result<serde_json::Map<String, Value>, WriteRefusal> {
    let value: Value = if bytes.is_empty() {
        return Err(validation(
            json!([{"type": "missing", "loc": ["body"], "msg": "Field required", "input": null}]),
        ));
    } else if headers
        .get(CONTENT_TYPE)
        .is_none_or(|header| json_media_type(header.as_bytes()))
    {
        let text = json_text(bytes).ok_or_else(body_read_error)?;
        serde_json::from_str(&text).map_err(|error| {
            let (at, message) = json_decode_error(&text).unwrap_or((error.column().saturating_sub(1), "Invalid JSON"));
            validation(json!([{"type": "json_invalid", "loc": ["body", at], "msg": "JSON decode error", "input": {}, "ctx": {"error": message}}]))
        })?
    } else {
        Value::String(String::from_utf8_lossy(bytes).into_owned())
    };
    match value {
        Value::Object(fields) => Ok(fields),
        value => Err(validation(
            json!([{"type": "model_attributes_type", "loc": ["body"], "msg": "Input should be a valid dictionary or object to extract fields from", "input": value}]),
        )),
    }
}

pub(crate) fn parse_fields<const N: usize>(
    headers: &HeaderMap,
    bytes: &[u8],
    names: [&str; N],
) -> Result<[String; N], WriteRefusal> {
    let fields = parse_object(headers, bytes)?;
    let mut errors = Vec::new();
    let fields = names.map(|name| match fields.get(name) {
        Some(Value::String(value)) => value.clone(),
        Some(value) => {
            errors.push(json!({"type": "string_type", "loc": ["body", name], "msg": "Input should be a valid string", "input": value}));
            String::new()
        }
        None => {
            errors.push(json!({"type": "missing", "loc": ["body", name], "msg": "Field required", "input": fields}));
            String::new()
        }
    });
    if errors.is_empty() {
        Ok(fields)
    } else {
        Err(validation(json!(errors)))
    }
}

pub(crate) fn validation(errors: Value) -> WriteRefusal {
    Box::new(reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": errors}),
    ))
}

#[cfg(not(unix))]
async fn write(_root: String, _path: String, _content: String) -> Result<String, WriteRefusal> {
    Err(Box::new(reply(
        StatusCode::NOT_IMPLEMENTED,
        &json!({"detail": "checkout files are not supported on this platform"}),
    )))
}

#[cfg(unix)]
async fn write(root: String, path: String, content: String) -> Result<String, WriteRefusal> {
    blocking(move || {
        let target = write_target(&root, &path)?;
        let (parent, name) = target.parent().map_err(path_refused)?;
        publish_file(&parent, &name, content.as_bytes(), |directory| {
            File::from(directory.try_clone()?).sync_all()
        })?;
        Ok(path)
    })
    .await
    .map_err(|refusal| Box::new(refusal.into_response()))
}

#[cfg(unix)]
fn write_target(root: &str, path: &str) -> Result<Target, Refused> {
    if path.contains('\0') {
        return Err(Refused::Internal("the path holds a NUL".into()));
    }
    let target = Target::resolve(Path::new(root), path).map_err(path_refused)?;
    if target.relative.starts_with(".git") {
        return Err(Refused::detail(
            StatusCode::FORBIDDEN,
            "Cannot write to .git directory",
        ));
    }
    if target.relative.as_os_str().is_empty() {
        return Err(Refused::Internal("the checkout root is a directory".into()));
    }
    Ok(target)
}

#[cfg(unix)]
fn path_refused(error: PathError) -> Refused {
    match error {
        PathError::Outside => Refused::detail(StatusCode::FORBIDDEN, "Path traversal not allowed"),
        PathError::Missing => {
            Refused::detail(StatusCode::NOT_FOUND, "Parent directory does not exist")
        }
        PathError::Denied => Refused::detail(StatusCode::FORBIDDEN, "Permission denied"),
        PathError::Unopened(error) => Refused::Internal(error.to_string()),
    }
}

/// Renaming is the commit point. A failed directory sync leaves the complete new file visible.
#[cfg(unix)]
fn publish_file(
    parent: &OwnedFd,
    name: &OsStr,
    content: &[u8],
    sync_parent: impl FnOnce(&OwnedFd) -> io::Result<()>,
) -> Result<(), Refused> {
    let previous = existing_file(parent, name)?;
    if previous.is_some() {
        accessat(parent, name, Access::WRITE_OK, AtFlags::EACCESS).map_err(io_refused)?;
    }
    let stage = format!(".gobby-write-{}.tmp", Uuid::new_v4());
    mkdirat(parent, stage.as_str(), Mode::RWXU).map_err(io_refused)?;
    let published = (|| {
        let staging = openat(
            parent,
            stage.as_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io_refused)?;
        stage_and_rename(&staging, parent, name, previous, content)
    })();
    let cleaned = unlinkat(parent, stage.as_str(), AtFlags::REMOVEDIR);
    if let Err(error) = cleaned {
        tracing::warn!(
            errno = error.raw_os_error(),
            "checkout write staging directory cleanup failed"
        );
    }
    published?;
    sync_parent(parent)
        .and(cleaned.map_err(io::Error::from))
        .map_err(|error| {
            tracing::warn!(
                error_kind = ?error.kind(),
                "checkout file was replaced but publication could not be finalized"
            );
            Refused::detail(
                StatusCode::SERVICE_UNAVAILABLE,
                "File was replaced but its durability is uncertain",
            )
        })
}

#[cfg(unix)]
fn stage_and_rename(
    staging: &OwnedFd,
    parent: &OwnedFd,
    name: &OsStr,
    previous: Option<Stat>,
    content: &[u8],
) -> Result<(), Refused> {
    let mut file = File::from(
        openat(
            staging,
            "file",
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o666),
        )
        .map_err(io_refused)?,
    );
    let result = (|| {
        file.write_all(content).map_err(io_refused)?;
        if let Some(previous) = &previous {
            fchmod(&file, Mode::from_raw_mode(previous.st_mode & 0o777)).map_err(io_refused)?;
        }
        file.sync_all().map_err(io_refused)?;
        let identity = |stat: Stat| (stat.st_dev, stat.st_ino);
        if previous.map(identity) != existing_file(parent, name)?.map(identity) {
            return Err(Refused::detail(
                StatusCode::CONFLICT,
                "File changed before publication",
            ));
        }
        renameat(staging, "file", parent, name).map_err(io_refused)
    })();
    if result.is_err()
        && let Err(error) = unlinkat(staging, "file", AtFlags::empty())
    {
        tracing::warn!(
            errno = error.raw_os_error(),
            "checkout write staging file cleanup failed"
        );
    }
    result
}

#[cfg(unix)]
fn existing_file(parent: &OwnedFd, name: &OsStr) -> Result<Option<Stat>, Refused> {
    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => Ok(Some(stat)),
            FileType::Symlink => Err(path_refused(PathError::Outside)),
            _ => Err(Refused::Internal(
                "checkout write target is not a regular file".into(),
            )),
        },
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(io_refused(error)),
    }
}

#[cfg(unix)]
fn io_refused(error: impl std::fmt::Display) -> Refused {
    Refused::Internal(error.to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use std::cell::Cell;
    use std::fs;

    use super::*;

    #[test]
    fn publication_commit_point_is_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let parent = fs::File::open(dir.path()).unwrap().into();
        let target = dir.path().join("fixture.txt");
        let sync_called = Cell::new(false);
        fs::create_dir(&target).unwrap();
        fs::write(target.join("preserved.txt"), b"complete predecessor").unwrap();
        let name = target.file_name().unwrap();

        let result = publish_file(&parent, name, b"complete replacement", |_| {
            sync_called.set(true);
            Ok(())
        });
        assert!(result.is_err());
        assert!(!sync_called.get());
        assert_eq!(
            fs::read(target.join("preserved.txt")).unwrap(),
            b"complete predecessor"
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        fs::remove_dir_all(&target).unwrap();
        fs::write(&target, b"complete predecessor").unwrap();
        let result = publish_file(&parent, name, b"complete replacement", |_| {
            assert_eq!(fs::read(&target).unwrap(), b"complete replacement");
            Err(io::Error::other("fixture parent sync failure"))
        });
        let refusal = result.expect_err("post-publication sync failure must refuse");
        assert_eq!(
            refusal.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(fs::read(target).unwrap(), b"complete replacement");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
