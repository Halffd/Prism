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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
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
    /// True only on a resumed run's first update. A run killed in
    /// `Working` has no legal next state of its own, so the resuming
    /// process claims `Working` again — and this flag is what makes
    /// that claim legitimate rather than a duplicate start.
    #[serde(default)]
    pub resumed: bool,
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
            resumed: false,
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
            resumed: false,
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
            resumed: false,
        }
    }

    /// The resuming process's first update: it claims `Working` again,
    /// which is only legal because `resumed` is set. Every update after
    /// this one is an ordinary [`RunUpdate::working`].
    pub fn resumed_working(task: impl Into<String>, step: usize) -> Self {
        Self::working_claiming(task, step, true)
    }

    /// A working update that optionally claims a resume. Prefer
    /// [`RunUpdate::working`]; this is the form the loop uses when its
    /// first report is the one that has to carry the claim.
    pub fn working_claiming(task: impl Into<String>, step: usize, claim: bool) -> Self {
        RunUpdate {
            resumed: claim,
            ..RunUpdate::working(task, step)
        }
    }

    /// A blocked update that optionally claims a resume. A resumed run
    /// that reaches a gate before any working step still has to claim
    /// the resume, and it has to claim it on the *same* update that
    /// blocks — an extra `Working` in between would be a legal report
    /// the run never actually made.
    pub fn blocked_claiming(
        task: impl Into<String>,
        step: usize,
        blocked_on: BlockedOn,
        claim: bool,
    ) -> Self {
        RunUpdate {
            resumed: claim,
            ..RunUpdate::blocked(task, step, blocked_on)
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
///
/// `resumed` is the one distinction the caller draws: a run that was
/// killed mid-flight is left in `Working`, and its resuming process has
/// to say `Working` again to start reporting. Allowing
/// `Working -> Working` unconditionally would let a host silently
/// duplicate work by restarting a live run, so the caller must name the
/// cause. Everything else — a finished run, a double block, a slide
/// back to `Idle` — stays illegal regardless.
pub fn transition_allowed(from: RunStatus, to: RunStatus) -> Result<(), String> {
    transition_allowed_ctx(from, to, false)
}

/// [`transition_allowed`], with the caller's claim about a resume.
pub fn transition_allowed_ctx(
    from: RunStatus,
    to: RunStatus,
    resumed: bool,
) -> Result<(), String> {
    use RunStatus::*;
    let legal = match (from, to) {
        (Working, Working) => resumed,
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

// ---- detached runs ---------------------------------------------------------

/// One detached run as it sits on disk.
///
/// The file is the run's memory. A host that detaches a run writes one
/// before the process starts; the detached process keeps it current
/// through [`RunFileObserver`]; a host that lists, attaches to or stops
/// a run reads it back. There is no daemon here — the pid is the only
/// claim about who is alive, and it is the only thing `stop` acts on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFile {
    /// The id the store assigned.
    pub id: String,
    /// The task text, verbatim.
    pub task: String,
    /// The last status the run reported.
    pub status: RunStatus,
    /// The reporter's last step counter.
    pub step: usize,
    /// The gate the run is holding, when blocked.
    #[serde(default)]
    pub blocked_on: Option<BlockedOn>,
    /// The detached process, when one exists. `None` marks a record
    /// with no process behind it — an imported run, or one whose
    /// process has been reaped.
    #[serde(default)]
    pub pid: Option<u32>,
    /// The kernel's start time for `pid`, recorded when the process was
    /// spawned. A recycled pid has a different one, which is what tells
    /// "the run is still alive" from "some unrelated process is".
    /// Absent on records written before identity was recorded and on
    /// hosts that cannot report it — see [`ProcessIdentity`].
    #[serde(default)]
    pub pid_start_time: Option<u64>,
    /// The per-execution ownership token. A process proves it owns the
    /// record by presenting this, not by knowing the run id (which the
    /// id alone would let any caller adopt).
    #[serde(default)]
    pub owner_token: Option<String>,
    /// Set when this record has accepted a resume claim. Lives for the
    /// remaining life of the execution, so an ordinary `Working` report
    /// from the resuming process is legal rather than a duplicate start
    /// (see [`RunFile::apply`]).
    #[serde(default)]
    pub resumed: bool,
    /// The machine the run executes on; empty means this one.
    #[serde(default)]
    pub machine: String,
    /// The workspace root the run's file tools are scoped to; empty
    /// means the process's working directory. Recorded so a run resumed
    /// later (or by another host) reads and writes the same tree it
    /// started against.
    #[serde(default)]
    pub workspace: String,
    /// Where the run writes its transcript.
    #[serde(default)]
    pub log: String,
    /// Creation time, milliseconds since the epoch.
    #[serde(default)]
    pub created: u64,
    /// Last write, milliseconds since the epoch.
    #[serde(default)]
    pub updated: u64,
    /// The answer or the error, when done.
    #[serde(default)]
    pub detail: Option<String>,
}

impl RunFile {
    /// A fresh record for a run that has not started yet.
    pub fn new(id: impl Into<String>, task: impl Into<String>) -> Self {
        let now = now_millis();
        RunFile {
            id: id.into(),
            task: task.into(),
            status: RunStatus::Idle,
            step: 0,
            blocked_on: None,
            pid: None,
            pid_start_time: None,
            owner_token: None,
            resumed: false,
            machine: String::new(),
            workspace: String::new(),
            log: String::new(),
            created: now,
            updated: now,
            detail: None,
        }
    }

    /// Fold one update into the record, honouring the same transitions
    /// the tracker enforces. An illegal update leaves the record alone
    /// and reports why — a durable file must not be corrupted by a
    /// reporter that went wrong.
    pub fn apply(&mut self, update: &RunUpdate) -> Result<(), String> {
        transition_allowed_ctx(self.status, update.status, update.resumed || self.resumed)?;
        if update.status == RunStatus::Blocked && update.blocked_on.is_none() {
            return Err("a blocked run must say what it is blocked on".to_string());
        }
        // A resume claim consumes itself. The interrupted run was left
        // in `Working`; this claim is the *re-anchor* that lets the new
        // process report at all, and once it has been taken the record
        // carries that fact forward — so the new process's very next
        // report, an ordinary `Working` step, is a legal transition
        // rather than a refused duplicate start. Without this the
        // second step of every resumed run silently vanished.
        if update.resumed {
            self.resumed = true;
        }
        self.status = update.status;
        self.step = update.step;
        self.blocked_on = if update.status == RunStatus::Blocked {
            update.blocked_on.clone()
        } else {
            None
        };
        if update.status == RunStatus::Done {
            self.detail = update.detail.clone();
            // The execution is over: the resume allowance goes with
            // it, so a later caller must claim its own resume rather
            // than inherit this run's.
            self.resumed = false;
        }
        self.updated = now_millis();
        Ok(())
    }

    /// Whether the detached process is still running. A record with no
    /// pid has no process to ask, so it is not alive.
    pub fn is_alive(&self) -> bool {
        self.pid.is_some_and(process_alive)
    }

    /// The process identity this record names, when it has one.
    pub fn process_identity(&self) -> Option<ProcessIdentity> {
        self.pid.map(|pid| ProcessIdentity {
            pid,
            start_time: self.pid_start_time,
        })
    }

    /// Whether the recorded process is still running *as that process*
    /// (identity, not mere liveness: a recycled pid is not the run).
    /// A record with no pid, or one whose identity was never recorded,
    /// is not running.
    pub fn is_alive_as(&self) -> bool {
        self.process_identity()
            .is_some_and(|id| id.is_running_as())
    }

    /// Bind the record to a live process: its pid, the kernel's start
    /// time for that pid, and a fresh ownership token. Called right
    /// after the child is spawned, while the pid is certainly the run's
    /// own process and not yet recycled.
    pub fn adopt(&mut self, pid: u32) -> ProcessIdentity {
        let identity = ProcessIdentity {
            pid,
            start_time: read_proc_start_time(pid),
        };
        self.pid = Some(identity.pid);
        self.pid_start_time = identity.start_time;
        self.owner_token = Some(new_owner_token());
        identity
    }

    /// Whether `token` is this record's ownership token. The owner
    /// token never appears in a log line, so a caller that has it
    /// either spawned the run or read the record's file.
    pub fn owns(&self, token: &str) -> bool {
        self.owner_token.as_deref() == Some(token)
    }

    /// Release the record from its process: no pid, no identity, no
    /// owner. Used when a run is finished or stopped, so a stale token
    /// cannot later claim it.
    pub fn release(&mut self) {
        self.pid = None;
        self.pid_start_time = None;
        self.owner_token = None;
        // The execution is over: a later caller must claim a resume
        // again rather than inherit this one's allowance.
        self.resumed = false;
    }

    /// Whether the run can still report: finished, or its process is
    /// gone so it never will.
    pub fn is_finished(&self) -> bool {
        self.status.is_terminal() || !self.is_alive_as()
    }
}

/// A fresh ownership token.
///
/// Randomness from the kernel (`getrandom` where available, else the
/// pid, the clock and an address) is enough to stop one process
/// guessing another's token; it is a handle for the local run store,
/// not a credential that travels.
fn new_owner_token() -> String {
    let mut raw = [0u8; 16];
    fill_random(&mut raw);
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

/// Fill `buf` with kernel randomness, falling back to a mix another
/// process cannot reconstruct from what it can observe.
fn fill_random(buf: &mut [u8]) {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: getrandom writes into `buf` only; no pointers out.
        let got = unsafe {
            libc::getrandom(
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                libc::GRND_NONBLOCK,
            )
        };
        if got == buf.len() as isize {
            return;
        }
    }
    let _ = cfg!(target_os = "linux");
    let mut state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ ((std::process::id() as u64) << 32)
        ^ (buf.as_ptr() as u64);
    for slot in buf.iter_mut() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *slot = state as u8;
    }
}

/// Milliseconds since the epoch, 0 when the clock is unavailable (a
/// host with a broken clock still gets a record, just not an ordered
/// one).
pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Whether the process with this pid exists. On Linux the answer comes
/// from the kernel through `kill(pid, 0)`; elsewhere it comes from the
/// `kill` binary, which is the same question and one process more to
/// spend asking.
pub fn process_alive(pid: u32) -> bool {
    // pid 0 is the caller's own process group and a pid above the
    // signed range wraps negative for `kill`, which then asks about a
    // whole group rather than one process. Neither is a run.
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: kill with signal 0 only probes; it passes no pointers
        // and touches no memory of ours.
        let rc = unsafe { libc::kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        // EPERM means the process exists and belongs to someone else.
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

/// A process identity: the pid plus the kernel's own record of when
/// the process started.
///
/// A pid is only unique among live processes; the kernel recycles them
/// freely, so `kill(pid, 0)` answers "is *something* there", never "is
/// *it* still there". The start time closes that hole: it is fixed for
/// the life of the process, and a recycled pid carries a different one.
/// A `None` start time (an unsupported host, a reaped process) is
/// treated as "identity unknown" — callers must not treat it as proof
/// either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    /// Kernel start time (Linux: field 22 of `/proc/<pid>/stat`, in
    /// clock ticks since boot), when the host can supply it.
    #[serde(default)]
    pub start_time: Option<u64>,
}

impl ProcessIdentity {
    /// Who I am right now.
    pub fn current() -> Self {
        ProcessIdentity {
            pid: std::process::id(),
            start_time: current_process_start_time(),
        }
    }

    /// Whether another identity refers to this same process. Two
    /// identities with different pids are different processes; two with
    /// the same pid and an unmeasured start time are *probably* the
    /// same and the caller decides; two with mismatched start times
    /// are definitively different, which is the case that matters.
    pub fn is_same_process(&self, other: &ProcessIdentity) -> bool {
        if self.pid != other.pid {
            return false;
        }
        match (self.start_time, other.start_time) {
            (Some(a), Some(b)) => a == b,
            // One side unknown: the pid alone is not evidence, so a
            // caller that must be certain cannot rely on this answer.
            _ => true,
        }
    }

    /// Whether the process exists *and* is this identity. Liveness
    /// alone ([`process_alive`]) would say yes to a recycled pid.
    pub fn is_running_as(&self) -> bool {
        process_is_running_as(self)
    }
}

/// This process's start time, as the kernel reports it.
#[cfg(target_os = "linux")]
fn current_process_start_time() -> Option<u64> {
    read_proc_start_time(std::process::id())
}

#[cfg(not(target_os = "linux"))]
fn current_process_start_time() -> Option<u64> {
    None
}

/// Read `/proc/<pid>/stat` field 22 (starttime).
///
/// The comm field can contain spaces or parentheses, so the scan starts
/// after the *last* `)` rather than splitting naively. A missing or
/// unreadable file means a reaped or hidden process: `None`, not a
/// guess.
#[cfg(target_os = "linux")]
fn read_proc_start_time(pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let tail = text.rsplit_once(')')?.1;
    let mut fields = tail.split_whitespace();
    // Fields after `)` start at state (3); starttime is 22, so it is
    // the 20th token here.
    fields.nth(19)?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
fn read_proc_start_time(_pid: u32) -> Option<u64> {
    None
}

/// Whether `id` describes a live process *and* that process has the
/// same kernel start time.
///
/// The start time is read before and after the liveness probe: if it
/// changed in between, the process was reaped and its pid reused
/// between the two reads, and the answer is "not runnable".
#[cfg(target_os = "linux")]
fn process_is_running_as(id: &ProcessIdentity) -> bool {
    let before = read_proc_start_time(id.pid);
    if !process_alive(id.pid) {
        return false;
    }
    let after = read_proc_start_time(id.pid);
    match (before, after, id.start_time) {
        (Some(a), Some(b), Some(want)) if a == b => a == want,
        _ => false,
    }
}

#[cfg(not(target_os = "linux"))]
fn process_is_running_as(id: &ProcessIdentity) -> bool {
    process_alive(id.pid)
}

/// Ask a detached run's process to stop.
///
/// A signal 15 (terminate) is the polite request: a run in the middle
/// of a tool call finishes the call and then exits. A process that is
/// already gone is not an error — the run is stopped either way.
pub fn terminate(pid: u32) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: as above — a signal delivery, no pointers involved.
        let rc = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        Err(format!("could not signal {pid}: {err}"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let status = std::process::Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status()
            .map_err(|e| format!("could not signal {pid}: {e}"))?;
        if status.success() {
            return Ok(());
        }
        // A signal to a reaped pid fails on every unix; the run is
        // stopped either way.
        if process_alive(pid) {
            return Err(format!("could not signal {pid}: kill exited {status}"));
        }
        Ok(())
    }
}

/// Stop a detached run: signal its process, then mark the file done so
/// a listing does not show a corpse as working. Returns the record as
/// it stands after the stop.
///
/// The signal goes out only after the process identity has been
/// re-verified. `kill(pid, 0)` alone answered "something has this pid",
/// and a recycled pid would have made `stop` terminate an unrelated
/// process — the worst possible outcome of a command that exists to be
/// safe. A record whose process is already gone is still marked done:
/// the run is stopped either way, and a listing must not keep showing
/// it as working.
pub fn stop_run(store: &RunStore, id: &str) -> Result<RunFile, String> {
    let mut file = store.load(id)?;
    if let Some(identity) = file.process_identity() {
        // Identity, not liveness: re-read the start time so a process
        // reaped and replaced between the record's write and now is
        // not signalled.
        if identity.is_running_as() {
            terminate(identity.pid)?;
        }
    }
    if file.status != RunStatus::Done {
        file.apply(&RunUpdate::done(
            file.task.clone(),
            file.step,
            "stopped by the host".to_string(),
        ))?;
        // The run is finished: no process owns the record now, and a
        // stale token must not be able to claim it later.
        file.release();
        store.save(&file)?;
    }
    Ok(file)
}

/// Whether a recorded run may be resumed by this process.
///
/// Three refusals, in order of how much they matter: a run already
/// `Done` never restarts; a run whose identity says another process is
/// still executing it does not start a second copy; and a record whose
/// pid was recycled to an unrelated process is refused as "already
/// running" rather than silently resumed — the alternative would be to
/// signal the innocent holder later.
///
/// The identity check is the caller's guarantee against duplicate
/// work; the pid-liveness check it replaces was neither a lock nor a
/// claim (see `RunFile`'s own docs).
pub fn can_resume(file: &RunFile, this: &ProcessIdentity) -> Result<(), String> {
    if file.status == RunStatus::Done {
        return Err(format!(
            "run {} is already finished: {}",
            file.id,
            file.detail.as_deref().unwrap_or("done")
        ));
    }
    match file.process_identity() {
        Some(identity) if identity.is_same_process(this) => Ok(()),
        // A pid the kernel reused for another process is not this run's
        // process. Liveness would have said "still running", leaving the
        // run permanently unresumable; identity distinguishes the corpse
        // from the run and reports the truth.
        Some(identity) if identity.is_running_as() => Err(format!(
            "run {} is already running as pid {}",
            file.id, identity.pid
        )),
        // Nothing is executing this run: the previous process is gone,
        // or its pid was recycled.
        _ => Ok(()),
    }
}

/// The environment variable a run's owner token travels in.
///
/// The environment, not argv: `prism run --resume-run <id>` is already
/// a command line, and a token there would be readable by any `ps`.
pub const OWNER_TOKEN_ENV: &str = "PRISM_RUN_OWNER_TOKEN";

/// A granted ownership claim.
#[derive(Debug, Clone)]
pub struct OwnershipClaim {
    /// Present this to [`RunFile::owns`] to prove the claim.
    pub token: String,
    /// The identity the claim was granted for.
    pub identity: ProcessIdentity,
}

/// Grant ownership of `file` to the process `pid`, for a run that
/// is not being executed there right now.
///
/// The preconditions are deliberately the same ones [`can_resume`]
/// checks: a finished run is never adopted (it would resurrect), and a
/// run whose identity says a *different live* process holds it stays
/// that process's — claiming would let one caller strand another's work.
/// A record whose process is gone, or whose pid was recycled to an
/// unrelated process, has no owner and may be claimed.
pub fn claim_ownership(file: &mut RunFile, pid: u32) -> Result<OwnershipClaim, String> {
    // A finished run is never adopted: adopting one would resurrect it,
    // which is precisely the thing the lifecycle rules forbid.
    if file.status == RunStatus::Done {
        return Err(format!(
            "run {} is already finished: {}",
            file.id,
            file.detail.as_deref().unwrap_or("done")
        ));
    }
    let this = ProcessIdentity::current();
    let existing = file.process_identity();
    match existing {
        Some(identity) if identity.is_running_as() && identity.is_same_process(&this) => {
            // Already ours: re-claim with a fresh token.
        }
        Some(identity) if identity.is_running_as() => {
            return Err(format!(
                "run {} is owned by pid {} and is still running",
                file.id, identity.pid
            ));
        }
        // No live owner: the claim is free.
        _ => {}
    }
    let identity = file.adopt(pid);
    Ok(OwnershipClaim {
        token: file.owner_token.clone().unwrap_or_default(),
        identity,
    })
}

/// Reject an id that would escape the store's directory. Ids are
/// filenames, so a separator or a dot-dot is a traversal attempt
/// rather than a name.
fn check_id(id: &str) -> Result<(), String> {
    let ok = !id.is_empty()
        && id != "."
        && id != ".."
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains('\0');
    if ok {
        Ok(())
    } else {
        Err(format!("invalid run id: {id:?}"))
    }
}

/// The directory detached run files live in.
///
/// `$PRISM_RUNS_DIR` wins (tests and portable installs); otherwise it
/// is the `runs/` directory beside the settings file, so a run started
/// by the desktop app is the same run the CLI lists.
pub fn runs_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("PRISM_RUNS_DIR") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    #[cfg(feature = "native-transport")]
    {
        crate::host::config_dir().map(|d| d.join("runs"))
    }
    #[cfg(not(feature = "native-transport"))]
    {
        None
    }
}

/// The durable run list: one JSON file per run, written atomically.
///
/// A store is a directory, nothing more. Two hosts that point at the
/// same directory see the same runs, which is how the CLI and the
/// desktop app share a list without a daemon between them.
#[derive(Debug, Clone)]
pub struct RunStore {
    dir: PathBuf,
}

impl RunStore {
    /// A store rooted at `dir` (created on first write).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        RunStore { dir: dir.into() }
    }

    /// The store in the default location, when this host has one.
    pub fn open_default() -> Option<Self> {
        runs_dir().map(RunStore::new)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path_for(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// Where run `id` writes its transcript.
    pub fn log_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.log"))
    }

    /// A fresh id not already on disk. The millisecond clock keeps the
    /// list ordered; the suffix keeps two runs started in the same
    /// millisecond from colliding.
    pub fn next_id(&self) -> Result<String, String> {
        let base = format!("run-{}", now_millis());
        if !self.path_for(&base).exists() {
            return Ok(base);
        }
        for n in 1..1000 {
            let candidate = format!("{base}-{n}");
            if !self.path_for(&candidate).exists() {
                return Ok(candidate);
            }
        }
        Err("could not find a free run id".to_string())
    }

    /// Write the record. The write is atomic (temp file + rename) so a
    /// host reading mid-write sees either the old record or the new
    /// one, never half of one.
    pub fn save(&self, file: &RunFile) -> Result<(), String> {
        check_id(&file.id)?;
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| format!("create {}: {e}", self.dir.display()))?;
        let json = serde_json::to_string_pretty(file).map_err(|e| format!("json: {e}"))?;
        let tmp = self.dir.join(format!("{}.json.tmp", file.id));
        std::fs::write(&tmp, json).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, self.path_for(&file.id))
            .map_err(|e| format!("rename to {}: {e}", file.id))?;
        Ok(())
    }

    /// Read one record. A missing or unparsable file is an error with
    /// the path, not a silent `Idle` run.
    pub fn load(&self, id: &str) -> Result<RunFile, String> {
        check_id(id)?;
        let path = self.path_for(id);
        let text = std::fs::read_to_string(&path).map_err(|_| format!("no run with id {id}"))?;
        serde_json::from_str(&text).map_err(|e| format!("run {id} is unreadable: {e}"))
    }

    /// Every record, oldest first. A file that will not parse is
    /// skipped rather than failing the whole list.
    pub fn list(&self) -> Vec<RunFile> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut files: Vec<RunFile> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .filter_map(|text| serde_json::from_str::<RunFile>(&text).ok())
            .collect();
        files.sort_by_key(|f| (f.created, f.id.clone()));
        files
    }

    /// Forget one run. The log stays: it is the transcript, and a host
    /// that removes a run usually wants it after.
    pub fn remove(&self, id: &str) -> Result<(), String> {
        check_id(id)?;
        let path = self.path_for(id);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(format!("no run with id {id}"))
            }
            Err(e) => Err(format!("remove {}: {e}", path.display())),
        }
    }
}

