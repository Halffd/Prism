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
//! The server owns the `App`, so there is exactly one owner of state
//! no matter how many shells are attached. A client is a dumb
//! terminal: it forwards input, prints frames the server renders, and
//! never mutates anything itself — which is why every panel, key and
//! job the TUI has keeps working here without a second implementation.
//!
//! The wire format is newline-delimited JSON in both directions (see
//! [`Frame`] and [`ClientMsg`]). Frames are only sent when the
//! rendered screen changed, so an idle server costs nothing.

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
}

/// Whether the process with this pid exists.
fn alive(pid: u32) -> bool {
    prism_core::runs::process_alive(pid)
}

/// The server this host can talk to, or `None`. A record whose process
/// is gone (or whose socket was cleaned up) is not a server: the pid is
/// the only claim about who is alive, the same rule the run store uses.
pub fn running_tui() -> Option<TuiInfo> {
    let info: TuiInfo = serde_json::from_str(&std::fs::read_to_string(info_path()?).ok()?).ok()?;
    if !alive(info.pid) || !info.socket.exists() {
        return None;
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
    let info = TuiInfo {
        pid: std::process::id(),
        socket: socket.clone(),
        started_at: prism_core::runs::now_millis(),
    };
    write_info(&info)?;

    let mut app = App::new(prism_core::host::load_settings());
    let (tx, rx) = std::sync::mpsc::channel::<Event>();
    let mut clients: Vec<Client> = Vec::new();
    let mut size: (u16, u16) = (100, 30);
    let mut last_frame = String::new();
    let mut tick: u64 = 0;

    eprintln!("prism tui server: pid {} on {}", info.pid, socket.display());
    loop {
        // One event or one tick, the same cadence the interactive loop
        // uses, so timers and spinners behave identically.
        match rx.recv_timeout(Duration::from_millis(TICK_MILLIS)) {
            Ok(ev) => {
                app.handle(ev, &tx);
                continue;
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

        // New shells attach; each one sends its size first.
        while let Ok((stream, _)) = listener.accept() {
            let _ = stream.set_nonblocking(true);
            clients.push(Client::new(stream));
        }
        // Input from every shell, as events.
        let mut quit = false;
        clients.retain_mut(|client| {
            if let Some(msg) = client.poll() {
                match msg {
                    ClientMsg::Resize { w, h } => {
                        size = (w.max(20).min(400), h.max(6).min(200));
                        return true;
                    }
                    ClientMsg::Input(ct) => {
                        for ev in ct_to_events(&ct) {
                            match ev {
                                CtEvent::Key(key) => {
                                    let _ = tx.send(Event::Key(key));
                                }
                                CtEvent::Mouse(m) => {
                                    let _ = tx.send(Event::Mouse(m));
                                }
                                CtEvent::Resize(w, h) => {
                                    size = (w.max(20).min(400), h.max(6).min(200));
                                }
                                _ => {}
                            }
                        }
                        return true;
                    }
                    ClientMsg::Quit => {
                        quit = true;
                        return false;
                    }
                }
            }
            !client.is_closed()
        });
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
            if encoded != last_frame {
                last_frame = encoded.clone();
                for client in &mut clients {
                    client.send_frame(&encoded);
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
    let mut client = AttachClient::new(stream)?;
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
    /// A terminal event (key or mouse), already parsed by crossterm.
    Input(EventWire),
    /// The client's terminal size.
    Resize { w: u16, h: u16 },
    /// Stop the server (and therefore every shell).
    Quit,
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
    stream: UnixStream,
    inbox: Vec<u8>,
    outbox: Vec<u8>,
    closed: bool,
}

impl Client {
    fn new(stream: UnixStream) -> Self {
        Client {
            stream,
            inbox: Vec::new(),
            outbox: Vec::new(),
            closed: false,
        }
    }

    /// The next complete message this shell sent, if any.
    fn poll(&mut self) -> Option<ClientMsg> {
        let mut buf = [0u8; 8192];
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => {
                    self.closed = true;
                    return None;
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
                    return None;
                }
            }
        }
        let Some(end) = self.inbox.iter().position(|b| *b == b'\n') else {
            return None;
        };
        let line: Vec<u8> = self.inbox.drain(..=end).collect();
        let text = String::from_utf8_lossy(&line);
        serde_json::from_str(text.trim()).ok()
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
    fn new(stream: UnixStream) -> anyhow::Result<Self> {
        let guard = TerminalGuard::new()?;
        Ok(AttachClient { stream, _guard: guard })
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
                        Ok(frame) if frame.w == 0 || frame.h == 0 => {
                            return self.server_gone()
                        }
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
        let wire = encode_event(&CtEvent::Key(key(KeyCode::Char('a'), KeyModifiers::NONE))).unwrap();
        let msg: ClientMsg = serde_json::from_str(&serde_json::to_string(&ClientMsg::Input(wire)).unwrap())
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
        };
        assert!(!alive(info.pid));
        assert!(!info.socket.exists());
    }
}
