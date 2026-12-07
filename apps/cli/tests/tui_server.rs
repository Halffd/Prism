//! The shared TUI, end to end: one server process, shells that attach to
//! it, and input that moves the single `App` they all show.
//!
//! These tests speak the wire protocol directly rather than through a
//! pty: what is under test is that one server process owns the state and
//! that a second shell sees what the first one typed. A terminal is a
//! separate concern (the client side), covered by `scripts/tui-shared-e2e.sh`.

use prism_cli::tui_server::{ClientMsg, EventWire};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// The server's socket, in a fresh config root per test.
fn harness(name: &str) -> (PathBuf, PathBuf, PathBuf, Child) {
    let dir = std::env::temp_dir().join(format!("prism-tui-test-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("tui.sock");
    let settings = dir.join("settings.json");
    std::fs::write(
        &settings,
        serde_json::to_vec_pretty(&json!({
            "provider": "ollama",
            "model": "stub-model",
            "local_base_url": "http://127.0.0.1:9/v1",
        }))
        .unwrap(),
    )
    .unwrap();
    let log = dir.join("server.err");
    let stderr = std::fs::File::create(&log).expect("the server's stderr file");
    let child = Command::new(env!("CARGO_BIN_EXE_prism"))
        .arg("tui")
        .arg("--server")
        .env("PRISM_CONFIG_DIR", &dir)
        .env("PRISM_TUI_SOCKET", &socket)
        .env("PRISM_RUNS_DIR", dir.join("runs"))
        .stdout(std::process::Stdio::null())
        .stderr(stderr)
        .spawn()
        .expect("the server binary must start");
    (dir, socket, log, child)
}

/// Whether the process is *running*: a zombie still has /proc/<pid>, so
/// the state field is what distinguishes one.
fn running(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // The state is the field after the (possibly parenthesised) name.
    let after = stat.rsplit(')').next().unwrap_or("");
    let state = after.split_whitespace().next().unwrap_or("");
    state != "Z" && state != "X"
}

/// A shell attached to the server: the socket plus its own buffer.
struct Shell {
    stream: UnixStream,
    inbox: String,
    /// The server's stderr, read when a screen check fails.
    log: PathBuf,
}

impl Shell {
    fn attach(socket: &PathBuf, log: &PathBuf) -> Self {
        // The socket appears once the server has bound it.
        let mut last = None;
        for _ in 0..100 {
            match UnixStream::connect(socket) {
                Ok(stream) => {
                    // A frame arrives when the screen changes, so the
                    // socket must not block a read that has nothing to
                    // wait for — the same rule the server reads by.
                    stream
                        .set_nonblocking(true)
                        .expect("socket options apply");
                    let mut shell = Shell {
                        stream,
                        inbox: String::new(),
                        log: log.clone(),
                    };
                    shell.resize(120, 40);
                    return shell;
                }
                Err(e) => {
                    last = Some(e);
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        panic!("the server never bound {}: {last:?}", socket.display());
    }

    fn send(&mut self, msg: &ClientMsg) {
        let mut line = serde_json::to_string(msg).unwrap();
        line.push('\n');
        self.stream
            .write_all(line.as_bytes())
            .expect("the server is reading");
    }

    fn resize(&mut self, w: u16, h: u16) {
        self.send(&ClientMsg::Resize { w, h });
    }

    /// One key, the way the client encodes it.
    fn key(&mut self, ch: char) {
        self.send(&ClientMsg::Input(EventWire::Key {
            code: "char".into(),
            ch: Some(ch.to_string()),
            ctrl: false,
            alt: false,
        }));
    }

    fn enter(&mut self) {
        self.send(&ClientMsg::Input(EventWire::Key {
            code: "enter".into(),
            ch: None,
            ctrl: false,
            alt: false,
        }));
    }

    /// Type a line and submit it.
    fn line(&mut self, text: &str) {
        for ch in text.chars() {
            self.key(ch);
        }
        self.enter();
    }

    /// Read whatever the server has sent, without waiting for it.
    fn drain(&mut self) -> Vec<String> {
        let mut buf = [0u8; 65536];
        let mut frames = Vec::new();
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    self.inbox.push_str(&String::from_utf8_lossy(&buf[..n]));
                    while let Some(end) = self.inbox.find('\n') {
                        let line: String = self.inbox.drain(..=end).collect();
                        if !line.trim().is_empty() {
                            frames.push(line);
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        frames
    }

    /// The text of the last non-empty frame the server rendered.
    fn screen_text(&mut self) -> String {
        let frames = self.drain();
        let mut text = String::new();
        for line in &frames {
            if let Ok(frame) = serde_json::from_str::<Value>(line) {
                if let Some(rows) = frame.get("lines").and_then(|l| l.as_array()) {
                    text = rows
                        .iter()
                        .filter_map(|r| r.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                }
            }
        }
        text
    }

    /// Wait until the screen contains `needle`, or fail with what the
    /// server actually rendered.
    fn wait_for(&mut self, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut seen = String::new();
        while Instant::now() < deadline {
            seen = self.screen_text();
            if !seen.is_empty() && seen.contains(needle) {
                return seen;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let log = std::fs::read_to_string(&self.log).unwrap_or_default();
        panic!(
            "the screen never showed {needle:?}; it showed:\n{seen}\n--- server stderr:\n{log}"
        );
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.stream.write_all(b"{\"t\":\"quit\"}\n");
    }
}

#[test]
fn one_server_process_serves_two_shells_with_the_same_state() {
    let (dir, socket, log, mut server) = harness("two-shells");
    let mut first = Shell::attach(&socket, &log);
    // The first shell runs a command; the second shell attaches after
    // it and must see the result, because there is one App.
    first.line("/help");
    // The help output lands in the one transcript every shell renders:
    // the last screen ends with the plugins line, which is only there
    // because /help ran in the server's App.
    first.wait_for("plugins:");

    let mut second = Shell::attach(&socket, &log);
    second.resize(120, 40);
    let screen = second.wait_for("plugins:");
    assert!(
        screen.contains("plugins:"),
        "the second shell shows the same transcript:\n{screen}"
    );

    // Input from either shell moves the same run list forward: the
    // second shell's command lands in the one App the server owns.
    second.line("/workspace show");
    second.wait_for("workspace:");

    // The server record names one process, and it is still running
    // after two shells came and went.
    let info: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("tui.json")).unwrap()).unwrap();
    let pid = info.get("pid").and_then(|p| p.as_u64()).unwrap();
    assert!(running(pid as u32), "the server process should still be alive");

    drop(first);
    drop(second);
    // Stopping is a message, and it must end the process.
    let stop = Command::new(env!("CARGO_BIN_EXE_prism"))
        .arg("tui")
        .arg("--stop")
        .env("PRISM_CONFIG_DIR", &dir)
        .env("PRISM_TUI_SOCKET", &socket)
        .output()
        .unwrap();
    assert!(stop.status.success(), "{stop:?}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && running(pid as u32) {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!running(pid as u32), "--stop should end the server");
    let _ = server.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_workspace_panel_opens_over_the_shared_session() {
    let (dir, socket, log, mut server) = harness("workspace-panel");
    let root = dir.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("notes.md"), "line one\nline two\n").unwrap();

    let mut shell = Shell::attach(&socket, &log);
    shell.line(&format!("/workspace {}", root.display()));
    shell.wait_for("workspace:");
    shell.line("/tree");
    let screen = shell.wait_for("notes.md");
    assert!(screen.contains("notes.md"), "{screen}");

    shell.enter();
    let screen = shell.wait_for("line one");
    assert!(screen.contains("line one"), "the file's text should show");

    drop(shell);
    let _ = Command::new(env!("CARGO_BIN_EXE_prism"))
        .arg("tui")
        .arg("--stop")
        .env("PRISM_CONFIG_DIR", &dir)
        .env("PRISM_TUI_SOCKET", &socket)
        .output();
    let _ = server.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
