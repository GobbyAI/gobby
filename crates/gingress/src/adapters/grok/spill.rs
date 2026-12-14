//! The defensive Grok MCP spill reader (coordinator rulings 83b0f12e and 06f04bdb).
//!
//! Grok keeps only the first ~19.5 KB of a large MCP result in the hook payload and names
//! the file holding the full JSON, `<project>/<session>/mcp/<toolUseId>.json` below its
//! sessions directory. A managed run prints that path through its own Grok home, so only the
//! notice's last four parts are used. They are opened below the trusted root the caller
//! bound, through `files_home`'s descriptor-confined, no-follow, single-link admission, and
//! only for the caller's proven session and this call. The read hydrates only when descriptor
//! snapshots taken before and after it match each other and the admission, it returns exactly
//! the admitted length, no byte follows, and the content is one whole JSON value (coordinator
//! ruling 6562cc4d). Every refusal keeps Grok's text, notice and path included, marked
//! incomplete; no content is logged.

use std::{fs::File, io, path::Path, time::SystemTime};

use gobby_core::files_home::{Identity, ReadOnlyFilesHome, RelPath};
use serde_json::{Map, Value};

/// The largest spill file hydrated, inclusive.
pub const GROK_SPILL_LIMIT: u64 = 16 * 1024 * 1024;

const NOTICE_HEAD: &str = "\n\n[MCP output truncated: ";
const NOTICE_WRITTEN: &str = " Full output written to: ";
const NOTICE_TAIL: &str = ".json. The full output is valid JSON";

/// A reader bound at ingress to Grok's trusted local sessions directory and one proven
/// session. Delivery text never supplies the root.
pub struct GrokSpillReader {
    home: ReadOnlyFilesHome,
    session: String,
}

impl GrokSpillReader {
    /// Hold the sessions directory `trusted_root` for `session`, the Grok session id the
    /// caller has proven. `files_home` refuses a root that is not private to this user or
    /// sits below a writable ancestor.
    pub fn new(trusted_root: &Path, session: &str) -> io::Result<Self> {
        Ok(Self {
            home: ReadOnlyFilesHome::hold(trusted_root).map_err(io::Error::other)?,
            session: session.to_owned(),
        })
    }

    /// The full output for a notice that names this session's `<tool_use_id>.json`, when that
    /// file is an admitted regular file within [`GROK_SPILL_LIMIT`] holding one complete
    /// UTF-8 JSON document; otherwise `None`, and the caller keeps the truncated text.
    pub(super) fn hydrate(&self, text: &str, tool_use_id: &str) -> Option<String> {
        let file = overflow_file(notice_path(text)?, &self.session, tool_use_id)?;
        let bytes = read_stable(&self.home, &file, GROK_SPILL_LIMIT)?;
        let full = String::from_utf8(bytes).ok()?;
        whole_document(&full).then_some(full)
    }
}

/// `<project>/<session>/mcp/<tool_use_id>.json`, the last four parts of the notice's `path`,
/// when they name this session and call. `RelPath` refuses a part that is not a plain name.
fn overflow_file(path: &str, session: &str, tool_use_id: &str) -> Option<RelPath> {
    // Split as text, so a `.`, `..` or empty part stays visible.
    let mut parts = path.rsplitn(5, '/');
    let (file, folder, owner, project) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if tool_use_id.is_empty()
        || file.strip_suffix(".json") != Some(tool_use_id)
        || folder != "mcp"
        || owner != session
    {
        return None;
    }
    RelPath::new(&format!("{project}/{owner}/{folder}/{file}")).ok()
}

/// The whole content of the regular file `rel` below `home`, when it holds at most `limit`
/// bytes and does not change during the read; otherwise `None`.
pub fn read_stable(home: &ReadOnlyFilesHome, rel: &RelPath, limit: u64) -> Option<Vec<u8>> {
    let file = home.open_read(rel).ok()?;
    let len = file.len();
    if len > limit {
        return None;
    }
    let admitted = Snapshot {
        len,
        identity: Some(file.identity()),
        modified: None,
        changed: None,
        links: None,
    };
    let before = Snapshot::of(file.get())?;
    let mut bytes = Vec::with_capacity(usize::try_from(len).ok()?);
    let read = home.read_range(&file, 0..len, &mut bytes).ok()?;
    // An unknown answer counts as excess, so the read fails closed.
    let excess = excess(file.get(), len).unwrap_or(true);
    let after = Snapshot::of(file.get())?;
    stable(&admitted, &before, &after, read, excess).then_some(bytes)
}

/// Descriptor metadata observed around the read. A field a platform cannot observe
/// through `std` is `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Snapshot {
    len: u64,
    identity: Option<Identity>,
    modified: Option<SystemTime>,
    changed: Option<(i64, i64)>,
    links: Option<u64>,
}

