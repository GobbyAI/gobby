//! Waiting context: what fits one answer, what waits, and how the rest is stored.
use gobby_chat::hosts::claude::ports::{ClaudePort, Paged, StagedContext};
use gobby_daemon::chat_hosts::claude::{
    NO_LEASE, NOT_PAGED, QUEUE_CHANGED, QUEUE_NOT_STORED, QUEUE_UNREADABLE,
};
use serde_json::json;

use super::*;

/// One answer holds at most this many characters.
const ANSWER: usize = 9_950;

fn entry(body: &str) -> Value {
    json!(["fixture", body])
}

/// Words that make `length` characters, each part with its own word.
fn long(word: &str, length: usize) -> String {
    format!("{word} ")
        .repeat(length / (word.len() + 1))
        .trim_end()
        .to_owned()
}

fn staged(stored: &[Value], rest: &[Value]) -> StagedContext {
    StagedContext {
        stored: stored.to_vec(),
        rest: rest.to_vec(),
    }
}

fn body(entry: &Value) -> &str {
    entry[1].as_str().expect("an entry has a body")
}

impl Hub {
    async fn page(
        &self,
        before: Option<&StagedContext>,
        owed: &[Value],
        parts: &[&str],
    ) -> Result<Paged, String> {
        let parts = parts.iter().map(|part| (*part).to_owned()).collect();
        self.port.page(&self.target, before, owed, parts).await
    }

    async fn paged(&self, owed: &[Value], parts: &[&str]) -> Result<Paged> {
        let paged = self.page(None, owed, parts).await;
        paged.map_err(anyhow::Error::msg)
    }

    async fn commit(&self, staged: &StagedContext) -> Result<(), String> {
        let lease = self.port.lease()?;
        self.port.commit(&self.target, &lease, staged).await
    }
}

// One answer

#[tokio::test]
async fn an_answer_takes_the_stored_queue_then_what_is_owed_then_the_parts() -> Result<()> {
    let hub = Hub::open().await?;
    let nothing = hub.paged(&[], &[]).await?;
    assert_eq!(nothing.text, None);
    assert!(nothing.context.stored.is_empty() && nothing.context.rest.is_empty());

    hub.store(&hub.target, json!({QUEUE: [entry("stored")]}))
        .await?;
    hub.store(&hub.other, json!({QUEUE: [entry("foreign")]}))
        .await?;
    let paged = hub.paged(&[entry("owed")], &["one", "", "two"]).await?;
    assert_eq!(paged.text.as_deref(), Some("stored\n\nowed\n\none\n\ntwo"));
    assert_eq!(paged.context.stored, [entry("stored")]);
    assert_eq!(paged.context.rest, Vec::<Value>::new());
    assert_eq!(paged.waiting, [0, 0, 0]);
    Ok(())
}

#[tokio::test]
async fn what_does_not_fit_waits_and_nothing_is_lost() -> Result<()> {
    let hub = Hub::open().await?;
    let parts = [long("alpha", 25_000), long("beta", 3_000), "gamma".into()];
    let sent: Vec<&str> = parts.iter().map(String::as_str).collect();
    let first = hub.paged(&[], &sent).await?;
    assert_eq!(first.waiting.len(), 3);
    assert!(first.waiting[0] > 1, "{:?}", first.waiting);
    assert_eq!(first.waiting[1..], [1, 1]);
    let rest = &first.context.rest;
    assert_eq!(rest.len(), first.waiting.iter().sum::<usize>());

    // The pages that wait are the end of the split part, and the answer holds its start.
    let pages: String = rest[..first.waiting[0]].iter().map(body).collect();
    let shipped = parts[0].strip_suffix(&pages).context("a lossless split")?;
    let text = first.text.context("the first page")?;
    assert!(!shipped.is_empty() && text.contains(shipped));
    assert!(text.chars().count() <= ANSWER);

    // The next answers take the rest, without reading the store again.
    let mut before = first.context;
    let mut seen = String::new();
    while !before.rest.is_empty() {
        let next = hub.page(Some(&before), &[], &[]).await;
        let next = next.map_err(anyhow::Error::msg)?;
        assert!(next.context.rest.len() < before.rest.len());
        seen.push_str(&next.text.context("context waited")?);
        before = next.context;
    }
    assert!(seen.contains(&parts[1]) && seen.contains("gamma"));
    assert_eq!(
        seen.matches("alpha").count() + shipped.matches("alpha").count(),
        parts[0].matches("alpha").count()
    );
    Ok(())
}

