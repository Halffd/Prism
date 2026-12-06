//! Detached runs and remote machines for the desktop host.
//!
//! Two surfaces of the same feature, both thin over the core:
//!
//! - **machines**: the book of SSH machines (`prism_core::machines`),
//!   read from the same file the CLI writes. A machine is a target plus
//!   an endpoint that lives on that machine, so model calls travel over
//!   `ssh` instead of over the local network.
//! - **detached runs**: a run that outlives the window that started
//!   it. The host hands the work to the `prism` CLI (`prism run --detach`),
//!   which records it in the shared run store and carries it in a child
//!   process of its own. The panel then shows those runs alongside its
//!   own, and can stop one or read its log.
//!
//! Nothing here is a daemon or a socket: the run file names the pid,
//! and the CLI is the process that owns the run.

use crate::shared::{push_system, AgentEvent, AppWindow, ChatLine, State};
use prism_core::machines::{self, Machine, MachineBook};
use prism_core::runs::{RunFile, RunStatus, RunStore};
use slint::{SharedString, VecModel};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

/// The run store the desktop host shares with the CLI.
pub fn open_store() -> Option<RunStore> {
    RunStore::open_default()
}

/// The machine book, read fresh: another process (the CLI) may have
/// edited it since this window last looked.
pub fn machine_book() -> MachineBook {
    machines::load_machine_book()
}

/// Picker labels: "this machine" first, then every machine in the
/// book in stored order. Index 0 is therefore always "run here".
pub fn machine_labels(book: &MachineBook) -> Vec<SharedString> {
    let mut labels = vec![SharedString::from("this machine")];
    for machine in &book.machines {
        labels.push(SharedString::from(machine.display()));
    }
    labels
}

/// The machine a picker index names. Index 0 (or an index the picker
/// cannot satisfy) means "here" — the safe reading of a stale index.
pub fn machine_at(book: &MachineBook, idx: i32) -> Option<Machine> {
    if idx <= 0 {
        return None;
    }
    book.machines.get((idx - 1) as usize).cloned()
}

/// The machine a saved run used, when the book still knows it.
pub fn machine_for(book: &MachineBook, file: &RunFile) -> Option<Machine> {
    if file.machine.is_empty() {
        return None;
    }
    book.find(&file.machine).cloned()
}

/// Start a detached run through the CLI.
///
/// The host resolves the machine, asks the CLI to record and carry the
/// run, and reports the id the CLI assigned. The CLI does the work (one
/// implementation of "detach" for every surface), so the transcript
/// shows whatever the CLI answered — including its refusal, verbatim.
pub fn start(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    lines_model: &Rc<VecModel<ChatLine>>,
    task: &str,
    machine_idx: i32,
) {
    if task.trim().is_empty() {
        push_system(ui, state, lines_model, "nothing to detach".into());
        return;
    }
    let book = machine_book();
    let machine = machine_at(&book, machine_idx);
    let Some(cli) = prism_cli() else {
        push_system(
            ui,
            state,
            lines_model,
            "cannot detach: the prism CLI was not found (set PRISM_CLI to its path)".into(),
        );
        return;
    };
    // The CLI answers on a worker thread; the transcript hears it
    // through the same notice channel every other agent job uses.
    let (tx, rx) = std::sync::mpsc::channel::<AgentEvent>();
    state.borrow_mut().rx_agent.push(rx);
    let task = task.to_string();
    std::thread::spawn(move || {
        let mut command = std::process::Command::new(&cli);
        command.arg("run").arg("--detach").arg("--json").arg(&task);
        if let Some(machine) = &machine {
            command.arg("--machine").arg(&machine.id);
        }
        let note = match command.output() {
            Ok(output) if output.status.success() => {
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                match run_id_from(&stdout) {
                    Some(id) => format!("detached run {id}"),
                    None => format!(
                        "prism run --detach answered {stdout}",
                        stdout = stdout.trim()
                    ),
                }
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                format!(
                    "prism run --detach failed: {}",
                    stderr.trim().lines().last().unwrap_or("(no output)")
                )
            }
            Err(e) => format!("could not run {}: {e}", cli.display()),
        };
        let _ = tx.send(AgentEvent::Notice(note));
    });
}

