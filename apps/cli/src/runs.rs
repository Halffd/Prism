//! Detached runs: `prism run --detach` and `prism runs …`.
//!
//! A detached run is a run that outlives the window that started it.
//! The mechanism is deliberately small: the CLI writes one JSON file
//! per run into the shared run store, then re-execs itself as a child
//! process in its own process group with its output going to that
//! run's log file. There is no daemon to keep alive and no port to
//! open — the run file names the pid, and the pid is the run.
//!
//! Every command here is a real driver over `prism_core::runs`: the
//! same store the desktop app reads, so `prism runs ls` from a shell
//! and the app's run list are the same list.

use crate::chat;
use prism_core::host;
use prism_core::machines::{self, Machine};
use prism_core::runs::{RunFile, RunFileObserver, RunObserver, RunStatus, RunStore, RunUpdate};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

/// The store every command works in: `$PRISM_RUNS_DIR`, else the
/// config root's `runs/`.
pub fn open_store() -> Result<RunStore, String> {
    RunStore::open_default()
        .ok_or_else(|| "no run store: set PRISM_RUNS_DIR or a config directory".to_string())
}

/// An observer that logs every transition to stdout — which, for a
/// detached run, is the run's log file — and keeps the durable record.
pub struct LoggingRunObserver {
    inner: RunFileObserver,
}

impl LoggingRunObserver {
    pub fn new(store: RunStore, file: RunFile) -> Self {
        LoggingRunObserver {
            inner: RunFileObserver::new(store, file),
        }
    }
}

impl RunObserver for LoggingRunObserver {
    fn observe(&self, id: &str, update: RunUpdate) {
        match update.status {
            RunStatus::Blocked => {
                let gate = update.blocked_on.as_ref();
                println!(
                    "[{id}] step {} blocked on {}: {}",
                    update.step,
                    gate.map(|g| g.tool.as_str()).unwrap_or("?"),
                    gate.map(|g| g.input.as_str()).unwrap_or("")
                );
            }
            RunStatus::Done => {
                println!(
                    "[{id}] done: {}",
                    update.detail.as_deref().unwrap_or("(no answer)")
                );
            }
            _ => println!("[{id}] step {} working", update.step),
        }
        let _ = std::io::stdout().flush();
        self.inner.observe(id, update);
    }
}

/// Detach a run: record it, then start the process that carries it.
/// Returns the run id the host can list, attach to or stop.
///
/// The host does not need settings to detach: the child process loads
/// the same settings file the host would have used, so there is one
/// place they come from.
pub fn start_detached(task: &str, machine_id: Option<&str>) -> Result<String, String> {
    if task.trim().is_empty() {
        return Err("nothing to run: the task is empty".to_string());
    }
    let store = open_store()?;
    let book = machines::load_machine_book();
    let machine = match machine_id {
        Some(id) => Some(
            book.find(id)
                .cloned()
                .ok_or_else(|| format!("no machine with id {id} (see prism machines list)"))?,
        ),
        None => book.active().cloned(),
    };
    if let Some(machine) = &machine {
        if !machine.is_ready() {
            return Err(format!("machine {} is not configured", machine.id));
        }
    }
    let id = store.next_id()?;
    let mut file = RunFile::new(id.clone(), task);
    file.machine = machine
        .as_ref()
        .map(|m| m.id.clone())
        .unwrap_or_else(String::new);
    file.log = store.log_path(&id).display().to_string();
    store.save(&file)?;

    // The detached process is this binary again, running the run. It
    // gets its own process group so it survives the terminal that
    // started it, and its output is the run's log.
    let log_file = std::fs::File::create(store.log_path(&id))
        .map_err(|e| format!("create {}: {e}", store.log_path(&id).display()))?;
    let stderr_file = log_file.try_clone().map_err(|e| format!("log file: {e}"))?;
    let exe = std::env::current_exe().map_err(|e| format!("current exe: {e}"))?;
    let mut command = std::process::Command::new(exe);
    command
        .arg("run")
        .arg("--resume-run")
        .arg(&id)
        .stdin(std::process::Stdio::null())
        .stdout(log_file)
        .stderr(stderr_file);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A new process group: no terminal signal reaches the run when
        // the window that detached it closes.
        command.process_group(0);
    }
    let child = command
        .spawn()
        .map_err(|e| format!("could not start the detached run: {e}"))?;
    file.pid = Some(child.id());
    store.save(&file)?;
    Ok(id)
}

