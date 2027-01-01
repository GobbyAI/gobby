use std::collections::VecDeque;

use super::{QuiesceEffects, QuiesceError, ThreadTarget, TurnOutcome, quiesce_tree};

const CHILD: &str = "fixture-child";
const SAVED_CHILD: &str = "fixture-unloaded-child";

#[derive(Debug, Eq, PartialEq)]
enum Call {
    List,
    InterruptIfActive(Option<String>),
    Clean(Option<String>),
}

#[derive(Default)]
struct Effects {
    calls: Vec<Call>,
    listings: VecDeque<Result<Vec<String>, QuiesceError>>,
    turns: VecDeque<Result<TurnOutcome, QuiesceError>>,
}

fn child(target: ThreadTarget<'_>) -> Option<String> {
    match target {
        ThreadTarget::Root => None,
        ThreadTarget::Descendant(thread) => Some(thread.to_owned()),
    }
}

impl QuiesceEffects for Effects {
    async fn descendants(&mut self) -> Result<Vec<String>, QuiesceError> {
        self.calls.push(Call::List);
        self.listings.pop_front().expect("unexpected list")
    }

    async fn interrupt_if_active(
        &mut self,
        target: ThreadTarget<'_>,
    ) -> Result<TurnOutcome, QuiesceError> {
        self.calls.push(Call::InterruptIfActive(child(target)));
        self.turns
            .pop_front()
            .expect("unexpected active-turn check")
    }

    async fn clean_background(&mut self, target: ThreadTarget<'_>) -> Result<(), QuiesceError> {
        self.calls.push(Call::Clean(child(target)));
        Ok(())
    }
}

#[tokio::test]
async fn quiesce_tree_repeats_until_idle_before_cleaning_loaded_threads() {
    use TurnOutcome::{Idle, Interrupted, NotLoaded};
    let mut effects = Effects {
        listings: VecDeque::from([
            Ok(vec![CHILD.into(), SAVED_CHILD.into()]),
            Ok(vec![CHILD.into(), SAVED_CHILD.into()]),
            Ok(vec![CHILD.into(), SAVED_CHILD.into()]),
        ]),
        turns: [
            Interrupted,
            Interrupted,
            NotLoaded,
            Interrupted,
            Idle,
            NotLoaded,
            Idle,
            Idle,
            NotLoaded,
        ]
        .map(Ok)
        .into(),
        ..Effects::default()
    };
    assert_eq!(quiesce_tree(&mut effects).await, Ok(()), "idle tree drains");
    let mut expected = Vec::new();
    for _ in 0..3 {
        expected.extend([
            Call::InterruptIfActive(None),
            Call::List,
            Call::InterruptIfActive(Some(CHILD.into())),
            Call::InterruptIfActive(Some(SAVED_CHILD.into())),
        ]);
    }
    expected.extend([Call::Clean(None), Call::Clean(Some(CHILD.into()))]);
    assert_eq!(effects.calls, expected);
}

#[tokio::test]
async fn quiesce_tree_stops_at_the_first_failed_effect_recheck() {
    let mut effects = Effects {
        listings: VecDeque::from([Ok(vec![CHILD.into(), "fixture-sibling".into()])]),
        turns: VecDeque::from([
            Ok(TurnOutcome::Interrupted),
            Err(QuiesceError::AuthorityRefused),
        ]),
        ..Effects::default()
    };
    assert_eq!(
        quiesce_tree(&mut effects).await,
        Err(QuiesceError::AuthorityRefused)
    );
    assert_eq!(
        effects.calls,
        [
            Call::InterruptIfActive(None),
            Call::List,
            Call::InterruptIfActive(Some(CHILD.into())),
        ],
        "after failed refresh there are no further requests"
    );
}

#[tokio::test]
async fn quiesce_tree_unloaded_root_still_drains_loaded_descendants() {
    use TurnOutcome::{Idle, Interrupted, NotLoaded};
    let mut effects = Effects {
        listings: VecDeque::from([Ok(vec![CHILD.into()]), Ok(vec![CHILD.into()])]),
        turns: VecDeque::from([Ok(NotLoaded), Ok(Interrupted), Ok(NotLoaded), Ok(Idle)]),
        ..Effects::default()
    };
    assert_eq!(
        quiesce_tree(&mut effects).await,
        Ok(()),
        "an unloaded root can still have a loaded descendant"
    );
    assert_eq!(
        effects.calls,
        [
            Call::InterruptIfActive(None),
            Call::List,
            Call::InterruptIfActive(Some(CHILD.into())),
            Call::InterruptIfActive(None),
            Call::List,
            Call::InterruptIfActive(Some(CHILD.into())),
            Call::Clean(Some(CHILD.into())),
        ]
    );
}

#[tokio::test]
async fn quiesce_tree_unloaded_root_with_incomplete_listing_is_undetermined() {
    let mut effects = Effects {
        listings: VecDeque::from([Err(QuiesceError::EnumerationUndetermined)]),
        turns: VecDeque::from([Ok(TurnOutcome::NotLoaded)]),
        ..Effects::default()
    };
    assert_eq!(
        quiesce_tree(&mut effects).await,
        Err(QuiesceError::EnumerationUndetermined),
        "an unloaded root cannot turn an incomplete listing into success"
    );
    assert_eq!(effects.calls, [Call::InterruptIfActive(None), Call::List]);
}
