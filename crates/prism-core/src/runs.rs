//! Run status: the one list a window shows for "which agent needs me?".
//!
//! Borrowed from the terminal-multiplexer side of agent tooling, where
//! every pane is marked working, blocked or idle and the point is that
//! you never hunt for the stuck one. The same shape applies to any
//! surface that starts a run: a chat window, an IDE sidebar, a daemon
//! task list, a phone.
//!
//! Three pieces, deliberately separate:
//!
//! - the status model and its legal transitions, which are pure and
//!   tested. A run moves forward or not at all: a finished run does not
//!   resurrect, and a double-block is a host bug rather than a state.
//! - the tracker, which is the in-memory list of runs a process shows.
//!   It is the shared object a window renders and a caller waits on.
//! - `wait_until_blocked`, the coordination primitive: another agent (or
//!   a script, or a CI job) blocks on one run rather than polling a UI.
//!
//! "Blocked" is a precise claim: the run reached a permission gate and
//! is holding a tool call until a human answers. Nothing else counts —
//! a slow model call is Working, not Blocked, because nothing is waiting
//! on a person.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// Where a run is right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunStatus {
    /// Registered but not started.
    Idle,
    /// Running: a model call or a tool is in flight.
    Working,
    /// Holding a tool call at the permission gate, waiting for a person.
    Blocked,
    /// Finished — with an answer, or with an error.
    Done,
}

impl RunStatus {
    /// The label a surface shows.
    pub fn label(self) -> &'static str {
        match self {
            RunStatus::Idle => "idle",
            RunStatus::Working => "working",
            RunStatus::Blocked => "blocked",
            RunStatus::Done => "done",
        }
    }

    /// Whether the run can still change.
    pub fn is_terminal(self) -> bool {
        matches!(self, RunStatus::Done)
    }
}

/// What a blocked run is waiting for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedOn {
    /// The tool the gate is holding.
    pub tool: String,
    /// The argument it would run with.
    pub input: String,
}

/// One transition a reporter observes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunUpdate {
    /// Where the run now is.
    pub status: RunStatus,
    /// What the run is doing, for a list row.
    pub task: String,
    /// The reporter's own step counter; the tracker never invents one.
    #[serde(default)]
    pub step: usize,
    /// Set exactly when `status` is [`RunStatus::Blocked`].
    #[serde(default)]
    pub blocked_on: Option<BlockedOn>,
    /// Set when `status` is [`RunStatus::Done`]: the answer or the error.
    #[serde(default)]
    pub detail: Option<String>,
}

impl RunUpdate {
    /// A working update with no further detail.
    pub fn working(task: impl Into<String>, step: usize) -> Self {
        RunUpdate {
            status: RunStatus::Working,
            task: task.into(),
            step,
            blocked_on: None,
            detail: None,
        }
    }

    /// A blocked update holding one gate.
    pub fn blocked(task: impl Into<String>, step: usize, blocked_on: BlockedOn) -> Self {
        RunUpdate {
            status: RunStatus::Blocked,
            task: task.into(),
            step,
            blocked_on: Some(blocked_on),
            detail: None,
        }
    }

    /// A finished update carrying the answer or the error.
    pub fn done(task: impl Into<String>, step: usize, detail: impl Into<String>) -> Self {
        RunUpdate {
            status: RunStatus::Done,
            task: task.into(),
            step,
            blocked_on: None,
            detail: Some(detail.into()),
        }
    }
}

/// One run, as the tracker holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    /// The id the host assigned.
    pub id: String,
    /// What the run is doing.
    pub task: String,
    /// Where it is.
    pub status: RunStatus,
    /// The reporter's last step counter.
    pub step: usize,
    /// How many updates the tracker has taken for this run.
    pub updates: usize,
    /// The gate it is holding, when blocked.
    pub blocked_on: Option<BlockedOn>,
    /// The answer or the error, when done.
    pub detail: Option<String>,
}

