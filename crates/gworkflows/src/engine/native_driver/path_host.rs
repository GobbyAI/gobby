//! The delivery's path helper host, lent to the native rule pass.

use std::path::PathBuf;

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};

use super::{CompiledRuleSource, DriverStore, NativeRuleDriver};
use crate::condition::helpers::paths::{PathHost, PlanConversation};
use crate::engine::driver::{
    BlockingBudget, DriverError, DriverInput, DriverOutcome, StopAnalysisHost,
};
use crate::event::HookEvent;
use crate::normalize::EXTRA_TEMP_ROOTS;
use crate::seams::{CheckoutReads, NodeCheckoutBackend};

/// The event data key the plan write helper falls back to.
const CANONICAL_FILE_PATH: &str = "canonical_file_path";

impl<S: CompiledRuleSource, T: DriverStore> NativeRuleDriver<S, T> {
    /// Evaluate an admitted event with the delivery's path host and optional Stop analysis.
    pub fn evaluate_with_path_host<'a>(
        &'a self,
        input: DriverInput<'a>,
        path_host: &'a PathHost,
        stop_analysis: Option<StopAnalysisHost<'a>>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.evaluate_delivery(input, Some(path_host), stop_analysis, None)
    }

    /// Evaluate an admitted event with whatever its delivery lends: a path host, a Stop
    /// analysis, and the budget its blocking effects share.
    pub fn evaluate_delivery<'a>(
        &'a self,
        input: DriverInput<'a>,
        path_host: Option<&'a PathHost>,
        stop_analysis: Option<StopAnalysisHost<'a>>,
        budget: Option<&'a BlockingBudget>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let deadline = input.deadline;
            let admitted = self.admitted(input, stop_analysis, path_host, budget);
            tokio::time::timeout_at(deadline.into(), admitted)
                .await
                .unwrap_or(Err(DriverError::DeadlineExceeded))
        })
    }
}

/// The lent host for one delivery. The driver binds both per-hook plan facts itself, so a
/// caller's own values are never read.
pub(super) struct DeliveryPaths(PathHost);

impl DeliveryPaths {
    pub(super) fn lend<B: NodeCheckoutBackend>(
        hub: &PathHost,
        admitted_checkout: Option<String>,
        reads: &mut CheckoutReads<'_, B>,
    ) -> Option<Self> {
        if !reads.node_origin() {
            return Some(Self::new(hub, admitted_checkout));
        }
        let facts = reads.path_facts(None, &[], None).ok()?;
        let home = PathBuf::from(&facts.home);
        let temp = PathBuf::from(&facts.temp_dir);
        Some(Self(PathHost {
            temp_roots: std::iter::once(temp.clone())
                .chain(EXTRA_TEMP_ROOTS.map(PathBuf::from))
                .collect(),
            transcript_roots: vec![home.join(".claude/projects").to_string_lossy().into_owned()],
            workspaces_root: None,
            environment: crate::condition::helpers::read_path_patterns::HostEnvironment::new([
                ("HOME".to_owned(), facts.home),
                ("TMPDIR".to_owned(), facts.temp_dir),
            ]),
            credential_roots: vec![home.join(".gobby")],
            resolved_home: home,
            plan_project_path: Some(facts.root),
            plan_canonical_file_path: None,
            plan_provider_dirs: hub.plan_provider_dirs.clone(),
            plan_temp_root: Some(temp),
            plan_conversation: PlanConversation::Unchecked,
        }))
    }

    /// Bind the checkout the delivery owner admitted as the plan project. Without one, or
    /// with an empty one, the plan project stays absent.
    pub(super) fn new(host: &PathHost, admitted_checkout: Option<String>) -> Self {
        Self(PathHost {
            plan_project_path: admitted_checkout.filter(|path| !path.is_empty()),
            plan_canonical_file_path: None,
            ..host.clone()
        })
    }

    /// A web chat does not pass its provider's conversation id yet, so it owns no plan file
    /// that is kept by conversation.
    pub(super) fn written_by(mut self, event: &HookEvent) -> Self {
        if event.metadata.get("session_type").and_then(Value::as_str) == Some("web_chat") {
            self.0.plan_conversation = PlanConversation::Unknown;
        }
        self
    }

