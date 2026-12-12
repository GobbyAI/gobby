use super::*;

#[tokio::test(start_paused = true)]
async fn is_tombstoned_reads_only_a_live_tombstone_in_its_own_namespace() {
    let registry = Arc::new(Registry::new());
    let (a, b) = (Scope::new("session-a"), Scope::new("session-b"));
    registry.cancel(&a, "stone");
    let running = registry.admit(Some(&a), Some("running"));
    registry.admit(Some(&a), Some("done")).map(drop).ok();
    let shape = |registry: &Registry| (registry.held(&a), registry.held(&b), registry.buckets());
    let before = shape(&registry);
    let reads = [
        registry.is_tombstoned(Some(&a), "stone"),
        registry.is_tombstoned(None, "stone"),
        registry.is_tombstoned(Some(&b), "stone"),
        registry.is_tombstoned(Some(&a), "running"),
        registry.is_tombstoned(Some(&a), "done"),
        registry.is_tombstoned(Some(&a), "unknown"),
        registry.is_tombstoned(Some(&b), "unknown"),
    ];
    let after = shape(&registry);
    let still_refused = registry.admit(Some(&a), Some("stone")).map(drop);
    tokio::time::advance(RETENTION - Duration::from_secs(1)).await;
    let before_expiry = registry.is_tombstoned(Some(&a), "stone");
    tokio::time::advance(Duration::from_secs(1)).await;
    let at_expiry = registry.is_tombstoned(Some(&a), "stone");
    let unpruned = registry.buckets();
    drop(running);
    assert_eq!(
        (
            reads,
            before,
            after,
            still_refused,
            before_expiry,
            at_expiry,
            unpruned
        ),
        (
            [true, false, false, false, false, false, false],
            (2, 0, 1),
            (2, 0, 1),
            Err(Refused::Cancelled),
            true,
            false,
            1,
        )
    );
}

/// A call id of `len` bytes that differs from every other `index` only in its last
/// eight bytes.
fn sized_id(index: usize, len: usize) -> String {
    let suffix = format!("{index:08}");
    let mut id = "p".repeat(len.saturating_sub(suffix.len()));
    id.push_str(&suffix);
    id
}

/// Fills `scope` with `marks` tombstones of ids `len` bytes long, retires one call to a
/// Completed marker and leaves one Running, then answers how many marks the namespace
/// holds and the bytes it retains for its call ids.
fn filled(registry: &Arc<Registry>, scope: &Scope, marks: usize, len: usize) -> (usize, usize) {
    for index in 0..marks {
        registry.cancel(scope, &sized_id(index, len));
    }
    registry
        .admit(Some(scope), Some(&sized_id(marks, len)))
        .map(drop)
        .ok();
    let running = registry.admit(Some(scope), Some(&sized_id(marks + 1, len)));
    let shape = (registry.held(scope), registry.retained_id_bytes(scope));
    drop(running);
    shape
}

#[tokio::test(start_paused = true)]
async fn a_namespaces_retained_call_ids_hold_a_fixed_size_whatever_the_ids_length() {
    const MIB: usize = 1 << 20;
    let registry = Arc::new(Registry::new());
    let few =
        [16, 1024, MIB].map(|len| filled(&registry, &Scope::new(format!("few-{len}")), 4, len));
    let full = [16, 4096].map(|len| {
        filled(
            &registry,
            &Scope::new(format!("full-{len}")),
            PER_SCOPE + 16,
            len,
        )
    });
    let (few_short, full_short) = (few[0], full[0]);
    assert_eq!(
        (few, full),
        ([few_short; 3], [full_short; 2]),
        "a namespace's retained call-id bytes depend only on how many ids it holds"
    );
    assert_eq!(
        (few_short.0, full_short.0),
        (5, PER_SCOPE),
        "every live tombstone and Completed marker is held up to the bound"
    );
}

#[tokio::test(start_paused = true)]
async fn long_call_ids_keep_their_namespace_and_duplicate_answers_at_a_fixed_size() {
    let answers = |len: usize| {
        let registry = Arc::new(Registry::new());
        let (a, b) = (Scope::new("session-a"), Scope::new("session-b"));
        let (stone, twin, done) = (sized_id(0, len), sized_id(1, len), sized_id(2, len));
        let cancelled_unknown = registry.cancel(&a, &stone);
        let twin_running = registry.admit(Some(&a), Some(&twin));
        let twin_admitted = twin_running.is_ok();
        let stone_admit = registry.admit(Some(&a), Some(&stone)).map(drop);
        let running_again = registry.admit(Some(&a), Some(&twin)).map(drop);
        let cancel_running = registry.cancel(&a, &twin);
        registry.admit(Some(&a), Some(&done)).map(drop).ok();
        let completed_again = registry.admit(Some(&a), Some(&done)).map(drop);
        let cancel_completed = registry.cancel(&a, &done);
        let other_namespace = registry.admit(Some(&b), Some(&stone)).map(drop);
        let other_cancel = registry.cancel(&b, &twin);
        let tombstones = (
            registry.is_tombstoned(Some(&a), &stone),
            registry.is_tombstoned(Some(&a), &twin),
            registry.is_tombstoned(Some(&b), &twin),
        );
        let retained = (
            registry.retained_id_bytes(&a),
            registry.retained_id_bytes(&b),
        );
        drop(twin_running);
        (
            (
                cancelled_unknown,
                twin_admitted,
                stone_admit,
                running_again,
                cancel_running,
                completed_again,
                cancel_completed,
                other_namespace,
                other_cancel,
            ),
            tombstones,
            (registry.held(&a), registry.held(&b)),
            retained,
        )
    };
    let short = answers(16);
    assert_eq!(
        (answers(1 << 20), short.0, short.1, short.2),
        (
            short,
            (
                true,
                true,
                Err(Refused::Cancelled),
                Err(Refused::DuplicateCallId),
                false,
                Err(Refused::DuplicateCallId),
                false,
                Ok(()),
                true,
            ),
            (true, false, true),
            (3, 2),
        ),
        "ids sharing all but their last bytes keep their answers, and only their count \
         sets the bytes retained"
    );
}