/// Whether one transition is legal, and why not when it is not.
///
/// The rule is "forward or nowhere": a run may become busier, may wait,
/// may resume, and may finish — but a finished run does not come back,
/// and a run that is already waiting does not wait twice.
pub fn transition_allowed(from: RunStatus, to: RunStatus) -> Result<(), String> {
    use RunStatus::*;
    let legal = match (from, to) {
        (_, Working) => matches!(from, Idle | Blocked),
        (_, Blocked) => matches!(from, Working | Idle),
        (_, Done) => true,
        (_, Idle) => false,
    };
    if legal {
        Ok(())
    } else {
        Err(format!(
            "illegal run transition: {} -> {}",
            from.label(),
            to.label()
        ))
    }
}

/// What a run reports through.
pub trait RunObserver: Send + Sync {
    /// One transition. Implementations must not block: a blocked
    /// observer stalls the run it is observing.
    fn observe(&self, id: &str, update: RunUpdate);
}

/// The observer a host installs when nobody is watching.
pub struct NoRunObserver;
impl RunObserver for NoRunObserver {
    fn observe(&self, _id: &str, _update: RunUpdate) {}
}

/// A tracker observes its own runs: this is the adapter a host hands
/// straight to [`crate::agent::run_with_strategy_observed`].
///
/// A transition the tracker refuses (a finished run resurrecting, a
/// double-block) is dropped here — the host chose the tracker's rules
/// when it installed it, and the loop must not fail over status.
impl RunObserver for RunTracker {
    fn observe(&self, id: &str, update: RunUpdate) {
        let _ = self.update(id, update);
    }
}

/// The in-memory list of runs a process shows.
///
/// One tracker per process: the window renders its list, a CLI prints
/// it, and a caller waits on it. It is safe to share across threads
/// because hosts run their loops off the UI thread.
pub struct RunTracker {
    inner: Mutex<Inner>,
    /// Signals `wait_until_blocked` / `wait_until`.
    signal: Condvar,
}

#[derive(Default)]
struct Inner {
    runs: BTreeMap<String, RunRecord>,
    /// Insertion order, kept separately because a map reorders on read.
    order: Vec<String>,
}

impl Default for RunTracker {
    fn default() -> Self {
        RunTracker {
            inner: Mutex::new(Inner::default()),
            signal: Condvar::new(),
        }
    }
}

impl RunTracker {
    /// An empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Take one transition for `id`.
    ///
    /// An illegal transition is refused with the reason, and the record
    /// is left as it was: a host that reports nonsense must not corrupt
    /// the list the window is showing.
    pub fn update(&self, id: &str, update: RunUpdate) -> Result<(), String> {
        let mut inner = self.lock();
        let existing = inner.runs.get(id);
        let from = existing.map(|r| r.status).unwrap_or(RunStatus::Idle);
        transition_allowed(from, update.status)?;
        let updates = existing.map(|r| r.updates).unwrap_or(0) + 1;
        if existing.is_none() {
            inner.order.push(id.to_string());
        }
        let record = RunRecord {
            id: id.to_string(),
            task: update.task,
            status: update.status,
            step: update.step,
            updates,
            blocked_on: if update.status == RunStatus::Blocked {
                update.blocked_on
            } else {
                None
            },
            detail: if update.status == RunStatus::Done {
                update.detail
            } else {
                None
            },
        };
        inner.runs.insert(id.to_string(), record);
        drop(inner);
        self.signal.notify_all();
        Ok(())
    }