#[tokio::test]
async fn only_new_parts_are_counted() -> Result<()> {
    let hub = Hub::open().await?;
    let queued = [entry(&long("stored", 9_000)), entry(&long("later", 9_000))];
    hub.store(&hub.target, json!({QUEUE: queued})).await?;
    let owed = entry(&long("owed", 9_000));
    let paged = hub
        .paged(std::slice::from_ref(&owed), &["one", "", "two"])
        .await?;
    assert_eq!(paged.waiting, [1, 0, 1]);
    assert_eq!(paged.context.stored, queued);
    let rest = &paged.context.rest;
    assert_eq!(rest[..2], [queued[1].clone(), owed]);
    assert_eq!([body(&rest[2]), body(&rest[3])], ["one", "two"]);
    Ok(())
}

#[tokio::test]
async fn a_queued_whole_is_not_queued_twice() -> Result<()> {
    let hub = Hub::open().await?;
    let (blocker, again) = (long("blocker", 9_000), long("again", 2_000));
    let first = hub.paged(&[], &[&blocker, &again]).await?;
    assert_eq!(first.waiting, [0, 1]);
    // The same part comes again while its first copy waits in the stored queue.
    let waits = first.context.rest[0].clone();
    hub.store(&hub.target, json!({QUEUE: [entry(&blocker), waits]}))
        .await?;
    let paged = hub.paged(&[], &[&again, "new"]).await?;
    assert_eq!(paged.waiting, [0, 1]);
    assert_eq!(paged.context.rest.len(), 2);
    assert_eq!(paged.context.rest[0], waits);
    assert_eq!(body(&paged.context.rest[1]), "new");
    Ok(())
}

#[tokio::test]
async fn parts_that_wait_always_come_with_text() -> Result<()> {
    let hub = Hub::open().await?;
    let (long, short) = (long("word", 30_000), "short");
    for (queued, owed, parts) in [
        (vec![], vec![], vec![long.as_str(), short]),
        (vec![entry(&long)], vec![], vec![short]),
        (vec![], vec![entry(&long)], vec![short]),
        (vec![entry(&long)], vec![entry(&long)], vec![long.as_str()]),
    ] {
        hub.store(&hub.target, json!({QUEUE: queued})).await?;
        let paged = hub.paged(&owed, &parts).await?;
        assert!(paged.waiting.iter().sum::<usize>() > 0);
        assert!(paged.text.is_some_and(|text| !text.is_empty()));
    }
    Ok(())
}

