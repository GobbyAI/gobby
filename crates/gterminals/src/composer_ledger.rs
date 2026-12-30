//! Dormant, daemon-side composer state.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::write::{Kind, Origin, Step};

#[cfg(unix)]
mod guards;
#[path = "composer_ledger/host_receipts.rs"]
mod host_receipts;
mod input;
mod persistence;
#[cfg(unix)]
pub mod saver;
#[cfg(unix)]
pub(crate) use guards::WriteGuard;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockReason {
    Gap,
    Interrupt,
    ProviderLimit,
    Untracked,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ComposerRead {
    Blocked(BlockReason),
    Draft {
        cursor_only: bool,
    },
    Held {
        text: Option<String>,
        unsubmitted: bool,
    },
    Empty,
}

/// The parts of a held composer that a receipted clear key cannot change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldLineage {
    epoch: String,
    clean: u64,
    human: u64,
    typed: u64,
    blocked: u64,
    flagged: u64,
    unflagged: u64,
    dialog: u64,
    wait_clean: Option<bool>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputEffect {
    Control,
    Cursor,
    Edit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Edit {
    Insert(u32),
    EraseLeft(u32),
    Submit,
}

/// Distinguishes older events from a host that could not locate the edit.
#[derive(Clone, Copy, Debug)]
pub enum EditSummary<'a> {
    Absent,
    Unknown,
    Known(&'a [Edit]),
}

pub enum HostEvent<'a> {
    Control,
    Input {
        terminal_id: &'a str,
        effect: InputEffect,
        interrupt: bool,
        submit: Option<bool>,
        edits: EditSummary<'a>,
    },
    ControlWrite {
        terminal_id: &'a str,
        connection_id: &'a str,
    },
    Exited {
        terminal_id: &'a str,
    },
}

pub struct HostResume<'a> {
    pub epoch: &'a str,
    pub seq: u64,
    pub since: Option<u64>,
    pub gap: bool,
    pub composer_floor: Option<u64>,
    pub composer_gap: Option<&'a [&'a str]>,
}

pub struct WriteReceipt {
    ledger: Uuid,
    terminal_id: String,
    expected: Entry,
    human_seq: u64,
    edit_count: Option<u32>,
}

#[derive(Default)]
pub struct ComposerLedger {
    receipt_scope: Option<Uuid>,
    seq: u64,
    host: Option<(String, u64)>,
    subscription: Subscription,
    terminals: BTreeMap<String, Entry>,
    verified_writes: BTreeMap<String, host_receipts::PendingWrite>,
    #[cfg(unix)]
    guards: guards::WriteGuards,
    unreadable_snapshot: bool,
    #[cfg(unix)]
    delivery_owner: Option<Arc<AtomicBool>>,
}

#[derive(Clone, Default, Deserialize, PartialEq, Serialize)]
struct Entry {
    clean_seq: u64,
    #[serde(default)]
    human_seq: u64,
    #[serde(default)]
    input_revision: u64,
    #[serde(default)]
    typed_seq: u64,
    #[serde(rename = "unsafe")]
    blocked: Option<BlockReason>,
    #[serde(default)]
    unsafe_seq: u64,
    #[serde(default)]
    flagged_seq: u64,
    #[serde(default)]
    unflagged_seq: u64,
    #[serde(default)]
    pending_seq: u64,
    pending_text: Option<String>,
    wait_clean: Option<bool>,
    #[serde(default)]
    dialog_seq: u64,
    #[serde(default)]
    dialog_interrupt: bool,
    interrupt_prior_human_seq: Option<u64>,
    interrupt_at: Option<f64>,
    flagged_at: Option<f64>,
    daemon_enter_at: Option<f64>,
    #[serde(skip)]
    edit_count: Option<u32>,
    #[serde(skip)]
    edit_anchor: u64,
    #[serde(skip)]
    edit_source: Option<EditSource>,
}

#[derive(Clone, Copy, PartialEq)]
enum EditSource {
    Host,
    Operator,
}