    /// Normalize one pass's data and lend the host with the canonical file path that this
    /// normalization derived. A value the data already carried is withheld from normalization
    /// and from the host, then restored for the rules only when nothing was derived, so a
    /// block-only replay reads the rewritten input's own path.
    pub(super) fn normalized<'h, E>(
        paths: Option<&'h mut Self>,
        data: &mut Map<String, Value>,
        normalize: impl FnOnce(&mut Map<String, Value>) -> Result<(), E>,
    ) -> Result<Option<&'h PathHost>, E> {
        let Some(paths) = paths else {
            normalize(data)?;
            return Ok(None);
        };
        let carried = data.remove(CANONICAL_FILE_PATH);
        normalize(data)?;
        paths.0.plan_canonical_file_path = data
            .get(CANONICAL_FILE_PATH)
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(carried) = carried {
            data.entry(CANONICAL_FILE_PATH).or_insert(carried);
        }
        Ok(Some(&paths.0))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn caller() -> PathHost {
        PathHost {
            plan_project_path: Some("/fixture/caller".into()),
            plan_canonical_file_path: Some("/fixture/caller/plan.md".into()),
            temp_roots: vec!["/fixture/scratch".into()],
            ..PathHost::default()
        }
    }

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn delivery_paths_bind_only_the_admitted_checkout() {
        let host = caller();
        let mut admitted = DeliveryPaths::new(&host, Some("/fixture/checkout".into()));
        let mut data = Map::new();
        let lent = DeliveryPaths::normalized(Some(&mut admitted), &mut data, |_| Ok::<_, ()>(()))
            .unwrap()
            .unwrap();
        assert_eq!(lent.plan_project_path.as_deref(), Some("/fixture/checkout"));
        assert_eq!(lent.temp_roots, host.temp_roots);
        for absent in [None, Some(String::new())] {
            let mut paths = DeliveryPaths::new(&host, absent);
            let lent = DeliveryPaths::normalized(Some(&mut paths), &mut data, |_| Ok::<_, ()>(()))
                .unwrap()
                .unwrap();
            assert_eq!(lent.plan_project_path, None);
        }
    }

    #[test]
    fn the_host_reads_only_a_path_this_pass_derived() {
        let mut paths = DeliveryPaths::new(&caller(), None);
        let mut data = object(json!({"canonical_file_path": "/fixture/carried.md"}));
        let lent = DeliveryPaths::normalized(Some(&mut paths), &mut data, |data| {
            assert!(
                !data.contains_key(CANONICAL_FILE_PATH),
                "withheld from normalization"
            );
            data.insert(CANONICAL_FILE_PATH.into(), json!("/fixture/derived.md"));
            Ok::<_, ()>(())
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            lent.plan_canonical_file_path.as_deref(),
            Some("/fixture/derived.md")
        );
        assert_eq!(data[CANONICAL_FILE_PATH], json!("/fixture/derived.md"));
    }

    #[test]
    fn absent_derivation_leaves_the_host_path_absent_and_keeps_the_rule_view() {
        let mut paths = DeliveryPaths::new(&caller(), None);
        let mut data = object(json!({"canonical_file_path": "/fixture/carried.md"}));
        let lent = DeliveryPaths::normalized(Some(&mut paths), &mut data, |_| Ok::<_, ()>(()))
            .unwrap()
            .unwrap();
        assert_eq!(lent.plan_canonical_file_path, None);
        assert_eq!(data[CANONICAL_FILE_PATH], json!("/fixture/carried.md"));

        let mut data = object(json!({}));
        let lent = DeliveryPaths::normalized(Some(&mut paths), &mut data, |data| {
            data.insert(CANONICAL_FILE_PATH.into(), json!(7));
            Ok::<_, ()>(())
        })
        .unwrap()
        .unwrap();
        assert_eq!(lent.plan_canonical_file_path, None);
    }

    #[test]
    fn no_host_normalizes_the_data_unchanged() {
        let mut data = object(json!({"canonical_file_path": "/fixture/carried.md"}));
        let lent = DeliveryPaths::normalized(None, &mut data, |data| {
            assert!(data.contains_key(CANONICAL_FILE_PATH));
            Ok::<_, ()>(())
        })
        .unwrap();
        assert!(lent.is_none());
        assert_eq!(data[CANONICAL_FILE_PATH], json!("/fixture/carried.md"));
    }
}
