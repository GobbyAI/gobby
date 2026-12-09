//! The defensive Grok MCP spill reader (coordinator rulings 83b0f12e and 06f04bdb).
//!
//! Grok keeps only the first ~19.5 KB of a large MCP result in the hook payload and names
//! the file holding the full JSON, `<session>/mcp/<toolUseId>.json`. The notice path is a
//! predicate only: the one file ever opened is `<toolUseId>.json` below the trusted root
//! the caller bound, through `files_home`'s descriptor-confined, single-link admission.
//! Every refusal keeps the truncated text, and no content is logged.

use std::{io, path::Path, path::PathBuf};

use gobby_core::files_home::{ReadOnlyFilesHome, RelPath};

/// The largest spill file hydrated, inclusive.
pub const GROK_SPILL_LIMIT: u64 = 16 * 1024 * 1024;

const NOTICE_HEAD: &str = "\n\n[MCP output truncated: ";
const NOTICE_WRITTEN: &str = " Full output written to: ";
const NOTICE_TAIL: &str = ".json. The full output is valid JSON";

/// A reader bound at ingress to one trusted local provider-session spill directory.
/// Delivery text never supplies the root or the path that is opened.
pub struct GrokSpillReader {
    root: PathBuf,
    home: ReadOnlyFilesHome,
}

impl GrokSpillReader {
    /// Admit an independently trusted spill directory supplied by the caller: the
    /// provider session's `mcp` directory, spelled exactly as Grok prints it (canonical).
    /// `files_home` refuses a root that is not private to this user or sits below a
    /// writable ancestor.
    pub fn new(trusted_root: &Path) -> io::Result<Self> {
        let home = ReadOnlyFilesHome::hold(trusted_root).map_err(io::Error::other)?;
        Ok(Self {
            root: trusted_root.to_path_buf(),
            home,
        })
    }

    /// The full output for a notice that names `<tool_use_id>.json` in this root, when that
    /// file is an admitted regular file within [`GROK_SPILL_LIMIT`] holding one complete
    /// UTF-8 JSON document; otherwise `None`, and the caller keeps the truncated text.
    pub(super) fn hydrate(&self, text: &str, tool_use_id: &str) -> Option<String> {
        if tool_use_id.is_empty() {
            return None;
        }
        let named = Path::new(notice_path(text)?);
        let name = format!("{tool_use_id}.json");
        let parent = named.parent()?;
        if named.file_name()? != name.as_str()
            || parent.file_name()? != "mcp"
            || parent != self.root
        {
            return None;
        }
        let file = self.home.open_read(&RelPath::new(&name).ok()?).ok()?;
        if file.len() > GROK_SPILL_LIMIT {
            return None;
        }
        let mut bytes = Vec::with_capacity(usize::try_from(file.len()).ok()?);
        let read = self
            .home
            .read_range(&file, 0..file.len(), &mut bytes)
            .ok()?;
        if read != file.len() {
            return None;
        }
        let full = String::from_utf8(bytes).ok()?;
        serde_json::from_str::<serde::de::IgnoredAny>(&full).ok()?;
        Some(full)
    }
}

/// The path in Grok's spill notice, as Python's anchored pattern finds it:
/// `\n\n\[MCP output truncated: [^\]]*? Full output written to: (?P<path>/.+?\.json)\.
/// The full output is valid JSON[^\]]*\]\Z`, leftmost match, lazy quantifiers shortest.
/// The pattern is slash-only on every OS; a drive-native notice never matches.
fn notice_path(text: &str) -> Option<&str> {
    for (start, _) in text.match_indices(NOTICE_HEAD) {
        let rest = &text[start + NOTICE_HEAD.len()..];
        for (gap, _) in rest.match_indices(NOTICE_WRITTEN) {
            if rest[..gap].contains(']') {
                break;
            }
            let after = &rest[gap + NOTICE_WRITTEN.len()..];
            if !after.starts_with('/') {
                continue;
            }
            for (end, _) in after.match_indices(NOTICE_TAIL) {
                // `.+?` is at least one character and never a newline.
                let middle = &after[1..end];
                if middle.contains('\n') {
                    break;
                }
                if middle.is_empty() {
                    continue;
                }
                let tail = &after[end + NOTICE_TAIL.len()..];
                if tail
                    .strip_suffix(']')
                    .is_some_and(|inner| !inner.contains(']'))
                {
                    return Some(&after[..end + ".json".len()]);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::notice_path;

    fn notice(path: &str) -> String {
        format!(
            "{{\"partial\": true\n\n[MCP output truncated: 19500 of 80000 bytes shown. Full \
             output written to: {path}. The full output is valid JSON]"
        )
    }

    #[test]
    fn notice_path_matches_python_pattern() {
        assert_eq!(
            notice_path(&notice("/s/mcp/call_7.json")),
            Some("/s/mcp/call_7.json")
        );
        // The lazy path stops at the first `.json. The full output…` that completes.
        assert_eq!(
            notice_path(&notice(
                "/s/a.json. The full output is valid JSON/mcp/b.json"
            )),
            Some("/s/a.json")
        );
        for refused in [
            notice("C:\\s\\mcp\\call_7.json"),
            notice("/.json"),
            notice("/s/mc\np/call_7.json"),
            format!("{} trailing", notice("/s/mcp/call_7.json")),
            notice("/s/mcp/call_7.json").replace("19500 of", "] 19500 of"),
            notice("/s/mcp/call_7.json").replace("valid JSON]", "valid JSON]]"),
            notice("/s/mcp/call_7.json").replace("\n\n[", "\n["),
        ] {
            assert_eq!(notice_path(&refused), None, "{refused:?}");
        }
    }
}
