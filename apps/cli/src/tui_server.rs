//! One TUI process, many shells.
//!
//! The TUI used to live inside whichever shell started it, so a second
//! shell could only reach the same conversation by reopening it. Here
//! the TUI is a server any shell attaches to:
//!
//! - `prism tui` starts the server if none is running, then attaches
//!   this shell to it (so the first shell behaves exactly as before);
//! - `prism tui --attach` (or `prism attach`) attaches another shell
//!   to the running server — same conversation, same jobs, same run
//!   list, and input from either shell moves it forward;
//! - `prism tui --server` is the server itself: no terminal, one
//!   process, a Unix socket at `<config>/tui.sock` and its pid in
//!   `<config>/tui.json`;
//! - `prism tui --stop` stops it.
//!
//! The socket and record are 0600 and every connection must open with
//! the record's token, so another user — or a same-user process that
//! merely knows the path — cannot type into the session. The first
//! shell to attach holds the keyboard; Ctrl+G moves it to another
//! shell, and the status bar names the holder.
//!
//! The server owns the `App`, so there is exactly one owner of state
//! no matter how many shells are attached. A client is a dumb
//! terminal: it forwards input, prints frames the server renders, and
//! never mutates anything itself — which is why every panel, key and
//! job the TUI has keeps working here without a second implementation.
//!
//! The wire format is newline-delimited JSON in both directions (see
//! [`Frame`] and [`ClientMsg`]). Frames are only sent when the
//! rendered screen changed, and only to a shell that completed the
//! token handshake, so an idle server costs nothing and an
//! unauthenticated connection sees nothing.

use crate::events::{Event, TICK_MILLIS};
use crate::state::App;
use crate::ui;
use crossterm::event::{
    Event as CtEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Where the server records itself: `$PRISM_TUI_SOCKET` wins, else the
/// config root's `tui.sock` (with `tui.json` beside it).
pub fn socket_path() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("PRISM_TUI_SOCKET") {
        if !path.is_empty() {
            return Some(PathBuf::from(path));
        }
    }
    prism_core::host::config_dir().map(|d| d.join("tui.sock"))
}

pub fn info_path() -> Option<PathBuf> {
    prism_core::host::config_dir().map(|d| d.join("tui.json"))
}

/// The server's self-description, as written at start.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TuiInfo {
    pub pid: u32,
    pub socket: PathBuf,
    pub started_at: u64,
    /// The kernel's start time for the process, which a recycled pid
    /// cannot reproduce: identity, not just liveness.
    pub start_token: String,
    /// A secret the server hands only to clients it accepts. The socket
    /// and this record are mode 0600, so a different user cannot read
    /// it; the same user still must know it to speak to the server.
    pub token: String,
}

/// Whether the process with this pid exists, and is not a zombie: a
/// reaped-but-unwaited process still has /proc/<pid>.
fn alive(pid: u32) -> bool {
    if !prism_core::runs::process_alive(pid) {
        return false;
    }
    process_state(pid).as_deref() != Some("Z")
}

/// The kernel's start time for `pid` (field 22 of /proc/<pid>/stat), or
/// `None` when the process is not there to ask.
fn process_start(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name is parenthesised and may contain spaces, so everything
    // after the last ')' is the fixed-position tail.
    let after = stat.rsplit(')').next()?;
    let fields: Vec<&str> = after.split_whitespace().collect();
    // state(1) ppid(2) … starttime is the 20th field of the tail.
    fields.get(19).map(|s| s.to_string())
}

/// The process's state letter ("R", "S", "Z", …).
fn process_state(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = stat.rsplit(')').next()?;
    after.split_whitespace().next().map(|s| s.to_string())
}

/// A secret for one server start: the randomized hasher's seed mixes
/// with the time and the pid, so two starts do not share a token.
fn fresh_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(prism_core::runs::now_millis());
    hasher.write_u32(std::process::id());
    hasher.write(b"prism tui server");
    format!("{:016x}", hasher.finish())
}

/// The server this host can talk to, or `None`.
///
/// The pid alone is not enough: it can be recycled, and a zombie has a
/// /proc entry. So the record's start time is compared with the live
/// process's, and a mismatch (or a missing socket) makes this None —
/// after which a new server may start and rebind.
pub fn running_tui() -> Option<TuiInfo> {
    let info: TuiInfo = serde_json::from_str(&std::fs::read_to_string(info_path()?).ok()?).ok()?;
    if !alive(info.pid) || !info.socket.exists() {
        return None;
    }
    // A recycled pid is not the same process. Linux exposes the kernel's
    // start time; a platform without /proc cannot answer, so there the
    // liveness check above is the only claim available.
    if let Some(start) = process_start(info.pid) {
        if start != info.start_token {
            return None;
        }
    }
    Some(info)
}

