//! Chat attachments: `GET /api/chat/attachments/limits` and `POST /api/chat/attachments`.
//!
//! The bytes live in the files owner's `files_home` and the rows in the hub database. A
//! remote-mode daemon relays an upload to the owner and answers the limits itself.

mod form;
mod repository;
mod upload;

use axum::body::Body;
use axum::http::{Method, Request, Response, StatusCode};
use gobby_core::family::ConfigEpoch;
use gobby_core::route_family::RouteClaim;
use serde_json::{Value, json};

use crate::services::ProjectServices;
use crate::user_document::{admitted, claim, reply};

/// The upload route.
pub const PATH: &str = "/api/chat/attachments";
/// The limits route.
pub const LIMITS_PATH: &str = "/api/chat/attachments/limits";

/// The attachment rows, answered after the refusal gate and the credential check.
pub const CLAIMS: &[RouteClaim] = &[claim(Method::GET, LIMITS_PATH), claim(Method::POST, PATH)];

const MAX_FILE_BYTES_KEY: &str = "chat.attachment_max_file_bytes";
const DEFAULT_MAX_FILE_BYTES: u64 = 100_000_000;

/// The longest name a stored file has, in bytes.
const MAX_NAME_BYTES: usize = 255;
const DEFAULT_NAME: &str = "attachment";

/// Answers the claimed request. The caller is checked first.
pub async fn serve(services: Option<&ProjectServices>, request: Request<Body>) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let services = match admitted(services, &parts) {
        Ok(services) => services,
        Err(refusal) => return refusal.into_response(),
    };
    if parts.method == Method::GET {
        let limit = max_file_bytes(&services.config_epoch());
        return reply(StatusCode::OK, &json!({ "max_file_bytes": limit }));
    }
    upload::serve(services, Request::from_parts(parts, body)).await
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
fn safe_name(name: &str) -> String {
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
        return DEFAULT_NAME.to_owned();
    }
    if safe.len() <= MAX_NAME_BYTES {
        return safe;
    }
    let (stem, extension) = split_extension(&safe);
    let extension = &extension[..extension.len().min(MAX_NAME_BYTES - 1)];
    let stem = &stem[..stem.len().min(MAX_NAME_BYTES - extension.len())];
    match stem.trim_end_matches(['.', '_', '-']) {
        "" => DEFAULT_NAME.to_owned(),
        stem => format!("{stem}{extension}"),
    }
}

/// `name` split before its last extension, as Python's `posixpath.splitext` splits it. Leading
/// dots begin no extension.
fn split_extension(name: &str) -> (&str, &str) {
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
fn guessed_type(filename: &str) -> Option<&'static str> {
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
    use std::sync::Arc;

    use super::*;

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