#[tokio::test]
async fn malformed_context_is_skipped_but_a_queue_read_failure_is_an_error() -> Result<()> {
    let hub = Hub::open().await?;
    hub.paged(&[], &["part"]).await?;
    for (queue, expected) in [
        (json!("text"), "part"),
        (json!({"part": "body"}), "part"),
        (json!([entry("good"), "bad"]), "good\n\npart"),
        (json!([["part"]]), "part"),
        (json!([["part", 1]]), "part"),
        (json!([["part", "body", 0, 2]]), "part"),
        (json!([["part", "body", 3, 2]]), "part"),
        (json!([["part", "body", "1", 2]]), "part"),
    ] {
        hub.store(&hub.target, json!({QUEUE: queue})).await?;
        let paged = hub.paged(&[], &["part"]).await?;
        assert_eq!(paged.text.as_deref(), Some(expected), "{queue}");
        assert_eq!(hub.queue(&hub.target).await?, queue);
    }

    hub.store(&hub.target, json!({QUEUE: "text"})).await?;
    let part = long("word", 30_000);
    let paged = hub.paged(&[], &[&part]).await?;
    assert!(!paged.context.rest.is_empty());
    hub.commit(&paged.context)
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(hub.queue(&hub.target).await?, json!(paged.context.rest));

    // Without a value there is nothing to misread.
    for variables in [json!({}), json!({QUEUE: null})] {
        hub.store(&hub.target, variables).await?;
        let paged = hub.paged(&[], &["part"]).await?;
        assert_eq!(paged.text.as_deref(), Some("part"));
    }

    let port = port(hub.root.path(), no_database()?, hub.port.machine_id);
    let read = port.page(&hub.target, None, &[], vec!["part".into()]).await;
    assert_eq!(read.err().as_deref(), Some(QUEUE_UNREADABLE));
    // A later answer of the turn needs no read.
    let before = staged(&[], &[entry("waits")]);
    let paged = port.page(&hub.target, Some(&before), &[], vec![]).await;
    let paged = paged.map_err(anyhow::Error::msg)?;
    assert_eq!(paged.text.as_deref(), Some("waits"));
    Ok(())
}

#[tokio::test]
async fn a_bad_stored_entry_does_not_block_later_turns() -> Result<()> {
    let hub = Hub::open().await?;
    let unsplittable = entry(&"x".repeat(ANSWER + 50));
    hub.store(
        &hub.target,
        json!({QUEUE: [entry("first"), "malformed", unsplittable, entry("last")]}),
    )
    .await?;
    let delivery = hub.paged(&[], &["current turn"]).await?;
    assert_eq!(
        delivery.text.as_deref(),
        Some("first\n\nlast\n\ncurrent turn")
    );
    hub.commit(&delivery.context)
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(hub.queue(&hub.target).await?, json!([]));

    let next = hub.paged(&[], &["next turn"]).await?;
    assert_eq!(next.text.as_deref(), Some("next turn"));
    Ok(())
}

#[tokio::test]
async fn a_part_that_cannot_be_split_never_waits() -> Result<()> {
    let hub = Hub::open().await?;
    let queue = json!([entry("stored")]);
    hub.store(&hub.target, json!({QUEUE: queue})).await?;
    let run = "x".repeat(ANSWER + 50);
    let run = run.as_str();
    for parts in [vec!["short", run], vec!["short", run, "later"]] {
        let error = hub.page(None, &[], &parts).await.err();
        assert_eq!(error.as_deref(), Some(NOT_PAGED));
        assert_eq!(hub.queue(&hub.target).await?, queue);
    }
    let next = hub.paged(&[], &["next"]).await?;
    assert_eq!(next.text.as_deref(), Some("stored\n\nnext"));
    Ok(())
}

#[tokio::test]
async fn a_run_that_fits_only_an_answer_of_its_own_never_waits() -> Result<()> {
    let hub = Hub::open().await?;
    let run = "x".repeat(ANSWER - 10);
    let error = hub.page(None, &[], &["short", &run, "later"]).await.err();
    assert_eq!(error.as_deref(), Some(NOT_PAGED));
    assert_eq!(hub.stored(&hub.target).await?, None);

    let alone = hub.paged(&[], &[&run]).await?;
    assert_eq!(alone.text, Some(run));
    assert_eq!(alone.waiting, [0]);
    Ok(())
}

#[tokio::test]
async fn a_page_writes_nothing() -> Result<()> {
    let hub = Hub::open().await?;
    let part = long("word", 25_000);
    hub.paged(&[], &[&part]).await?;
    assert_eq!(hub.stored(&hub.target).await?, None);

    hub.store(&hub.target, json!({QUEUE: [entry("stored")], "other": 1}))
        .await?;
    let before = hub.stored(&hub.target).await?;
    hub.paged(&[entry("owed")], &[&part]).await?;
    assert_eq!(hub.stored(&hub.target).await?, before);
    Ok(())
}

// Storing the rest

