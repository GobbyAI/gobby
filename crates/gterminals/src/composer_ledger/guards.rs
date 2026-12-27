//! In-flight control writes. Only the durable projection modifies saved entries.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use uuid::Uuid;

#[derive(Default)]
pub(super) struct WriteGuards(Arc<Mutex<Book>>);

#[derive(Default)]
struct Book {
    active: BTreeMap<Uuid, BTreeMap<String, Target>>,
    uncertain: BTreeSet<(String, String)>,
}

struct Target {
    epoch: String,
    remaining: usize,
    attempts: BTreeMap<String, usize>,
    started: bool,
    acknowledged: bool,
}

pub(crate) struct WriteGuard {
    id: Uuid,
    book: Arc<Mutex<Book>>,
}

fn lock(book: &Mutex<Book>) -> MutexGuard<'_, Book> {
    book.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl WriteGuards {
    pub(super) fn begin(&self, targets: Vec<(String, String, usize)>) -> WriteGuard {
        let id = Uuid::new_v4();
        lock(&self.0).active.insert(
            id,
            targets
                .into_iter()
                .map(|(terminal, epoch, remaining)| {
                    (
                        terminal,
                        Target {
                            epoch,
                            remaining,
                            attempts: BTreeMap::new(),
                            started: false,
                            acknowledged: false,
                        },
                    )
                })
                .collect(),
        );
        WriteGuard {
            id,
            book: Arc::clone(&self.0),
        }
    }

    pub(super) fn observe(&self, epoch: &str, terminal: &str, writer: &str) {
        let mut book = lock(&self.0);
        book.active.retain(|_, targets| {
            if let Some(target) = targets.get_mut(terminal)
                && target.epoch == epoch
                && target.remaining > 0
                && let Some(count) = target.attempts.get_mut(writer)
                && *count > 0
            {
                *count -= 1;
                target.remaining -= 1;
                if target.acknowledged && target.remaining == 0 {
                    targets.remove(terminal);
                }
            }
            !targets.is_empty()
        });
    }

    pub(super) fn forget_terminal(&self, terminal: &str) {
        let mut book = lock(&self.0);
        book.uncertain.retain(|(id, _)| id != terminal);
        book.active.retain(|_, targets| {
            targets.remove(terminal);
            !targets.is_empty()
        });
    }

    pub(super) fn retain_epoch(&self, epoch: &str) {
        let mut book = lock(&self.0);
        book.uncertain.retain(|(_, prior)| prior == epoch);
        book.active.retain(|_, targets| {
            targets.retain(|_, target| target.epoch == epoch);
            !targets.is_empty()
        });
    }

    pub(super) fn retire_after_proof(&self, terminal: &str, prove_empty: impl FnOnce() -> bool) {
        // Keep settlement ordered with the proof so an in-flight write cannot retire here.
        let mut book = lock(&self.0);
        if prove_empty() {
            book.uncertain.retain(|(id, _)| id != terminal);
            book.active.retain(|_, targets| {
                if targets
                    .get(terminal)
                    .is_some_and(|target| target.acknowledged)
                {
                    targets.remove(terminal);
                }
                !targets.is_empty()
            });
        }
    }

    pub(super) fn for_each_target(&self, mut visit: impl FnMut(&str)) {
        let book = lock(&self.0);
        for targets in book.active.values() {
            for terminal in targets.keys() {
                visit(terminal);
            }
        }
        for (terminal, _) in &book.uncertain {
            visit(terminal);
        }
    }
}

impl WriteGuard {
    pub(crate) fn start(&self, terminal: &str, connection: Option<&str>, writes: usize) {
        let mut book = lock(&self.book);
        if let Some(target) = book
            .active
            .get_mut(&self.id)
            .and_then(|group| group.get_mut(terminal))
        {
            target.started = true;
            if let Some(connection) = connection {
                target.attempts.insert(connection.to_owned(), writes);
            }
        }
    }

    pub(crate) fn not_sent(&self, terminal: &str, connection: Option<&str>) {
        let mut book = lock(&self.book);
        if let Some(connection) = connection
            && let Some(target) = book
                .active
                .get_mut(&self.id)
                .and_then(|group| group.get_mut(terminal))
        {
            target.attempts.remove(connection);
        }
    }

    pub(crate) fn confirmed(&self, terminal: &str) {
        let mut book = lock(&self.book);
        if let Some(group) = book.active.get_mut(&self.id)
            && let Some(target) = group.get_mut(terminal)
        {
            target.acknowledged = true;
            if target.remaining == 0 {
                group.remove(terminal);
            }
        }
    }

    /// A positively correlated no-effect refusal or a reconciled ordered receipt.
    pub(crate) fn settle(&self, terminal: &str) {
        if let Some(group) = lock(&self.book).active.get_mut(&self.id) {
            group.remove(terminal);
        }
    }
}

impl Drop for WriteGuard {
    fn drop(&mut self) {
        let mut book = lock(&self.book);
        if let Some(mut group) = book.active.remove(&self.id) {
            group.retain(|terminal, target| {
                if !target.acknowledged && target.started {
                    book.uncertain
                        .insert((terminal.clone(), target.epoch.clone()));
                }
                target.acknowledged
            });
            if !group.is_empty() {
                book.active.insert(self.id, group);
            }
        }
    }
}