impl Snapshot {
    /// The open descriptor's metadata; `None` when it is unreadable or not a regular file.
    fn of(file: &File) -> Option<Self> {
        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        #[cfg(unix)]
        let (identity, changed, links) = {
            use std::os::unix::fs::MetadataExt;
            (
                Some(Identity {
                    dev: meta.dev(),
                    ino: meta.ino(),
                }),
                Some((meta.ctime(), meta.ctime_nsec())),
                Some(meta.nlink()),
            )
        };
        #[cfg(not(unix))]
        let (identity, changed, links) = (None, None, None);
        Some(Self {
            len: meta.len(),
            identity,
            modified: meta.modified().ok(),
            changed,
            links,
        })
    }
}

/// Whether a byte follows offset `len` in `file`, read positionally; `None` when the
/// platform cannot answer or the read fails.
fn excess(file: &File, len: u64) -> Option<bool> {
    let mut byte = [0_u8; 1];
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        loop {
            match file.read_at(&mut byte, len) {
                Ok(read) => return Some(read != 0),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        file.seek_read(&mut byte, len).ok().map(|read| read != 0)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, len, byte);
        None
    }
}

/// Whether one read of `read` bytes saw a single stable, complete file: the snapshots taken
/// before and after the read match each other and the admission, the read returned exactly
/// the admitted length, and no byte followed it.
fn stable(
    admitted: &Snapshot,
    before: &Snapshot,
    after: &Snapshot,
    read: u64,
    excess: bool,
) -> bool {
    before == after
        && before.modified.is_some()
        && before.len == admitted.len
        && (before.identity.is_none() || before.identity == admitted.identity)
        && before.links.is_none_or(|links| links == 1)
        && read == admitted.len
        && !excess
}

/// Whether `text` is exactly one whole JSON value, object, array or scalar, with only
/// whitespace around it. A strict prefix of an object, array or string cannot pass; a
/// number's prefix is still a number, so for a number only the exact-length stable read
/// shows the file is whole.
fn whole_document(text: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok()
}

/// How complete the hook's tool output is (coordinator ruling 2d908f36). The reference is
/// provenance only and grants no read.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Completeness {
    Complete,
    Incomplete { reference: String },
}

/// The tool output for Grok's delivered MCP `text`: the hydrated full output when there is
/// one, else the delivered text unchanged, notice included, with its completeness. Text
/// without a notice carries none (Unknown).
pub(super) fn resolve(text: String, hydrated: Option<String>) -> (String, Option<Completeness>) {
    if let Some(full) = hydrated {
        return (full, Some(Completeness::Complete));
    }
    let completeness = notice_path(&text).map(|reference| Completeness::Incomplete {
        reference: reference.to_owned(),
    });
    (text, completeness)
}

/// Write `completeness` as the event data's wire fields, first removing any the provider
/// supplied; `None` leaves neither key (Unknown).
pub(super) fn record(completeness: Option<Completeness>, data: &mut Map<String, Value>) {
    data.remove("tool_output_completeness");
    data.remove("tool_output_reference");
    match completeness {
        None => {}
        Some(Completeness::Complete) => {
            data.insert("tool_output_completeness".into(), "complete".into());
        }
        Some(Completeness::Incomplete { reference }) => {
            data.insert("tool_output_completeness".into(), "incomplete".into());
            data.insert("tool_output_reference".into(), Value::String(reference));
        }
    }
}