/// The detached process's own body: adopt the recorded run, run it,
/// print the transcript, exit with the run's verdict.
pub fn resume_run(id: &str) -> anyhow::Result<()> {
    let store = open_store().map_err(anyhow::Error::msg)?;
    let file = store.load(id).map_err(anyhow::Error::msg)?;
    if file.status == RunStatus::Done {
        anyhow::bail!(
            "run {id} is already finished: {}",
            file.detail.as_deref().unwrap_or("done")
        );
    }
    if file.pid.is_some_and(|pid| {
        // A record pointing at this process is not a lock: it is the
        // run's own record, written by the host that detached it.
        pid != std::process::id() && prism_core::runs::process_alive(pid)
    }) {
        anyhow::bail!("run {id} is already running as pid {}", file.pid.unwrap());
    }
    let settings = host::load_settings();
    let workspace = std::env::current_dir()?;
    let book = machines::load_machine_book();
    let machine = if file.machine.is_empty() {
        None
    } else {
        match book.find(&file.machine) {
            Some(machine) => Some(machine.clone()),
            None => {
                eprintln!("run {}: machine {} is gone, running here", id, file.machine);
                None
            }
        }
    };
    let observer: &'static dyn RunObserver = Box::leak(Box::new(LoggingRunObserver::new(
        store.clone(),
        file.clone(),
    )));
    let run_id: &'static str = Box::leak(id.to_string().into_boxed_str());
    let done = chat::agent_job::spawn_detached(
        &settings, &file.task, workspace, observer, run_id, machine,
    )
    .map_err(anyhow::Error::msg)?;
    println!("run {id}: {}", file.task);
    let result = done
        .recv_timeout(Duration::from_secs(3600))
        .map_err(|_| anyhow::anyhow!("run {id} produced no result"))?;
    for (i, step) in result.steps.iter().enumerate() {
        println!(
            "[{}/{}] {}: {} -> {}",
            i + 1,
            result.steps.len(),
            step.action,
            step.action_input,
            step.observation
        );
    }
    if result.completed {
        println!("{}", result.answer);
        Ok(())
    } else {
        anyhow::bail!(
            "{}",
            result
                .error
                .as_deref()
                .unwrap_or("agent stopped without an answer")
        )
    }
}

/// `prism runs [ls|attach <id>|stop <id>|rm <id>] [--json] [--follow]`.
pub fn runs_cli(args: &[String]) -> anyhow::Result<()> {
    let rest: Vec<String> = args
        .iter()
        .filter(|a| a.as_str() != "--json" && a.as_str() != "--follow")
        .cloned()
        .collect();
    let as_json = args.iter().any(|a| a == "--json");
    let follow = args.iter().any(|a| a == "--follow");
    let sub = rest.first().map(String::as_str).unwrap_or("ls");
    match sub {
        "ls" | "list" => list_runs(&rest, as_json),
        "attach" | "log" | "logs" => {
            let id = rest
                .get(1)
                .map(String::as_str)
                .ok_or_else(|| anyhow::anyhow!("usage: prism runs attach <run-id> [--follow]"))?;
            attach_run(id, follow)
        }
        "stop" => {
            let id = rest
                .get(1)
                .map(String::as_str)
                .ok_or_else(|| anyhow::anyhow!("usage: prism runs stop <run-id>"))?;
            stop_run_cmd(id, as_json)
        }
        "rm" | "remove" => {
            let id = rest
                .get(1)
                .map(String::as_str)
                .ok_or_else(|| anyhow::anyhow!("usage: prism runs rm <run-id>"))?;
            let store = open_store().map_err(anyhow::Error::msg)?;
            let file = store.load(id).map_err(anyhow::Error::msg)?;
            if file.is_alive() {
                anyhow::bail!(
                    "run {id} is still running (pid {:?}) — stop it first",
                    file.pid
                );
            }
            store.remove(id).map_err(anyhow::Error::msg)?;
            println!("removed run {id}");
            Ok(())
        }
        other => anyhow::bail!("unknown runs subcommand: {other} (ls | attach | stop | rm)"),
    }
}

fn list_runs(rest: &[String], as_json: bool) -> anyhow::Result<()> {
    let store = open_store().map_err(anyhow::Error::msg)?;
    let runs = store.list();
    // `prism runs ls <machine-id>` narrows to one machine.
    let wanted = rest.get(1).map(String::as_str);
    let runs: Vec<&RunFile> = match wanted {
        Some(machine) => runs
            .iter()
            .filter(|r| r.machine == machine || (machine == "local" && r.machine.is_empty()))
            .collect(),
        None => runs.iter().collect(),
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&runs)?);
        return Ok(());
    }
    if runs.is_empty() {
        println!("no runs (start one with: prism run <task> --detach)");
        return Ok(());
    }
    for file in runs {
        println!(
            "{}  {:<8} step {:<3} {}  {}  {}",
            file.id,
            file.status.label(),
            file.step,
            process_note(file),
            if file.machine.is_empty() {
                "local".to_string()
            } else {
                file.machine.clone()
            },
            file.task
        );
    }
    Ok(())
}

/// "pid 1234 (alive)" / "pid 1234 (gone)" / "no process" — the honest
/// answer, because a stale pid is the normal end of a detached run.
fn process_note(file: &RunFile) -> String {
    match file.pid {
        Some(pid) => format!(
            "pid {pid} ({})",
            if file.is_alive() { "alive" } else { "gone" }
        ),
        None => "no process".to_string(),
    }
}

fn stop_run_cmd(id: &str, as_json: bool) -> anyhow::Result<()> {
    let store = open_store().map_err(anyhow::Error::msg)?;
    let file = prism_core::runs::stop_run(&store, id).map_err(anyhow::Error::msg)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&file)?);
    } else {
        println!("stopped {} — {}", file.id, file.task);
    }
    Ok(())
}

