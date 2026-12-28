//! Reads a landing back from the branch reflog (`_recover_landing`,
//! `src/gobby/tasks/land_commit.py:188-283`). What the reflog cannot prove is `unknown`.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::git::{Git, GitError};
use super::policy::classify;
use crate::close::version_transform;

/// Reflogs keep landings of the retired class `sync`, which reads as `restart`.
static ACTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\Agobby-land candidate=([0-9a-f]{40}) mode=(ff|merge) class=(none|reload|ui_build|restart|cutover|sync)(?: lander=([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}))?(?:: .*)?\z",
    )
    .expect("static landing action pattern")
});
static ENTRY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A([0-9a-f]{40}) ([0-9a-f]{40}) .+ <[^<>]*> [0-9]+ [+-][0-9]{4}\t(.*)\z")
        .expect("static reflog entry pattern")
});

/// The landed branch, as one attempt read it.
pub(super) struct Landed<'a> {
    pub(super) git: &'a Git,
    pub(super) main: &'a Path,
    pub(super) common: &'a Path,
    pub(super) branch: &'a str,
    pub(super) tip: &'a str,
}

fn unknown(landed: &Landed<'_>) -> Map<String, Value> {
    [
        ("branch", landed.branch),
        ("landed_tip", landed.tip),
        ("observed_tip", landed.tip),
        ("mode", "already_landed"),
        ("activation_class", "unknown"),
        ("provenance", "unknown"),
        ("landed_by_session_id", "unknown"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), json!(value)))
    .collect()
}

pub(super) struct Recovery {
    pub(super) facts: Map<String, Value>,
    pub(super) index_range: Option<(String, String)>,
}

pub(super) async fn recover(landed: &Landed<'_>, sha: &str) -> Recovery {
    match read(landed, sha).await {
        Ok(Some(recovery)) => recovery,
        Ok(None) | Err(_) => Recovery {
            facts: unknown(landed),
            index_range: None,
        },
    }
}

async fn read(landed: &Landed<'_>, sha: &str) -> Result<Option<Recovery>, GitError> {
    let Landed { git, main, tip, .. } = *landed;
    if git.text(main, &["rev-parse", "--show-ref-format"]).await? != "files" {
        return Ok(None);
    }
    let log = landed.common.join("logs/refs/heads").join(landed.branch);
    let Ok(Ok(text)) = tokio::task::spawn_blocking(move || std::fs::read_to_string(log)).await
    else {
        return Ok(None);
    };
    let Some(entries) = text
        .lines()
        .map(|line| Some(ENTRY.captures(line)?.extract::<3>().1))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    for [old, new, message] in entries {
        if !message.starts_with("gobby-land ") {
            continue;
        }
        let Some(action) = ACTION.captures(message) else {
            return Ok(None);
        };
        let (candidate, mode, class) = (&action[1], &action[2], &action[3]);
        if git.resolve(main, candidate).await.is_none() {
            return Ok(None);
        }
        if !git.ancestor(main, new, tip).await? || !git.ancestor(main, sha, new).await? {
            continue;
        }
        if old.bytes().all(|digit| digit == b'0') || git.resolve(main, old).await.is_none() {
            return Ok(None);
        }
        if git.ancestor(main, sha, old).await? {
            continue;
        }
        let mut facts = unknown(landed);
        let mut set = |key: &str, value: &str| facts.insert(key.to_owned(), json!(value));
        set("integration_base", old);
        set("landed_tip", new);
        set("mode", mode);
        set("provenance", "reflog");
        if mode == "merge" {
            set("merge_commit", new);
        }
        if candidate != sha {
            // The entry proves neither this candidate's class nor its lander.
            let merged = git.merge_tree(main, old, sha).await?;
            let paths = git.candidate_paths(main, old, sha, merged.tree()).await?;
            set("activation_class", classify(&paths));
            return Ok(Some(Recovery {
                facts,
                index_range: None,
            }));
        }
        set(
            "activation_class",
            if class == "sync" { "restart" } else { class },
        );
        if let Some(lander) = action.get(4) {
            set("landed_by_session_id", lander.as_str());
        }
        let body = git.text(main, &["show", "-s", "--format=%B", new]).await?;
        if body.contains("Gobby-Version-Base:") {
            let source = git.text(main, &["rev-parse", &format!("{new}^")]).await?;
            if !version_transform(&git.0, main, [sha, old, &source, new]).await {
                let mut facts = unknown(landed);
                facts.insert("version_bump_commit".to_owned(), json!(new));
                return Ok(Some(Recovery {
                    facts,
                    index_range: None,
                }));
            }
            set("reviewed_sha", sha);
            set("version_source_commit", &source);
            set("version_bump_commit", new);
            if mode == "merge" {
                set("merge_commit", &source);
            }
        }
        return Ok(Some(Recovery {
            facts,
            index_range: Some((old.to_owned(), new.to_owned())),
        }));
    }
    Ok(None)
}
