//! Chat attachments: the routes under `/api/chat/attachments`.
//!
//! The bytes live in the files owner's `files_home` and the rows in the hub database. A
//! remote-mode daemon answers the limits itself and relays every other route to the owner.

pub mod cleanup;
pub(crate) mod content;
mod delete;
mod form;
pub mod namespace;
mod repository;
mod upload;

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub(crate) use repository::ChatAttachmentMutation;
pub(crate) use upload::check_proxied as check_upload;

use std::io;
use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, Response, StatusCode};
use gobby_core::family::ConfigEpoch;
use gobby_core::files_home::{FilesHome, FilesHomeError, Unlinked};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::{PathMatch, RouteClaim};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::files_owner::{AttachmentRoute, relay};
use crate::services::ProjectServices;
use crate::user_document::{Refused, admitted, claim, owned_root, reply};

fn warn_unlink_refused(outcome: &Result<Unlinked, FilesHomeError>) {
    let reason = match outcome {
        Ok(Unlinked::Removed | Unlinked::Missing) => return,
        Ok(Unlinked::Changed) => "changed",
        Ok(Unlinked::Conflict { .. }) => "conflict",
        Err(error) => error.class(),
    };
    tracing::warn!(reason, "attachment file was not removed");
}

/// The upload route.
pub const PATH: &str = "/api/chat/attachments";
/// The limits route.
pub const LIMITS_PATH: &str = "/api/chat/attachments/limits";
pub(crate) const HUB_PATH: &str = "/api/hub/chat/attachments";
pub(crate) const HUB_LIMITS_PATH: &str = "/api/hub/chat/attachments/limits";

/// What the content and delete paths start with. A claim cannot match an id in a path, so
/// [`serve`] passes on every other path below it.
const BELOW: &str = "/api/chat/attachments/";
const HUB_BELOW: &str = "/api/hub/chat/attachments/";

/// The attachment rows, answered after the refusal gate and the credential check.
pub const CLAIMS: &[RouteClaim] = &[
    claim(Method::GET, PathMatch::Exact(LIMITS_PATH)),
    claim(Method::POST, PathMatch::Exact(PATH)),
    claim(Method::GET, PathMatch::RawPrefix(BELOW)),
    claim(Method::DELETE, PathMatch::RawPrefix(BELOW)),
    claim(Method::GET, PathMatch::Exact(HUB_LIMITS_PATH)),
    claim(Method::POST, PathMatch::Exact(HUB_PATH)),
    claim(Method::GET, PathMatch::RawPrefix(HUB_BELOW)),
    claim(Method::DELETE, PathMatch::RawPrefix(HUB_BELOW)),
];

const MAX_FILE_BYTES_KEY: &str = "chat.attachment_max_file_bytes";
const DEFAULT_MAX_FILE_BYTES: u64 = 100_000_000;

/// The longest name a stored file has, in bytes.
const MAX_NAME_BYTES: usize = 255;
const DEFAULT_NAME: &str = "attachment";

/// Answers the claimed request, or returns one that names no attachment route. The caller is
/// checked first. A remote-mode daemon relays the request before it reads its id or body.
pub async fn serve(
    services: Option<&ProjectServices>,
    request: Request<Body>,
) -> Result<Request<Body>, Box<Response<Body>>> {
    let route = AttachmentRoute::of(request.method(), request.uri().path());
    let is_limits = request.method() == Method::GET
        && matches!(request.uri().path(), LIMITS_PATH | HUB_LIMITS_PATH);
    if route.is_none() && !is_limits {
        return Ok(request);
    }
    let (parts, body) = request.into_parts();
    let services = admitted(services, &parts).map_err(|refusal| refusal.into_response())?;
    let Some(route) = route else {
        let limit = max_file_bytes(&services.config_epoch());
        return Err(Box::new(reply(
            StatusCode::OK,
            &json!({ "max_file_bytes": limit }),
        )));
    };
    let request = Request::from_parts(parts, body);
    let root = match owned_root(services.home()).await {
        Ok(root) => root,
        Err(Refused::RemoteTarget) => {
            return Err(Box::new(match services.files_owner() {
                Some(owner) => relay(&*owner, route, request).await,
                None => unavailable("files owner unavailable").into_response(),
            }));
        }
        Err(refused) => return Err(Box::new(refused.into_response())),
    };
    Err(Box::new(match route {
        AttachmentRoute::Upload => upload::serve(services, root, request).await,
        AttachmentRoute::Content => content::serve(services, root, request).await,
        AttachmentRoute::Delete => delete::serve(services, root, request).await,
    }))
}

