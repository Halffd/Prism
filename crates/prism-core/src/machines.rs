//! SSH machines: run the work where the machine is.
//!
//! A second machine — a build box with the GPU, a VPS with the models,
//! a workstation at the other end of a tailscale link — is reached over
//! SSH. The core owns the machine model and the command construction;
//! the host owns the SSH connection itself, because the core never
//! opens sockets.
//!
//! The transport here is deliberately the boring one: the local process
//! asks the remote machine to run `curl` against its own localhost
//! endpoint, over one `ssh` invocation. That keeps every existing
//! endpoint working (any OpenAI-compatible or Ollama base URL on the
//! remote side) without the core learning SSH, and it keeps the request
//! body out of the shell by base64-decoding it on the remote side.
//!
//! What this does *not* give you: an interactive session, a shared
//! filesystem, or a long-lived connection. A machine is an address-book
//! entry plus a transport — the run that executes there is a run the
//! local surface starts and the local tracker watches.

// The book-on-disk half only builds with the native host: a wasm host
// keeps the machine model but has no config directory to read.
#[cfg(feature = "native-transport")]
use crate::storage::Storage as _;
use crate::transport::{ByteStream, HttpRequest, Transport};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
#[cfg(feature = "native-transport")]
use std::path::PathBuf;

/// A machine reachable over SSH.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    /// Stable id (the id, not the host: hosts move, ids stick).
    pub id: String,
    /// Hostname or IP.
    pub host: String,
    /// SSH user; empty means "let ssh config decide".
    pub user: String,
    /// SSH port; 0 or 22 means the default.
    pub port: u16,
    /// Identity file; empty means the ssh config default.
    pub identity_file: String,
    /// The endpoint on that machine, from *its* point of view — usually
    /// a localhost one, because SSH reaches it for us:
    /// `http://127.0.0.1:11434/v1`.
    pub base_url: String,
    /// Shown in a surface's machine list.
    pub label: String,
}

impl Machine {
    /// A machine with the default port and no identity file.
    pub fn new(id: impl Into<String>, host: impl Into<String>, base_url: impl Into<String>) -> Self {
        Machine {
            id: id.into(),
            host: host.into(),
            user: String::new(),
            port: 0,
            identity_file: String::new(),
            base_url: base_url.into(),
            label: String::new(),
        }
    }

    /// The `ssh` argument that names this machine: `user@host`, with the
    /// port applied through `-p` rather than in the target.
    pub fn target(&self) -> String {
        match self.user.trim() {
            "" => self.host.trim().to_string(),
            user => format!("{}@{}", user.trim(), self.host.trim()),
        }
    }

    /// The `ssh` argv before the remote command: `[-p port] [-i id] target`.
    pub fn ssh_argv(&self) -> Vec<String> {
        let mut argv = Vec::new();
        if self.port != 0 && self.port != 22 {
            argv.push("-p".to_string());
            argv.push(self.port.to_string());
        }
        if !self.identity_file.trim().is_empty() {
            argv.push("-i".to_string());
            argv.push(self.identity_file.trim().to_string());
        }
        argv.push(self.target());
        argv
    }

    /// Whether the entry is usable: a machine with no host is not one.
    pub fn is_ready(&self) -> bool {
        !self.host.trim().is_empty() && !self.base_url.trim().is_empty()
    }

    /// The label a surface shows: the explicit label, else the host.
    pub fn display(&self) -> &str {
        let label = self.label.trim();
        if label.is_empty() {
            self.host.trim()
        } else {
            label
        }
    }
}

/// The machines a surface knows, and which one is active.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineBook {
    /// Id of the active machine; empty means "this machine".
    pub active: String,
    /// The machines, in the order they were added.
    pub machines: Vec<Machine>,
}

impl MachineBook {
    pub fn new() -> Self {
        MachineBook::default()
    }

    /// Add or replace a machine by id. Re-adding updates in place, so a
    /// changed port does not duplicate the row.
    pub fn upsert(&mut self, machine: Machine) {
        match self.machines.iter_mut().find(|m| m.id == machine.id) {
            Some(existing) => *existing = machine,
            None => self.machines.push(machine),
        }
    }

    /// Drop a machine by id; the active entry falls back to this machine
    /// when it goes away.
    pub fn remove(&mut self, id: &str) {
        self.machines.retain(|m| m.id != id);
        if self.active == id {
            self.active = String::new();
        }
    }

    /// The active machine, or `None` when work runs here.
    pub fn active(&self) -> Option<&Machine> {
        if self.active.is_empty() {
            return None;
        }
        self.machines.iter().find(|m| m.id == self.active)
    }

