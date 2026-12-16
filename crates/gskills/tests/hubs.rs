use std::{collections::BTreeMap, num::NonZeroUsize, sync::Arc, time::Duration};

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_skills::hubs::{HubSearchError, search_hubs};
use tokio::sync::Notify;

#[tokio::test]
async fn default_and_explicit_selection_preserve_order_and_limits() {
    let configured = ["second".to_owned(), "first".to_owned()];
    let selected = ["first".to_owned(), "second".to_owned()];
    for (requested, expected) in [
        (None, &configured[..]),
        (Some(&[][..]), &configured[..]),
        (Some(&selected[..]), &selected[..]),
    ] {
        let matches = search_hubs(
            &configured,
            requested,
            "fixture query",
            2,
            NonZeroUsize::MIN,
            async |hub, query, limit| Ok(vec![(hub, query, limit)]),
        )
        .await;
        assert_eq!(
            matches.results,
            expected
                .iter()
                .map(|name| (name.clone(), (name.clone(), "fixture query".to_owned(), 2)))
                .collect::<Vec<_>>(),
        );
        assert!(matches.errors.is_empty());
    }
}

#[tokio::test]
async fn unknown_and_failed_hubs_preserve_successful_results() {
    let configured = ["up".to_owned(), "down".to_owned()];
    let selected = ["missing".to_owned(), "down".to_owned(), "up".to_owned()];
    let matches = search_hubs(
        &configured,
        Some(&selected),
        "fixture query",
        5,
        NonZeroUsize::MIN,
        async |hub, _, _| match hub.as_str() {
            "up" => Ok(vec!["result"]),
            "down" => Err(DomainError::new(
                DomainErrorClass::Unavailable,
                "internal fixture diagnostic",
            )),
            _ => panic!("unknown hubs never reach a provider"),
        },
    )
    .await;
    assert_eq!(matches.results, vec![("up".to_owned(), "result")]);
    assert_eq!(
        matches.errors,
        BTreeMap::from([
            ("missing".to_owned(), HubSearchError::UnknownHub),
            ("down".to_owned(), HubSearchError::SearchFailed),
        ]),
    );
}

#[tokio::test]
async fn concurrent_search_returns_results_in_selection_order() -> anyhow::Result<()> {
    let configured = ["waits".to_owned(), "releases".to_owned()];
    let release = Arc::new(Notify::new());
    let matches = tokio::time::timeout(
        Duration::from_secs(3),
        search_hubs(
            &configured,
            None,
            "fixture query",
            1,
            NonZeroUsize::new(2).expect("two providers can run concurrently"),
            move |hub, _, _| {
                let release = Arc::clone(&release);
                async move {
                    if hub == "waits" {
                        release.notified().await;
                    } else {
                        release.notify_one();
                    }
                    Ok(vec![hub])
                }
            },
        ),
    )
    .await?;
    assert_eq!(
        matches.results,
        vec![
            ("waits".to_owned(), "waits".to_owned()),
            ("releases".to_owned(), "releases".to_owned()),
        ],
    );
    assert!(matches.errors.is_empty());
    Ok(())
}
