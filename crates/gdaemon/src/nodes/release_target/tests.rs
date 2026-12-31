use std::collections::BTreeMap;

use semver::Version;
use serde_json::json;

use super::ReleaseIndex;
use crate::node_setup::release::{NodeRelease, ReleaseError};

fn published(tag: &str) -> serde_json::Value {
    json!({ "tag_name": tag, "draft": false, "prerelease": false })
}

fn manifest(version: &str, contract: u64) -> NodeRelease {
    NodeRelease {
        release: version.to_owned(),
        contract,
        versions: BTreeMap::new(),
        members: BTreeMap::new(),
    }
}

#[tokio::test]
async fn selects_the_newest_verified_release_that_the_hub_can_speak() {
    let index = json!([
        published("gdaemon-v1.5.0"),
        published("gdaemon-v1.3.0"),
        published("gdaemon-v1.1.0"),
        published("gdaemon-v1.4.0"),
        published("gdaemon-v1.2.0"),
        published("gdaemon-v1.3.0"),
        published("gclient-v1.4.0"),
        published("gdaemon-v1.4.0-rc.1"),
        { "tag_name": "gdaemon-v1.4.1", "draft": true, "prerelease": false },
        { "tag_name": "gdaemon-v1.4.2", "draft": false, "prerelease": true }
    ]);
    let index = ReleaseIndex::from_json(&serde_json::to_vec(&index).unwrap()).unwrap();
    let hub = Version::new(1, 4, 2);
    let mut attempts = Vec::new();
    let target = index
        .compatible_target(&hub, 7, async |version: &Version| {
            attempts.push(version.clone());
            match version.minor {
                4 => Err(ReleaseError::Signature),
                3 => Ok(manifest("1.3.0", 6)),
                2 => Ok(manifest("1.2.1", 7)),
                1 => Ok(manifest("1.1.0", 7)),
                _ => panic!("unexpected manifest request for {version}"),
            }
        })
        .await;
    assert_eq!(target, Some(Version::new(1, 1, 0)));
    assert_eq!(
        attempts,
        [
            Version::new(1, 4, 0),
            Version::new(1, 3, 0),
            Version::new(1, 2, 0),
            Version::new(1, 1, 0)
        ]
    );
}

#[tokio::test]
async fn reports_no_target_when_no_verified_release_matches() {
    let index =
        ReleaseIndex::from_json(&serde_json::to_vec(&[published("gdaemon-v1.0.0")]).unwrap())
            .unwrap();
    let target = index
        .compatible_target(&Version::new(1, 1, 0), 7, async |_version: &Version| {
            Ok(manifest("1.0.0", 6))
        })
        .await;
    assert_eq!(target, None);
}
