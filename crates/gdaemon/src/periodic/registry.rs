//! The periodic group table, native bindings and group statuses.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::family::ConfigEpoch;
use gobby_core::recovery_step::RecoverySlot;

use crate::lifecycle::ownership::{OwnerKey, OwnerSelection, OwnerSnapshot};

pub use gobby_core::periodic::{
    AttemptContext, NativeFuture, NativeOutcome, NativeStep, NativeStop,
};

/// Native steps that, once bound, carry their own error rule instead of the Python step's:
/// `(group, step, skip_rest_on_error, error_scope)`. Keys use the same constants that
/// [`super::natives::NATIVE_STEPS`] registers, so a rename fails to compile.
pub(crate) const OWN_SCOPES: &[(&str, &str, bool, &str)] = &[
    (
        super::agent_monitor::GROUP,
        super::run_recovery::RUN_RECOVERY_STEP,
        false,
        super::run_recovery::RUN_RECOVERY_SCOPE,
    ),
    #[cfg(unix)]
    (
        super::agent_monitor::GROUP,
        super::acknowledged_stale_sweep::STEP,
        false,
        super::acknowledged_stale_sweep::STEP,
    ),
];

/// A group's cadence when the driver times it itself: a native-only group, or the fallback
/// for an op group whose iteration ended with no Python result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cadence {
    pub first_run: Duration,
    pub next: Duration,
}

/// One segment of a group's static plan: a maximal run of Python steps, or one native step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentSpec {
    Python {
        steps: Vec<String>,
    },
    /// A native step. When it fails with `skip_rest_on_error`, the later steps of its
    /// `error_scope` are skipped in that iteration, as the legacy loop's try block did.
    Native {
        step: String,
        skip_rest_on_error: bool,
        error_scope: String,
    },
}

/// Who defines a group, and so how the driver starts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupOrigin {
    /// A row of the worker's loop inventory. It starts only from an agreeing
    /// `periodic.schedule` reply, whatever its bound natives.
    WorkerRow,
    /// A group a native owner declares. It starts for each attached generation once that
    /// generation's gate opens, its slots succeed and its owner's ready receipt holds; the
    /// generation's replacement stops and joins it before the successor starts.
    GenerationNative,
    /// A lease-owned native group (the test-schema sweep, native cron). It starts at lease
    /// entry and never takes part in schedule agreement.
    LeaseNative,
}

/// One group of the loop list: one Python loop iteration, as ordered segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSpec {
    pub group: String,
    pub origin: GroupOrigin,
    pub segments: Vec<SegmentSpec>,
    /// Slots that must be in this spawn's succeeded set on a hub.
    pub slots: Vec<RecoverySlot>,
    /// Slots that replace `slots` on a node, when the group names them.
    pub node_slots: Option<Vec<RecoverySlot>>,
    pub hub_only: bool,
    /// The whole-iteration budget across segments, when the group has one.
    pub iteration_timeout: Option<Duration>,
    pub cadence: Cadence,
}

impl GroupSpec {
    /// Resolves build eligibility and the first delay from the native admission's startup
    /// epoch. `None` means the group is disabled for this start.
    pub fn native_first_run(&self, epoch: &ConfigEpoch) -> Option<Duration> {
        let rule = super::steps::native_schedule_rule(&self.group);
        let enabled = rule
            .enabled_key
            .and_then(|key| epoch.active_values.get(key))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        if !enabled {
            return None;
        }
        let first_run = if rule.first_run_from_interval {
            rule.interval(epoch).unwrap_or(self.cadence.first_run)
        } else {
            rule.initial_delay_key
                .and_then(|key| epoch.active_values.get(key))
                .and_then(serde_json::Value::as_u64)
                .map(Duration::from_secs)
                .unwrap_or(self.cadence.first_run)
        };
        Some(first_run)
    }

    /// Resolves the group's fallback delay from the epoch captured for this native attempt.
    pub(crate) fn native_interval(&self, epoch: &ConfigEpoch) -> Duration {
        super::steps::native_schedule_rule(&self.group)
            .interval(epoch)
            .unwrap_or(self.cadence.next)
    }