/// Stop a detached run: signal its process and mark the record done.
pub fn stop(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    lines_model: &Rc<VecModel<ChatLine>>,
    id: &str,
) {
    let Some(store) = open_store() else {
        push_system(ui, state, lines_model, "no run store on this host".into());
        return;
    };
    match prism_core::runs::stop_run(&store, id) {
        Ok(file) => push_system(
            ui,
            state,
            lines_model,
            format!("stopped {} — {}", file.id, file.task),
        ),
        Err(e) => push_system(ui, state, lines_model, e),
    }
}

/// Remove a finished run's record (its log stays on disk).
pub fn remove(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    lines_model: &Rc<VecModel<ChatLine>>,
    id: &str,
) {
    let Some(store) = open_store() else {
        push_system(ui, state, lines_model, "no run store on this host".into());
        return;
    };
    match store.load(id) {
        Ok(file) if file.is_alive() => push_system(
            ui,
            state,
            lines_model,
            format!("run {id} is still running — stop it first"),
        ),
        Ok(_) => match store.remove(id) {
            Ok(()) => push_system(ui, state, lines_model, format!("removed run {id}")),
            Err(e) => push_system(ui, state, lines_model, e),
        },
        Err(e) => push_system(ui, state, lines_model, e),
    }
}

/// Attach to a run: read its log into the transcript.
///
/// "Attach" for a detached run means reading what it wrote, because the
/// run is a process rather than a channel. The last 200 lines are shown
/// — enough to see where it is, without flooding a window with a
/// transcript that is already on disk.
pub fn attach(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    lines_model: &Rc<VecModel<ChatLine>>,
    id: &str,
) {
    let Some(store) = open_store() else {
        push_system(ui, state, lines_model, "no run store on this host".into());
        return;
    };
    let Ok(file) = store.load(id) else {
        push_system(ui, state, lines_model, format!("no run with id {id}"));
        return;
    };
    let path = log_path_for(&store, &file);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    if text.trim().is_empty() {
        push_system(
            ui,
            state,
            lines_model,
            format!(
                "run {id} has no log yet — {} ({})",
                path.display(),
                file.status.label()
            ),
        );
        return;
    }
    push_system(
        ui,
        state,
        lines_model,
        format!("run {id} — {} ({})", file.task, file.status.label()),
    );
    let lines: Vec<&str> = text.lines().collect();
    let shown = lines.len().min(200);
    for line in &lines[lines.len() - shown..] {
        push_system(ui, state, lines_model, format!("  {line}"));
    }
    if lines.len() > shown {
        push_system(
            ui,
            state,
            lines_model,
            format!(
                "  … {} earlier line(s) in {}",
                lines.len() - shown,
                path.display()
            ),
        );
    }
}

/// Every detached run, oldest first.
pub fn durable_runs() -> Vec<RunFile> {
    match open_store() {
        Some(store) => store.list(),
        None => Vec::new(),
    }
}

/// What a durable row's single button does right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowAction {
    /// The run is alive — offer to stop it.
    Stop,
    /// The run is finished — offer to read its log.
    Attach,
    /// The run is gone and reaped — offer to forget the record.
    Remove,
}

impl RowAction {
    pub fn label(self) -> &'static str {
        match self {
            RowAction::Stop => "Stop",
            RowAction::Attach => "Attach",
            RowAction::Remove => "Remove",
        }
    }
}

/// The action a durable row offers: a live run can be stopped, a
/// finished one read, a reaped one forgotten.
pub fn row_action(file: &RunFile) -> RowAction {
    if file.is_alive() {
        RowAction::Stop
    } else if file.status == RunStatus::Done {
        RowAction::Attach
    } else {
        RowAction::Remove
    }
}

/// The log a run writes to: the recorded path, else the store's own.
pub fn log_path_for(store: &RunStore, file: &RunFile) -> PathBuf {
    if file.log.trim().is_empty() {
        store.log_path(&file.id)
    } else {
        PathBuf::from(&file.log)
    }
}

/// The run id from the CLI's `--json` answer.
pub fn run_id_from(stdout: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    let id = value.get("id")?.as_str()?.to_string();
    if id.is_empty() {
        None
    } else {
        Some(id)
    }
}