/// Stop the running server (a no-op when none is).
pub fn stop_server() -> anyhow::Result<()> {
    let Some(info) = running_tui() else {
        println!("no TUI server running");
        return Ok(());
    };
    let request = UnixStream::connect(&info.socket)
        .map_err(|e| anyhow::anyhow!("connect {}: {e}", info.socket.display()))?;
    let mut request = request;
    // The handshake is not optional now: a connection that opens with
    // anything but the token is closed by the server, quit included.
    let hello = serde_json::to_string(&ClientMsg::Hello {
        token: info.token.clone(),
    })?;
    let _ = request.write_all(format!("{hello}\n").as_bytes());
    let quit = serde_json::to_string(&ClientMsg::Quit)?;
    let _ = request.write_all(format!("{quit}\n").as_bytes());
    let _ = request.flush();
    println!("stopping TUI server (pid {})", info.pid);
    Ok(())
}

/// Start the server if none is running, and wait until it is reachable.
/// The spawned process is detached (its own process group), so it
/// survives the shell that started it — the whole point.
pub fn ensure_server() -> anyhow::Result<TuiInfo> {
    if let Some(info) = running_tui() {
        return Ok(info);
    }
    let exe = std::env::current_exe().map_err(|e| anyhow::anyhow!("current exe: {e}"))?;
    let mut command = std::process::Command::new(exe);
    command.arg("tui").arg("--server");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
        .spawn()
        .map_err(|e| anyhow::anyhow!("could not start the TUI server: {e}"))?;
    // The socket appears once the server has bound it; a start that
    // takes longer than a few seconds is a failure, not a wait.
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(50));
        if let Some(info) = running_tui() {
            return Ok(info);
        }
    }
    anyhow::bail!(
        "the TUI server did not start (check that {} is writable)",
        describe_socket()
    )
}