    /// The `skip_rest_on_error` and `error_scope` of this group's native segment for `step`.
    pub(crate) fn native_error_rule(&self, step: &str) -> Option<(bool, &str)> {
        self.segments.iter().find_map(|segment| match segment {
            SegmentSpec::Native {
                step: name,
                skip_rest_on_error,
                error_scope,
            } if name == step => Some((*skip_rest_on_error, error_scope.as_str())),
            _ => None,
        })
    }

    fn has_native(&self, step: &str) -> bool {
        self.segments.iter().any(
            |segment| matches!(segment, SegmentSpec::Native { step: name, .. } if name == step),
        )
    }

    /// Whether a Python segment of this group holds `step`.
    fn holds_python(&self, step: &str) -> bool {
        self.segments.iter().any(|segment| {
            matches!(segment, SegmentSpec::Python { steps } if steps.iter().any(|name| name == step))
        })
    }

    /// Splits `step` out of its Python segment into a native segment at the same ordinal,
    /// keeping its Python siblings on either side. Returns false when no Python segment of
    /// this group names it.
    fn split_python(&mut self, step: &str) -> bool {
        let Some((index, at)) = self
            .segments
            .iter()
            .enumerate()
            .find_map(|(index, segment)| match segment {
                SegmentSpec::Python { steps } => steps
                    .iter()
                    .position(|name| name == step)
                    .map(|at| (index, at)),
                SegmentSpec::Native { .. } => None,
            })
        else {
            return false;
        };
        let SegmentSpec::Python { steps } = &mut self.segments[index] else {
            return false;
        };
        let mut before = std::mem::take(steps);
        let after = before.split_off(at + 1);
        before.pop();
        let (skip_rest_on_error, error_scope) = OWN_SCOPES
            .iter()
            .find(|(group, name, _, _)| *group == self.group && *name == step)
            .map_or_else(
                || super::steps::python_rule(&self.group, step),
                |&(_, _, skip, scope)| (skip, scope),
            );
        let mut parts = Vec::with_capacity(3);
        if !before.is_empty() {
            parts.push(SegmentSpec::Python { steps: before });
        }
        parts.push(SegmentSpec::Native {
            step: step.to_owned(),
            skip_rest_on_error,
            error_scope: error_scope.to_owned(),
        });
        if !after.is_empty() {
            parts.push(SegmentSpec::Python { steps: after });
        }
        self.segments.splice(index..=index, parts);
        true
    }
}

/// A native step that runs within a worker attempt through the exchange that owns that
/// generation. Only the daemon binds one.
pub trait WorkerStep: NativeStep {
    fn run_for_worker(&self, stop: NativeStop, worker: &dyn super::WorkerPort) -> NativeFuture;
}

/// A bound native step: a shared step, or a worker-aware daemon step.
#[derive(Clone)]
pub(crate) enum BoundStep {
    Shared(Arc<dyn NativeStep>),
    Worker(Arc<dyn WorkerStep>),
}

impl BoundStep {
    /// Runs one attempt's step: a worker step within a worker attempt uses that worker, and
    /// every other run receives the attempt's shared capture.
    pub(crate) fn run(
        &self,
        stop: NativeStop,
        context: Option<&AttemptContext>,
        worker: Option<&dyn super::WorkerPort>,
    ) -> NativeFuture {
        match (self, worker) {
            (Self::Worker(step), Some(worker)) => step.run_for_worker(stop, worker),
            (Self::Worker(step), None) => step.run_attempt(stop, context),
            (Self::Shared(step), _) => step.run_attempt(stop, context),
        }
    }
}

/// Why `bind_native` refused a binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindRefused {
    /// The driver has started; bindings are closed for the lease.
    Started,
    /// No group in the table has a native segment with this step.
    UnknownStep,
    AlreadyBound,
}

/// The last finished iteration of a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastResult {
    pub ok: bool,
    pub error: Option<String>,
    pub timed_out: bool,
    pub skipped_rest: bool,
    /// Counts reported by native steps in this iteration, keyed by step name.
    pub counts: BTreeMap<String, u64>,
}