/// The `prism` CLI binary, when this host can find one. A detached run
/// is carried by a child process of the CLI, so a host without it can
/// only run in the foreground — and says so instead of pretending.
pub fn prism_cli() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("PRISM_CLI") {
        if !path.is_empty() {
            let candidate = PathBuf::from(path);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    // The desktop install ships both binaries side by side.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("prism");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    on_path("prism")
}

/// A named executable on `PATH`. Scanning the variable is cheaper and
/// quieter than spawning the binary to ask whether it exists.
fn on_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var("PATH").ok()?;
    paths
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| PathBuf::from(dir).join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(id: &str, status: RunStatus, pid: Option<u32>) -> RunFile {
        let mut file = RunFile::new(id, "task");
        file.status = status;
        file.pid = pid;
        file
    }

    #[test]
    fn the_labels_start_with_this_machine() {
        let mut book = MachineBook::new();
        book.upsert(Machine::new(
            "gpu",
            "box.local",
            "http://127.0.0.1:11434/v1",
        ));
        book.upsert(Machine::new(
            "vps",
            "example.com",
            "http://127.0.0.1:8080/v1",
        ));
        let labels = machine_labels(&book);
        assert_eq!(labels[0], SharedString::from("this machine"));
        assert_eq!(labels[1], SharedString::from("box.local"));
        assert_eq!(labels.len(), 3);
        // Index 0 is "here"; the rest follow the book's order.
        assert!(machine_at(&book, 0).is_none());
        assert_eq!(machine_at(&book, 1).unwrap().id, "gpu");
        assert_eq!(machine_at(&book, 2).unwrap().id, "vps");
        // An index the picker cannot satisfy also means "here".
        assert!(machine_at(&book, 99).is_none());
        assert!(machine_at(&book, -1).is_none());
    }

    #[test]
    fn a_run_names_the_machine_it_used() {
        let mut book = MachineBook::new();
        book.upsert(Machine::new(
            "gpu",
            "box.local",
            "http://127.0.0.1:11434/v1",
        ));
        let mut local = file("run-1", RunStatus::Working, None);
        assert!(machine_for(&book, &local).is_none());
        local.machine = "gpu".into();
        assert_eq!(machine_for(&book, &local).unwrap().host, "box.local");
        // A machine that was removed does not silently become another one.
        local.machine = "gone".into();
        assert!(machine_for(&book, &local).is_none());
    }

    #[test]
    fn the_action_follows_the_runs_state() {
        // This process is alive, so a row carrying its pid can be stopped.
        let alive = file("run-1", RunStatus::Working, Some(std::process::id()));
        assert_eq!(row_action(&alive), RowAction::Stop);
        assert_eq!(RowAction::Stop.label(), "Stop");
        // A finished run is for reading.
        let done = file("run-2", RunStatus::Done, None);
        assert_eq!(row_action(&done), RowAction::Attach);
        assert_eq!(RowAction::Attach.label(), "Attach");
        // A run whose process vanished without finishing is for forgetting.
        let reaped = file("run-3", RunStatus::Working, None);
        assert_eq!(row_action(&reaped), RowAction::Remove);
        assert_eq!(RowAction::Remove.label(), "Remove");
    }

    #[test]
    fn the_run_id_comes_from_the_clis_json() {
        assert_eq!(
            run_id_from("{\n  \"id\": \"run-1764880000000\"\n}").as_deref(),
            Some("run-1764880000000")
        );
        // Anything else is not an answer: the host must not invent an id.
        assert!(run_id_from("").is_none());
        assert!(run_id_from("detached run abc").is_none());
        assert!(run_id_from("{}").is_none());
        assert!(run_id_from("{\"id\": \"\"}").is_none());
    }

    #[test]
    fn the_log_path_falls_back_to_the_store() {
        let dir = std::env::temp_dir().join("prism-detached-test");
        let store = RunStore::new(&dir);
        let mut file = RunFile::new("run-1", "task");
        assert_eq!(log_path_for(&store, &file), dir.join("run-1.log"));
        file.log = "/tmp/somewhere-else.log".into();
        assert_eq!(
            log_path_for(&store, &file),
            PathBuf::from("/tmp/somewhere-else.log")
        );
    }
}