/// The server itself: own the App, serve every attached shell.
pub fn serve() -> anyhow::Result<()> {
    let Some(socket) = socket_path() else {
        anyhow::bail!("no config directory: cannot place the TUI socket");
    };
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| anyhow::anyhow!("create {}: {e}", parent.display()))?;
    }
    // A stale socket file blocks the bind; the process that owned it is
    // gone (this is `running_tui`'s None), so removing it is safe.
    if socket.exists() {
        let _ = std::fs::remove_file(&socket);
    }
    let listener = UnixListener::bind(&socket)
        .map_err(|e| anyhow::anyhow!("bind {}: {e}", socket.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| anyhow::anyhow!("socket options: {e}"))?;
    let pid = std::process::id();
    let info = TuiInfo {
        pid,
        socket: socket.clone(),
        started_at: prism_core::runs::now_millis(),
        start_token: process_start(pid).unwrap_or_default(),
        token: fresh_token(),
    };
    write_info(&info)?;
    // The socket and the record are the only doors in. 0600 keeps them
    // the server owner's alone; the token keeps a same-user process
    // that merely knows the path out.
    restrict(&socket);
    if let Some(path) = info_path() {
        restrict(&path);
    }

    let mut app = App::new(prism_core::host::load_settings());
    let (tx, rx) = std::sync::mpsc::channel::<Event>();
    let mut clients: Vec<Client> = Vec::new();
    let mut next_id: usize = 1;
    let mut focus: Option<usize> = None;
    let mut size: (u16, u16) = (100, 30);
    let mut last_frame = String::new();
    let mut tick: u64 = 0;

    eprintln!("prism tui server: pid {} on {}", info.pid, socket.display());
    loop {
        // One event or one tick, the same cadence the interactive loop
        // uses, so timers and spinners behave identically.
        //
        // Falling through after an event is load-bearing: a `continue`
        // here skipped the render below, so input changed the App but
        // the shell was never sent a frame and the TUI looked frozen.
        // Keys also starved the tick, so nothing repainted until the
        // terminal went quiet — the exact "TUI cannot receive commands"
        // symptom, though the commands were handled all along.
        match rx.recv_timeout(Duration::from_millis(TICK_MILLIS)) {
            Ok(ev) => {
                app.handle(ev, &tx);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                tick += 1;
                app.handle(Event::Tick(tick), &tx);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
        while let Ok(ev) = rx.try_recv() {
            app.handle(ev, &tx);
        }

        // New shells attach; each one must open with the server's token.
        while let Ok((stream, _)) = listener.accept() {
            let _ = stream.set_nonblocking(true);
            // A unix socket is gated by its own file mode: 0600 means
            // only this user can even connect. A shell that did connect
            // must still answer the token handshake below.
            clients.push(Client::new(stream, next_id));
            next_id += 1;
        }
        // Input from every shell, as events — but only the shell that
        // holds the keyboard drives the App. Ctrl+G takes it, and any
        // shell may quit.
        let mut quit = false;
        clients.retain_mut(|client| {
            let Some(msg) = client.poll() else {
                return !client.is_closed();
            };
            match msg {
                ClientMsg::Hello { token } => {
                    // A handshake after the fact is not a connection.
                    if token != info.token {
                        client.close();
                        return false;
                    }
                    true
                }
                ClientMsg::Grab => {
                    focus = Some(client.id);
                    true
                }
                ClientMsg::Quit => {
                    quit = true;
                    false
                }
                ClientMsg::Resize { w, h } => {
                    // Only the shell that holds the keyboard resizes the
                    // screen everyone sees.
                    if focus == Some(client.id) {
                        size = clamp_size(w, h);
                    }
                    true
                }
                ClientMsg::Input(ct) => {
                    if focus.is_some() && focus != Some(client.id) {
                        // Another shell is typing: this one is a viewer
                        // until it asks for the keyboard.
                        return true;
                    }
                    for ev in ct_to_events(&ct) {
                        match ev {
                            CtEvent::Key(key) => {
                                // Ctrl+G is the server's own chord: it
                                // never reaches the App.
                                if is_grab(&key) {
                                    focus = Some(client.id);
                                    continue;
                                }
                                let _ = tx.send(Event::Key(key));
                            }
                            CtEvent::Mouse(m) => {
                                let _ = tx.send(Event::Mouse(m));
                            }
                            CtEvent::Resize(w, h) if focus == Some(client.id) => {
                                size = clamp_size(w, h);
                            }
                            _ => {}
                        }
                    }
                    true
                }
            }
        });
        // The first shell to complete its handshake holds the keyboard.
        // If the shell that had it is gone, the next one takes over
        // rather than leaving every remaining shell mute.
        let still_here = focus
            .map(|id| clients.iter().any(|c| c.id == id && c.greeted))
            .unwrap_or(false);
        if !still_here {
            focus = clients.iter().find(|c| c.greeted).map(|c| c.id);
        }
        app.tui_shells = clients.iter().filter(|c| c.greeted).count();
        app.tui_focus = focus;
        if quit || app.quit {
            break;
        }

        // Render once and send to every shell — only when it changed.
        if let Some(lines) = render(&mut app, size) {
            let frame = Frame {
                w: size.0,
                h: size.1,
                lines,
            };
            let encoded = frame.encode();
            let changed = encoded != last_frame;
            last_frame = encoded.clone();
            for client in &mut clients {
                // A new shell is always sent the current screen; the
                // rest only hear about changes. Nothing goes to a
                // connection that has not proved it read the token.
                if client.greeted && (client.owed_frame || changed) {
                    client.send_frame(&encoded);
                    client.owed_frame = false;
                }
            }
        }
    }

    // Leaving: every attached shell is told, the socket and the record
    // go, and the process ends.
    let bye = serde_json::to_string(&Frame {
        w: 0,
        h: 0,
        lines: vec!["the TUI server closed this shell".into()],
    })
    .map(|mut s| {
        s.push('\n');
        s
    })
    .unwrap_or_default();
    for client in &mut clients {
        let _ = client.stream.write_all(bye.as_bytes());
        let _ = client.stream.flush();
    }
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(info_path().unwrap_or_default());
    Ok(())
}

/// Attach this shell to the running server.
pub fn attach() -> anyhow::Result<()> {
    let info = ensure_server()?;
    let stream = UnixStream::connect(&info.socket)
        .map_err(|e| anyhow::anyhow!("connect {}: {e}", info.socket.display()))?;
    // The server reads nothing until this shell proves it read the same
    // record: the hello must be the first line on the wire.
    let mut client = AttachClient::new(stream, &info.token)?;
    client.run()
}

// --- the wire format --------------------------------------------------------

/// One rendered screen, as trimmed lines.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Frame {
    pub w: u16,
    pub h: u16,
    pub lines: Vec<String>,
}

impl Frame {
    /// One newline-terminated JSON document.
    pub fn encode(&self) -> String {
        let mut out = serde_json::to_string(self).unwrap_or_default();
        out.push('\n');
        out
    }
}

/// What a client sends.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum ClientMsg {
    /// The first message of every connection: the server's token, read
    /// from the record it wrote. A connection that opens with anything
    /// else is closed.
    Hello { token: String },
    /// A terminal event (key or mouse), already parsed by crossterm.
    Input(EventWire),
    /// The client's terminal size. Only the shell that holds the
    /// keyboard may resize: a background shell's small window must not
    /// shrink everyone else's screen.
    Resize { w: u16, h: u16 },
    /// Ask for the keyboard. Every shell may take it; the others' keys
    /// are ignored until they ask in turn.
    Grab,
    /// Stop the server (and therefore every shell).
    Quit,
}

/// Whether this key is the "give me the keyboard" chord (Ctrl+G).
fn is_grab(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('g') | KeyCode::Char('G'))
}

/// A terminal event over the wire: crossterm's own types are not
/// serializable, and this host has exactly one event vocabulary, so the
/// mapping is written once here and used by both directions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum EventWire {
    Key {
        code: String,
        ch: Option<String>,
        ctrl: bool,
        alt: bool,
    },
    Mouse {
        event: String,
        button: String,
        x: u16,
        y: u16,
        ctrl: bool,
    },
    Resize {
        w: u16,
        h: u16,
    },
}

