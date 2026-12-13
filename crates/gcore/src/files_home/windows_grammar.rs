//! The Windows carrier's pure parts: the root path grammar and the full file identity. They are
//! compiled on Windows and in every platform's tests, so macOS covers them.

/// A file's Windows identity: the volume serial number and the 128-bit file ID that
/// `FILE_ID_INFO` reports, compared in full with no truncation or hashing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileId {
    volume: u64,
    file: [u8; 16],
}

impl FileId {
    /// Admits a reported identity. An all-zero or all-ones file ID means the file system
    /// supplied none, and it is refused, never admitted.
    pub(crate) fn admit(volume: u64, file: [u8; 16]) -> Option<Self> {
        if file == [0; 16] || file == [u8::MAX; 16] {
            return None;
        }
        Some(Self { volume, file })
    }

    /// Whether `other` is on the same volume.
    pub(crate) fn same_volume(&self, other: &Self) -> bool {
        self.volume == other.volume
    }
}

const SEPARATOR: u16 = b'\\' as u16;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// The length of `server\share` at the start of `rest`, with its separator when one follows.
fn unc_root(rest: &[u16]) -> Option<usize> {
    let server = rest.iter().position(|&unit| unit == SEPARATOR)?;
    let share = rest[server + 1..]
        .iter()
        .position(|&unit| unit == SEPARATOR)
        .unwrap_or(rest.len() - server - 1);
    if server == 0 || share == 0 {
        return None;
    }
    Some((server + 1 + share + 1).min(rest.len()))
}

/// Splits an absolute path, as `GetFullPathNameW` returns it, into the prefix that opens its
/// volume or share root (ending in a separator) and its literal components. Drive-absolute,
/// UNC, verbatim (`\\?\`, `\\?\UNC\`) and device (`\\.\`, `\\.\UNC\`) forms are admitted.
/// Anything else, or a `.` or `..` component (a verbatim path is not normalized), is `None`.
pub(crate) fn split_root(path: &[u16]) -> Option<(Vec<u16>, Vec<Vec<u16>>)> {
    let starts = |prefix: &str| path.starts_with(&wide(prefix));
    let length = if starts("\\\\?\\UNC\\") || starts("\\\\.\\UNC\\") {
        8 + unc_root(&path[8..])?
    } else if starts("\\\\?\\") || starts("\\\\.\\") {
        4 + path[4..].iter().position(|&unit| unit == SEPARATOR)? + 1
    } else if starts("\\\\") {
        2 + unc_root(&path[2..])?
    } else if path.len() >= 3
        && u8::try_from(path[0]).is_ok_and(|letter| letter.is_ascii_alphabetic())
        && path[1] == u16::from(b':')
        && path[2] == SEPARATOR
    {
        3
    } else {
        return None;
    };
    let mut prefix = path[..length].to_vec();
    if prefix.last() != Some(&SEPARATOR) {
        prefix.push(SEPARATOR);
    }
    let mut components = Vec::new();
    for component in path[length..].split(|&unit| unit == SEPARATOR) {
        if component.is_empty() {
            continue;
        }
        if component == wide(".").as_slice() || component == wide("..").as_slice() {
            return None;
        }
        components.push(component.to_vec());
    }
    Some((prefix, components))
}

#[cfg(test)]
mod tests {
    use super::{FileId, split_root, wide};

    fn split(path: &str) -> Option<(String, Vec<String>)> {
        let (prefix, components) = split_root(&wide(path))?;
        let text = |units: &[u16]| String::from_utf16(units).expect("UTF-16 test input");
        Some((text(&prefix), components.iter().map(|c| text(c)).collect()))
    }

    #[test]
    fn root_forms_split_into_a_volume_prefix_and_literal_components() {
        let cases = [
            ("C:\\a\\b", "C:\\", vec!["a", "b"]),
            ("c:\\", "c:\\", vec![]),
            ("\\\\server\\share\\a", "\\\\server\\share\\", vec!["a"]),
            ("\\\\server\\share", "\\\\server\\share\\", vec![]),
            ("\\\\?\\C:\\a\\b", "\\\\?\\C:\\", vec!["a", "b"]),
            ("\\\\?\\UNC\\host\\s\\a", "\\\\?\\UNC\\host\\s\\", vec!["a"]),
            ("\\\\.\\C:\\a", "\\\\.\\C:\\", vec!["a"]),
            ("\\\\.\\UNC\\host\\s\\a", "\\\\.\\UNC\\host\\s\\", vec!["a"]),
            ("\\\\?\\Volume{x}\\a", "\\\\?\\Volume{x}\\", vec!["a"]),
            ("C:\\a\\\\b\\", "C:\\", vec!["a", "b"]),
        ];
        for (path, prefix, components) in cases {
            let components = components.into_iter().map(String::from).collect();
            assert_eq!(split(path), Some((prefix.to_owned(), components)), "{path}");
        }
        for refused in [
            "a\\b",
            "C:a",
            "\\a",
            "\\\\server",
            "\\\\server\\",
            "\\\\?\\C:",
            "\\\\?\\C:\\a\\..\\b",
            "\\\\?\\C:\\.\\b",
        ] {
            assert_eq!(split(refused), None, "{refused}");
        }
    }

    #[test]
    fn file_ids_compare_in_full_and_refuse_a_missing_id() {
        let low = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut high = low;
        high[15] = 1;
        let a = FileId::admit(7, low).expect("a reported id");
        assert_eq!(FileId::admit(7, low), Some(a));
        assert_ne!(FileId::admit(7, high), Some(a), "the high bytes count");
        assert_ne!(FileId::admit(8, low), Some(a), "the volume counts");
        assert!(a.same_volume(&FileId::admit(7, high).expect("a reported id")));
        assert!(!a.same_volume(&FileId::admit(8, low).expect("a reported id")));
        assert_eq!(FileId::admit(7, [0; 16]), None);
        assert_eq!(FileId::admit(7, [u8::MAX; 16]), None);
    }
}