/// A Python segment's start-skew bound: `started_received_at - dispatched_at - start_wait`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentSkew {
    pub segment: u32,
    pub bound: Duration,
}

/// The latest completed outcome for an attempted native step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepResult {
    pub elapsed: Duration,
    pub outcome: StepOutcome,
}

/// Fixed categories for native results exposed in status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    Succeeded,
    Failed,
    TimedOut,
}

/// One group's status for the current lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupStatus {
    pub group: String,
    pub enabled: bool,
    pub interval: Option<Duration>,
    pub last_result: Option<LastResult>,
    /// Number of completed iterations, including errors and timeouts.
    pub tick_count: u64,
    pub last_tick_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    /// The latest result per stable native step key. A scope skip leaves it intact.
    pub native_results: BTreeMap<String, StepResult>,
    /// `withheld:<slot>` or `withheld:not_built`.
    pub withheld: Option<String>,
    /// `refused:<reason>`.
    pub refused: Option<String>,
    pub held: Vec<String>,
    pub start_skew: Vec<SegmentSkew>,
}

impl GroupStatus {
    fn new(spec: &GroupSpec) -> Self {
        Self {
            group: spec.group.clone(),
            enabled: false,
            interval: Some(spec.cadence.next),
            last_result: None,
            tick_count: 0,
            last_tick_at: None,
            last_success_at: None,
            native_results: BTreeMap::new(),
            withheld: None,
            refused: None,
            held: Vec::new(),
            start_skew: Vec::new(),
        }
    }

    /// Records `bound` as `segment`'s latest start-skew bound.
    pub(crate) fn record_skew(&mut self, segment: u32, bound: Duration) {
        match self
            .start_skew
            .iter_mut()
            .find(|skew| skew.segment == segment)
        {
            Some(skew) => skew.bound = bound,
            None => {
                self.start_skew.push(SegmentSkew { segment, bound });
                self.start_skew.sort_by_key(|skew| skew.segment);
            }
        }
    }
}

/// Every group's status, and the native bindings refused after start.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Statuses {
    pub groups: Vec<GroupStatus>,
    pub refused_bindings: Vec<String>,
}

impl Statuses {
    /// The status of `group`, if the table has it.
    pub fn group(&self, group: &str) -> Option<&GroupStatus> {
        self.groups.iter().find(|status| status.group == group)
    }
}

/// Why a staged cohort stayed with the worker, recorded as `<group>:<reason>` in
/// [`Statuses::refused_bindings`]; it never carries a constructor's error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CohortRefusal {
    /// A wanted member is missing, ineligible or failed to construct.
    Incomplete,
    /// The registration itself is wrong.
    Invalid,
    /// The driver had started, so bindings were closed.
    Started,
}

impl CohortRefusal {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Incomplete => "cohort_incomplete",
            Self::Invalid => "cohort_invalid",
            Self::Started => "cohort_started",
        }
    }
}

struct RegistryState {
    /// The table's groups, in order. A binding may split a worker row's Python segment, but
    /// groups are never added or removed, so statuses stay index-aligned.
    groups: Vec<GroupSpec>,
    natives: BTreeMap<String, BoundStep>,
    started: bool,
    refused_bindings: Vec<String>,
    statuses: Vec<GroupStatus>,
    /// The attached generation whose op-group results may be recorded.
    generation: Option<u64>,
    /// Groups whose interval and failure retry resolve from each attempt's captured epoch.
    cadences: BTreeMap<String, CapturedCadence>,
    /// Groups whose owner must hold a ready receipt for the generation: a generation-native
    /// group, or a worker row whose bound cohort the receipt gates.
    readiness: BTreeMap<String, ReadyReceipt>,
    /// Each worker row's bound cohorts, in binding order.
    cohorts: BTreeMap<String, Vec<Vec<String>>>,
    /// The step whose entry declared a worker row's ready receipt. The receipt gates that
    /// step's cohort, or the step alone; a receipt with no recorded owner gates every cohort.
    ready_owners: BTreeMap<String, String>,
}