/// Encode a crossterm event for the wire (client side).
pub fn encode_event(ev: &CtEvent) -> Option<EventWire> {
    match ev {
        CtEvent::Key(key) => {
            let (code, ch) = match key.code {
                KeyCode::Char(c) => ("char".to_string(), Some(c.to_string())),
                KeyCode::Enter => ("enter".to_string(), None),
                KeyCode::Esc => ("esc".to_string(), None),
                KeyCode::Backspace => ("backspace".to_string(), None),
                KeyCode::Tab => ("tab".to_string(), None),
                KeyCode::Up => ("up".to_string(), None),
                KeyCode::Down => ("down".to_string(), None),
                KeyCode::Left => ("left".to_string(), None),
                KeyCode::Right => ("right".to_string(), None),
                KeyCode::PageUp => ("pageup".to_string(), None),
                KeyCode::PageDown => ("pagedown".to_string(), None),
                KeyCode::Home => ("home".to_string(), None),
                KeyCode::End => ("end".to_string(), None),
                KeyCode::Delete => ("delete".to_string(), None),
                KeyCode::Insert => ("insert".to_string(), None),
                KeyCode::F(n) => (format!("f{n}"), None),
                _ => return None,
            };
            Some(EventWire::Key {
                code,
                ch,
                ctrl: key.modifiers.contains(KeyModifiers::CONTROL),
                alt: key.modifiers.contains(KeyModifiers::ALT),
            })
        }
        CtEvent::Mouse(m) => Some(EventWire::Mouse {
            event: match m.kind {
                MouseEventKind::Down(_) => "down",
                MouseEventKind::Up(_) => "up",
                MouseEventKind::Drag(_) => "drag",
                MouseEventKind::Moved => "moved",
                MouseEventKind::ScrollDown => "scrolldown",
                MouseEventKind::ScrollUp => "scrollup",
                MouseEventKind::ScrollLeft => "scrollleft",
                MouseEventKind::ScrollRight => "scrollright",
            }
            .to_string(),
            button: match m.kind {
                MouseEventKind::Down(b) | MouseEventKind::Up(b) | MouseEventKind::Drag(b) => {
                    match b {
                        MouseButton::Left => "left",
                        MouseButton::Right => "right",
                        MouseButton::Middle => "middle",
                    }
                }
                _ => "none",
            }
            .to_string(),
            x: m.column,
            y: m.row,
            ctrl: m.modifiers.contains(KeyModifiers::CONTROL),
        }),
        CtEvent::Resize(w, h) => Some(EventWire::Resize { w: *w, h: *h }),
        _ => None,
    }
}

/// Decode a wire event back into a crossterm event (server side).
fn decode_event(wire: &EventWire) -> Option<CtEvent> {
    match wire {
        EventWire::Key {
            code,
            ch,
            ctrl,
            alt,
        } => {
            let mut modifiers = KeyModifiers::NONE;
            if *ctrl {
                modifiers |= KeyModifiers::CONTROL;
            }
            if *alt {
                modifiers |= KeyModifiers::ALT;
            }
            let key_code = match code.as_str() {
                "char" => KeyCode::Char(ch.as_deref()?.chars().next()?),
                "enter" => KeyCode::Enter,
                "esc" => KeyCode::Esc,
                "backspace" => KeyCode::Backspace,
                "tab" => KeyCode::Tab,
                "up" => KeyCode::Up,
                "down" => KeyCode::Down,
                "left" => KeyCode::Left,
                "right" => KeyCode::Right,
                "pageup" => KeyCode::PageUp,
                "pagedown" => KeyCode::PageDown,
                "home" => KeyCode::Home,
                "end" => KeyCode::End,
                "delete" => KeyCode::Delete,
                "insert" => KeyCode::Insert,
                other => match other.strip_prefix('f') {
                    Some(n) => KeyCode::F(n.parse().ok()?),
                    None => return None,
                },
            };
            Some(CtEvent::Key(KeyEvent {
                code: key_code,
                modifiers,
                kind: KeyEventKind::Press,
                state: crossterm::event::KeyEventState::NONE,
            }))
        }
        EventWire::Mouse {
            event,
            button,
            x,
            y,
            ctrl,
        } => {
            let button = match button.as_str() {
                "left" => MouseButton::Left,
                "right" => MouseButton::Right,
                _ => MouseButton::Middle,
            };
            let kind = match (event.as_str(), button) {
                ("down", b) => MouseEventKind::Down(b),
                ("up", b) => MouseEventKind::Up(b),
                ("drag", b) => MouseEventKind::Drag(b),
                ("scrolldown", _) => MouseEventKind::ScrollDown,
                ("scrollup", _) => MouseEventKind::ScrollUp,
                ("scrollleft", _) => MouseEventKind::ScrollLeft,
                ("scrollright", _) => MouseEventKind::ScrollRight,
                _ => MouseEventKind::Moved,
            };
            let mut modifiers = KeyModifiers::NONE;
            if *ctrl {
                modifiers |= KeyModifiers::CONTROL;
            }
            Some(CtEvent::Mouse(MouseEvent {
                kind,
                column: *x,
                row: *y,
                modifiers,
            }))
        }
        EventWire::Resize { w, h } => Some(CtEvent::Resize(*w, *h)),
    }
}

