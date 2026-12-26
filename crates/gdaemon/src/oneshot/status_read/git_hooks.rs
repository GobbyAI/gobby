use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

const HOOK_START: &str = "# >>> GOBBY HOOK START >>>";
const HOOK_END: &str = "# <<< GOBBY HOOK END <<<";

// Regenerate from the Python oracle with:
// uv run python -c 'import hashlib, json; from gobby.cli.installers.git_hooks import HOOK_TEMPLATES, _wrap_gobby_section; print(json.dumps({name: hashlib.sha256(_wrap_gobby_section(body).strip().encode()).hexdigest() for name, body in HOOK_TEMPLATES.items()}, indent=2))'
const FINGERPRINTS: &str = include_str!("git_hook_fingerprints.json");

pub(super) fn drift(
    roots: Vec<String>,
) -> Result<BTreeMap<String, Vec<String>>, serde_json::Error> {
    let fingerprints: Map<String, Value> = serde_json::from_str(FINGERPRINTS)?;
    Ok(roots
        .into_iter()
        .filter_map(|root| {
            let hooks = hooks_dir(Path::new(&root))?;
            let stale = stale_hooks(&hooks, &fingerprints);
            (!stale.is_empty()).then_some((root, stale))
        })
        .collect())
}

fn hooks_dir(worktree: &Path) -> Option<PathBuf> {
    let git = worktree.join(".git");
    if git.is_dir() {
        return Some(git.join("hooks"));
    }
    let pointer = read_regular_text(&git).ok()?;
    let git_dir = worktree.join(pointer.trim().strip_prefix("gitdir:")?.trim());
    let common = read_regular_text(&git_dir.join("commondir"));
    Some(match common {
        Ok(pointer) => git_dir.join(pointer.trim()).join("hooks"),
        Err(_) => git_dir.join("hooks"),
    })
}

fn stale_hooks(hooks: &Path, fingerprints: &Map<String, Value>) -> Vec<String> {
    let mut has_managed_section = false;
    let mut stale = Vec::new();
    for (name, expected) in fingerprints {
        let content = match read_regular_text(&hooks.join(name)) {
            Ok(content) => content,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                stale.push(name.clone());
                continue;
            }
            Err(_) => continue,
        };
        let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
        let section = managed_section(&normalized);
        has_managed_section |= section.is_some();
        let hash = section.map(|section| format!("{:x}", Sha256::digest(section.as_bytes())));
        if hash.as_deref() != expected.as_str() {
            stale.push(name.clone());
        }
    }
    if has_managed_section {
        stale
    } else {
        Vec::new()
    }
}

fn managed_section(content: &str) -> Option<&str> {
    let start = content.find(HOOK_START)?;
    let remainder = &content[start..];
    let end = remainder.find(HOOK_END)? + HOOK_END.len();
    Some(&remainder[..end])
}

fn read_regular_text(path: &Path) -> std::io::Result<String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let mut file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    Ok(content)
}
