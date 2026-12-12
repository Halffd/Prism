//! The shared TUI, end to end: one server process, shells that attach to
//! it, and input that moves the single `App` they all show.
//!
//! These tests speak the wire protocol directly rather than through a
//! pty: what is under test is that one server process owns the state and
//! that a second shell sees what the first one typed. A terminal is a
//! separate concern (the client side), covered by `scripts/tui-shared-e2e.sh`.

use prism_cli::tui_server::{ClientMsg, EventWire};
use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// The server's socket, in a fresh config root per test.
fn harness(name: &str) -> Harness {
    let dir = std::env::temp_dir().join(format!("prism-tui-test-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("tui.sock");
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
    Harness {
        dir,
        socket,
        log,
        server: child,
        token: std::sync::OnceLock::new(),
    }
}

/// One server process plus the places a test needs: its socket, its
/// stderr, and the token its record hands out.
struct Harness {
    dir: PathBuf,
    socket: PathBuf,
    log: PathBuf,
    server: Child,
    token: std::sync::OnceLock<String>,
}

impl Harness {
    /// The token from the server's record; the same secret a real shell
    /// reads out of it.
    fn token(&self) -> String {
        self.token
            .get_or_init(|| {
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    if let Ok(text) = std::fs::read_to_string(self.dir.join("tui.json")) {
                        if let Ok(info) = serde_json::from_str::<Value>(&text) {
                            if let Some(token) = info.get("token").and_then(|t| t.as_str()) {
                                return token.to_string();
                            }
                        }
                    }
                    assert!(Instant::now() < deadline, "the server wrote no token");
                    std::thread::sleep(Duration::from_millis(50));
                }
            })
            .clone()
    }

    /// A shell attached to this server, authenticated like a real one.
    fn shell(&self) -> Shell {
        Shell::attach(&self.socket, &self.log, &self.token())
    }

    /// Stop the server the way a user does.
    fn stop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_prism"))
            .arg("tui")
            .arg("--stop")
            .env("PRISM_CONFIG_DIR", &self.dir)
            .env("PRISM_TUI_SOCKET", &self.socket)
            .output();
        // A stop that leaves the process alive would wedge every test
        // that waits for it, so this is bounded and then fatal.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && self.running() {
            std::thread::sleep(Duration::from_millis(100));
        }
        if self.running() {
            let _ = self.server.kill();
        }
    }

    /// Whether the server process is running (not a zombie).
    fn running(&self) -> bool {
        let stat = match std::fs::read_to_string(format!("/proc/{}/stat", self.server.id())) {
            Ok(s) => s,
            Err(_) => return false,
        };
        let after = stat.rsplit(')').next().unwrap_or("");
        let state = after.split_whitespace().next().unwrap_or("");
        state != "Z" && state != "X"
    }

    /// Wait until the server has ended.
    fn wait_gone(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && self.running() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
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
    fn attach(socket: &Path, log: &Path, token: &str) -> Self {
        // The socket appears once the server has bound it.
        let mut last = None;
        for _ in 0..100 {
            match UnixStream::connect(socket) {
                Ok(stream) => {
                    // A frame arrives when the screen changes, so the
                    // socket must not block a read that has nothing to
                    // wait for — the same rule the server reads by.
                    stream.set_nonblocking(true).expect("socket options apply");
                    let mut shell = Shell {
                        stream,
                        inbox: String::new(),
                        log: log.to_path_buf(),
                    };
                    shell.hello(token);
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

    fn hello(&mut self, token: &str) {
        self.send(&ClientMsg::Hello {
            token: token.to_string(),
        });
    }

    fn resize(&mut self, w: u16, h: u16) {
        self.send(&ClientMsg::Resize { w, h });
    }

    /// Ask the server for the keyboard.
    fn grab(&mut self) {
        self.send(&ClientMsg::Grab);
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
        panic!("the screen never showed {needle:?}; it showed:\n{seen}\n--- server stderr:\n{log}");
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        // A shell going away is not a server stop: the shared session
        // outlives every shell. The tests stop the server by name.
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

#[test]
fn one_server_process_serves_two_shells_with_the_same_state() {
    let mut h = harness("two-shells");
    let mut first = h.shell();
    // The first shell runs a command; the second shell attaches after it
    // and must see the result, because there is one App.
    first.line("/help");
    first.wait_for("plugins:");

    let mut second = h.shell();
    second.resize(120, 40);
    // A shell that attaches after the last redraw is shown the current
    // screen at once: without that it would sit blank until the next
    // keystroke, which is exactly what a second shell sees here.
    let screen = second.wait_for("plugins:");
    assert!(
        screen.contains("plugins:"),
        "the second shell shows the same transcript:\n{screen}"
    );

    // Input from either shell moves the same App forward.
    second.line("/workspace show");
    second.wait_for("workspace:");

    // The record names one process, and it is still running after two
    // shells came and went.
    let info: Value =
        serde_json::from_str(&std::fs::read_to_string(h.dir.join("tui.json")).unwrap()).unwrap();
    let pid = info.get("pid").and_then(|p| p.as_u64()).unwrap();
    assert!(
        running(pid as u32),
        "the server process should still be alive"
    );

    drop(first);
    drop(second);
    h.stop();
    h.wait_gone();
    assert!(!h.running(), "--stop should end the server");
    let _ = h.server.wait();
    let _ = std::fs::remove_dir_all(&h.dir);
}

#[test]
fn only_the_shell_holding_the_keyboard_types() {
    let mut h = harness("focus");
    let mut first = h.shell();
    first.wait_for("Chat");
    let mut second = h.shell();

    // The first shell holds the keyboard: the second one's keys are a
    // viewer's, until it asks for it.
    first.line("/workspace show");
    first.wait_for("workspace:");
    second.line("/help");
    std::thread::sleep(Duration::from_millis(400));
    let screen = second.screen_text();
    assert!(
        !screen.contains("plugins:"),
        "a shell without the keyboard must not be able to type:\n{screen}"
    );

    // Ctrl+G is the ask; the status bar names the shell that holds it.
    second.grab();
    // The status bar names the shell that now holds the keyboard, and
    // the shell that lost it sees the same frame.
    let screen = second.wait_for("shell 2/2");
    assert!(
        screen.contains("shell 2/2"),
        "the status bar should name the focused shell:\n{screen}"
    );
    let first_screen = first.wait_for("shell 2/2");
    assert!(
        first_screen.contains("shell 2/2"),
        "the other shell sees the focus move too:\n{first_screen}"
    );
    second.line("/help");
    second.wait_for("plugins:");

    drop(first);
    drop(second);
    h.stop();
    let _ = h.server.wait();
    let _ = std::fs::remove_dir_all(&h.dir);
}

#[test]
fn the_keyboard_moves_when_its_shell_leaves() {
    let mut h = harness("focus-handoff");
    let mut first = h.shell();
    first.wait_for("Chat");
    let mut second = h.shell();
    second.grab();
    second.wait_for("shell 2/2");

    // The shell holding the keyboard goes away. The remaining shell must
    // be able to type without asking, or the session is mute for good.
    drop(second);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut typed = false;
    while Instant::now() < deadline {
        first.line("/workspace show");
        std::thread::sleep(Duration::from_millis(150));
        if first.screen_text().contains("workspace:") {
            typed = true;
            break;
        }
    }
    assert!(
        typed,
        "the remaining shell never got the keyboard:\n{}",
        first.screen_text()
    );

    drop(first);
    h.stop();
    let _ = h.server.wait();
    let _ = std::fs::remove_dir_all(&h.dir);
}

#[test]
fn a_connection_without_the_token_is_not_a_shell() {
    let mut h = harness("no-token");
    let token = h.token();
    // A socket that speaks the wrong secret gets nothing: not frames,
    // not a chance to type.
    let mut stranger = UnixStream::connect(&h.socket).expect("the socket is reachable");
    stranger
        .write_all(b"{\"t\":\"hello\",\"token\":\"not-the-token\"}\n")
        .unwrap();
    stranger
        .write_all(b"{\"t\":\"input\",\"kind\":\"Key\",\"code\":\"char\",\"ch\":\"/\",\"ctrl\":false,\"alt\":false}\n")
        .unwrap();
    stranger.set_nonblocking(true).unwrap();
    let mut buf = [0u8; 512];
    let mut got = Vec::new();
    for _ in 0..20 {
        match stranger.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break,
        }
    }
    assert!(
        got.is_empty(),
        "an unauthenticated connection received {} bytes",
        got.len()
    );
    // The real client still gets in, so the refusal is not a broken door.
    let mut shell = h.shell();
    shell.wait_for("Chat");
    assert_eq!(token.len(), 16, "the token is a 64-bit secret in hex");
    drop(shell);
    h.stop();
    let _ = h.server.wait();
    let _ = std::fs::remove_dir_all(&h.dir);
}

#[test]
fn a_record_from_a_dead_process_is_not_a_server() {
    let dir = std::env::temp_dir().join("prism-tui-test-stale");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("tui.sock");
    // A record whose pid is gone, and one whose pid has been recycled to
    // a different process, must both read as "no server".
    let dead = serde_json::json!({
        "pid": 999_999,
        "socket": socket,
        "started_at": 0,
        "start_token": "0",
        "token": "deadbeefdeadbeef",
    });
    std::fs::write(dir.join("tui.json"), dead.to_string()).unwrap();
    assert!(
        prism_cli::tui_server::running_tui().is_none(),
        "a dead pid is not a server"
    );
    // This process is alive, but the record names another start time:
    // identity, not liveness, decides.
    let recycled = serde_json::json!({
        "pid": std::process::id(),
        "socket": socket,
        "started_at": 0,
        "start_token": "not-this-process",
        "token": "deadbeefdeadbeef",
    });
    std::fs::write(dir.join("tui.json"), recycled.to_string()).unwrap();
    assert!(
        prism_cli::tui_server::running_tui().is_none(),
        "a recycled pid is not a server"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_workspace_panel_opens_over_the_shared_session() {
    let mut h = harness("workspace-panel");
    let root = h.dir.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("notes.md"), "line one\nline two\n").unwrap();

    let mut shell = h.shell();
    shell.line(&format!("/workspace {}", root.display()));
    shell.wait_for("workspace:");
    shell.line("/tree");
    let screen = shell.wait_for("notes.md");
    assert!(screen.contains("notes.md"), "{screen}");

    shell.enter();
    let screen = shell.wait_for("line one");
    assert!(screen.contains("line one"), "the file's text should show");

    drop(shell);
    h.stop();
    let _ = h.server.wait();
    let _ = std::fs::remove_dir_all(&h.dir);
}
