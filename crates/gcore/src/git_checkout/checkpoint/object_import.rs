//! Create-only publication of locally generated loose objects from a private checkpoint view.

use std::ffi::OsStr;
use std::fs::{File, Permissions};
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

use flate2::{Decompress, FlushDecompress, Status};
use rustix::fs::{AtFlags, Dir, Mode, OFlags, linkat, mkdirat, openat};
use sha1_checked::Sha1;
use sha2::{Digest as _, Sha256};

use super::{
    Checkout, CheckpointCommit, HeldCheckoutGit, ImportedCheckpointObjects, ObjectImportError,
    ObjectImportFailure,
};
use crate::files_home::Identity;

const MAX_OBJECTS: usize = 16_384;
const MAX_OBJECT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_IMPORT_BYTES: usize = 512 * 1024 * 1024;

#[derive(Default)]
struct ImportCounts {
    inserted: usize,
    verified_existing: usize,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct ObjectName {
    fanout: String,
    suffix: String,
}

impl ObjectName {
    fn from_id(id: &str, length: usize) -> io::Result<Self> {
        if !is_hex(id.as_bytes(), length) {
            return Err(invalid());
        }
        let (fanout, suffix) = id.split_at(2);
        Ok(Self {
            fanout: fanout.to_owned(),
            suffix: suffix.to_owned(),
        })
    }

    fn matches_digest(&self, digest: &[u8]) -> bool {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let hash = self.fanout.bytes().chain(self.suffix.bytes());
        let encoded = digest
            .iter()
            .flat_map(|&byte| [HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 0xf)]]);
        hash.eq(encoded)
    }
}

pub(super) fn import(
    checkout: &Checkout,
    held: &HeldCheckoutGit,
    checkpoint: &CheckpointCommit,
) -> Result<ImportedCheckpointObjects, ObjectImportError> {
    let mut counts = ImportCounts::default();
    let object_directory =
        import_objects(checkout, held, checkpoint, &mut counts).map_err(|error| {
            ObjectImportError {
                inserted: counts.inserted,
                failure: if error.kind() == ErrorKind::AlreadyExists {
                    ObjectImportFailure::Collision
                } else {
                    ObjectImportFailure::Unavailable
                },
            }
        })?;
    Ok(ImportedCheckpointObjects {
        checkpoint: checkpoint.clone(),
        inserted: counts.inserted,
        verified_existing: counts.verified_existing,
        checkout: held.identity().clone(),
        object_directory,
    })
}

fn import_objects(
    checkout: &Checkout,
    held: &HeldCheckoutGit,
    checkpoint: &CheckpointCommit,
    counts: &mut ImportCounts,
) -> io::Result<File> {
    if checkout.verified.as_ref() != Some(held.identity()) {
        return Err(invalid());
    }
    let expected = ObjectName::from_id(checkpoint.as_str(), checkout.oid_hex_len)?;
    let object_directory = held.open_object_directory()?;
    let stage = crate::held_directory::open(checkout.snapshot.path())?;
    if file_identity(&object_directory)? != checkout.objects_identity
        || stage.metadata()?.dev() != checkout.objects_identity.dev
    {
        return Err(invalid());
    }
    let private = open_directory(&stage, "objects")?;
    let names = collect_names(&private, checkout.oid_hex_len)?;
    if names.binary_search(&expected).is_err() {
        let fanout = open_directory(&object_directory, &expected.fanout)?;
        let (file, bytes) = read_object(&fanout, &expected.suffix)?;
        if !decode(&expected, &bytes)?.starts_with(b"commit ") {
            return Err(invalid());
        }
        require_entry(&fanout, expected.suffix.as_ref(), &file)?;
        require_entry(&object_directory, expected.fanout.as_ref(), &fanout)?;
    }

    let mut remaining = MAX_IMPORT_BYTES;
    for name in names {
        let source_fanout = open_directory(&private, &name.fanout)?;
        let (_, bytes) = read_object(&source_fanout, &name.suffix)?;
        let decoded = decode(&name, &bytes)?;
        if name == expected && !decoded.starts_with(b"commit ") {
            return Err(invalid());
        }
        remaining = remaining
            .checked_sub(bytes.len() + decoded.len())
            .ok_or_else(invalid)?;

        checkout.confirm().map_err(|_| invalid())?;
        let mut staged = tempfile::NamedTempFile::new_in(checkout.snapshot.path())?;
        staged.write_all(&bytes)?;
        staged
            .as_file()
            .set_permissions(Permissions::from_mode(0o444))?;
        staged.as_file().sync_all()?;
        let staged_name = staged.path().file_name().ok_or_else(invalid)?;
        checkout.confirm().map_err(|_| invalid())?;
        let fanout = create_fanout(&object_directory, &name.fanout)?;
        require_entry(&object_directory, name.fanout.as_ref(), &fanout)?;
        require_entry(&stage, staged_name, staged.as_file())?;
        match linkat(
            &stage,
            staged_name,
            &fanout,
            name.suffix.as_str(),
            AtFlags::empty(),
        ) {
            Ok(()) => {
                counts.inserted += 1;
                require_entry(&fanout, name.suffix.as_ref(), staged.as_file())?;
            }
            Err(rustix::io::Errno::EXIST) => {
                verify_match(&fanout, &name, &decoded)?;
                counts.verified_existing += 1;
            }
            Err(error) => return Err(error.into()),
        }
        fanout.sync_all()?;
        object_directory.sync_all()?;
        require_entry(&object_directory, name.fanout.as_ref(), &fanout)?;
    }
    checkout.confirm().map_err(|_| invalid())?;
    Ok(object_directory)
}