    /// Forget every run. A finished run is terminal, so a host reusing an
    /// id clears it first.
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.runs.clear();
        inner.order.clear();
    }

    /// The run, if the tracker knows it.
    pub fn record(&self, id: &str) -> Option<RunRecord> {
        self.lock().runs.get(id).cloned()
    }

    /// Every run, in the order they were first reported.
    pub fn list(&self) -> Vec<RunRecord> {
        let inner = self.lock();
        inner
            .order
            .iter()
            .filter_map(|id| inner.runs.get(id).cloned())
            .collect()
    }

    /// Every run in one status.
    pub fn with_status(&self, status: RunStatus) -> Vec<RunRecord> {
        self.list()
            .into_iter()
            .filter(|r| r.status == status)
            .collect()
    }

    /// The runs holding a gate — the list a person actually has to read.
    pub fn blocked(&self) -> Vec<RunRecord> {
        self.with_status(RunStatus::Blocked)
    }

    /// True when any run is blocked.
    pub fn has_blocked(&self) -> bool {
        !self.blocked().is_empty()
    }

    /// Wait until some run is blocked, or `timeout` elapses.
    ///
    /// This is the coordination primitive: an agent that must not storm
    /// ahead blocks here instead of polling a UI or sleeping. It returns
    /// as soon as a run is blocked, with that run.
    pub fn wait_until_blocked(&self, timeout: Duration) -> Option<RunRecord> {
        self.wait_until(RunStatus::Blocked, timeout)
    }

    /// Wait until some run is in `status`, or `timeout` elapses.
    pub fn wait_until(&self, status: RunStatus, timeout: Duration) -> Option<RunRecord> {
        if timeout.is_zero() {
            return self.with_status(status).into_iter().next();
        }
        let deadline = std::time::Instant::now() + timeout;
        let mut inner = self.lock();
        loop {
            if let Some(record) = inner.first_in(status) {
                return Some(record);
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, _) = self
                .signal
                .wait_timeout(inner, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
    }
}

impl Inner {
    /// The first run in a status, in insertion order.
    fn first_in(&self, status: RunStatus) -> Option<RunRecord> {
        self.order
            .iter()
            .filter_map(|id| self.runs.get(id))
            .find(|r| r.status == status)
            .cloned()
    }
}

impl RunTracker {
    /// Lock the inner map, recovering a poisoned lock rather than
    /// panicking: a status list is not worth a crashed window.
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocked(tool: &str, input: &str) -> BlockedOn {
        BlockedOn {
            tool: tool.into(),
            input: input.into(),
        }
    }

    #[test]
    fn a_run_walks_idle_working_blocked_working_done() {
        assert!(transition_allowed(RunStatus::Idle, RunStatus::Working).is_ok());
        assert!(transition_allowed(RunStatus::Working, RunStatus::Blocked).is_ok());
        assert!(transition_allowed(RunStatus::Blocked, RunStatus::Working).is_ok());
        assert!(transition_allowed(RunStatus::Working, RunStatus::Done).is_ok());
    }

    #[test]
    fn a_finished_run_does_not_resurrect() {
        let err = transition_allowed(RunStatus::Done, RunStatus::Working).unwrap_err();
        assert!(err.contains("done -> working"), "{err}");
        assert!(transition_allowed(RunStatus::Done, RunStatus::Done).is_ok());
    }

    #[test]
    fn a_run_does_not_block_twice_without_resuming() {
        let err = transition_allowed(RunStatus::Blocked, RunStatus::Blocked).unwrap_err();
        assert!(err.contains("blocked -> blocked"), "{err}");
    }

    #[test]
    fn nothing_slides_back_to_idle() {
        assert!(transition_allowed(RunStatus::Working, RunStatus::Idle).is_err());
        assert!(transition_allowed(RunStatus::Blocked, RunStatus::Idle).is_err());
    }

    #[test]
    fn the_tracker_holds_one_record_per_run_in_start_order() {
        let tracker = RunTracker::new();
        tracker
            .update("b", RunUpdate::working("second task", 0))
            .unwrap();
        tracker
            .update("a", RunUpdate::working("first task", 0))
            .unwrap();
        assert_eq!(
            tracker.list().into_iter().map(|r| r.id).collect::<Vec<_>>(),
            vec!["b".to_string(), "a".to_string()]
        );
    }

    #[test]
    fn the_tracker_records_the_gate_a_blocked_run_holds() {
        let tracker = RunTracker::new();
        tracker
            .update("r1", RunUpdate::working("write a file", 1))
            .unwrap();
        tracker
            .update(
                "r1",
                RunUpdate::blocked(
                    "write a file",
                    1,
                    blocked("write_file", "notes.md\n---\nhi"),
                ),
            )
            .unwrap();
        let record = tracker.record("r1").unwrap();
        assert_eq!(record.status, RunStatus::Blocked);
        assert_eq!(record.blocked_on.as_ref().unwrap().tool, "write_file");
        assert_eq!(record.updates, 2);
        assert_eq!(tracker.blocked().len(), 1);
        assert!(tracker.has_blocked());
    }

    #[test]
    fn resuming_clears_the_gate() {
        let tracker = RunTracker::new();
        tracker
            .update("r1", RunUpdate::blocked("t", 1, blocked("shell", "ls")))
            .unwrap();
        tracker.update("r1", RunUpdate::working("t", 2)).unwrap();
        let record = tracker.record("r1").unwrap();
        assert_eq!(record.status, RunStatus::Working);
        assert!(record.blocked_on.is_none());
    }

    #[test]
    fn a_finished_run_keeps_its_detail() {
        let tracker = RunTracker::new();
        tracker.update("r1", RunUpdate::working("t", 0)).unwrap();
        tracker
            .update("r1", RunUpdate::done("t", 3, "the answer"))
            .unwrap();
        let record = tracker.record("r1").unwrap();
        assert_eq!(record.detail.as_deref(), Some("the answer"));
        // Terminal: further updates are refused and the record survives.
        let err = tracker
            .update("r1", RunUpdate::working("t", 4))
            .unwrap_err();
        assert!(err.contains("done -> working"), "{err}");
        assert_eq!(tracker.record("r1").unwrap().step, 3);
    }

    #[test]
    fn an_illegal_update_leaves_the_record_alone() {
        let tracker = RunTracker::new();
        tracker.update("r1", RunUpdate::working("t", 1)).unwrap();
        assert!(tracker.update("r1", RunUpdate::working("t", 2)).is_err());
        // A repeat of the same status is not a forward move.
        let record = tracker.record("r1").unwrap();
        assert_eq!(record.step, 1);
        assert_eq!(record.updates, 1);
    }

    #[test]
    fn wait_until_blocked_returns_as_soon_as_a_run_waits() {
        let tracker = std::sync::Arc::new(RunTracker::new());
        let reporter = tracker.clone();
        let waiter = tracker.clone();
        let handle = std::thread::spawn(move || {
            // The run starts, then holds a gate a moment later.
            reporter.update("r1", RunUpdate::working("t", 0)).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            reporter
                .update(
                    "r1",
                    RunUpdate::blocked("t", 1, blocked("write_file", "a.md\n---\nx")),
                )
                .unwrap();
        });
        let found = waiter.wait_until_blocked(Duration::from_secs(5));
        handle.join().unwrap();
        let found = found.expect("the blocked run should have arrived");
        assert_eq!(found.id, "r1");
        assert_eq!(found.blocked_on.as_ref().unwrap().tool, "write_file");
    }

    #[test]
    fn wait_times_out_when_nothing_is_blocked() {
        let tracker = RunTracker::new();
        tracker.update("r1", RunUpdate::working("t", 0)).unwrap();
        assert!(tracker
            .wait_until_blocked(Duration::from_millis(30))
            .is_none());
    }

    #[test]
    fn a_zero_timeout_answers_from_current_state() {
        let tracker = RunTracker::new();
        tracker
            .update("r1", RunUpdate::blocked("t", 1, blocked("shell", "ls")))
            .unwrap();
        assert!(tracker.wait_until_blocked(Duration::ZERO).is_some());
        assert!(tracker
            .wait_until(RunStatus::Working, Duration::ZERO)
            .is_none());
    }

    #[test]
    fn clearing_forgets_every_run() {
        let tracker = RunTracker::new();
        tracker.update("r1", RunUpdate::working("t", 0)).unwrap();
        tracker.clear();
        assert!(tracker.list().is_empty());
        assert!(tracker.record("r1").is_none());
        // The id is free again.
        tracker.update("r1", RunUpdate::working("t", 0)).unwrap();
        assert_eq!(tracker.list().len(), 1);
    }

    #[test]
    fn a_tracker_driven_by_many_threads_keeps_a_consistent_list() {
        let tracker = std::sync::Arc::new(RunTracker::new());
        let mut handles = Vec::new();
        for i in 0..8 {
            let t = tracker.clone();
            handles.push(std::thread::spawn(move || {
                let id = format!("r{i}");
                t.update(&id, RunUpdate::working(format!("task {i}"), 0))
                    .unwrap();
                t.update(&id, RunUpdate::done(format!("task {i}"), 1, "ok"))
                    .unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let list = tracker.list();
        assert_eq!(list.len(), 8);
        assert!(list.iter().all(|r| r.status == RunStatus::Done));
    }
}
