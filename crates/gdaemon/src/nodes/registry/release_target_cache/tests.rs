use semver::Version;

use super::ReleaseTargetCache;

#[tokio::test]
async fn failed_refresh_preserves_the_last_verified_release_target() {
    let cache = ReleaseTargetCache::default();
    let selected = Version::new(1, 2, 3);
    assert_eq!(cache.current(), None);

    assert_eq!(
        cache
            .refresh(async || Ok::<_, &str>(Some(selected.clone())))
            .await,
        Ok(Some(selected.clone()))
    );
    assert_eq!(cache.current().as_ref(), Some(&selected));
    assert_eq!(
        cache.refresh(async || Err("temporary outage")).await,
        Err("temporary outage")
    );
    assert_eq!(cache.current(), Some(selected));

    assert_eq!(cache.refresh(async || Ok::<_, &str>(None)).await, Ok(None));
    assert_eq!(cache.current(), None);
}
