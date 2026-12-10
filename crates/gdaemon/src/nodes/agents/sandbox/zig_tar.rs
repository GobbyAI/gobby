//! The Zig package tarball reader (D125, ruled in 57c44efa): gzip through flate2 and a ustar
//! walk, with nothing fetched. It accepts regular files, directories, the ustar name prefix,
//! GNU long names and pax path records. It refuses absolute and `..` member paths and every
//! other member type, links included, each by name; Python's data filter would extract a
//! contained link, and no machine package carries one (record.md).

use std::{fmt, io, path::Path};

/// Why an archive member was not extracted.
#[derive(Debug)]
pub(super) enum ZigTarError {
    /// Reading the archive or writing below the destination failed.
    Io(io::Error),
    /// A member names an absolute path.
    AbsolutePath(String),
    /// A member's path leaves the destination.
    OutsideDestination(String),
    /// A symbolic or hard link member.
    Link(String),
    /// A device, fifo or other special member, or an unsupported header.
    SpecialFile(String),
    /// A header the reader cannot parse.
    Malformed(String),
}

impl fmt::Display for ZigTarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::AbsolutePath(name) => write!(f, "member {name:?} has an absolute path"),
            Self::OutsideDestination(name) => {
                write!(
                    f,
                    "member {name:?} would be extracted outside the destination"
                )
            }
            Self::Link(name) => write!(f, "member {name:?} is a link"),
            Self::SpecialFile(name) => write!(f, "member {name:?} is a special file"),
            Self::Malformed(detail) => write!(f, "malformed archive: {detail}"),
        }
    }
}

/// Unpacks a `.tar.gz` below `dest`, which must exist.
pub(super) fn extract_tar_gz(_tarball: &Path, _dest: &Path) -> Result<(), ZigTarError> {
    // Red stub: inert until the green ports the reader.
    Ok(())
}