#[tokio::test]
async fn an_entry_added_meanwhile_survives() -> Result<()> {
    let hub = Hub::open().await?;
    let [a, b, c, new] = ["a", "b", "c", "new"].map(entry);
    for (read, now, rest, left) in [
        (
            vec![&a, &b],
            vec![&a, &b, &new],
            vec![&b, &c],
            vec![&b, &c, &new],
        ),
        (vec![&a], vec![&a, &new], vec![], vec![&new]),
        (vec![], vec![&new], vec![&c], vec![&c, &new]),
        (vec![&a, &b], vec![&a, &b], vec![&b], vec![&b]),
    ] {
        hub.store(&hub.target, json!({QUEUE: now, "other": 1}))
            .await?;
        let staged = StagedContext {
            stored: read.into_iter().cloned().collect(),
            rest: rest.into_iter().cloned().collect(),
        };
        hub.commit(&staged).await.map_err(anyhow::Error::msg)?;
        assert_eq!(hub.queue(&hub.target).await?, json!(left));
        let (variables, _) = hub.stored(&hub.target).await?.context("a row")?;
        assert_eq!(variables["other"], 1);
    }
    Ok(())
}

#[tokio::test]
async fn a_first_commit_needs_no_row_and_leaves_other_sessions_and_receipts_alone() -> Result<()> {
    let hub = Hub::open().await?;
    hub.store(&hub.other, json!({QUEUE: [entry("foreign")]}))
        .await?;
    let foreign = hub.stored(&hub.other).await?;
    let waits = [entry("waits")];
    hub.commit(&staged(&[], &waits))
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(hub.queue(&hub.target).await?, json!(waits));
    assert_eq!(hub.stored(&hub.other).await?, foreign);
    let receipts: i64 = hub
        .pool()
        .get()
        .await?
        .query_one("SELECT count(*) FROM hook_receipt_effects", &[])
        .await?
        .get(0);
    assert_eq!(receipts, 0);
    Ok(())
}

#[tokio::test]
async fn a_session_of_another_project_or_machine_is_refused() -> Result<()> {
    let mut hub = Hub::open().await?;
    hub.store(&hub.target, json!({QUEUE: [entry("a")]})).await?;
    let before = hub.stored(&hub.target).await?;
    let foreign = TurnIdentity {
        conversation_id: hub.target.conversation_id.clone(),
        project_id: hub.other.project_id.clone(),
        session_id: hub.target.session_id.clone(),
    };
    let lease = hub.port.lease().map_err(anyhow::Error::msg)?;
    let changed = staged(&[entry("a")], &[]);
    for (target, machine) in [
        (foreign, hub.port.machine_id),
        (hub.target.clone(), Uuid::new_v4()),
    ] {
        hub.port.machine_id = machine;
        let page = hub.port.page(&target, None, &[], vec!["part".into()]).await;
        assert_eq!(page.err().as_deref(), Some(QUEUE_UNREADABLE));
        let error = hub.port.commit(&target, &lease, &changed).await.err();
        assert_eq!(error.as_deref(), Some(QUEUE_NOT_STORED));
        assert_eq!(hub.stored(&hub.target).await?, before);
    }
    Ok(())
}

#[tokio::test]
async fn a_second_commit_changes_nothing() -> Result<()> {
    let hub = Hub::open().await?;
    for (read, rest) in [
        (vec![], vec![entry("b"), entry("c")]),
        (vec![entry("a"), entry("b")], vec![entry("b"), entry("c")]),
        (vec![entry("a")], vec![]),
    ] {
        hub.store(&hub.target, json!({QUEUE: read})).await?;
        let staged = staged(&read, &rest);
        hub.commit(&staged).await.map_err(anyhow::Error::msg)?;
        // Another entry arrives before the commit is repeated.
        let mut queue = rest.clone();
        queue.push(entry("new"));
        hub.store(&hub.target, json!({QUEUE: queue})).await?;
        let before = hub.stored(&hub.target).await?;
        hub.commit(&staged).await.map_err(anyhow::Error::msg)?;
        assert_eq!(hub.stored(&hub.target).await?, before);
    }
    Ok(())
}