    /// A machine by id.
    pub fn find(&self, id: &str) -> Option<&Machine> {
        self.machines.iter().find(|m| m.id == id)
    }

    /// Select by id; an unknown id selects this machine rather than
    /// silently pointing at the wrong host.
    pub fn select(&mut self, id: &str) {
        self.active = if self.find(id).is_some() {
            id.to_string()
        } else {
            String::new()
        };
    }

    /// Labels for a surface's picker, in stored order.
    pub fn labels(&self) -> Vec<String> {
        self.machines.iter().map(|m| m.display().to_string()).collect()
    }
}

/// Quote a string for a remote POSIX shell.
///
/// The bodies we send are base64 (no quotes) and the headers a provider
/// needs are ASCII, so single quotes are enough; anything containing a
/// quote or a backslash is escaped with the standard close-escape-reopen
/// sequence rather than mangled.
pub fn shell_quote(value: &str) -> String {
    let escaped = value.replace('\'', "'\\''");
    format!("'{escaped}'")
}

/// The remote `curl` command for one request.
///
/// The body is base64-encoded locally and decoded on the remote side, so
/// neither the shell nor `ps` sees the JSON. Headers travel as curl
/// flags — see the module note about keys in the remote process list.
pub fn remote_curl(req: &HttpRequest) -> String {
    let body = req.body.as_deref().unwrap_or("").as_bytes().to_vec();
    let encoded = crate::media::base64_encode(&body);
    let mut command = String::new();
    command.push_str("printf '%s' ");
    command.push_str(&shell_quote(&encoded));
    command.push_str(" | base64 -d | curl -sS -X POST");
    for (name, value) in &req.headers {
        if name.is_empty() {
            continue;
        }
        command.push_str(" -H ");
        command.push_str(&shell_quote(&format!("{name}: {value}")));
    }
    // `@-` reads the body from the pipe, so nothing lands on the remote
    // filesystem.
    command.push_str(" --data-binary @- ");
    command.push_str(&shell_quote(&req.url));
    command
}

/// The full argv that runs one request on a machine: ssh options, the
/// target, and the remote command as one argument.
pub fn remote_argv(machine: &Machine, req: &HttpRequest) -> Vec<String> {
    let mut argv = machine.ssh_argv();
    argv.push(remote_curl(req));
    argv
}

/// A transport that runs every request on a remote machine over SSH.
///
/// A command is one request, so this suits the request/response calls the
/// core makes (completions, model lists). Streaming is served as a
/// single chunk: the core's ask-gated loop reads full bodies anyway, and
/// an interactive channel is a different transport.
pub struct MachineTransport {
    machine: Machine,
}

impl MachineTransport {
    pub fn new(machine: Machine) -> Self {
        MachineTransport { machine }
    }

    /// The machine this transport reaches.
    pub fn machine(&self) -> &Machine {
        &self.machine
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl Transport for MachineTransport {
    async fn post_stream(&self, req: HttpRequest) -> Result<ByteStream, String> {
        let body = self.post_body(req).await?;
        Ok(Box::pin(futures_util::stream::once(async move { Ok(body) })))
    }

    async fn post_body(&self, req: HttpRequest) -> Result<Vec<u8>, String> {
        let argv = remote_argv(&self.machine, &req);
        let output = std::process::Command::new("ssh")
            .args(&argv)
            .output()
            .map_err(|e| format!("ssh to {} failed to start: {e}", self.machine.target()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "ssh to {} exited {}: {}",
                self.machine.target(),
                output.status,
                stderr.trim()
            ));
        }
        Ok(output.stdout)
    }

    async fn get_body(&self, req: HttpRequest) -> Result<Vec<u8>, String> {
        let mut get = req;
        get.body = None;
        self.post_body(get).await
    }
}

// ---- the book on disk ------------------------------------------------------

/// Where the machine book lives: `$PRISM_MACHINES_FILE`, else
/// `machines.json` beside the settings file.
#[cfg(feature = "native-transport")]
pub fn machine_book_path() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("PRISM_MACHINES_FILE") {
        if !path.is_empty() {
            return Some(PathBuf::from(path));
        }
    }
    crate::host::config_dir().map(|d| d.join("machines.json"))
}