fn unavailable(detail: &str) -> Refused {
    Refused::detail(StatusCode::SERVICE_UNAVAILABLE, detail)
}

/// A database failure, with its SQLSTATE and without the statement's values.
pub(crate) fn database(error: TransactionError) -> Refused {
    let state = match &error {
        TransactionError::Server(source) => source.code().map(|code| code.code().to_owned()),
        _ => None,
    };
    Refused::Internal(format!("{error} (SQLSTATE {state:?})"))
}

fn serve_pool(services: &ProjectServices) -> Result<Arc<Pool>, Refused> {
    services
        .serve_pool()
        .cloned()
        .ok_or_else(|| unavailable("database unavailable"))
}

/// The id a content or delete path names.
fn addressed(path: &str) -> Result<Uuid, Refused> {
    attachment_suffix(path)
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|rest| rest.split('/').next())
        .and_then(|id| percent_encoding::percent_decode_str(id).decode_utf8().ok())
        .and_then(|id| Uuid::parse_str(&id).ok())
        .ok_or_else(|| Refused::detail(StatusCode::NOT_FOUND, "Invalid attachment_id"))
}

pub(crate) fn attachment_suffix(path: &str) -> Option<&str> {
    let suffix = path
        .strip_prefix(PATH)
        .or_else(|| path.strip_prefix(HUB_PATH))?;
    (suffix.is_empty() || suffix.starts_with('/')).then_some(suffix)
}

fn not_found() -> Refused {
    Refused::detail(StatusCode::NOT_FOUND, "Attachment not found")
}

pub(crate) async fn check_delete(
    services: &ProjectServices,
    path: &str,
    status: StatusCode,
    response: &[u8],
) -> gobby_core::route_family::ProxiedCheck {
    use gobby_core::route_family::ProxiedCheck;

    if status != StatusCode::OK {
        return ProxiedCheck::Skipped;
    }
    let Ok(body) = serde_json::from_slice::<Value>(response) else {
        return ProxiedCheck::Mismatch("/ok".into());
    };
    if body == json!({ "ok": false }) {
        return ProxiedCheck::Skipped;
    }
    if body != json!({ "ok": true }) {
        return ProxiedCheck::Mismatch("/ok".into());
    }
    let (Ok(id), Ok(pool)) = (addressed(path), serve_pool(services)) else {
        return ProxiedCheck::Skipped;
    };
    match repository::exists(&pool, id).await {
        Ok(true) => ProxiedCheck::Mismatch("attachment row remains".into()),
        // Once the row is gone, its owner and locator cannot be verified from this request.
        Ok(false) | Err(_) => ProxiedCheck::Skipped,
    }
}

fn hold(root: Option<&Path>) -> Result<FilesHome, FilesHomeError> {
    let root = root.ok_or_else(|| io::Error::other("files_home is not configured"))?;
    FilesHome::hold(root)
}

/// Whether opening a file failed because nothing holds its name.
fn is_missing(error: &FilesHomeError) -> bool {
    matches!(error, FilesHomeError::Io(error) if error.kind() == io::ErrorKind::NotFound)
}

/// The largest upload `epoch` allows. Python's fallback covers a value that is no positive
/// integer.
fn max_file_bytes(epoch: &ConfigEpoch) -> u64 {
    epoch
        .active_values
        .get(MAX_FILE_BYTES_KEY)
        .and_then(Value::as_u64)
        .filter(|&limit| limit > 0)
        .unwrap_or(DEFAULT_MAX_FILE_BYTES)
}

/// `name` as one path component of at most [`MAX_NAME_BYTES`] ASCII bytes. A name cut to that
/// length keeps its extension.
pub(crate) fn safe_name(name: &str) -> String {
    safe_part(name, DEFAULT_NAME)
}