#[derive(Default)]
enum Subscription {
    #[default]
    Live,
    Awaiting,
    Replaying(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitOutcome {
    Resumed,
    Abandoned,
    Ambiguous,
}

impl ComposerLedger {
    /// The previous state could not be recovered. Host events cannot prove it clean.
    pub fn unreadable() -> Self {
        Self {
            unreadable_snapshot: true,
            subscription: Subscription::Awaiting,
            ..Self::default()
        }
    }

    /// Inspect recorded content. Write admission uses `read_for_delivery`.
    pub fn read(&self, terminal_id: &str) -> ComposerRead {
        if self.unreadable_snapshot {
            return ComposerRead::Blocked(BlockReason::Gap);
        }
        self.terminals
            .get(terminal_id)
            .map_or(ComposerRead::Blocked(BlockReason::Untracked), Entry::read)
    }

    /// Read for delivery, withholding proof when the ledger cannot admit writes.
    pub fn read_for_delivery(&self, terminal_id: &str) -> ComposerRead {
        if self.delivery_ready() {
            self.read(terminal_id)
        } else {
            ComposerRead::Blocked(BlockReason::Gap)
        }
    }

    /// Read a known composer without mistaking a ledger-wide gap for a pane's gap.
    pub fn tracked_read_for_delivery(&self, terminal_id: &str) -> Option<ComposerRead> {
        if !self.delivery_ready() {
            return None;
        }
        self.terminals.get(terminal_id).map(Entry::read)
    }

    fn delivery_ready(&self) -> bool {
        #[cfg(unix)]
        if self
            .delivery_owner
            .as_ref()
            .is_some_and(|open| !open.load(Ordering::Acquire))
        {
            return false;
        }
        !self.unreadable_snapshot && matches!(self.subscription, Subscription::Live)
    }

    /// Comparable only within the same host epoch and continuously tracked pane.
    pub fn input_revision(&self, terminal_id: &str, epoch: &str) -> Option<u64> {
        if !self.delivery_ready() || self.host_cursor()?.0 != epoch {
            return None;
        }
        let revision = self.terminals.get(terminal_id)?.input_revision;
        (revision != 0).then_some(revision)
    }

    /// Compare this before each clear step and settlement. Daemon erase steps
    /// intentionally invalidate pending text without freeing the original hold.
    pub fn held_lineage(&self, terminal_id: &str) -> Option<HeldLineage> {
        if !matches!(
            self.read_for_delivery(terminal_id),
            ComposerRead::Held { .. }
        ) {
            return None;
        }
        let (epoch, _) = self.host_cursor()?;
        let entry = self.terminals.get(terminal_id)?;
        Some(HeldLineage {
            epoch: epoch.into(),
            clean: entry.clean_seq,
            human: entry.human_seq,
            typed: entry.typed_seq,
            blocked: entry.unsafe_seq,
            flagged: entry.flagged_seq,
            unflagged: entry.unflagged_seq,
            dialog: entry.dialog_seq,
            wait_clean: entry.wait_clean,
        })
    }

    pub fn await_subscription(&mut self) {
        self.subscription = Subscription::Awaiting;
        self.verified_writes.clear();
    }

    pub fn host_cursor(&self) -> Option<(&str, u64)> {
        self.host
            .as_ref()
            .map(|(epoch, seq)| (epoch.as_str(), *seq))
    }

    pub fn record_spawn(&mut self, terminal_id: &str, epoch: &str) {
        if !epoch.is_empty() && self.host_cursor().is_none_or(|(prior, _)| prior != epoch) {
            self.terminals.clear();
            self.host = Some((epoch.into(), 0));
            self.subscription = Subscription::Live;
            #[cfg(unix)]
            {
                self.guards.retain_epoch(epoch);
                if self.delivery_owner.is_some() {
                    self.await_subscription();
                }
            }
        }
        self.reset_entry(terminal_id);
    }

    pub fn observe_host_event(
        &mut self,
        epoch: &str,
        seq: u64,
        event: HostEvent<'_>,
        writer_connection: Option<&str>,
        received_at: f64,
    ) {
        if self
            .host_cursor()
            .is_some_and(|(prior, seen)| prior != epoch || seq <= seen)
        {
            return;
        }
        let restoring = !matches!(self.subscription, Subscription::Live);
        if let Subscription::Replaying(until) = self.subscription {
            if self
                .host_cursor()
                .is_some_and(|(_, seen)| seen.checked_add(1) != Some(seq))
            {
                self.mark_gap(None);
            }
            if seq >= until {
                self.subscription = Subscription::Live;
            }
        }
        self.host = Some((epoch.into(), seq));
        match event {
            HostEvent::Control => {}
            HostEvent::ControlWrite {
                terminal_id,
                connection_id,
            } => {
                if restoring || writer_connection != Some(connection_id) {
                    self.mark_gap(Some(&[terminal_id]));
                }
                #[cfg(unix)]
                self.guards.observe(epoch, terminal_id, connection_id);
            }
            HostEvent::Exited { terminal_id } => {
                self.terminals.remove(terminal_id);
                #[cfg(unix)]
                self.guards.forget_terminal(terminal_id);
            }
            HostEvent::Input {
                terminal_id,
                effect,
                interrupt,
                submit,
                edits,
            } => {
                if !interrupt && submit != Some(true) && effect == InputEffect::Control {
                    return;
                }
                if let Some(entry) = self.terminals.get_mut(terminal_id) {
                    entry.human(
                        &mut self.seq,
                        HumanInput {
                            effect,
                            submit,
                            interrupt,
                            edits,
                            source: EditSource::Host,
                            received_at,
                        },
                    );
                }
            }
        }
    }

    pub fn resume_host(&mut self, resume: HostResume<'_>) {
        let HostResume {
            epoch,
            seq,
            since,
            gap,
            composer_floor,
            composer_gap,
        } = resume;
        match self.host_cursor() {
            Some((prior, _)) if prior != epoch => {
                self.terminals.clear();
                #[cfg(unix)]
                self.guards.retain_epoch(epoch);
            }
            Some((_, seen)) if seq >= seen && gap => {
                let complete = since == Some(seen)
                    && seq > seen
                    && composer_floor.is_some_and(|floor| floor <= seen);
                self.mark_gap(if complete { composer_gap } else { None });
            }
            Some((_, seen))
                if seq == seen || (seq > seen && since.is_some_and(|start| start <= seen)) =>
            {
                if composer_floor.is_none_or(|floor| floor > seen) {
                    self.mark_gap(None);
                }
                self.subscription = if seq > seen {
                    Subscription::Replaying(seq)
                } else {
                    Subscription::Live
                };
                return;
            }
            _ => self.mark_gap(None),
        }
        self.host = Some((epoch.into(), seq));
        self.subscription = Subscription::Live;
    }

    pub fn observe_write(
        &mut self,
        terminal_id: &str,
        origin: Origin,
        step: &Step,
        confirmed: bool,
        received_at: f64,
    ) -> Option<WriteReceipt> {
        let entry = self.terminals.get_mut(terminal_id)?;
        if !matches!(origin, Origin::Operator | Origin::Attention) {
            entry.daemon_write(next(&mut self.seq), step, received_at);
            return None;
        }
        let observed = input::operator(step, received_at);
        let event = HumanInput {
            edits: observed
                .edits
                .as_deref()
                .map_or(EditSummary::Unknown, EditSummary::Known),
            ..observed.activity
        };
        if event.effect == InputEffect::Control && !event.interrupt && event.submit != Some(true) {
            return None;
        }
        entry.human(&mut self.seq, event);
        if confirmed {
            return None;
        }
        let human_seq = entry.human_seq;
        let edit_count = entry.edit_count.take();
        entry.human_seq = next(&mut self.seq);
        Some(WriteReceipt {
            ledger: *self.receipt_scope.get_or_insert_with(Uuid::new_v4),
            terminal_id: terminal_id.into(),
            expected: entry.clone(),
            human_seq,
            edit_count,
        })
    }

    pub fn confirm_write(&mut self, receipt: WriteReceipt) {
        if self.receipt_scope != Some(receipt.ledger) {
            return;
        }
        if let Some(entry) = self.terminals.get_mut(&receipt.terminal_id)
            && *entry == receipt.expected
        {
            entry.human_seq = receipt.human_seq;
            entry.edit_count = receipt.edit_count;
            next(&mut self.seq);
        }
    }

    pub fn block(&mut self, terminal_id: &str, reason: BlockReason) {
        if let Some(entry) = self.terminals.get_mut(terminal_id) {
            entry.block(reason, next(&mut self.seq));
        }
    }

    pub fn record_submit(&mut self, terminal_id: &str, adopt: bool) {
        if adopt && !self.terminals.contains_key(terminal_id) {
            self.reset_entry(terminal_id);
        }
        if let Some(entry) = self.terminals.get_mut(terminal_id) {
            #[cfg(unix)]
            self.guards
                .retire_after_proof(terminal_id, || entry.consume_submit(&mut self.seq));
            #[cfg(not(unix))]
            entry.consume_submit(&mut self.seq);
        }
    }

    /// Settle only the observed Enter covered by a delayed submit receipt.
    pub fn record_late_submit(&mut self, terminal_id: &str, submitted_at: f64) {
        let Some(entry) = self.terminals.get_mut(terminal_id) else {
            return;
        };
        if entry.flagged_seq <= entry.clean_seq || !submitted_at.is_finite() {
            return;
        }
        let entered_at = if entry.human_seq == entry.flagged_seq {
            entry.flagged_at
        } else {
            entry.daemon_enter_at
        };
        if entered_at.is_some_and(|at| at <= submitted_at) {
            entry.clean_seq = entry.flagged_seq;
            next(&mut self.seq);
        }
    }

    /// Whether a tracked terminal has observed a submit after its clean point.
    pub fn has_pending_submit(&self, terminal_id: &str) -> Option<bool> {
        let entry = self.terminals.get(terminal_id)?;
        Some(entry.flagged_seq.max(entry.unflagged_seq) > entry.clean_seq)
    }

    pub fn record_queued_submit(&mut self, terminal_id: &str, consumed_at: f64) {
        let Some(entry) = self.terminals.get_mut(terminal_id) else {
            return;
        };
        match entry.active_block() {
            None => entry.clean_seq = entry.clean_seq.max(entry.flagged_seq),
            Some(BlockReason::Interrupt) => {
                let Some(prior) = entry.interrupt_prior_human_seq else {
                    return;
                };
                if !entry.interrupt_at.is_some_and(|at| at < consumed_at) {
                    return;
                }
                if entry.flagged_seq <= entry.unsafe_seq {
                    entry.clean_seq = entry.clean_seq.max(entry.flagged_seq);
                }
                if entry.human_seq == entry.unsafe_seq {
                    entry.human_seq = prior;
                }
                entry.blocked = None;
                entry.interrupt_prior_human_seq = None;
            }
            Some(_) => return,
        }
        next(&mut self.seq);
    }

    pub fn unconsumed_submit_at(&self, terminal_id: &str) -> Option<f64> {
        self.terminals.get(terminal_id)?.unconsumed_submit_at()
    }

    /// A human Enter later than any gap, observed on a currently tracked host feed.
    pub fn human_enter_for_delivery(&self, terminal_id: &str, submitted_at: f64) -> Option<f64> {
        if !self.delivery_ready() {
            return None;
        }
        let entry = self.terminals.get(terminal_id)?;
        (entry.flagged_seq > entry.clean_seq.max(entry.unsafe_seq)
            && entry.daemon_enter_at.is_none())
        .then_some(entry.flagged_at?)
        .filter(|at| *at <= submitted_at)
    }

    /// Settle this proved Enter without clearing any draft entered after it.
    pub fn settle_human_enter_for_delivery(&mut self, terminal_id: &str, submitted_at: f64) {
        if self
            .human_enter_for_delivery(terminal_id, submitted_at)
            .is_some()
            && let Some(entry) = self.terminals.get_mut(terminal_id)
        {
            entry.clean_seq = entry.flagged_seq;
            next(&mut self.seq);
        }
    }

    /// Capture a pending human submit's identity before reading its transcript.
    pub fn pending_human_submits(&self) -> Vec<(String, u64, f64)> {
        if !self.delivery_ready() {
            return Vec::new();
        }
        self.terminals
            .iter()
            .filter_map(|(id, entry)| {
                Some((id.clone(), entry.flagged_seq, entry.unconsumed_submit_at()?))
            })
            .collect()
    }

    /// Apply transcript evidence only if the captured human submit is still current.
    pub fn settle_local_command(
        &mut self,
        terminal_id: &str,
        epoch: &str,
        submit_seq: u64,
        submitted_at: f64,
        row_at: f64,
    ) {
        if self.delivery_ready()
            && self
                .host_cursor()
                .is_some_and(|(current, _)| current == epoch)
            && self.terminals.get(terminal_id).is_some_and(|entry| {
                entry.flagged_seq == submit_seq
                    && entry.unconsumed_submit_at() == Some(submitted_at)
            })
        {
            self.record_local_command(terminal_id, row_at);
        }
    }

    pub fn record_local_command(&mut self, terminal_id: &str, row_at: f64) {
        if let Some(entry) = self.terminals.get_mut(terminal_id)
            && entry.unconsumed_submit_at().is_some_and(|at| row_at >= at)
        {
            entry.clean_seq = entry.flagged_seq;
            next(&mut self.seq);
        }
    }

    pub fn release(&mut self, terminal_id: &str) {
        #[cfg(unix)]
        self.guards.retire_after_proof(terminal_id, || true);
        self.reset_entry(terminal_id);
    }

    fn reset_entry(&mut self, terminal_id: &str) {
        let seq = next(&mut self.seq);
        self.terminals.insert(
            terminal_id.into(),
            Entry {
                clean_seq: seq,
                input_revision: seq,
                ..Entry::default()
            },
        );
    }

    pub fn record_drain(&mut self, terminal_id: &str) {
        if let Some(entry) = self.terminals.get_mut(terminal_id) {
            entry.pending_seq = 0;
            entry.pending_text = None;
        }
    }

    pub fn record_command_consumed(&mut self, terminal_id: &str, command: &str) {
        if let Some(entry) = self.terminals.get_mut(terminal_id)
            && entry.pending_seq > entry.clean_seq
            && entry
                .pending_text
                .as_deref()
                .is_some_and(|text| text.trim_end_matches(['\r', '\n']) == command)
        {
            entry.clean_seq = entry.pending_seq;
            next(&mut self.seq);
        }
    }

    pub fn open_wait(&mut self, terminal_id: &str) {
        if let Some(entry) = self.terminals.get_mut(terminal_id) {
            entry.wait_clean = Some(matches!(
                entry.read(),
                ComposerRead::Empty | ComposerRead::Held { .. }
            ));
            entry.dialog_seq = 0;
            entry.dialog_interrupt = false;
        }
    }

    pub fn close_wait(&mut self, terminal_id: &str, outcome: WaitOutcome) {
        if let Some(entry) = self.terminals.get_mut(terminal_id) {
            entry.close_wait(outcome);
        }
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        persistence::load(path)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        persistence::save(self, path)
    }

    fn mark_gap(&mut self, changed: Option<&[&str]>) {
        let seq = next(&mut self.seq);
        if let Some(ids) = changed {
            for id in ids {
                if let Some(entry) = self.terminals.get_mut(*id) {
                    entry.input_revision = seq;
                    entry.block(BlockReason::Gap, seq);
                }
            }
        } else {
            for entry in self.terminals.values_mut() {
                entry.input_revision = seq;
                entry.block(BlockReason::Gap, seq);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct HumanInput<'a> {
    effect: InputEffect,
    submit: Option<bool>,
    interrupt: bool,
    edits: EditSummary<'a>,
    source: EditSource,
    received_at: f64,
}

impl Entry {
    fn consume_submit(&mut self, sequence: &mut u64) -> bool {
        self.close_wait(WaitOutcome::Resumed);
        let prior_clean = self.clean_seq;
        let seq = next(sequence);
        if self.unflagged_seq > self.clean_seq {
            self.clean_seq = seq;
        } else {
            self.clean_seq = self.clean_seq.max(self.flagged_seq);
        }
        self.clean_seq > prior_clean && matches!(self.read(), ComposerRead::Empty)
    }

    fn active_block(&self) -> Option<BlockReason> {
        self.blocked.filter(|_| self.unsafe_seq > self.clean_seq)
    }

    fn read(&self) -> ComposerRead {
        if let Some(reason) = self.active_block() {
            return ComposerRead::Blocked(reason);
        }
        if self.human_seq > self.clean_seq {
            return ComposerRead::Draft {
                cursor_only: self.typed_seq <= self.clean_seq && self.pending_seq <= self.clean_seq,
            };
        }
        if self.pending_seq > self.clean_seq {
            return ComposerRead::Held {
                text: self.pending_text.clone(),
                unsubmitted: self.pending_text.is_some() && self.pending_seq > self.flagged_seq,
            };
        }
        ComposerRead::Empty
    }

    fn block(&mut self, reason: BlockReason, seq: u64) {
        self.blocked = Some(reason);
        self.unsafe_seq = seq;
        self.edit_count = None;
    }

    fn unconsumed_submit_at(&self) -> Option<f64> {
        if self.flagged_seq > self.clean_seq
            && self.human_seq == self.flagged_seq
            && self.active_block().is_none()
        {
            return self.flagged_at;
        }
        None
    }

    fn close_wait(&mut self, outcome: WaitOutcome) {
        if self.wait_clean.take().is_none() {
            return;
        }
        if self.dialog_seq != 0 && outcome != WaitOutcome::Resumed {
            self.human_seq = self.human_seq.max(self.dialog_seq);
            if self.dialog_interrupt {
                self.block(BlockReason::Interrupt, self.dialog_seq);
            }
        }
        self.dialog_seq = 0;
        self.dialog_interrupt = false;
    }

    fn daemon_write(&mut self, seq: u64, step: &Step, received_at: f64) {
        self.edit_count = None;
        if step.kind == Kind::Key {
            match step.payload.as_str() {
                "enter" => self.daemon_enter(seq, received_at),
                "ctrl_u" | "ctrl_k" | "backspace" | "delete" => {
                    if self.pending_seq > self.clean_seq {
                        self.pending_text = None;
                    }
                }
                _ => {
                    self.pending_seq = seq;
                    self.pending_text = None;
                }
            }
            return;
        }
        let pending = if self.pending_seq > self.clean_seq {
            self.pending_text.take()
        } else {
            Some(String::new())
        };
        self.pending_seq = seq;
        self.pending_text = pending
            .filter(|_| step.kind != Kind::Input)
            .map(|mut text| {
                text.push_str(&step.payload);
                text
            });
        if step.submit || (step.kind == Kind::Input && step.payload.contains('\r')) {
            self.daemon_enter(seq, received_at);
        }
    }

    fn daemon_enter(&mut self, seq: u64, received_at: f64) {
        self.flagged_seq = seq;
        self.daemon_enter_at = received_at.is_finite().then_some(received_at);
    }

    fn human(&mut self, seq: &mut u64, event: HumanInput<'_>) {
        if self.active_block().is_none()
            && self.human_seq <= self.clean_seq
            && self.pending_seq <= self.clean_seq
        {
            self.edit_count = Some(0);
            self.edit_anchor = self.clean_seq;
        } else if self.edit_source != Some(event.source) {
            // Different receipt paths cannot cancel one another's edits.
            self.edit_count = None;
        }
        self.edit_source = Some(event.source);
        if let EditSummary::Known(edits) = event.edits
            && !event.interrupt
            && self.wait_clean != Some(true)
        {
            for edit in edits {
                let submit = *edit == Edit::Submit;
                self.activity(
                    next(seq),
                    HumanInput {
                        effect: if matches!(edit, Edit::Insert(_)) {
                            InputEffect::Edit
                        } else {
                            InputEffect::Cursor
                        },
                        submit: Some(submit),
                        ..event
                    },
                );
                self.edit_count = match edit {
                    Edit::Submit => {
                        self.edit_anchor = self.flagged_seq;
                        self.unflagged_seq = 0;
                        Some(0)
                    }
                    Edit::Insert(count) => {
                        self.edit_count.and_then(|prior| prior.checked_add(*count))
                    }
                    Edit::EraseLeft(count) => {
                        self.edit_count.map(|prior| prior.saturating_sub(*count))
                    }
                };
                if self.edit_count == Some(0) {
                    self.human_seq = self.edit_anchor;
                }
            }
        } else {
            self.edit_count = None;
            self.activity(next(seq), event);
            if !matches!(event.edits, EditSummary::Absent)
                && event.submit == Some(true)
                && self.wait_clean != Some(true)
            {
                // An unlocated Enter cannot establish whether text followed it.
                self.activity(
                    next(seq),
                    HumanInput {
                        effect: InputEffect::Edit,
                        submit: Some(false),
                        ..event
                    },
                );
            }
        }
    }

    fn activity(&mut self, seq: u64, event: HumanInput<'_>) {
        self.input_revision = seq;
        if event.effect == InputEffect::Edit {
            self.typed_seq = seq;
        }
        if self.wait_clean == Some(true) {
            self.dialog_seq = seq;
            self.dialog_interrupt |= event.interrupt;
            return;
        }
        if event.interrupt && matches!(self.blocked, None | Some(BlockReason::Interrupt)) {
            if self.blocked != Some(BlockReason::Interrupt) || self.human_seq != self.unsafe_seq {
                self.interrupt_prior_human_seq = Some(self.human_seq);
            }
            self.block(BlockReason::Interrupt, seq);
            self.interrupt_at = event.received_at.is_finite().then_some(event.received_at);
        }
        self.human_seq = seq;
        match event.submit {
            None => self.unflagged_seq = seq,
            Some(true) => {
                self.flagged_seq = seq;
                self.flagged_at = event.received_at.is_finite().then_some(event.received_at);
                self.daemon_enter_at = None;
            }
            Some(false) => {}
        }
    }
}

fn next(seq: &mut u64) -> u64 {
    *seq += 1;
    *seq
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_delivery_refuses_unreadable_snapshot_with_pane_gap() {
        let mut ledger = ComposerLedger::unreadable();
        ledger.record_spawn("pane", "epoch");
        ledger.block("pane", BlockReason::Gap);

        assert_eq!(
            ledger.read_for_delivery("pane"),
            ComposerRead::Blocked(BlockReason::Gap)
        );
        assert_eq!(ledger.tracked_read_for_delivery("pane"), None);
    }

    #[cfg(unix)]
    #[test]
    fn tracked_delivery_refuses_closed_owner_with_pane_gap() {
        let mut ledger = ComposerLedger::default();
        ledger.record_spawn("pane", "epoch");
        ledger.block("pane", BlockReason::Gap);
        let owner = Arc::new(AtomicBool::new(true));
        ledger.delivery_owner = Some(Arc::clone(&owner));

        assert_eq!(
            ledger.tracked_read_for_delivery("pane"),
            Some(ComposerRead::Blocked(BlockReason::Gap))
        );
        owner.store(false, Ordering::Release);

        assert_eq!(
            ledger.read_for_delivery("pane"),
            ComposerRead::Blocked(BlockReason::Gap)
        );
        assert_eq!(ledger.tracked_read_for_delivery("pane"), None);
    }
}
