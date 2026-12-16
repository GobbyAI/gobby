//! Extract Zig package members from the shared gzip TAR reader.

use std::{
    fmt,
    fs::{self, File},
    io::{self, BufReader, Read},
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
};

use gobby_core::tar::{TarCompletion, TarError, read_gzip_tar};

/// Why an archive member was not extracted.
#[derive(Debug)]
pub(super) enum ZigTarError {
    Io(io::Error),
    AbsolutePath(String),
    OutsideDestination(String),
    Link(String),
    SpecialFile(String),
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

impl From<io::Error> for ZigTarError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<TarError> for ZigTarError {
    fn from(error: TarError) -> Self {
        match error {
            TarError::Io(error) => Self::Io(error),
            TarError::Malformed(detail) => Self::Malformed(detail),
            TarError::DecodedLimit => Self::Malformed(error.to_string()),
        }
    }
}

pub(super) fn extract_tar_gz(tarball: &Path, dest: &Path) -> Result<(), ZigTarError> {
    read_gzip_tar(
        BufReader::new(File::open(tarball)?),
        TarCompletion::FirstEndMarker,
        |member, body| {
            let target = member_target(dest, &member.name)?;
            match member.kind {
                b'0' | b'\0' | b'7' => {
                    let mode = data_filter_mode(member.mode()?);
                    write_member(body, &target, member.size, mode)
                }
                b'5' => fs::create_dir_all(&target).map_err(ZigTarError::from),
                b'1' | b'2' => Err(ZigTarError::Link(member.name)),
                _ => Err(ZigTarError::SpecialFile(member.name)),
            }
        },
    )
}

fn member_target(dest: &Path, name: &str) -> Result<PathBuf, ZigTarError> {
    let path = Path::new(name);
    if path.has_root() {
        return Err(ZigTarError::AbsolutePath(name.to_owned()));
    }
    let mut target = dest.to_path_buf();
    for component in path.components() {
        match component {
            Component::Normal(part) => target.push(part),
            Component::CurDir => {}
            _ => return Err(ZigTarError::OutsideDestination(name.to_owned())),
        }
    }
    Ok(target)
}

fn data_filter_mode(mode: u64) -> u32 {
    let mut mode = (mode & 0o755) as u32;
    if mode & 0o100 == 0 {
        mode &= !0o111;
    }
    mode | 0o600
}

fn write_member(
    body: &mut dyn Read,
    target: &Path,
    size: u64,
    mode: u32,
) -> Result<(), ZigTarError> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = File::create(target)?;
    if io::copy(body, &mut file)? != size {
        return Err(ZigTarError::Malformed("unexpected end of data".to_owned()));
    }
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    Ok(())
}