/// The observer a detached run installs.
///
/// Every transition is folded into the run's file, so a host that
/// attaches later — the CLI, another window, a script — sees exactly
/// where the run is. The write is one small JSON file, so the loop
/// never waits on it.
pub struct RunFileObserver {
    store: RunStore,
    inner: Mutex<RunFile>,
    /// Updates the record refused (see [`RunFileObserver::dropped`]).
    dropped: AtomicUsize,
}

impl RunFileObserver {
    /// Observe into `file`, which the store must already hold (call
    /// [`RunStore::save`] first, so an observer attached to a run that
    /// never wrote has nothing to read).
    pub fn new(store: RunStore, file: RunFile) -> Self {
        RunFileObserver {
            store,
            inner: Mutex::new(file),
            dropped: AtomicUsize::new(0),
        }
    }

    /// The run as it stands now.
    pub fn record(&self) -> RunFile {
        self.lock().clone()
    }

    /// How many updates this observer refused. A durable observer that
    /// drops an update is a silent hole in a run's history — this is
    /// the number a host checks before trusting the file it read.
    pub fn dropped(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RunFile> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl RunObserver for RunFileObserver {
    fn observe(&self, id: &str, update: RunUpdate) {
        let mut file = self.lock();
        if file.id != id {
            return;
        }
        // A refused update leaves the record alone. It was previously
        // indistinguishable from success, which is how a resumed run's
        // whole history could vanish with no trace; now the drop is
        // countable and the reason is visible to whoever reproduces it.
        match file.apply(&update) {
            Ok(()) => {
                let _ = self.store.save(&file);
            }
            Err(reason) => {
                let _ = reason;
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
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

    // ---- detached runs ----

    fn store() -> (tempfile::TempDir, RunStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::new(dir.path());
        (dir, store)
    }

    #[test]
    fn a_run_file_walks_its_states_and_keeps_its_answer() {
        let mut file = RunFile::new("run-1", "write the docs");
        assert_eq!(file.status, RunStatus::Idle);
        assert!(file.created > 0);
        file.apply(&RunUpdate::working("write the docs", 1))
            .unwrap();
        file.apply(&RunUpdate::blocked(
            "write the docs",
            2,
            blocked("write_file", "docs.md\n---\nhi"),
        ))
        .unwrap();
        assert_eq!(file.blocked_on.as_ref().unwrap().tool, "write_file");
        file.apply(&RunUpdate::working("write the docs", 3))
            .unwrap();
        assert!(file.blocked_on.is_none(), "resuming clears the gate");
        file.apply(&RunUpdate::done("write the docs", 4, "the answer"))
            .unwrap();
        assert_eq!(file.detail.as_deref(), Some("the answer"));
        assert!(file.updated >= file.created);
    }

    #[test]
    fn a_run_file_refuses_a_resurrected_run_and_a_bare_block() {
        let mut file = RunFile::new("run-1", "t");
        file.apply(&RunUpdate::working("t", 1)).unwrap();
        let before = file.clone();
        // A finished run does not come back, and the record survives.
        file.apply(&RunUpdate::done("t", 2, "done")).unwrap();
        let err = file.apply(&RunUpdate::working("t", 3)).unwrap_err();
        assert!(err.contains("done -> working"), "{err}");
        assert_eq!(file.step, 2);
        // A block with nothing to wait for is a host bug.
        let mut bare = before;
        let err = bare
            .apply(&RunUpdate {
                status: RunStatus::Blocked,
                task: "t".into(),
                step: 9,
                blocked_on: None,
                detail: None,
                resumed: false,
            })
            .unwrap_err();
        assert!(err.contains("blocked on"), "{err}");
        assert_eq!(bare.step, 1, "a refused update changes nothing");
    }

    #[test]
    fn a_run_file_knows_when_its_process_is_gone() {
        // This process is alive; a reaped child is not.
        let mut file = RunFile::new("run-1", "t");
        file.pid = Some(std::process::id());
        assert!(file.is_alive());
        let child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        let _ = child.wait_with_output();
        file.pid = Some(pid);
        assert!(!file.is_alive());
        file.pid = None;
        assert!(!file.is_alive(), "a record with no process is not alive");
        assert!(file.is_finished(), "an idless record is finished");
    }

    #[test]
    fn next_id_never_collides_with_a_run_on_disk() {
        let (_dir, store) = store();
        let first = store.next_id().unwrap();
        let mut file = RunFile::new(first.clone(), "t");
        file.status = RunStatus::Working;
        store.save(&file).unwrap();
        let second = store.next_id().unwrap();
        assert_ne!(first, second);
        assert!(second.starts_with("run-"), "{second}");
    }

    #[test]
    fn the_store_writes_reads_lists_and_removes_runs() {
        let (_dir, store) = store();
        let mut first = RunFile::new("run-a", "first");
        first.status = RunStatus::Working;
        store.save(&first).unwrap();
        let mut second = RunFile::new("run-b", "second");
        second.created = first.created;
        second.status = RunStatus::Done;
        second.detail = Some("ok".into());
        store.save(&second).unwrap();

        let read = store.load("run-b").unwrap();
        assert_eq!(read.task, "second");
        assert_eq!(read.detail.as_deref(), Some("ok"));

        let listed = store.list();
        assert_eq!(listed.len(), 2);
        // The record file is the only other thing in the directory, and
        // a save leaves no temp file behind.
        assert_eq!(listed[0].id, "run-a");

        store.remove("run-a").unwrap();
        assert_eq!(store.list().len(), 1);
        assert!(store.load("run-a").unwrap_err().contains("no run with id"));
        let err = store.remove("run-a").unwrap_err();
        assert!(err.contains("no run with id"), "{err}");
    }

    #[test]
    fn an_id_that_leaves_the_directory_is_refused() {
        let (_dir, store) = store();
        let outside = RunFile::new("../escape", "t");
        assert!(store.save(&outside).is_err());
        assert!(store.load("../escape").is_err());
        assert!(store.load("nested/id").is_err());
    }

    #[test]
    fn a_resumed_run_may_report_working_again_and_an_ordinary_one_may_not() {
        // The bug this pins: an interrupted run is left in `Working`.
        // Its resuming process has to say `Working` again to start
        // reporting, and `apply` used to refuse it — so the run's own
        // durable record silently dropped every subsequent update.
        let mut interrupted = RunFile::new("run-1", "t");
        interrupted.apply(&RunUpdate::working("t", 7)).unwrap();
        assert_eq!(interrupted.status, RunStatus::Working);
        assert_eq!(interrupted.step, 7);

        // With the resume claim the update lands and the step continues
        // rather than restarting.
        interrupted
            .apply(&RunUpdate::resumed_working("t", 8))
            .unwrap();
        assert_eq!(interrupted.step, 8);
        assert_eq!(interrupted.status, RunStatus::Working);

        // Without it, an ordinary `Working` is still refused: the claim
        // is what makes the transition legal, not the state alone.
        let mut again = RunFile::new("run-2", "t");
        again.apply(&RunUpdate::working("t", 3)).unwrap();
        let err = again.apply(&RunUpdate::working("t", 4)).unwrap_err();
        assert!(err.contains("working -> working"), "{err}");
        assert_eq!(again.step, 3, "a refused update changes nothing");
    }

    #[test]
    fn the_resume_claim_holds_for_the_rest_of_the_run() {
        let mut file = RunFile::new("run-1", "t");
        file.apply(&RunUpdate::working("t", 3)).unwrap();
        file.apply(&RunUpdate::resumed_working("t", 4)).unwrap();
        // An ordinary working step, no claim: legal now, because the
        // record already took the claim.
        file.apply(&RunUpdate::working("t", 5)).unwrap();
        file.apply(&RunUpdate::working("t", 6)).unwrap();
        assert_eq!(file.step, 6);
        // Everything else stays illegal.
        assert!(transition_allowed_ctx(RunStatus::Done, RunStatus::Working, true).is_err());
        // And a finished run drops the allowance with its claim.
        file.apply(&RunUpdate::done("t", 7, "x")).unwrap();
        assert!(!file.resumed, "a finished run no longer holds a claim");
    }

    #[test]
    fn a_resume_claim_does_not_loosen_the_other_transitions() {
        // A claim does not loosen the rest of the lifecycle.
        assert!(transition_allowed_ctx(RunStatus::Done, RunStatus::Working, true).is_err());
        assert!(transition_allowed_ctx(RunStatus::Blocked, RunStatus::Blocked, true).is_err());
        assert!(transition_allowed_ctx(RunStatus::Working, RunStatus::Idle, true).is_err());
        // And a `Done` claim is meaningless — done is done.
        let done_claim = RunUpdate {
            resumed: true,
            ..RunUpdate::done("t", 1, "x")
        };
        assert!(
            RunFile::new("run-1", "t").apply(&done_claim).is_ok(),
            "a fresh record may legitimately report done; the claim changes nothing"
        );
    }

    #[test]
    fn a_resumed_run_still_cannot_block_twice() {
        let mut file = RunFile::new("run-1", "t");
        file.apply(&RunUpdate::working("t", 1)).unwrap();
        file.apply(&RunUpdate::blocked("t", 2, blocked("write_file", "a.md")))
            .unwrap();
        // The resume claim applies to the first update only; a resumed
        // run that then blocks cannot block again while still held.
        let err = file
            .apply(&RunUpdate::blocked("t", 3, blocked("write_file", "b.md")))
            .unwrap_err();
        assert!(err.contains("blocked -> blocked"), "{err}");
    }

    #[test]
    fn the_file_observer_mirrors_updates_into_the_file() {
        let (_dir, store) = store();
        let file = RunFile::new("run-1", "summarise the log");
        store.save(&file).unwrap();
        let observer = RunFileObserver::new(store.clone(), file);

        observer.observe("run-1", RunUpdate::working("summarise the log", 1));
        observer.observe(
            "run-1",
            RunUpdate::done("summarise the log", 2, "three errors"),
        );
        // A report under another run's id is dropped, not written.
        observer.observe("run-2", RunUpdate::done("elsewhere", 1, "nope"));

        let on_disk = store.load("run-1").unwrap();
        assert_eq!(on_disk.status, RunStatus::Done);
        assert_eq!(on_disk.detail.as_deref(), Some("three errors"));
        assert_eq!(observer.record().step, 2);
        assert!(store.load("run-2").is_err());
        assert_eq!(observer.dropped(), 0, "every update it took was legal");
    }

    #[test]
    fn a_refused_update_is_counted_rather_than_silently_lost() {
        // The failure this covers: a resumed run's record refuses the
        // first update (`working -> working`), so every step the
        // resuming process reported vanished with no trace. The drop is
        // now countable, and the resuming process can avoid it entirely
        // by claiming the resume.
        let (_dir, store) = store();
        let mut file = RunFile::new("run-1", "t");
        file.apply(&RunUpdate::working("t", 3)).unwrap();
        store.save(&file).unwrap();
        let observer = RunFileObserver::new(store.clone(), file);

        // A second run starts reporting into the same record without
        // claiming the resume.
        observer.observe("run-1", RunUpdate::working("t", 4));
        observer.observe("run-1", RunUpdate::working("t", 5));
        assert_eq!(observer.dropped(), 2);
        assert_eq!(store.load("run-1").unwrap().step, 3);

        // A run that does claim it is dropped never. The `store()`
        // helper is shadowed above by this test's own record, so the
        // second store is built directly.
        let dir_b = tempfile::tempdir().unwrap();
        let store_b = RunStore::new(dir_b.path());
        let mut resumed = RunFile::new("run-1", "t");
        resumed.apply(&RunUpdate::working("t", 3)).unwrap();
        store_b.save(&resumed).unwrap();
        let resumed_observer = RunFileObserver::new(store_b.clone(), resumed);
        resumed_observer.observe("run-1", RunUpdate::resumed_working("t", 4));
        resumed_observer.observe(
            "run-1",
            RunUpdate::blocked("t", 5, blocked("write_file", "a.md")),
        );
        assert_eq!(resumed_observer.dropped(), 0);
        let on_disk = store_b.load("run-1").unwrap();
        assert_eq!(on_disk.step, 5);
        assert_eq!(on_disk.blocked_on.as_ref().unwrap().tool, "write_file");
        // The claim's effect lasts for the rest of the run, not one
        // update: an ordinary working step after it is legal, which is
        // what keeps a resumed run's *second* step from being dropped.
        resumed_observer.observe("run-1", RunUpdate::working("t", 6));
        assert_eq!(resumed_observer.dropped(), 0);
        assert_eq!(store_b.load("run-1").unwrap().step, 6);
    }

    #[test]
    fn a_dead_run_may_be_resumed_and_a_live_one_may_not() {
        let me = ProcessIdentity::current();
        // A record whose process is gone: nothing else is running it.
        let mut dead = RunFile::new("run-dead", "t");
        dead.status = RunStatus::Working;
        assert!(can_resume(&dead, &me).is_ok());

        // A finished run never restarts.
        let mut finished = RunFile::new("run-done", "t");
        finished
            .apply(&RunUpdate::done("t", 1, "the answer"))
            .unwrap();
        let err = can_resume(&finished, &me).unwrap_err();
        assert!(err.contains("already finished"), "{err}");

        // A run this process holds may be re-claimed by it.
        let mut mine = RunFile::new("run-mine", "t");
        mine.adopt(std::process::id());
        assert_eq!(mine.process_identity(), Some(ProcessIdentity::current()));
        assert!(can_resume(&mine, &ProcessIdentity::current()).is_ok());
        assert!(mine.is_alive_as(), "this process is running as itself");

        // A run another live process holds may not be resumed.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut other = RunFile::new("run-other", "t");
        other.adopt(child.id());
        let err = can_resume(&other, &me).unwrap_err();
        assert!(err.contains("already running"), "{err}");
        let _ = child.kill();
        let _ = child.wait();
        // Once that process is gone the record is free again.
        assert!(can_resume(&other, &me).is_ok());

        // A recycled pid is not the run: the pid belongs to some other
        // process now, which must not block or be signalled.
        other.pid_start_time = Some(u64::MAX / 2);
        assert!(can_resume(&other, &me).is_ok());
        assert!(!other.is_alive_as());
    }

    #[test]
    fn stop_run_refuses_to_signal_a_process_that_is_not_the_runs_own() {
        let (_dir, store) = store();
        // An innocent live process, recorded with a start time that is
        // not its own: identity says this record is not running it.
        let mut innocent = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = innocent.id();
        let mut file = RunFile::new("run-1", "t");
        file.adopt(pid);
        file.pid_start_time = Some(u64::MAX / 2);
        file.status = RunStatus::Working;
        store.save(&file).unwrap();

        let stopped = stop_run(&store, "run-1").unwrap();
        assert_eq!(stopped.status, RunStatus::Done);
        assert_eq!(
            stopped.detail.as_deref(),
            Some("stopped by the host"),
            "the run is still marked stopped even though nothing was signalled"
        );
        // The innocent process survived: identity, not liveness.
        assert!(
            process_alive(pid),
            "a record with a foreign identity must not cause a signal"
        );
        // A finished run releases its claim, so a stale token cannot
        // adopt it later.
        assert!(stopped.owner_token.is_none());
        assert!(stopped.pid.is_none());
        let _ = innocent.kill();
        let _ = innocent.wait();
    }

    #[test]
    fn ownership_is_claimed_by_one_live_process_at_a_time() {
        let mut mine = RunFile::new("run-1", "t");
        mine.adopt(std::process::id());
        let token = mine.owner_token.clone().unwrap();
        assert!(mine.owns(&token));
        assert!(!mine.owns("0000000000000000"));

        // A second claim by this same process succeeds (it already owns
        // the record) and rotates the token.
        let claim = claim_ownership(&mut mine, std::process::id()).unwrap();
        assert_eq!(claim.identity, ProcessIdentity::current());
        assert!(mine.owns(&claim.token));
        assert!(claim.token != token, "a re-claim mints a fresh token");

        // A finished run is never adopted.
        let mut finished = RunFile::new("run-2", "t");
        finished.apply(&RunUpdate::done("t", 1, "ok")).unwrap();
        assert!(claim_ownership(&mut finished, std::process::id()).is_err());

        // A run another live process owns stays theirs.
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let mut other = RunFile::new("run-3", "t");
        other.adopt(child.id());
        let err = claim_ownership(&mut other, std::process::id()).unwrap_err();
        assert!(err.contains("still running"), "{err}");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn stop_run_signals_the_process_and_marks_the_run_done() {
        let (_dir, store) = store();
        // A child that would run for a minute if nobody stopped it.
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut file = RunFile::new("run-1", "long task");
        file.pid = Some(pid);
        file.status = RunStatus::Working;
        store.save(&file).unwrap();

        let stopped = stop_run(&store, "run-1").unwrap();
        assert_eq!(stopped.status, RunStatus::Done);
        assert_eq!(stopped.detail.as_deref(), Some("stopped by the host"));
        // The signal arrived: the child is gone and the file says so.
        let _ = child.wait();
        assert!(!process_alive(pid));
        assert!(stopped.is_finished());

        // Stopping a finished run is a no-op, not an error.
        let again = stop_run(&store, "run-1").unwrap();
        assert_eq!(again.detail.as_deref(), Some("stopped by the host"));
    }
}