/// [`safe_name`], with `fallback` for a name that has no safe part.
fn safe_part(name: &str, fallback: &str) -> String {
    let safe: String = name
        .replace('\0', "")
        .replace(['/', '\\'], "_")
        .trim_start_matches('.')
        .chars()
        .map(|character| match character {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '.' | '-' => character,
            _ => '_',
        })
        .collect();
    if safe.is_empty() {
        return fallback.to_owned();
    }
    if safe.len() <= MAX_NAME_BYTES {
        return safe;
    }
    let (stem, extension) = split_extension(&safe);
    let extension = &extension[..extension.len().min(MAX_NAME_BYTES - 1)];
    let stem = &stem[..stem.len().min(MAX_NAME_BYTES - extension.len())];
    match stem.trim_end_matches(['.', '_', '-']) {
        "" => fallback.to_owned(),
        stem => format!("{stem}{extension}"),
    }
}

/// `name` split before its last extension, as Python's `posixpath.splitext` splits it. Leading
/// dots begin no extension.
pub(crate) fn split_extension(name: &str) -> (&str, &str) {
    let base = name.rfind('/').map_or(0, |slash| slash + 1);
    let first = base + name[base..].len() - name[base..].trim_start_matches('.').len();
    let dot = name[first..].rfind('.').map(|dot| first + dot);
    name.split_at(dot.unwrap_or(name.len()))
}

/// The upload's MIME type without parameters: the declared one, or the one its extension names.
fn mime_type(declared: Option<&str>, filename: &str) -> String {
    let full = declared
        .filter(|declared| !declared.is_empty())
        .or_else(|| guessed_type(filename))
        .unwrap_or("application/octet-stream");
    let mime = full.split(';').next().unwrap_or_default().trim();
    if mime.is_empty() {
        "application/octet-stream".to_owned()
    } else {
        mime.to_lowercase()
    }
}

/// Python's `mimetypes.guess_type` over its built-in tables. A compression extension is skipped.
pub(crate) fn guessed_type(filename: &str) -> Option<&'static str> {
    let (stem, extension) = split_extension(filename);
    let name = match extension.to_ascii_lowercase().as_str() {
        ".svgz" => format!("{stem}.svg.gz"),
        ".tgz" | ".taz" | ".tz" => format!("{stem}.tar.gz"),
        ".tbz2" => format!("{stem}.tar.bz2"),
        ".txz" => format!("{stem}.tar.xz"),
        _ => filename.to_owned(),
    };
    let (stem, mut extension) = split_extension(&name);
    if matches!(extension, ".gz" | ".Z" | ".bz2" | ".xz" | ".br") {
        extension = split_extension(stem).1;
    }
    let extension = extension.strip_prefix('.')?.to_ascii_lowercase();
    MIME_TYPES
        .iter()
        .find(|(_, extensions)| extensions.split(' ').any(|known| known == extension))
        .map(|(mime, _)| *mime)
}

/// The type the first 512 bytes show, when they show one.
fn sniffed_type(sample: &[u8]) -> Option<&'static str> {
    let starts = |magics: &[&[u8]]| magics.iter().any(|magic| sample.starts_with(magic));
    if sample.is_empty() {
        None
    } else if starts(&[b"%PDF-"]) {
        Some("application/pdf")
    } else if starts(&[b"\x89PNG\r\n\x1a\n"]) {
        Some("image/png")
    } else if starts(&[b"\xff\xd8\xff"]) {
        Some("image/jpeg")
    } else if starts(&[b"GIF87a", b"GIF89a"]) {
        Some("image/gif")
    } else if starts(&[b"RIFF"]) && sample.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else if starts(&[b"PK\x03\x04", b"PK\x05\x06", b"PK\x07\x08"]) {
        Some("application/zip")
    } else if !sample.contains(&0) && std::str::from_utf8(sample).is_ok() {
        Some("text/plain")
    } else {
        None
    }
}

/// Whether `declared` is a text type, whose whole file must be UTF-8.
fn is_text(declared: &str) -> bool {
    declared.starts_with("text/")
        || matches!(
            declared,
            "application/json"
                | "application/javascript"
                | "application/typescript"
                | "application/xml"
                | "application/x-yaml"
                | "application/yaml"
        )
}

