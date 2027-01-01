//! Checked effects for quiescing one shared Codex seat.

use std::collections::HashSet;

const MAX_PARENT_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ThreadTarget<'a> {
    Root,
    Descendant(&'a str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TurnOutcome {
    Idle,
    NotLoaded,
    Interrupted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum QuiesceError {
    AuthorityRefused,
    EnumerationUndetermined,
}

trait QuiesceEffects {
    fn descendants(&mut self) -> impl Future<Output = Result<Vec<String>, QuiesceError>> + Send;

    fn interrupt_if_active(
        &mut self,
        target: ThreadTarget<'_>,
    ) -> impl Future<Output = Result<TurnOutcome, QuiesceError>> + Send;

    fn clean_background(
        &mut self,
        target: ThreadTarget<'_>,
    ) -> impl Future<Output = Result<(), QuiesceError>> + Send;
}

async fn quiesce_tree(effects: &mut impl QuiesceEffects) -> Result<(), QuiesceError> {
    loop {
        let root = effects.interrupt_if_active(ThreadTarget::Root).await?;
        let mut interrupted = root == TurnOutcome::Interrupted;
        let mut idle_descendants = Vec::new();
        for thread in effects.descendants().await? {
            match effects
                .interrupt_if_active(ThreadTarget::Descendant(&thread))
                .await?
            {
                TurnOutcome::Interrupted => interrupted = true,
                TurnOutcome::Idle => idle_descendants.push(thread),
                TurnOutcome::NotLoaded => {}
            }
        }
        if interrupted {
            continue;
        }
        if root == TurnOutcome::Idle {
            effects.clean_background(ThreadTarget::Root).await?;
        }
        for thread in idle_descendants {
            effects
                .clean_background(ThreadTarget::Descendant(&thread))
                .await?;
        }
        return Ok(());
    }
}

async fn prove_descendant(
    root: &str,
    target: &str,
    mut read_parent: impl AsyncFnMut(&str) -> Option<String>,
    mut prove_unclaimed: impl AsyncFnMut(&str) -> bool,
) -> bool {
    if root.is_empty() || target.is_empty() || root == target {
        return false;
    }
    let mut seen = HashSet::new();
    let mut thread = target.to_owned();
    for _ in 0..MAX_PARENT_DEPTH {
        if seen.contains(&thread) || !prove_unclaimed(&thread).await {
            return false;
        }
        let Some(parent) = read_parent(&thread)
            .await
            .filter(|parent| !parent.is_empty())
        else {
            return false;
        };
        if parent == root {
            return true;
        }
        seen.insert(thread);
        thread = parent;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::prove_descendant;

    const ROOT: &str = "fixture-root";
    const PARENT: &str = "fixture-parent";
    const TARGET: &str = "fixture-child";

    async fn prove(target: &str, parents: &[(&str, &str)], claimed: Option<&str>) -> bool {
        prove_descendant(
            ROOT,
            target,
            async |thread: &str| {
                parents
                    .iter()
                    .find(|(child, _)| *child == thread)
                    .map(|(_, parent)| (*parent).to_owned())
            },
            async |thread: &str| Some(thread) != claimed,
        )
        .await
    }

    #[tokio::test]
    async fn quiesce_ancestry_requires_a_fresh_chain_to_the_exact_root() {
        assert!(
            prove(TARGET, &[(TARGET, PARENT), (PARENT, ROOT)], None).await,
            "an unclaimed descendant with complete ancestry must be eligible"
        );
        assert!(!prove(TARGET, &[(TARGET, PARENT)], None).await);
        assert!(!prove(TARGET, &[(TARGET, PARENT), (PARENT, "other-root")], None).await);
        assert!(!prove(ROOT, &[], None).await);
    }

    #[tokio::test]
    async fn quiesce_ancestry_stops_at_a_competing_seat() {
        let parents = [(TARGET, PARENT), (PARENT, ROOT)];
        assert!(
            prove(TARGET, &parents, None).await,
            "ownership refusal must be distinguished from the valid chain"
        );
        assert!(!prove(TARGET, &parents, Some(TARGET)).await);
        assert!(!prove(TARGET, &parents, Some(PARENT)).await);
    }

    #[tokio::test]
    async fn quiesce_ancestry_stops_reading_when_a_parent_repeats() {
        let mut visited = Vec::new();
        let proof = prove_descendant(
            ROOT,
            TARGET,
            async |thread: &str| {
                visited.push(thread.to_owned());
                Some(if thread == TARGET { PARENT } else { TARGET }.to_owned())
            },
            async |_: &str| true,
        )
        .await;
        assert!(!proof);
        assert_eq!(visited, [TARGET, PARENT], "stop at the cycle");
    }
}

#[cfg(test)]
mod tree_tests;