#[tokio::test]
async fn a_lost_compare_is_an_error() -> Result<()> {
    let hub = Hub::open().await?;
    for (now, read) in [
        (json!([entry("x")]), entry("a")),
        // Entries are compared whole: a text that only begins the same is another entry.
        (json!([entry("ab")]), entry("a")),
        (json!([]), entry("a")),
        (json!([["other", "a"]]), entry("a")),
        (json!([["fixture", "a", 1, 2]]), entry("a")),
    ] {
        hub.store(&hub.target, json!({QUEUE: now})).await?;
        let before = hub.stored(&hub.target).await?;
        let error = hub.commit(&staged(&[read], &[entry("rest")])).await.err();
        assert_eq!(error.as_deref(), Some(QUEUE_CHANGED), "{now}");
        assert_eq!(hub.stored(&hub.target).await?, before);
    }
    Ok(())
}

#[tokio::test]
async fn nothing_staged_writes_nothing() -> Result<()> {
    let hub = Hub::open().await?;
    hub.commit(&staged(&[], &[]))
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(hub.stored(&hub.target).await?, None);

    hub.store(&hub.target, json!({QUEUE: [entry("a")]})).await?;
    let before = hub.stored(&hub.target).await?;
    for same in [staged(&[], &[]), staged(&[entry("a")], &[entry("a")])] {
        hub.commit(&same).await.map_err(anyhow::Error::msg)?;
        assert_eq!(hub.stored(&hub.target).await?, before);
    }
    Ok(())
}

// The lease

#[tokio::test]
async fn a_lost_lease_writes_nothing() -> Result<()> {
    for won_again in [false, true] {
        let hub = Hub::open().await?;
        hub.store(&hub.target, json!({QUEUE: [entry("a")]})).await?;
        let before = hub.stored(&hub.target).await?;
        let lease = hub.port.lease().map_err(anyhow::Error::msg)?;
        if won_again {
            hub.take_lease(2).await?;
        } else {
            hub.lose_lease(2).await?;
        }
        let changed = staged(&[entry("a")], &[]);
        let error = hub.port.commit(&hub.target, &lease, &changed).await.err();
        assert_eq!(
            error.as_deref(),
            Some(QUEUE_NOT_STORED),
            "won again: {won_again}"
        );
        assert_eq!(hub.stored(&hub.target).await?, before);
    }
    Ok(())
}

#[tokio::test]
async fn an_unarmed_or_foreign_lease_writes_nothing() -> Result<()> {
    let hub = Hub::open().await?;
    hub.store(&hub.target, json!({QUEUE: [entry("a")]})).await?;
    let before = hub.stored(&hub.target).await?;
    // Never armed, so a write under it would not be fenced at all.
    let dormant = pool(hub._database.url())?;
    let foreign = no_database()?;
    foreign.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    let changed = staged(&[entry("a")], &[]);
    let unarmed = port(hub.root.path(), dormant.clone(), hub.port.machine_id);
    for (port, lease) in [
        (&unarmed, dormant.capture_fence()),
        (&hub.port, dormant.capture_fence()),
        (&hub.port, foreign.capture_fence()),
    ] {
        let error = port.commit(&hub.target, &lease, &changed).await.err();
        assert_eq!(error.as_deref(), Some(NO_LEASE));
        assert_eq!(hub.stored(&hub.target).await?, before);
    }
    Ok(())
}

#[tokio::test]
async fn a_daemon_without_a_lease_gives_none() -> Result<()> {
    let root = tempfile::tempdir()?;
    let pool = no_database()?;
    let port = port(root.path(), pool.clone(), Uuid::new_v4());
    assert_eq!(port.lease().err().as_deref(), Some(NO_LEASE));
    pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    assert!(port.lease().is_ok_and(|lease| lease.is_armed_for(&pool)));
    pool.revoke_fence();
    assert_eq!(port.lease().err().as_deref(), Some(NO_LEASE));
    Ok(())
}