fn collect_names(objects: &File, id_length: usize) -> io::Result<Vec<ObjectName>> {
    let mut names = Vec::new();
    for fanout in Dir::read_from(objects)? {
        let fanout = fanout?;
        let name = fanout.file_name().to_bytes();
        match name {
            b"." | b".." | b"info" => continue,
            b"pack" => {
                for entry in Dir::read_from(open_directory(objects, "pack")?)? {
                    if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
                        return Err(invalid());
                    }
                }
                continue;
            }
            _ if !is_hex(name, 2) => return Err(invalid()),
            _ => {}
        }
        let name = fanout.file_name().to_str().map_err(|_| invalid())?;
        for entry in Dir::read_from(open_directory(objects, name)?)? {
            let entry = entry?;
            let suffix = entry.file_name().to_bytes();
            if matches!(suffix, b"." | b"..") {
                continue;
            }
            if names.len() == MAX_OBJECTS || !is_hex(suffix, id_length - 2) {
                return Err(invalid());
            }
            names.push(ObjectName {
                fanout: name.to_owned(),
                suffix: entry
                    .file_name()
                    .to_str()
                    .map_err(|_| invalid())?
                    .to_owned(),
            });
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn read_object(directory: &File, name: &str) -> io::Result<(File, Vec<u8>)> {
    let file = open_entry(directory, name.as_ref())?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_OBJECT_BYTES {
        return Err(invalid());
    }
    let mut data = Vec::new();
    (&file).take(MAX_OBJECT_BYTES + 1).read_to_end(&mut data)?;
    if data.len() as u64 != metadata.len() {
        return Err(invalid());
    }
    Ok((file, data))
}

fn decode(name: &ObjectName, compressed: &[u8]) -> io::Result<Vec<u8>> {
    let mut decoder = Decompress::new(true);
    let mut data = Vec::new();
    let mut buffer = [0; 16 * 1024];
    loop {
        let input = decoder.total_in();
        let written = decoder.total_out();
        let status = decoder
            .decompress(
                &compressed[input as usize..],
                &mut buffer,
                FlushDecompress::None,
            )
            .map_err(|_| invalid())?;
        if decoder.total_out() > MAX_OBJECT_BYTES {
            return Err(invalid());
        }
        data.extend_from_slice(&buffer[..(decoder.total_out() - written) as usize]);
        if status == Status::StreamEnd {
            if decoder.total_in() != compressed.len() as u64 {
                return Err(invalid());
            }
            break;
        }
        if decoder.total_in() == input && decoder.total_out() == written {
            return Err(invalid());
        }
    }

    let end = data
        .iter()
        .take(32)
        .position(|&byte| byte == 0)
        .ok_or_else(invalid)?;
    let (kind, size) = std::str::from_utf8(&data[..end])
        .ok()
        .and_then(|header| header.split_once(' '))
        .ok_or_else(invalid)?;
    if !matches!(kind, "blob" | "tree" | "commit" | "tag")
        || size != (data.len() - end - 1).to_string()
    {
        return Err(invalid());
    }
    let valid = match name.suffix.len() {
        38 => {
            let checked = Sha1::try_digest(&data);
            !checked.has_collision() && name.matches_digest(checked.hash())
        }
        62 => name.matches_digest(&Sha256::digest(&data)),
        _ => false,
    };
    if !valid {
        return Err(invalid());
    }
    Ok(data)
}

fn verify_match(fanout: &File, name: &ObjectName, expected: &[u8]) -> io::Result<()> {
    let (file, bytes) = read_object(fanout, &name.suffix).map_err(|_| ErrorKind::AlreadyExists)?;
    if decode(name, &bytes).map_err(|_| ErrorKind::AlreadyExists)? != expected {
        return Err(ErrorKind::AlreadyExists.into());
    }
    file.sync_all()?;
    require_entry(fanout, name.suffix.as_ref(), &file)
}

fn create_fanout(objects: &File, name: &str) -> io::Result<File> {
    match mkdirat(objects, name, Mode::from_bits_truncate(0o755)) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => open_directory(objects, name),
        Err(error) => Err(error.into()),
    }
}

fn open_directory(parent: &File, name: &str) -> io::Result<File> {
    Ok(File::from(openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}

fn open_entry(parent: &File, name: &OsStr) -> io::Result<File> {
    Ok(File::from(openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?))
}

fn require_entry(parent: &File, name: &OsStr, file: &File) -> io::Result<()> {
    if file_identity(&open_entry(parent, name)?)? != file_identity(file)? {
        return Err(invalid());
    }
    Ok(())
}

fn file_identity(file: &File) -> io::Result<Identity> {
    let metadata = file.metadata()?;
    Ok(Identity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}

pub(super) fn same_directory(left: &File, right: &File) -> bool {
    file_identity(left).is_ok_and(|expected| file_identity(right).is_ok_and(|id| id == expected))
}

fn is_hex(name: &[u8], length: usize) -> bool {
    name.len() == length
        && name
            .iter()
            .all(|&byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn invalid() -> io::Error {
    ErrorKind::InvalidData.into()
}