/// Read the book. A missing file is an empty book (no machines yet is
/// the normal first-run state, not an error); a corrupt one falls back
/// to empty rather than failing the host that opened it.
#[cfg(feature = "native-transport")]
pub fn load_machine_book() -> MachineBook {
    let Some(path) = machine_book_path() else {
        return MachineBook::new();
    };
    let Ok(text) = crate::host::storage().read_to_string(&path) else {
        return MachineBook::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// Write the book atomically.
#[cfg(feature = "native-transport")]
pub fn save_machine_book(book: &MachineBook) -> Result<(), String> {
    let Some(path) = machine_book_path() else {
        return Err("no config directory: cannot save machines".to_string());
    };
    let json = serde_json::to_string_pretty(book).map_err(|e| format!("json: {e}"))?;
    crate::host::storage()
        .write_atomic(&path, &json)
        .map_err(|e| format!("write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine() -> Machine {
        Machine {
            id: "gpu".into(),
            host: "box.local".into(),
            user: "dev".into(),
            port: 2222,
            identity_file: String::new(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            label: "GPU box".into(),
        }
    }

    #[test]
    fn the_target_names_user_and_host() {
        assert_eq!(machine().target(), "dev@box.local");
        let mut m = machine();
        m.user = String::new();
        assert_eq!(m.target(), "box.local");
    }

    #[test]
    fn the_argv_carries_port_identity_and_target() {
        let argv = machine().ssh_argv();
        assert_eq!(argv, vec!["-p", "2222", "dev@box.local"]);
        let mut m = machine();
        m.identity_file = "/keys/id".into();
        // Options in a fixed order — port, then identity, then target —
        // so a surface can read them back without re-deriving ssh's own.
        assert_eq!(
            m.ssh_argv(),
            vec![
                "-p".to_string(),
                "2222".to_string(),
                "-i".to_string(),
                "/keys/id".to_string(),
                "dev@box.local".to_string()
            ]
        );
        // A default port adds nothing.
        m.port = 22;
        assert_eq!(
            m.ssh_argv(),
            vec!["-i".to_string(), "/keys/id".to_string(), "dev@box.local".to_string()]
        );
    }

    #[test]
    fn an_entry_without_a_host_is_not_ready() {
        let mut m = machine();
        m.host = "  ".into();
        assert!(!m.is_ready());
    }

    #[test]
    fn the_book_upserts_removes_and_selects() {
        let mut book = MachineBook::new();
        book.upsert(machine());
        book.upsert(Machine::new("vps", "example.com", "http://127.0.0.1:8080/v1"));
        assert_eq!(book.machines.len(), 2);
        // Re-adding updates in place.
        let mut updated = machine();
        updated.port = 2200;
        book.upsert(updated);
        assert_eq!(book.machines.len(), 2);
        assert_eq!(book.find("gpu").unwrap().port, 2200);

        book.select("gpu");
        assert_eq!(book.active(), Some(&book.machines[0]));
        // An unknown id means "here", not "somewhere else".
        book.select("ghost");
        assert!(book.active().is_none());
        // Dropping the active machine falls back to here.
        book.select("gpu");
        book.remove("gpu");
        assert!(book.active().is_none());
        assert_eq!(book.machines.len(), 1);
    }

    #[test]
    fn labels_fall_back_to_the_host() {
        let mut m = machine();
        m.label = String::new();
        assert_eq!(m.display(), "box.local");
        m.label = "GPU box".into();
        assert_eq!(m.display(), "GPU box");
    }

    #[test]
    fn quoting_survives_awkward_characters() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn the_remote_command_pipes_the_body_as_base64() {
        let req = HttpRequest {
            url: "http://127.0.0.1:11434/v1/chat/completions".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: Some(r#"{"messages":[]}"#.into()),
        };
        let command = remote_curl(&req);
        // The JSON never appears: only its base64 does.
        assert!(!command.contains("messages"), "{command}");
        assert!(command.starts_with("printf '%s' '"), "{command}");
        assert!(command.contains("base64 -d"), "{command}");
        assert!(command.contains("--data-binary @-"), "{command}");
        assert!(command.contains("-H 'Content-Type: application/json'"), "{command}");
        assert!(command.ends_with("'http://127.0.0.1:11434/v1/chat/completions'"));
    }

    #[test]
    fn an_empty_body_still_produces_a_runnable_command() {
        let req = HttpRequest {
            url: "http://127.0.0.1:11434/v1/models".into(),
            headers: Vec::new(),
            body: None,
        };
        let command = remote_curl(&req);
        assert!(command.contains("printf '%s' ''"), "{command}");
        assert!(command.contains("-X POST"), "{command}");
    }

    #[test]
    fn the_argv_is_ssh_options_target_command() {
        let req = HttpRequest {
            url: "http://127.0.0.1:11434/v1/models".into(),
            headers: Vec::new(),
            body: None,
        };
        let argv = remote_argv(&machine(), &req);
        assert_eq!(argv[0], "-p");
        assert_eq!(argv[1], "2222");
        assert_eq!(argv[2], "dev@box.local");
        assert_eq!(argv.len(), 4, "one remote command");
        assert!(argv[3].contains("curl"), "{}", argv[3]);
    }
}