/// Print the run's log. With `--follow`, keep printing until the run
/// finishes — a tail on the transcript, which is all "attach" means
/// for a detached run.
fn attach_run(id: &str, follow: bool) -> anyhow::Result<()> {
    let store = open_store().map_err(anyhow::Error::msg)?;
    let file = store.load(id).map_err(anyhow::Error::msg)?;
    let log_path = log_path_for(&store, &file);
    let mut offset = print_log(&log_path, 0)?;
    if !follow {
        return Ok(());
    }
    loop {
        std::thread::sleep(Duration::from_millis(500));
        offset = print_log(&log_path, offset)?;
        let current = store.load(id).map_err(anyhow::Error::msg)?;
        if current.is_finished() {
            // Drain whatever landed after the last poll.
            let _ = print_log(&log_path, offset)?;
            println!("run {id} finished: {}", current.status.label());
            return Ok(());
        }
    }
}

/// The log a run writes to: the recorded path, else the store's own
/// (a run recorded before the field existed still has a log).
fn log_path_for(store: &RunStore, file: &RunFile) -> PathBuf {
    if file.log.trim().is_empty() {
        store.log_path(&file.id)
    } else {
        PathBuf::from(&file.log)
    }
}

/// Print the log from `offset` bytes in; return the new offset.
fn print_log(path: &std::path::Path, offset: u64) -> anyhow::Result<u64> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(offset);
    };
    if meta.len() <= offset {
        return Ok(offset);
    }
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut chunk = Vec::new();
    file.read_to_end(&mut chunk)?;
    // A tool's raw output is not guaranteed to be UTF-8; a transcript
    // is for reading, so lossy is the honest conversion.
    print!("{}", String::from_utf8_lossy(&chunk));
    let _ = std::io::stdout().flush();
    Ok(offset + chunk.len() as u64)
}

/// `prism machines [list|add|select|rm]` — the machine book.
pub fn machines_cli(args: &[String]) -> anyhow::Result<()> {
    let rest: Vec<String> = args
        .iter()
        .filter(|a| a.as_str() != "--json")
        .cloned()
        .collect();
    let as_json = args.iter().any(|a| a == "--json");
    let sub = rest.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" | "ls" => {
            let book = machines::load_machine_book();
            if as_json {
                println!("{}", serde_json::to_string_pretty(&book)?);
                return Ok(());
            }
            if book.machines.is_empty() {
                println!("no machines (add one with: prism machines add)");
                return Ok(());
            }
            for machine in &book.machines {
                let active = if book.active == machine.id { "*" } else { " " };
                println!(
                    "{active} {:<16} {:<24} {}",
                    machine.id,
                    machine.target(),
                    machine.base_url
                );
            }
            Ok(())
        }
        "add" => {
            // prism machines add <id> <host> <base-url> [--user u] [--port p] [--label l]
            let positional: Vec<&str> = rest[1..]
                .iter()
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .collect();
            if positional.len() < 3 {
                anyhow::bail!("usage: prism machines add <id> <host> <base-url> [--user u] [--port p] [--label l] [--identity file]");
            }
            let mut machine = Machine::new(positional[0], positional[1], positional[2]);
            machine.user = flag_value(&rest, "--user").unwrap_or_default();
            machine.port = flag_value(&rest, "--port")
                .and_then(|p| p.parse::<u16>().ok())
                .unwrap_or(0);
            machine.identity_file = flag_value(&rest, "--identity").unwrap_or_default();
            machine.label = flag_value(&rest, "--label").unwrap_or_default();
            if !machine.is_ready() {
                anyhow::bail!("a machine needs a host and a base url");
            }
            let mut book = machines::load_machine_book();
            book.upsert(machine.clone());
            machines::save_machine_book(&book).map_err(anyhow::Error::msg)?;
            println!("saved machine {} ({})", machine.id, machine.target());
            Ok(())
        }
        "select" => {
            let id = rest
                .get(1)
                .map(String::as_str)
                .ok_or_else(|| anyhow::anyhow!("usage: prism machines select <machine-id>"))?;
            let mut book = machines::load_machine_book();
            if book.find(id).is_none() {
                anyhow::bail!("no machine with id {id}");
            }
            book.select(id);
            machines::save_machine_book(&book).map_err(anyhow::Error::msg)?;
            println!("runs now go to {id}");
            Ok(())
        }
        "rm" | "remove" => {
            let id = rest
                .get(1)
                .map(String::as_str)
                .ok_or_else(|| anyhow::anyhow!("usage: prism machines rm <machine-id>"))?;
            let mut book = machines::load_machine_book();
            if book.find(id).is_none() {
                anyhow::bail!("no machine with id {id}");
            }
            book.remove(id);
            machines::save_machine_book(&book).map_err(anyhow::Error::msg)?;
            println!("removed machine {id}");
            Ok(())
        }
        other => anyhow::bail!("unknown machines subcommand: {other} (list | add | select | rm)"),
    }
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}