/// The path in Grok's spill notice, as Python's anchored pattern finds it:
/// `\n\n\[MCP output truncated: [^\]]*? Full output written to: (?P<path>/.+?\.json)\.
/// The full output is valid JSON[^\]]*\]\Z`, leftmost match, lazy quantifiers shortest.
/// The pattern is slash-only on every OS; a drive-native notice never matches.
pub(super) fn notice_path(text: &str) -> Option<&str> {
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
    use std::time::{Duration, SystemTime};

    #[cfg(not(windows))]
    use gobby_core::files_home::Identity;
    use serde_json::{Map, Value, json};

    use super::{Completeness, Snapshot, notice_path, record, resolve, stable, whole_document};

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

    /// Admission records only the length and identity; the read's snapshots add the rest.
    fn admitted() -> Snapshot {
        Snapshot {
            len: 10,
            identity: None,
            modified: None,
            changed: None,
            links: None,
        }
    }

    fn observed() -> Snapshot {
        Snapshot {
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(5)),
            changed: Some((5, 7)),
            links: Some(1),
            ..admitted()
        }
    }

    #[test]
    fn stable_read_hydrates() {
        assert!(stable(&admitted(), &observed(), &observed(), 10, false));
    }

    #[test]
    fn short_or_excess_read_is_refused() {
        assert!(!stable(&admitted(), &observed(), &observed(), 9, false));
        assert!(!stable(&admitted(), &observed(), &observed(), 10, true));
    }

    #[test]
    fn change_between_admission_and_read_is_refused() {
        let grown = Snapshot {
            len: 11,
            ..observed()
        };
        assert!(!stable(&admitted(), &grown, &grown, 10, false));
    }

    #[test]
    fn change_during_read_is_refused() {
        let base = observed();
        for after in [
            Snapshot { len: 11, ..base },
            Snapshot {
                modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(6)),
                ..base
            },
            Snapshot {
                changed: Some((5, 8)),
                ..base
            },
            Snapshot {
                links: Some(2),
                ..base
            },
        ] {
            assert!(!stable(&admitted(), &base, &after, 10, false), "{after:?}");
        }
    }

    #[test]
    fn missing_modified_time_is_refused() {
        let unobserved = Snapshot {
            modified: None,
            ..observed()
        };
        assert!(!stable(&admitted(), &unobserved, &unobserved, 10, false));
    }

    #[test]
    fn second_link_is_refused() {
        let linked = Snapshot {
            links: Some(2),
            ..observed()
        };
        assert!(!stable(&admitted(), &linked, &linked, 10, false));
    }

    #[cfg(not(windows))]
    #[test]
    fn identity_change_is_refused() {
        let held = Identity { dev: 1, ino: 2 };
        let admitted = Snapshot {
            identity: Some(held),
            ..admitted()
        };
        let same = Snapshot {
            identity: Some(held),
            ..observed()
        };
        assert!(stable(&admitted, &same, &same, 10, false));
        let swapped = Snapshot {
            identity: Some(Identity { dev: 1, ino: 3 }),
            ..observed()
        };
        assert!(!stable(&admitted, &swapped, &swapped, 10, false));
        assert!(!stable(&admitted, &same, &swapped, 10, false));
    }

    #[test]
    fn only_one_whole_json_value_is_a_document() {
        for whole in [
            "{\"a\": [1, 2]}",
            "[1, {\"b\": null}]",
            " \n{}\n ",
            "123",
            "-4.5e3",
            "\"text\"",
            "true",
            "null",
        ] {
            assert!(whole_document(whole), "{whole:?}");
        }
        for refused in [
            "{\"a\": 1",
            "[1, 2",
            "{} {}",
            "",
            " \n",
            "tru",
            "\"open",
            "1 2",
            "12abc",
        ] {
            assert!(!whole_document(refused), "{refused:?}");
        }
    }

    #[test]
    fn unhydrated_notice_is_incomplete_and_keeps_its_text() {
        let text = notice("/s/mcp/call_7.json");
        let (output, completeness) = resolve(text.clone(), None);
        assert_eq!(output, text);
        assert_eq!(
            completeness,
            Some(Completeness::Incomplete {
                reference: "/s/mcp/call_7.json".into()
            })
        );
    }

    #[test]
    fn hydrated_notice_is_complete() {
        let full = "{\"complete\": true}".to_owned();
        let (output, completeness) = resolve(notice("/s/mcp/call_7.json"), Some(full.clone()));
        assert_eq!(output, full);
        assert_eq!(completeness, Some(Completeness::Complete));
    }

    #[test]
    fn text_without_notice_carries_no_completeness() {
        let (output, completeness) = resolve("{\"short\": true}".into(), None);
        assert_eq!(output, "{\"short\": true}");
        assert_eq!(completeness, None);
    }

    #[test]
    fn completeness_wire_fields() {
        let mut data = Map::new();
        record(
            Some(Completeness::Incomplete {
                reference: "/s/mcp/call_7.json".into(),
            }),
            &mut data,
        );
        assert_eq!(
            Value::Object(data),
            json!({
                "tool_output_completeness": "incomplete",
                "tool_output_reference": "/s/mcp/call_7.json",
            })
        );

        let mut data = Map::new();
        record(Some(Completeness::Complete), &mut data);
        assert_eq!(
            Value::Object(data),
            json!({"tool_output_completeness": "complete"})
        );

        let mut data = Map::new();
        record(None, &mut data);
        assert!(data.is_empty());
    }

    #[test]
    fn record_replaces_payload_completeness() {
        let payload = || {
            Map::from_iter([
                ("tool_output_completeness".into(), json!("complete")),
                ("tool_output_reference".into(), json!("/provider/said.json")),
                ("tool_name".into(), json!("mcp__example__read")),
            ])
        };
        let mut data = payload();
        record(None, &mut data);
        assert_eq!(
            Value::Object(data),
            json!({"tool_name": "mcp__example__read"})
        );

        let mut data = payload();
        record(Some(Completeness::Complete), &mut data);
        assert_eq!(
            Value::Object(data),
            json!({"tool_output_completeness": "complete", "tool_name": "mcp__example__read"})
        );
    }
}
