use std::sync::{Arc, Mutex, MutexGuard};

use chrono::Utc;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Jobs {
    latest: Mutex<Option<Value>>,
}

impl Jobs {
    pub(super) fn reserve(self: &Arc<Self>, project: Option<Uuid>) -> Option<Reservation> {
        let mut latest = self.latest();
        if latest
            .as_ref()
            .is_some_and(|state| state["status"] == "running")
        {
            return None;
        }
        let id = Uuid::new_v4();
        let now = Utc::now().to_rfc3339();
        let mut snapshot = idle_snapshot();
        snapshot["job_id"] = json!(id.to_string());
        snapshot["status"] = json!("running");
        snapshot["project_id"] = json!(project.map(|id| id.to_string()));
        snapshot["started_at"] = json!(now);
        snapshot["updated_at"] = json!(now);
        let previous = latest.replace(snapshot);
        Some(Reservation {
            jobs: Arc::clone(self),
            id,
            previous,
            started: false,
        })
    }

    pub(super) fn snapshot(&self) -> Value {
        self.latest().clone().unwrap_or_else(idle_snapshot)
    }

    pub(super) fn coalesced(&self) -> Option<Value> {
        let latest = self.latest();
        let mut snapshot = latest
            .as_ref()
            .filter(|job| job["status"] == "running")?
            .clone();
        snapshot["started"] = json!(false);
        snapshot["already_running"] = json!(true);
        Some(snapshot)
    }

    fn latest(&self) -> MutexGuard<'_, Option<Value>> {
        self.latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub(super) struct Reservation {
    jobs: Arc<Jobs>,
    id: Uuid,
    previous: Option<Value>,
    started: bool,
}

impl Reservation {
    pub(super) fn progress(&self, progress: &Value) {
        let mut latest = self.jobs.latest();
        if let Some(job) = latest
            .as_mut()
            .filter(|job| job["job_id"] == self.id.to_string() && job["status"] == "running")
        {
            for field in [
                "memories_total",
                "memories_completed",
                "memories_marked_processed",
                "status_counts",
                "errors",
                "failed_memories",
            ] {
                job[field] = progress[field].clone();
            }
            job["updated_at"] = json!(Utc::now().to_rfc3339());
        }
    }

    pub(super) fn start(mut self) -> Self {
        self.started = true;
        self.previous = None;
        self
    }

    pub(super) fn finish(&self, result: Option<Value>) {
        self.settle(result, "Memory index rebuild failed");
    }

    /// Fail the job with the given public reason.
    pub(super) fn fail(&self, reason: &str) {
        self.settle(None, reason);
    }

    fn settle(&self, result: Option<Value>, reason: &str) {
        let mut latest = self.jobs.latest();
        let Some(job) = latest.as_mut() else {
            return;
        };
        if job["job_id"] != self.id.to_string() || job["status"] != "running" {
            return;
        }
        let now = Utc::now().to_rfc3339();
        job["status"] = json!(if result.is_some() {
            "completed"
        } else {
            "failed"
        });
        job["updated_at"] = json!(now);
        job["completed_at"] = json!(now);
        if result.is_none() {
            job["error"] = json!(reason);
            job["errors"] = json!(1);
        }
        job["result"] = json!(result);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.started {
            self.finish(None);
        } else {
            let mut latest = self.jobs.latest();
            if latest
                .as_ref()
                .is_some_and(|job| job["job_id"] == self.id.to_string())
            {
                *latest = self.previous.take();
            }
        }
    }
}

pub(super) fn idle_snapshot() -> Value {
    json!({
        "job_id": null,
        "status": "idle",
        "project_id": null,
        "started_at": null,
        "updated_at": null,
        "completed_at": null,
        "memories_total": 0,
        "memories_completed": 0,
        "memories_marked_processed": 0,
        "status_counts": {},
        "errors": 0,
        "failed_memories": [],
        "result": null,
        "error": null,
    })
}