/// Whether a native owner holds its ready receipt for an admitted generation.
pub type ReadyReceipt = fn(u64) -> bool;

/// Resolves a group's interval and its declared failure retry from a captured epoch.
pub type CapturedCadence = fn(&ConfigEpoch) -> (Duration, Option<Duration>);

/// Captures the configuration epoch and UTC anchor that one native attempt shares.
pub type AttemptCapture = Arc<dyn Fn() -> AttemptContext + Send + Sync>;

/// The lease's group table with its native bindings and statuses.
pub struct Registry {
    state: Mutex<RegistryState>,
    capture: Option<AttemptCapture>,
    owners: OnceLock<Arc<OwnerSnapshot>>,
    report: OnceLock<super::owners::ReportInputs>,
}

impl Registry {
    pub fn new(groups: Vec<GroupSpec>) -> Self {
        let statuses = groups.iter().map(GroupStatus::new).collect();
        Self {
            state: Mutex::new(RegistryState {
                groups,
                natives: BTreeMap::new(),
                started: false,
                refused_bindings: Vec::new(),
                statuses,
                generation: None,
                cadences: BTreeMap::new(),
                readiness: BTreeMap::new(),
                cohorts: BTreeMap::new(),
                ready_owners: BTreeMap::new(),
            }),
            capture: None,
            owners: OnceLock::new(),
            report: OnceLock::new(),
        }
    }

    pub(crate) fn install_report(&self, inputs: super::owners::ReportInputs) {
        self.report.get_or_init(|| inputs);
    }

    pub(crate) fn periodic_health(&self) -> super::owners::Report {
        self.health_report(None).unwrap_or_default()
    }

    pub(super) fn warn_periodic_health(&self, generation: u64) {
        let Some(report) = self.health_report(Some(generation)) else {
            return;
        };
        if !report.withheld.is_empty() || !report.missing_owners.is_empty() {
            tracing::warn!(
                target: "gobby.periodic",
                generation,
                withheld = ?report.withheld,
                missing_owners = ?report.missing_owners,
                "periodic generation withheld work"
            );
        }
    }

    fn health_report(&self, attached: Option<u64>) -> Option<super::owners::Report> {
        use super::owners::{Reason, Report, missing_owners};

        let inputs = self.report.get()?;
        let state = self.state();
        let active = inputs.active();
        if attached.is_some() && (!active || attached != state.generation) {
            return None;
        }
        let applies = |spec: &GroupSpec| inputs.hub || !spec.hub_only;
        let pending = !active || state.generation.is_none();
        let mut report = Report::default();
        if inputs.no_worker {
            report.missing_owners = missing_owners(
                state.groups.iter().filter(|spec| applies(spec)),
                &inputs.missing_slots,
                |step| matches!(state.natives.get(step), Some(BoundStep::Shared(_))),
            );
        }
        for (spec, status) in state
            .groups
            .iter()
            .zip(&state.statuses)
            .filter(|(spec, _)| applies(spec))
        {
            let reason = if pending {
                Some(Reason::Fixed("withheld:not_ready"))
            } else {
                status
                    .withheld
                    .as_deref()
                    .map(|value| Reason::from_status(spec, value))
            };
            if let Some(reason) = reason {
                report.degraded |= inputs.no_worker && reason.is_fault();
                report
                    .withheld
                    .insert(spec.group.clone(), reason.public_name());
            }
        }
        Some(report)
    }

    pub(crate) fn install_owners(&self, owners: Arc<OwnerSnapshot>) {
        let installed = self.owners.get_or_init(|| Arc::clone(&owners));
        assert!(
            Arc::ptr_eq(installed, &owners),
            "periodic owners are already installed"
        );
    }

    pub(crate) fn owners(&self) -> Option<&OwnerSnapshot> {
        self.owners.get().map(Arc::as_ref)
    }