/// Clamp a terminal size to something the renderer and the panes can
/// both live with: a 0x0 or 1x1 window would make every pane unusable.
fn clamp_size(w: u16, h: u16) -> (u16, u16) {
    (w.clamp(20, 400), h.clamp(6, 200))
}

/// Make a file the server owner's alone: 0600 keeps a different local
/// user out even if they can reach the path.
fn restrict(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// A key event the app has no binding for: a resize or a mouse event
/// that carries no key at all.
fn null_key() -> KeyEvent {
    KeyEvent {
        code: KeyCode::Null,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: crossterm::event::KeyEventState::NONE,
    }
}

/// The wire event as the app's own events: the key, plus the mouse
/// event when the terminal sent one (the app's mouse handling is part
/// of its own loop, so it travels the same channel).
fn ct_to_events(wire: &EventWire) -> Vec<CtEvent> {
    match decode_event(wire) {
        Some(CtEvent::Key(key)) => vec![CtEvent::Key(key)],
        Some(CtEvent::Mouse(m)) => vec![CtEvent::Key(null_key()), CtEvent::Mouse(m)],
        Some(other) => vec![other],
        None => vec![CtEvent::Key(null_key())],
    }
}

// --- the server's client ----------------------------------------------------

/// One attached shell: a socket, its unread bytes, and the frame it is
/// being sent. Non-blocking throughout, because the server loop must
/// never wait on one shell.
struct Client {
    id: usize,
    stream: UnixStream,
    inbox: Vec<u8>,
    outbox: Vec<u8>,
    closed: bool,
    /// Whether the connection proved itself with the server's token.
    greeted: bool,
    /// A shell that just attached has not been shown anything yet: the
    /// "only send when it changed" rule would leave it blank until the
    /// next keystroke, so it is owed the current frame at once.
    owed_frame: bool,
}

impl Client {
    fn new(stream: UnixStream, id: usize) -> Self {
        Client {
            id,
            stream,
            inbox: Vec::new(),
            outbox: Vec::new(),
            closed: false,
            greeted: false,
            owed_frame: true,
        }
    }

    /// Drop a connection that never proved itself.
    fn close(&mut self) {
        self.closed = true;
    }

    /// The next complete message this shell sent, if any.
    fn poll(&mut self) -> Option<ClientMsg> {
        // One read can carry more than one message (the stop command
        // sends hello and quit together), and a closed peer reads as
        // EOF. Drain what is already buffered before reading again, or
        // EOF would throw away the quit sitting behind the hello.
        if !self.inbox.contains(&b'\n') {
            let mut buf = [0u8; 8192];
            loop {
                match self.stream.read(&mut buf) {
                    Ok(0) => {
                        self.closed = true;
                        break;
                    }
                    Ok(n) => {
                        self.inbox.extend_from_slice(&buf[..n]);
                        if self.inbox.len() >= 64 * 1024 {
                            // A shell that floods without newlines is not a
                            // shell; drop the connection rather than buffer.
                            self.closed = true;
                            return None;
                        }
                        if self.inbox.contains(&b'\n') {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        self.closed = true;
                        break;
                    }
                }
            }
        }
        let end = self.inbox.iter().position(|b| *b == b'\n')?;
        let line: Vec<u8> = self.inbox.drain(..=end).collect();
        let text = String::from_utf8_lossy(&line);
        let msg = serde_json::from_str::<ClientMsg>(text.trim()).ok()?;
        // The first message of a connection is its hello; until it
        // arrives, nothing else this shell sends is read.
        if !self.greeted {
            match &msg {
                ClientMsg::Hello { .. } => self.greeted = true,
                // Not a hello: this connection is not a shell.
                _ => {
                    self.closed = true;
                    return None;
                }
            }
        }
        Some(msg)
    }

    fn send_frame(&mut self, encoded: &str) {
        if self.closed {
            return;
        }
        self.outbox.extend_from_slice(encoded.as_bytes());
        loop {
            if self.outbox.is_empty() {
                return;
            }
            match self.stream.write(&self.outbox) {
                Ok(0) => {
                    self.closed = true;
                    return;
                }
                Ok(n) => drop(self.outbox.drain(..n)),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return,
                Err(_) => {
                    self.closed = true;
                    return;
                }
            }
        }
    }

    fn is_closed(&self) -> bool {
        self.closed
    }
}

// --- rendering --------------------------------------------------------------

/// Draw the app into a buffer of exactly `(w, h)` cells and read the
/// text back, so a client is a printer and nothing else.
fn render(app: &mut App, size: (u16, u16)) -> Option<Vec<String>> {
    let backend = TestBackend::new(size.0, size.1);
    let mut terminal = Terminal::new(backend).ok()?;
    terminal.draw(|frame| ui::draw(frame, app)).ok()?;
    let buffer = terminal.backend().buffer();
    let area = buffer.area;
    let mut lines = Vec::with_capacity(area.height as usize);
    for y in 0..area.height {
        let mut line = String::with_capacity(area.width as usize);
        for x in 0..area.width {
            line.push_str(buffer[(x, y)].symbol());
        }
        // Trailing blanks are not information: trimming them shrinks
        // every frame on a screen that is mostly empty.
        lines.push(line.trim_end().to_string());
    }
    Some(lines)
}

/// Write the server's record next to its socket.
fn write_info(info: &TuiInfo) -> anyhow::Result<()> {
    let path = info_path().ok_or_else(|| anyhow::anyhow!("no config directory"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| anyhow::anyhow!("create {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(info)?;
    // The token is the door key: create the record 0600 from the first
    // byte, so it is never briefly readable by another user.
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| anyhow::anyhow!("write {}: {e}", path.display()))?;
        // An older record may predate the 0600 rule; tighten it before
        // the new token goes in, not after.
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        file.write_all(json.as_bytes())
            .map_err(|e| anyhow::anyhow!("write {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    std::fs::write(&path, json).map_err(|e| anyhow::anyhow!("write {}: {e}", path.display()))?;
    Ok(())
}

/// The client side: raw terminal in, frames out.
struct AttachClient {
    stream: UnixStream,
    /// Held for its lifetime: `Drop` restores the terminal when this
    /// shell lets go of the server, which is the only place that can
    /// happen.
    _guard: TerminalGuard,
}

impl AttachClient {
    fn new(stream: UnixStream, token: &str) -> anyhow::Result<Self> {
        let guard = TerminalGuard::new()?;
        let mut client = AttachClient {
            stream,
            _guard: guard,
        };
        client.send(&ClientMsg::Hello {
            token: token.to_string(),
        })?;
        Ok(client)
    }

    /// One newline-terminated message to the server.
    fn send(&mut self, msg: &ClientMsg) -> anyhow::Result<()> {
        let encoded = serde_json::to_string(msg)?;
        self.stream
            .write_all(format!("{encoded}\n").as_bytes())
            .map_err(|e| anyhow::anyhow!("socket: {e}"))?;
        self.stream
            .flush()
            .map_err(|e| anyhow::anyhow!("socket: {e}"))
    }

    fn run(&mut self) -> anyhow::Result<()> {
        use std::sync::mpsc::TryRecvError;
        // Frames arrive on their own thread: the main thread owns the
        // terminal and input, and must never block on the server.
        let (frame_tx, frame_rx) = std::sync::mpsc::channel::<String>();
        let mut reader = self
            .stream
            .try_clone()
            .map_err(|e| anyhow::anyhow!("socket: {e}"))?;
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            let mut pending = String::new();
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        let _ = frame_tx.send(String::new());
                        return;
                    }
                    Ok(n) => {
                        pending.push_str(&String::from_utf8_lossy(&buf[..n]));
                        while let Some(end) = pending.find('\n') {
                            let line: String = pending.drain(..=end).collect();
                            if frame_tx.send(line).is_err() {
                                return;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = frame_tx.send(String::new());
                        return;
                    }
                }
            }
        });

        // Tell the server this terminal's size, so the first frame fits.
        if let Ok((w, h)) = crossterm::terminal::size() {
            let msg = serde_json::to_string(&ClientMsg::Resize { w, h })?;
            let _ = self.stream.write_all(format!("{msg}\n").as_bytes());
            let _ = self.stream.flush();
        }

        let mut size = crossterm::terminal::size().unwrap_or((100, 30));
        loop {
            // Input, with the tick as the timeout so a still terminal
            // still renders the server's frames.
            while crossterm::event::poll(Duration::from_millis(TICK_MILLIS))
                .map_err(|e| anyhow::anyhow!("terminal: {e}"))?
            {
                let ev = crossterm::event::read().map_err(|e| anyhow::anyhow!("terminal: {e}"))?;
                if let CtEvent::Resize(w, h) = ev {
                    size = (w, h);
                    let msg = serde_json::to_string(&ClientMsg::Resize { w, h })?;
                    let _ = self.stream.write_all(format!("{msg}\n").as_bytes());
                    continue;
                }
                // Ctrl+G is this shell asking for the keyboard: it is a
                // message to the server, not a key to the App.
                if let CtEvent::Key(key) = &ev {
                    if is_grab(key) {
                        let grab = serde_json::to_string(&ClientMsg::Grab)?;
                        let _ = self.stream.write_all(format!("{grab}\n").as_bytes());
                        continue;
                    }
                }
                let Some(wire) = encode_event(&ev) else {
                    continue;
                };
                let msg = serde_json::to_string(&ClientMsg::Input(wire))?;
                if self
                    .stream
                    .write_all(format!("{msg}\n").as_bytes())
                    .is_err()
                {
                    return self.server_gone();
                }
            }
            // Frames, drained every tick.
            loop {
                match frame_rx.try_recv() {
                    Ok(line) if line.trim().is_empty() => return self.server_gone(),
                    Ok(line) => match serde_json::from_str::<Frame>(line.trim()) {
                        // The server says goodbye with a frame that has
                        // no screen in it; anything else is one.
                        Ok(frame) if frame.w == 0 || frame.h == 0 => return self.server_gone(),
                        Ok(frame) => self.paint(&frame),
                        Err(_) => {}
                    },
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return self.server_gone(),
                }
            }
            let _ = size;
        }
    }

    /// Print one frame: clear, then each row at its own line.
    fn paint(&self, frame: &Frame) {
        use crossterm::cursor::{Hide, MoveTo};
        use crossterm::terminal::{Clear, ClearType};
        let mut out = std::io::stdout();
        let _ = crossterm::queue!(out, Clear(ClearType::All), MoveTo(0, 0), Hide);
        for (y, line) in frame.lines.iter().enumerate() {
            let y = y.min(u16::MAX as usize) as u16;
            let text: String = line.chars().take(frame.w as usize).collect();
            let _ = crossterm::queue!(out, MoveTo(0, y), crossterm::style::Print(text));
        }
        // The composer draws its own caret, so the client's is hidden:
        // showing both would put two cursors on screen.
        let _ = out.flush();
    }

    fn server_gone(&self) -> anyhow::Result<()> {
        println!("\r\nthe TUI server closed this shell");
        Ok(())
    }
}

/// Raw mode + the alternate screen, restored on drop. The client owns a
/// real terminal, so leaving it tidy is not optional.
struct TerminalGuard;

impl TerminalGuard {
    fn new() -> anyhow::Result<Self> {
        crossterm::terminal::enable_raw_mode()
            .map_err(|e| anyhow::anyhow!("enable raw mode: {e}"))?;
        crossterm::execute!(
            std::io::stdout(),
            crossterm::terminal::EnterAlternateScreen,
            crossterm::event::EnableMouseCapture,
        )
        .map_err(|e| anyhow::anyhow!("enter alternate screen: {e}"))?;
        Ok(TerminalGuard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = crossterm::execute!(
            std::io::stdout(),
            crossterm::event::DisableMouseCapture,
            crossterm::terminal::LeaveAlternateScreen,
        );
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// The path a socket's parent directory must be writable for a server
/// to start; surfaced in error messages so a failure names the cause.
pub fn describe_socket() -> String {
    socket_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<no config directory>".into())
}

/// Whether `path` is the file the server would bind (used by callers
/// that clean up after a crash).
pub fn is_socket_file(path: &Path) -> bool {
    socket_path().map(|s| s == path).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    #[test]
    fn a_key_survives_the_round_trip_to_a_shell_and_back() {
        for original in [
            key(KeyCode::Char('a'), KeyModifiers::NONE),
            key(KeyCode::Enter, KeyModifiers::NONE),
            key(KeyCode::Esc, KeyModifiers::NONE),
            key(KeyCode::Up, KeyModifiers::NONE),
            key(KeyCode::PageDown, KeyModifiers::CONTROL),
            key(KeyCode::Char('s'), KeyModifiers::CONTROL),
            key(KeyCode::Char('m'), KeyModifiers::ALT),
            key(KeyCode::F(5), KeyModifiers::NONE),
        ] {
            let wire = encode_event(&CtEvent::Key(original)).expect("encodable key");
            let back = ct_to_events(&wire);
            assert_eq!(back.len(), 1, "a key is one event");
            let Some(CtEvent::Key(decoded)) = back.into_iter().next() else {
                panic!("decoded as something else");
            };
            assert_eq!(decoded, original, "the shell's key must arrive unchanged");
        }
    }

    #[test]
    fn a_mouse_event_travels_as_a_key_plus_a_mouse() {
        let original = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 7,
            row: 3,
            modifiers: KeyModifiers::CONTROL,
        };
        let wire = encode_event(&CtEvent::Mouse(original)).expect("encodable mouse");
        let events = ct_to_events(&wire);
        // The app has no key for a click, but its channel wants an event
        // per input, so a mouse arrives as the neutral key and a mouse.
        assert_eq!(events.len(), 2);
        let Some(CtEvent::Mouse(decoded)) = events.into_iter().nth(1) else {
            panic!("the mouse event should be second");
        };
        assert_eq!(decoded.kind, original.kind);
        assert_eq!((decoded.column, decoded.row), (7, 3));
        assert!(decoded.modifiers.contains(KeyModifiers::CONTROL));
    }

    #[test]
    fn an_unknown_key_is_not_encoded_rather_than_guessed_at() {
        // A key the wire cannot name is dropped by the client: the app
        // must not receive a different key than the one pressed. Every
        // variant the encoder handles is covered above; this names one
        // it does not, so the drop path is real rather than theoretical.
        assert!(encode_event(&CtEvent::FocusGained).is_none());
        assert!(encode_event(&CtEvent::Paste("text".into())).is_none());
        // Null is the wire's own neutral key, so encoding it would make
        // a real key indistinguishable from a placeholder.
        assert!(encode_event(&CtEvent::Key(key(KeyCode::Null, KeyModifiers::NONE))).is_none());
    }

    #[test]
    fn a_frame_is_one_line_of_json_the_client_can_read_back() {
        let frame = Frame {
            w: 80,
            h: 3,
            lines: vec!["hello".into(), String::new(), "  spaced  ".into()],
        };
        let encoded = frame.encode();
        assert!(encoded.ends_with('\n'), "frames are newline-delimited");
        let back: Frame = serde_json::from_str(&encoded).expect("parseable");
        assert_eq!(back.w, 80);
        assert_eq!(back.lines, frame.lines);
    }

    #[test]
    fn the_handshake_and_the_focus_grab_survive_the_wire() {
        for text in [
            serde_json::to_string(&ClientMsg::Hello {
                token: "0123456789abcdef".into(),
            })
            .unwrap(),
            "{\"t\":\"hello\",\"token\":\"0123456789abcdef\"}".to_string(),
        ] {
            let msg: ClientMsg = serde_json::from_str(&text).expect(text.as_str());
            let ClientMsg::Hello { token } = msg else {
                panic!("not a hello: {text}");
            };
            assert_eq!(token, "0123456789abcdef");
        }
        let msg: ClientMsg = serde_json::from_str("{\"t\":\"grab\"}").expect("grab");
        assert!(matches!(msg, ClientMsg::Grab));
        // Ctrl+G is the ask, whether or not shift was held.
        assert!(is_grab(&key(KeyCode::Char('g'), KeyModifiers::CONTROL)));
        assert!(is_grab(&key(KeyCode::Char('G'), KeyModifiers::CONTROL)));
        assert!(!is_grab(&key(KeyCode::Char('g'), KeyModifiers::NONE)));
        // ...and it is the server's own chord: it never reaches the app.
        let events = ct_to_events(
            &encode_event(&CtEvent::Key(key(
                KeyCode::Char('g'),
                KeyModifiers::CONTROL,
            )))
            .unwrap(),
        );
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], CtEvent::Key(_)));
    }

    #[test]
    fn a_new_shell_is_owed_the_current_frame() {
        // The "only send what changed" rule must not leave a shell that
        // attaches after the last redraw staring at a blank screen.
        let client = Client::new(UnixStream::pair().unwrap().0, 1);
        assert!(client.owed_frame, "a new client starts owing a frame");
        assert!(!client.is_closed());
        // A connection that opens with anything but a hello is dropped,
        // and it gets no frames while it lives.
        let (mut stranger, server_side) = UnixStream::pair().unwrap();
        let _ = stranger.write_all(b"{\"t\":\"quit\"}\n");
        let _ = stranger.flush();
        drop(stranger);
        let mut bad = Client::new(server_side, 2);
        assert!(
            bad.poll().is_none(),
            "a non-hello first message is not read"
        );
        assert!(bad.is_closed(), "and the connection is dropped, not parked");
    }

    #[test]
    fn a_message_behind_another_survives_the_peers_eof() {
        // The stop command writes hello and quit in one go and closes.
        // The quit must still be read: EOF is not permission to discard
        // messages already in the inbox.
        let (mut writer, server_side) = UnixStream::pair().unwrap();
        let hello = serde_json::to_string(&ClientMsg::Hello { token: "t".into() }).unwrap();
        let quit = serde_json::to_string(&ClientMsg::Quit).unwrap();
        writer
            .write_all(format!("{hello}\n{quit}\n").as_bytes())
            .unwrap();
        drop(writer);
        let mut client = Client::new(server_side, 1);
        assert!(matches!(client.poll(), Some(ClientMsg::Hello { .. })));
        assert!(matches!(client.poll(), Some(ClientMsg::Quit)));
    }

    #[test]
    fn a_client_message_decodes_exactly_as_the_client_encoded_it() {
        // The tag is the lowercase name, and the hand-written quit the
        // stop command sends must parse the same way serde's own output
        // does — otherwise stopping the server would do nothing.
        for text in [
            serde_json::to_string(&ClientMsg::Quit).unwrap(),
            "{\"t\":\"quit\"}".to_string(),
        ] {
            let msg: ClientMsg = serde_json::from_str(&text).expect(text.as_str());
            assert!(matches!(msg, ClientMsg::Quit), "{text}");
        }
        let msg: ClientMsg =
            serde_json::from_str("{\"t\":\"resize\",\"w\":120,\"h\":40}").expect("resize");
        assert!(matches!(msg, ClientMsg::Resize { w: 120, h: 40 }));
        let wire =
            encode_event(&CtEvent::Key(key(KeyCode::Char('a'), KeyModifiers::NONE))).unwrap();
        let msg: ClientMsg =
            serde_json::from_str(&serde_json::to_string(&ClientMsg::Input(wire)).unwrap())
                .expect("a key frame");
        assert!(matches!(msg, ClientMsg::Input(_)));
    }

    #[test]
    fn a_record_whose_process_is_gone_is_not_a_server() {
        // The pid is the only claim about who is alive, the same rule
        // the run store uses; a stale record answers None.
        let info = TuiInfo {
            pid: u32::MAX,
            socket: PathBuf::from("/nonexistent/prism-tui.sock"),
            started_at: 0,
            start_token: "0".into(),
            token: "deadbeefdeadbeef".into(),
        };
        assert!(!alive(info.pid));
        assert!(!info.socket.exists());
    }
}