/// Whether content that shows `sniffed` may be stored as `declared`.
fn matches_declared(declared: &str, sniffed: &str) -> bool {
    declared == sniffed
        || matches!(declared, "application/octet-stream" | "binary/octet-stream")
        || (sniffed == "text/plain" && is_text(declared))
        || (sniffed == "application/zip"
            && matches!(
                declared,
                "application/epub+zip"
                    | "application/vnd.oasis.opendocument.text"
                    | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                    | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                    | "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            ))
}

/// The strict table Python 3.14's `mimetypes` builds in, as each type and its extensions. The
/// host's own MIME files, which Python also reads, are not.
const MIME_TYPES: &[(&str, &str)] = &[
    ("application/epub+zip", "epub"),
    ("application/gzip", "gz"),
    ("application/json", "json"),
    ("application/manifest+json", "webmanifest"),
    ("application/msword", "doc dot wiz"),
    ("application/n-quads", "nq"),
    ("application/n-triples", "nt"),
    ("application/octet-stream", "a bin dll exe o obj so"),
    ("application/oda", "oda"),
    ("application/ogg", "ogx"),
    ("application/pdf", "pdf"),
    ("application/pkcs7-mime", "p7c"),
    ("application/postscript", "ai eps ps"),
    ("application/trig", "trig"),
    ("application/vnd.apple.mpegurl", "m3u m3u8"),
    ("application/vnd.ms-excel", "xlb xls"),
    ("application/vnd.ms-fontobject", "eot"),
    ("application/vnd.ms-powerpoint", "pot ppa pps ppt pwz"),
    ("application/vnd.oasis.opendocument.graphics", "odg"),
    ("application/vnd.oasis.opendocument.presentation", "odp"),
    ("application/vnd.oasis.opendocument.spreadsheet", "ods"),
    ("application/vnd.oasis.opendocument.text", "odt"),
    (
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "pptx",
    ),
    (
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "xlsx",
    ),
    (
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "docx",
    ),
    ("application/vnd.rar", "rar"),
    ("application/wasm", "wasm"),
    ("application/x-7z-compressed", "7z"),
    ("application/x-bcpio", "bcpio"),
    ("application/x-cpio", "cpio"),
    ("application/x-csh", "csh"),
    ("application/x-debian-package", "deb"),
    ("application/x-dvi", "dvi"),
    ("application/x-gtar", "gtar"),
    ("application/x-hdf", "hdf"),
    ("application/x-hdf5", "h5"),
    ("application/x-httpd-php", "php"),
    ("application/x-latex", "latex"),
    ("application/x-mif", "mif"),
    ("application/x-netcdf", "cdf nc"),
    ("application/x-pkcs12", "p12 pfx"),
    ("application/x-pn-realaudio", "ram"),
    ("application/x-python-code", "pyc pyo"),
    ("application/x-rpm", "rpm"),
    ("application/x-sh", "sh"),
    ("application/x-shar", "shar"),
    ("application/x-shockwave-flash", "swf"),
    ("application/x-sv4cpio", "sv4cpio"),
    ("application/x-sv4crc", "sv4crc"),
    ("application/x-tar", "tar"),
    ("application/x-tcl", "tcl"),
    ("application/x-tex", "tex"),
    ("application/x-texinfo", "texi texinfo"),
    ("application/x-troff", "roff t tr"),
    ("application/x-troff-man", "man"),
    ("application/x-troff-me", "me"),
    ("application/x-troff-ms", "ms"),
    ("application/x-ustar", "ustar"),
    ("application/x-wais-source", "src"),
    ("application/xml", "rdf wsdl xpdl xsl"),
    ("application/yaml", "yaml yml"),
    ("application/zip", "zip"),
    ("audio/3gpp", "3gp 3gpp"),
    ("audio/3gpp2", "3g2 3gpp2"),
    ("audio/aac", "aac adts ass loas"),
    ("audio/basic", "au snd"),
    ("audio/flac", "flac"),
    ("audio/matroska", "mka"),
    ("audio/mp4", "m4a"),
    ("audio/mpeg", "mp2 mp3"),
    ("audio/ogg", "ogg"),
    ("audio/opus", "opus"),
    ("audio/vnd.wave", "wav"),
    ("audio/webm", "weba"),
    ("audio/x-aiff", "aif aifc aiff"),
    ("audio/x-pn-realaudio", "ra"),
    ("font/otf", "otf"),
    ("font/ttf", "ttf"),
    ("font/woff", "woff"),
    ("font/woff2", "woff2"),
    ("image/avif", "avif"),
    ("image/bmp", "bmp"),
    ("image/emf", "emf"),
    ("image/fits", "fits"),
    ("image/g3fax", "g3"),
    ("image/gif", "gif"),
    ("image/heic", "heic"),
    ("image/heif", "heif"),
    ("image/ief", "ief"),
    ("image/jp2", "jp2"),
    ("image/jpeg", "jpe jpeg jpg"),
    ("image/jpm", "jpm"),
    ("image/jpx", "jpx"),
    ("image/png", "png"),
    ("image/svg+xml", "svg"),
    ("image/t38", "t38"),
    ("image/tiff", "tif tiff"),
    ("image/tiff-fx", "tfx"),
    ("image/vnd.microsoft.icon", "ico"),
    ("image/webp", "webp"),
    ("image/wmf", "wmf"),
    ("image/x-cmu-raster", "ras"),
    ("image/x-portable-anymap", "pnm"),
    ("image/x-portable-bitmap", "pbm"),
    ("image/x-portable-graymap", "pgm"),
    ("image/x-portable-pixmap", "ppm"),
    ("image/x-rgb", "rgb"),
    ("image/x-xbitmap", "xbm"),
    ("image/x-xpixmap", "xpm"),
    ("image/x-xwindowdump", "xwd"),
    ("message/rfc822", "eml mht mhtml nws"),
    ("model/gltf+json", "gltf"),
    ("model/gltf-binary", "glb"),
    ("model/stl", "stl"),
    ("text/css", "css"),
    ("text/csv", "csv"),
    ("text/html", "htm html"),
    ("text/javascript", "js mjs"),
    ("text/markdown", "markdown md"),
    ("text/n3", "n3"),
    ("text/plain", "bat c h ksh pl srt txt"),
    ("text/richtext", "rtx"),
    ("text/rtf", "rtf"),
    ("text/tab-separated-values", "tsv"),
    ("text/vtt", "vtt"),
    ("text/x-python", "py"),
    ("text/x-rst", "rst"),
    ("text/x-setext", "etx"),
    ("text/x-sgml", "sgm sgml"),
    ("text/x-vcard", "vcf"),
    ("text/xml", "xml"),
    ("video/matroska", "mkv"),
    ("video/matroska-3d", "mk3d"),
    ("video/mp4", "mp4"),
    ("video/mpeg", "m1v mpa mpe mpeg mpg"),
    ("video/ogg", "ogv"),
    ("video/quicktime", "mov qt"),
    ("video/vnd.avi", "avi"),
    ("video/webm", "webm"),
    ("video/x-m4v", "m4v"),
    ("video/x-ms-wmv", "wmv"),
    ("video/x-sgi-movie", "movie"),
];

#[cfg(test)]
mod tests {
    use gobby_core::admission::BrowserScope as _;

    use super::*;
    use crate::scope::ProjectsScope;

    #[tokio::test]
    async fn paths_that_name_no_route_are_passed_on() {
        for (method, path) in [
            (Method::GET, "/api/chat/attachments/a"),
            (Method::GET, "/api/chat/attachments/a/content/b"),
            (Method::GET, "/api/chat/attachments//content"),
            (Method::DELETE, "/api/chat/attachments/a/content"),
            (Method::DELETE, "/api/chat/attachments/"),
        ] {
            assert!(
                CLAIMS.iter().any(|row| row.matches(&method, path, false)),
                "{method} {path} is claimed"
            );
            let request = Request::builder()
                .method(method.clone())
                .uri(path)
                .body(Body::from("kept"))
                .unwrap();
            let passed = serve(None, request).await.expect("it is passed on");
            assert_eq!((passed.method(), passed.uri().path()), (&method, path));
            let body = axum::body::to_bytes(passed.into_body(), 16).await.unwrap();
            assert_eq!(&body[..], b"kept");
            // The front door refuses a confined caller a route the scope does not name.
            assert_eq!(ProjectsScope.object_scope(&method, path), None, "{path}");
        }
    }

    #[test]
    fn a_limit_that_is_no_positive_integer_falls_back() {
        for (value, expected) in [
            (json!(1), 1),
            (json!(0), DEFAULT_MAX_FILE_BYTES),
            (json!(-5), DEFAULT_MAX_FILE_BYTES),
            (json!(true), DEFAULT_MAX_FILE_BYTES),
            (json!(16.0), DEFAULT_MAX_FILE_BYTES),
            (json!("16"), DEFAULT_MAX_FILE_BYTES),
            (Value::Null, DEFAULT_MAX_FILE_BYTES),
        ] {
            let mut values = serde_json::Map::new();
            values.insert(MAX_FILE_BYTES_KEY.into(), value.clone());
            let epoch = ConfigEpoch {
                revision: 1,
                active_values: Arc::new(values),
            };
            assert_eq!(max_file_bytes(&epoch), expected, "{value}");
        }
    }

    #[test]
    fn names_become_one_safe_component() {
        for (name, safe) in [
            ("pixel.png", "pixel.png"),
            ("../../etc/pass wd", "_.._etc_pass_wd"),
            ("..\\x", "_x"),
            ("caf\u{e9}\0.txt", "caf_.txt"),
            ("...", "attachment"),
            ("", "attachment"),
        ] {
            assert_eq!(safe_name(name), safe, "{name:?}");
        }
        assert_eq!(safe_name(&"a".repeat(255)), "a".repeat(255));
        let long = format!("{}-.tar.gz", "a".repeat(300));
        assert_eq!(safe_name(&long), format!("{}.gz", "a".repeat(252)));
        let extension = format!("a.{}", "b".repeat(300));
        assert_eq!(safe_name(&extension), format!("a.{}", "b".repeat(253)));
        assert_eq!(safe_name(&format!("_.{}", "b".repeat(300))), "attachment");
    }

    #[test]
    fn mime_types_match_python() {
        for (declared, filename, expected) in [
            (Some("Image/PNG ; q=1"), "a.txt", "image/png"),
            (Some(" ;x"), "a.txt", "application/octet-stream"),
            (Some(""), "a.TXT", "text/plain"),
            (None, "a.svgz", "image/svg+xml"),
            (None, "a.tar.gz", "application/x-tar"),
            (None, "a.TGZ", "application/x-tar"),
            (None, "a.gz", "application/octet-stream"),
            (None, ".png", "application/octet-stream"),
            (None, "a.b/png", "application/octet-stream"),
            (
                None,
                "a.docx",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ),
            (None, "a.unknown", "application/octet-stream"),
        ] {
            assert_eq!(
                mime_type(declared, filename),
                expected,
                "{declared:?} {filename}"
            );
        }
        assert_eq!(MIME_TYPES.len(), 142);
        let extensions = MIME_TYPES
            .iter()
            .flat_map(|(_, extensions)| extensions.split(' '));
        assert_eq!(extensions.count(), 198, "Python 3.14's table size");
    }

    #[test]
    fn content_is_held_to_its_declared_type() {
        for (sample, sniffed) in [
            (&b""[..], None),
            (b"%PDF-1.7", Some("application/pdf")),
            (b"\x89PNG\r\n\x1a\n", Some("image/png")),
            (b"\xff\xd8\xff\xe0", Some("image/jpeg")),
            (b"GIF89a", Some("image/gif")),
            (b"RIFF\0\0\0\0WEBP", Some("image/webp")),
            (b"RIFF\0\0\0\0WAVE", None),
            (b"PK\x05\x06", Some("application/zip")),
            (b"plain", Some("text/plain")),
            (b"a\0b", None),
            (b"\xc3", None),
        ] {
            assert_eq!(sniffed_type(sample), sniffed, "{sample:?}");
        }
        assert!(matches_declared("application/json", "text/plain"));
        assert!(matches_declared("binary/octet-stream", "image/png"));
        assert!(matches_declared("application/epub+zip", "application/zip"));
        assert!(!matches_declared("image/png", "text/plain"));
        assert!(!matches_declared("image/svg+xml", "text/plain"));
        assert!(!matches_declared("application/pdf", "application/zip"));
    }
}