    pub(crate) fn mapped_steps(&self, spec: &GroupSpec) -> Vec<&'static str> {
        self.owners()
            .map(|owners| owners.mapped_periodic_steps(spec))
            .unwrap_or_default()
    }

    pub(crate) fn worker_keeps_step(&self, step: &str) -> bool {
        self.owners()
            .is_some_and(|owners| matches!(owners.periodic_selection(step), OwnerSelection::Python))
    }

    pub(crate) fn with_unsettled_owner_cohorts(
        &self,
        mut unsettled: BTreeSet<usize>,
    ) -> BTreeSet<usize> {
        let Some(owners) = self.owners() else {
            return unsettled;
        };
        if unsettled.is_empty() {
            return unsettled;
        }
        let specs = self.groups();
        let pending: BTreeSet<&str> = unsettled
            .iter()
            .filter_map(|&index| specs.get(index))
            .flat_map(|spec| self.mapped_steps(spec))
            .collect();
        unsettled.extend(specs.iter().enumerate().filter_map(|(index, spec)| {
            let linked =
                self.mapped_steps(spec).iter().any(|&step| {
                    owners.native_cohort(OwnerKey::PeriodicStep(step)).iter().any(|key| {
                    matches!(key, OwnerKey::PeriodicStep(step) if pending.contains(step))
                })
                });
            linked.then_some(index)
        }));
        unsettled
    }

    /// Captures one epoch and UTC anchor at the start of every native attempt.
    pub(crate) fn with_attempt_capture(
        mut self,
        capture: impl Fn() -> AttemptContext + Send + Sync + 'static,
    ) -> Self {
        self.capture = Some(Arc::new(capture));
        self
    }

    #[cfg(test)]
    pub(crate) fn with_captured_cadence(self, group: &str, resolve: CapturedCadence) -> Self {
        self.set_captured_cadence(group, resolve);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_ready(self, group: &str, predicate: ReadyReceipt) -> Self {
        self.set_ready(group, predicate);
        self
    }

    /// Declares `group`'s ready receipt with no owner step.
    #[cfg(test)]
    pub(crate) fn set_ready(&self, group: &str, predicate: ReadyReceipt) {
        self.state().readiness.insert(group.to_owned(), predicate);
    }

    /// Starts generation-native `group` only for a generation its owner reports ready, and
    /// records `step`'s entry as the owner of `group`'s ready receipt.
    pub(crate) fn set_step_ready(&self, group: &str, step: &str, predicate: ReadyReceipt) {
        let mut state = self.state();
        state.readiness.insert(group.to_owned(), predicate);
        state.ready_owners.insert(group.to_owned(), step.to_owned());
    }

    /// The ready receipt of `group`, if its owner declared one.
    pub(crate) fn ready(&self, group: &str) -> Option<ReadyReceipt> {
        self.state().readiness.get(group).copied()
    }

    /// Times `group` from each attempt's captured epoch instead of its fixed cadence.
    pub(crate) fn set_captured_cadence(&self, group: &str, resolve: CapturedCadence) {
        self.state().cadences.insert(group.to_owned(), resolve);
    }

    /// The epoch and UTC anchor for one attempt, when this lease captures them.
    pub(crate) fn capture_attempt(&self) -> Option<AttemptContext> {
        self.capture.as_ref().map(|capture| capture())
    }

    /// The captured cadence of `group`, if its owner declared one.
    pub(crate) fn captured_cadence(&self, group: &str) -> Option<CapturedCadence> {
        self.state().cadences.get(group).copied()
    }

    fn state(&self) -> MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A snapshot of the table's groups, in order.
    pub fn groups(&self) -> Vec<GroupSpec> {
        self.state().groups.clone()
    }

    /// Binds `native` to the native segment named `step`, or to the Python step `step` of a
    /// worker row, which then becomes a native segment at its ordinal. Refused once the
    /// driver has started, and the refusal is recorded in [`Registry::statuses`].
    pub fn bind_native(&self, step: &str, native: Arc<dyn NativeStep>) -> Result<(), BindRefused> {
        self.bind_step(step, BoundStep::Shared(native))
    }

    /// Binds a worker-aware daemon step the way [`Registry::bind_native`] binds a shared one.
    pub(crate) fn bind_worker_native(
        &self,
        step: &str,
        native: Arc<dyn WorkerStep>,
    ) -> Result<(), BindRefused> {
        self.bind_step(step, BoundStep::Worker(native))
    }

    /// Binds `native` to `step` of `group`, the row its owner declares, and adds the row when
    /// the table lacks that group. A refused binding adds no row.
    pub(crate) fn bind_generation(
        &self,
        group: GroupSpec,
        step: &str,
        native: Arc<dyn NativeStep>,
    ) -> Result<(), BindRefused> {
        let mut state = self.state();
        if !state.started
            && group.has_native(step)
            && !state.natives.contains_key(step)
            && !state.groups.iter().any(|row| row.group == group.group)
        {
            state.statuses.push(GroupStatus::new(&group));
            state.groups.push(group);
        }
        Self::bind_in(&mut state, step, BoundStep::Shared(native))
    }

    fn bind_step(&self, step: &str, native: BoundStep) -> Result<(), BindRefused> {
        Self::bind_in(&mut self.state(), step, native)
    }

    fn bind_in(
        state: &mut RegistryState,
        step: &str,
        native: BoundStep,
    ) -> Result<(), BindRefused> {
        if state.started {
            state.refused_bindings.push(step.to_owned());
            return Err(BindRefused::Started);
        }
        if !state.groups.iter().any(|group| group.has_native(step))
            && !state
                .groups
                .iter_mut()
                .any(|group| group.origin == GroupOrigin::WorkerRow && group.split_python(step))
        {
            return Err(BindRefused::UnknownStep);
        }
        if state.natives.contains_key(step) {
            return Err(BindRefused::AlreadyBound);
        }
        state.natives.insert(step.to_owned(), native);
        Ok(())
    }

    /// Binds every member of one staged cohort in row `group` under one lock, or none of
    /// them: each member must be an unbound step of that row and the driver must not have
    /// started. A refusal records the cohort's fixed reason in [`Registry::statuses`].
    pub(crate) fn bind_cohort(
        &self,
        group: &str,
        members: Vec<(&str, Arc<dyn NativeStep>)>,
    ) -> bool {
        let mut guard = self.state();
        let state = &mut *guard;
        let refusal = if state.started {
            Some(CohortRefusal::Started)
        } else if let Some(row) = state.groups.iter().find(|spec| spec.group == group)
            && members.iter().all(|(step, _)| {
                !state.natives.contains_key(*step)
                    && (row.has_native(step)
                        || (row.origin == GroupOrigin::WorkerRow && row.holds_python(step)))
            })
        {
            None
        } else {
            Some(CohortRefusal::Invalid)
        };
        if let Some(refusal) = refusal {
            state
                .refused_bindings
                .push(format!("{group}:{}", refusal.as_str()));
            return false;
        }
        if let Some(row) = state.groups.iter_mut().find(|spec| spec.group == group) {
            for (step, _) in &members {
                if !row.has_native(step) {
                    // The preflight proved this row's Python segment holds `step`.
                    let _ = row.split_python(step);
                }
            }
            if row.origin == GroupOrigin::WorkerRow {
                state
                    .cohorts
                    .entry(group.to_owned())
                    .or_default()
                    .push(members.iter().map(|(step, _)| (*step).to_owned()).collect());
            }
        }
        for (step, native) in members {
            state
                .natives
                .insert(step.to_owned(), BoundStep::Shared(native));
        }
        true
    }

    /// Records that the cohort of row `group` stays with the worker, for `reason`.
    pub(crate) fn refuse_cohort(&self, group: &str, reason: CohortRefusal) {
        self.state()
            .refused_bindings
            .push(format!("{group}:{}", reason.as_str()));
    }

    /// Records that the independent step `step` stays with the worker, in the same bare-key
    /// form a binding refused after start records.
    pub(crate) fn refuse_step(&self, step: &str) {
        self.state().refused_bindings.push(step.to_owned());
    }

    pub fn statuses(&self) -> Statuses {
        let state = self.state();
        Statuses {
            groups: state.statuses.clone(),
            refused_bindings: state.refused_bindings.clone(),
        }
    }

    /// Closes native bindings for the lease.
    pub(crate) fn close_bindings(&self) {
        self.state().started = true;
    }

    /// The native bound to `step`.
    pub(crate) fn native(&self, step: &str) -> Option<BoundStep> {
        self.state().natives.get(step).cloned()
    }

    /// The bound native steps, in table order.
    pub(crate) fn bound_natives(&self) -> Vec<String> {
        let state = self.state();
        let mut bound: Vec<String> = Vec::new();
        for group in &state.groups {
            for segment in &group.segments {
                if let SegmentSpec::Native { step, .. } = segment
                    && state.natives.contains_key(step)
                    && !bound.contains(step)
                {
                    bound.push(step.clone());
                }
            }
        }
        bound
    }

    /// The bound natives advertised to `generation`'s worker. On a worker row whose ready
    /// receipt refuses the generation, the receipt owner's cohort, or the owner alone, stays
    /// with Python for that generation.
    pub(crate) fn advertised_natives(&self, generation: u64) -> Vec<String> {
        let gated: Vec<(ReadyReceipt, Vec<String>)> = {
            let state = self.state();
            state
                .groups
                .iter()
                .filter(|row| row.origin == GroupOrigin::WorkerRow)
                .filter_map(|row| {
                    let ready = *state.readiness.get(&row.group)?;
                    let cohorts = state.cohorts.get(&row.group).map(Vec::as_slice);
                    let cohorts = cohorts.unwrap_or_default();
                    let steps = match state.ready_owners.get(&row.group) {
                        Some(owner) => cohorts
                            .iter()
                            .find(|members| members.contains(owner))
                            .cloned()
                            .unwrap_or_else(|| vec![owner.clone()]),
                        None => cohorts.concat(),
                    };
                    Some((ready, steps))
                })
                .collect()
        };
        let unready: Vec<String> = gated
            .into_iter()
            .filter(|(ready, _)| !ready(generation))
            .flat_map(|(_, steps)| steps)
            .collect();
        let mut bound = self.bound_natives();
        bound.retain(|step| !unready.contains(step));
        bound
    }

    /// Sets the generation whose results are recorded, and clears the admission state of every
    /// group that belongs to a generation: op groups and generation-native groups.
    pub(crate) fn set_generation(&self, generation: Option<u64>) {
        let mut guard = self.state();
        let state = &mut *guard;
        state.generation = generation;
        for (spec, status) in state.groups.iter().zip(state.statuses.iter_mut()) {
            // Mapped lease-native rows admit and retire with the worker generation.
            if spec.origin != GroupOrigin::LeaseNative || !self.mapped_steps(spec).is_empty() {
                status.enabled = false;
                status.withheld = None;
                status.refused = None;
                status.held.clear();
            }
        }
    }

    /// The attached generation whose op-group results are recorded.
    #[cfg(test)]
    pub(crate) fn generation(&self) -> Option<u64> {
        self.state().generation
    }

    /// Shows the runs each recovery slot held on every op group gated on that slot, until the
    /// generation changes.
    pub(crate) fn show_held(&self, held: &BTreeMap<RecoverySlot, Vec<String>>) {
        let mut guard = self.state();
        let state = &mut *guard;
        for (spec, status) in state.groups.iter().zip(state.statuses.iter_mut()) {
            if spec.origin != GroupOrigin::WorkerRow && status.enabled {
                continue;
            }
            let gates: BTreeSet<&RecoverySlot> = spec
                .slots
                .iter()
                .chain(spec.node_slots.iter().flatten())
                .collect();
            status.held = gates
                .into_iter()
                .filter_map(|slot| held.get(slot))
                .flatten()
                .cloned()
                .collect();
        }
    }

    /// Edits group `index`'s status. With `generation`, the edit applies only while that
    /// generation is attached, so a detached generation's late result is dropped.
    pub(crate) fn update(
        &self,
        index: usize,
        generation: Option<u64>,
        edit: impl FnOnce(&mut GroupStatus),
    ) {
        let mut state = self.state();
        if generation.is_some() && state.generation != generation {
            return;
        }
        if let Some(status) = state.statuses.get_mut(index) {
            edit(status);
        }
    }
}
