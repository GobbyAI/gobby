//! Inbox ownership and worker admission checks.

use anyhow::{Context, Result, ensure};

use super::*;

const INBOX_DRAIN: &str = "hook-inbox-drain";
const INBOX_PRUNE: &str = "hook-inbox-prune";

#[tokio::test]
async fn native_inbox_row_requires_both_steps_and_a_worker_skip() -> Result<()> {
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::family::{FamilyContext, lifecycle::ActivationEntry};
    use gobby_core::recovery_step::RecoverySlot;
    use gobby_core::route_family::RouteFamily;

    use crate::lifecycle::ownership::{OWNER_TABLE, OwnerKey, OwnerSnapshot};
    use crate::periodic::admission::admit_generation;
    use crate::periodic::natives::{CohortPolicy, NATIVE_STEPS};

    let mut entries = NATIVE_STEPS
        .iter()
        .filter(|entry| entry.group == INBOX_DRAIN);
    let drain = entries
        .next()
        .context("native inbox drain must be registered")?;
    let prune = entries
        .next()
        .context("native inbox prune must be registered")?;
    ensure!(
        entries.next().is_none(),
        "the inbox row must have exactly two registrations"
    );
    ensure!([drain.step, prune.step] == [INBOX_DRAIN, INBOX_PRUNE]);
    for entry in [drain, prune] {
        ensure!(entry.family == Some("hooks"));
        ensure!(entry.cohort == Some(CohortPolicy::AtomicRow));
        ensure!(
            entry
                .cut
                .as_ref()
                .is_some_and(|cut| cut.id == "CP-WAVE4-CUT")
        );
    }
    let cadence = drain
        .cadence
        .context("drain owns the captured inbox cadence")?;
    ensure!(prune.cadence.is_none());
    for _ in 0..12 {
        let (delay, retry) = cadence(&gobby_core::family::ConfigEpoch::unpublished());
        ensure!((Duration::from_secs(55)..=Duration::from_secs(65)).contains(&delay));
        ensure!(retry.is_none());
    }
    struct Hooks;
    impl RouteFamily<()> for Hooks {
        fn name(&self) -> &'static str {
            "hooks"
        }
        fn prefixes(&self) -> &'static [&'static str] {
            &[]
        }
        fn router(&self) -> axum::Router<()> {
            axum::Router::new()
        }
    }
    let registry = Registry::new(
        crate::periodic::steps::groups()
            .into_iter()
            .filter(|group| group.group == INBOX_DRAIN)
            .collect(),
    );
    let owners = OwnerSnapshot::resolve(
        OWNER_TABLE,
        &[ActivationEntry {
            family: &Hooks,
            backend: RouteBackend::Native,
        }],
        &FamilyContext::unconfigured(),
    )?;
    ensure!(owners.native_owns(OwnerKey::Recovery(RecoverySlot::HookInboxDrain)));
    ensure!(
        owners.native_cohort(OwnerKey::PeriodicStep(INBOX_DRAIN))
            == [
                OwnerKey::PeriodicStep(INBOX_DRAIN),
                OwnerKey::PeriodicStep(INBOX_PRUNE),
            ]
    );
    registry.install_owners(Arc::new(owners));
    let drain_probe = Arc::new(ProbeNative::new(INBOX_DRAIN, Duration::ZERO));
    let prune_probe = Arc::new(ProbeNative::new(INBOX_PRUNE, Duration::ZERO));
    ensure!(registry.native(INBOX_DRAIN).is_none());
    let python_reply = FakeWorker::scheduling(&[(INBOX_DRAIN, 0, &["python"])]);
    let succeeded = [RecoverySlot::HookInboxDrain].into_iter().collect();
    let deps = AdmissionDeps { hub: true };
    let missing = admit_generation(GENERATION, &python_reply, &succeeded, &registry, deps, None)
        .await
        .context("an unbound row yields an admission report")?;
    ensure!(
        missing.groups.is_empty(),
        "a native-owned inbox cannot fall back to Python"
    );

    ensure!(registry.bind_cohort(
        INBOX_DRAIN,
        vec![(INBOX_DRAIN, drain_probe), (INBOX_PRUNE, prune_probe)]
    ));
    let disagree = admit_generation(GENERATION, &python_reply, &succeeded, &registry, deps, None)
        .await
        .context("a disagreeing row yields an admission report")?;
    ensure!(
        disagree.groups.is_empty(),
        "a missing worker skip withholds the inbox row"
    );
    let worker = FakeWorker::scheduling(&[(
        INBOX_DRAIN,
        0,
        &["native:hook-inbox-drain", "native:hook-inbox-prune"],
    )]);
    let admitted = admit_generation(GENERATION, &worker, &succeeded, &registry, deps, None)
        .await
        .context("a matching worker plan yields an admission report")?;
    let [group] = admitted.groups.as_slice() else {
        anyhow::bail!("the admitted inbox row must run once");
    };
    use crate::periodic::admission::PlanSegment;
    ensure!(matches!(group.plan.as_slice(), [
        PlanSegment::Native { step: drain, skip_rest_on_error: true, error_scope },
        PlanSegment::Native { step: prune, .. },
    ] if drain == INBOX_DRAIN && prune == INBOX_PRUNE && error_scope == "pass"));
    Ok(())
}

#[test]
fn proxy_inbox_row_keeps_the_python_step_order() -> Result<()> {
    let row = crate::periodic::steps::groups()
        .into_iter()
        .find(|row| row.group == INBOX_DRAIN)
        .context("the worker inbox row must exist")?;
    ensure!(row.cadence.first_run == Duration::ZERO);
    ensure!(
        row.segments
            == [SegmentSpec::Python {
                steps: vec![INBOX_DRAIN.to_owned(), INBOX_PRUNE.to_owned()],
            }]
    );
    ensure!(crate::periodic::steps::python_rule(INBOX_DRAIN, INBOX_DRAIN) == (true, "pass"));
    Ok(())
}
