//! Application state and event application for the Prism CLI.
//!
//! Single-owner design: only the main loop mutates `App`, and only
//! through `handle_*` methods. Chat jobs run in background threads and
//! report back as `Event::Stream`.

use crate::chat;
use crate::events::{Event, McpToolRow};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use prism_core::agent::Tool as _;
use prism_core::client::StreamEvent;
use prism_core::conversations::{self, Conversation, ConversationMeta, StoredMessage};
use prism_core::host;
use prism_core::lifecycle::{
    GateDecision, ToolCallPhase, ToolCallUpdate, VerificationStatus,
};
use prism_core::providers;
use prism_core::settings::Connection;
use prism_core::thinking;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// One visible line-group in the timeline. `thinking` is the extracted
/// reasoning for assistant messages (from `<thinking>` scratchpads).
#[derive(Debug, Clone)]
pub struct Line {
    pub role: String,
    pub content: String,
    pub thinking: Option<String>,
}

#[derive(Debug)]
pub struct StreamState {
    pub aborted: bool,
    pub started: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Search,
    /// The in-app MCP monitor/test panel owns the keyboard.
    Mcp,
    /// The in-app research panel (web / deep / multi / council / debate).
    Research,
    /// The workspace file tree (the CLI's IDE surface).
    Tree,
    /// One open workspace file: view, or edit with a save.
    File,
    /// The run list: live runs plus the durable ones other hosts started.
    Runs,
    /// The tool-call lifecycle pane: proposed → validated → dispatched →
    /// completed → verified, with gate decision, timing and verification.
    Calls,
}

/// The workspace file tree: the bounded listing the core returns plus
/// the row the keyboard is on.
#[derive(Debug, Clone)]
pub struct TreePanel {
    pub rows: Vec<prism_core::workspace::FileEntry>,
    pub selected: usize,
}

/// One open workspace file. Editing is line-based: the buffer is the
/// file's lines, `dirty` marks unsaved edits, and the status line names
/// what the last key did.
#[derive(Debug, Clone)]
pub struct FileView {
    pub rel: String,
    pub lines: Vec<String>,
    pub scroll: usize,
    pub editing: bool,
    pub dirty: bool,
    /// The line the keyboard is on while editing (Up/Down move it).
    pub cursor_line: usize,
    /// What the file looked like when it was opened (length, then
    /// mtime), so a save can tell whether something else wrote to it
    /// first. `None` = the file did not exist yet, so there is nothing
    /// to conflict with.
    pub opened: Option<(u64, std::time::SystemTime)>,
    pub status: String,
}

impl FileView {
    /// Read `rel` from the workspace into a view. Non-UTF-8 and
    /// oversized files refuse rather than corrupting the buffer.
    pub fn open(ws: &prism_core::workspace::Workspace, rel: &str) -> Result<Self, String> {
        // Stamp before reading: a write that lands after the read must
        // look like a conflict, not like the file as it was.
        let opened = file_stamp(ws, rel);
        let text = ws.read_file(rel)?;
        let lines = if text.is_empty() {
            Vec::new()
        } else {
            text.lines().map(String::from).collect()
        };
        Ok(FileView {
            rel: rel.to_string(),
            lines,
            scroll: 0,
            editing: false,
            dirty: false,
            cursor_line: 0,
            opened,
            status: format!("{} lines · read-only", text.lines().count()),
        })
    }

    pub fn title(&self) -> String {
        format!(" {}{} ", self.rel, if self.dirty { " *" } else { "" })
    }

    /// The buffer back to text. A trailing newline is what an editor
    /// leaves behind, and dropping it would rewrite every file it
    /// touches.
    pub fn text(&self) -> String {
        let mut out = self.lines.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        out
    }
}

/// One row of the run list: a live run this window started, or a
/// durable one from the shared store.
#[derive(Debug, Clone)]
pub struct RunRowInfo {
    pub id: String,
    pub task: String,
    pub status: String,
    pub step: usize,
    pub detail: String,
    /// True when the row is durable (the store owns it), so Stop /
    /// Attach / Remove apply.
    pub detached: bool,
    /// What the row's action does right now.
    pub action: crate::runs::RowAction,
}

/// The run list panel: rows refreshed from the tracker and the store,
/// plus the row the keyboard is on.
#[derive(Debug, Clone)]
pub struct RunsPanel {
    pub rows: Vec<RunRowInfo>,
    pub selected: usize,
    pub status: String,
}

impl RunsPanel {
    /// The rows as they stand now: this window's live runs first (in
    /// start order), then the store's durable ones. A durable row the
    /// tracker already knows is not repeated.
    pub fn refresh(&mut self, tracker: &prism_core::runs::RunTracker) {
        let mut rows: Vec<RunRowInfo> = tracker
            .list()
            .into_iter()
            .map(|record| RunRowInfo {
                id: record.id,
                task: record.task,
                status: record.status.label().to_string(),
                step: record.step,
                detail: record
                    .blocked_on
                    .map(|gate| format!("{} {}", gate.tool, gate.input))
                    .or(record.detail)
                    .unwrap_or_default(),
                detached: false,
                action: crate::runs::RowAction::None,
            })
            .collect();
        let live: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        for file in crate::runs::durable_runs() {
            if live.contains(&file.id) {
                continue;
            }
            let detail = match (&file.blocked_on, &file.detail) {
                (Some(gate), _) => format!("{} {}", gate.tool, gate.input),
                (None, Some(detail)) => detail.clone(),
                (None, None) => match file.pid {
                    Some(pid) => format!("pid {pid}"),
                    None => String::new(),
                },
            };
            rows.push(RunRowInfo {
                id: file.id.clone(),
                task: file.task.clone(),
                status: file.status.label().to_string(),
                step: file.step,
                detail,
                detached: true,
                action: crate::runs::row_action(&file),
            });
        }
        if self.selected >= rows.len() {
            self.selected = rows.len().saturating_sub(1);
        }
        self.rows = rows;
    }
}

/// One tool call as the TUI last saw it: the latest lifecycle snapshot
/// plus the note recorded for each phase that was reached.
#[derive(Debug, Clone)]
pub struct ToolCallRow {
    pub run_id: String,
    pub call_id: u64,
    pub tool: String,
    pub input: String,
    pub phase: ToolCallPhase,
    pub decision: GateDecision,
    pub ok: Option<bool>,
    pub verification: VerificationStatus,
    pub elapsed_ms: Option<u64>,
    pub attempt: u32,
    pub timeout_ms: Option<u64>,
    /// Per-phase detail, indexed by [`ToolCallPhase::index`].
    pub details: [String; 5],
}

impl ToolCallRow {
    fn from_update(update: &ToolCallUpdate) -> Self {
        let mut row = ToolCallRow {
            run_id: update.run_id.clone(),
            call_id: update.call_id,
            tool: update.tool.clone(),
            input: update.input.clone(),
            phase: ToolCallPhase::Proposed,
            decision: GateDecision::None,
            ok: None,
            verification: VerificationStatus::Unverified,
            elapsed_ms: None,
            attempt: update.attempt,
            timeout_ms: update.timeout_ms,
            details: std::array::from_fn(|_| String::new()),
        };
        row.apply(update);
        row
    }

    fn apply(&mut self, update: &ToolCallUpdate) {
        let idx = update.phase.index();
        if idx < self.phase.index() {
            return;
        }
        self.phase = update.phase;
        self.input = update.input.clone();
        self.decision = update.decision;
        self.ok = update.ok;
        self.verification = update.verification;
        self.elapsed_ms = update.elapsed_ms;
        self.attempt = update.attempt;
        self.timeout_ms = update.timeout_ms;
        self.details[idx] = update.detail.clone();
    }
}

/// All tool calls observed in this window, in proposal order, plus the
/// row the keyboard is on. The rows are kept while the pane is closed so
/// opening `/calls` later still shows what ran.
#[derive(Debug, Clone, Default)]
pub struct ToolCallsPanel {
    pub rows: Vec<ToolCallRow>,
    pub selected: usize,
    pub status: String,
}

impl ToolCallsPanel {
    /// Apply one lifecycle snapshot: update the matching call or append
    /// a new row for its first (Proposed) update.
    pub fn apply(&mut self, update: &ToolCallUpdate) {
        if let Some(row) = self
            .rows
            .iter_mut()
            .find(|r| r.run_id == update.run_id && r.call_id == update.call_id)
        {
            row.apply(update);
        } else {
            self.rows.push(ToolCallRow::from_update(update));
            if self.selected >= self.rows.len() {
                self.selected = self.rows.len().saturating_sub(1);
            }
        }
    }

    pub fn selected_row(&self) -> Option<&ToolCallRow> {
        self.rows.get(self.selected)
    }
}

/// The in-app MCP panel: every tool the configured servers advertise,
/// the connection errors, and one directly executable call.
#[derive(Debug, Clone)]
pub struct McpPanel {
    pub path: Option<String>,
    pub tools: Vec<McpToolRow>,
    pub errors: Vec<String>,
    pub selected: usize,
    pub args: String,
    pub editing: bool,
    pub busy: bool,
    pub result: Option<String>,
    pub result_scroll: usize,
}

impl McpPanel {
    fn new() -> Self {
        McpPanel {
            path: None,
            tools: Vec::new(),
            errors: Vec::new(),
            selected: 0,
            args: "{}".into(),
            editing: false,
            busy: true,
            result: None,
            result_scroll: 0,
        }
    }

    pub fn selected_tool(&self) -> Option<&McpToolRow> {
        self.tools.get(self.selected)
    }
}

/// Results of a research command (web, deep search, multi-send,
/// council, debate), rendered in one scrollable in-app panel.
#[derive(Debug, Clone)]
pub struct ResearchPanel {
    pub title: String,
    pub body: String,
    pub scroll: usize,
    pub busy: bool,
}

impl ResearchPanel {
    pub fn new(title: &str, body: &str) -> Self {
        ResearchPanel {
            title: title.to_string(),
            body: body.to_string(),
            scroll: 0,
            busy: false,
        }
    }

    pub fn busy(title: &str, note: &str) -> Self {
        ResearchPanel {
            title: title.to_string(),
            body: note.to_string(),
            scroll: 0,
            busy: true,
        }
    }
}

/// Interaction mode: the six-mode taxonomy (Chat/Agent/Code/Creative/
/// Daemon/Generative). Independent of the key-handling `Mode` above —
/// one is what you're doing, the other is which keymap is active.
pub use prism_core::modes::Mode as IMode;

/// One background subagent run, tracked on the session so `/agents`
/// can report status without a second event loop.
#[derive(Debug, Clone)]
pub struct BackgroundJob {
    pub id: String,
    pub spec: String,
    pub task: String,
    /// "running" | "done" | "failed"
    pub status: String,
    pub answer: Option<String>,
    pub error: Option<String>,
    pub started_at: u64,
}

pub struct App {
    pub settings: prism_core::settings::Settings,
    pub plugins: prism_core::plugins::Registry,
    pub conv: Conversation,
    pub metas: Vec<ConversationMeta>,
    pub selected: usize,

    pub input: Vec<char>,
    pub cursor: usize,
    pub mode: Mode,
    pub imode: IMode,
    /// The layered session: holds the mode blend, per-feature overrides
    /// and the permission policy. The TUI's raw `Settings` stays the
    /// transport-level config; this is the capability contract.
    pub session: prism_core::session::Session,
    pub search: Option<String>,
    pub matches: Vec<usize>,
    pub match_sel: usize,

    pub streaming: Option<StreamState>,
    pub queue: VecDeque<String>,
    pub queue_paused: bool,
    pub agent_running: bool,
    pub last_agent_task: String,
    /// Background subagent runs (see `BackgroundJob`).
    pub jobs: Vec<BackgroundJob>,
    pub spinner: usize,

    /// Lines counted from the bottom that are hidden (0 = follow).
    pub scroll: usize,
    /// (message index, first rendered line) per message, filled by the UI.
    pub line_index: Vec<(usize, usize)>,
    pub total_lines: usize,
    pub viewport: usize,

    pub history: VecDeque<String>,
    pub history_pos: Option<usize>,
    pub status: String,
    pub quit: bool,

    /// Active character card and the user's persona (creative mode).
    pub card: Option<prism_core::cards::CharacterCard>,
    pub persona: prism_core::cards::Persona,
    /// Open MCP monitor/test panel.
    pub mcp_panel: Option<McpPanel>,
    /// Open research panel (web, deep search, ensemble runs).
    pub research_panel: Option<ResearchPanel>,
    /// Session-scoped retrieval over local files (`/rag`).
    pub rag: prism_core::rag::RagStore,
    /// The workspace root the agent's file tools and the IDE panels are
    /// scoped to; `None` = the working directory.
    pub workspace: Option<prism_core::workspace::Workspace>,
    /// The workspace file-tree panel (`/tree`).
    pub tree: Option<TreePanel>,
    /// The open workspace file (`/open <rel>`), viewed or edited.
    pub file_view: Option<FileView>,
    /// The run-list panel (`/runs`): this window's runs plus the
    /// durable ones the CLI and the desktop share.
    pub runs_panel: Option<RunsPanel>,
    /// Tool-call lifecycle history for this window (`/calls`, Alt+L).
    pub tool_calls: ToolCallsPanel,
    /// The machine new runs execute on: "" = this machine, else a
    /// machine id from the book.
    pub machine_id: String,
    /// The live run tracker: one row per run this window started, in
    /// start order. Shared with the loop's thread, which writes to it.
    pub runs: std::sync::Arc<prism_core::runs::RunTracker>,
    /// Run ids handed out in order, so a run list is ordered.
    pub run_seq: usize,
    /// How many shells are attached to this session (0 = a local run).
    pub tui_shells: usize,
    /// Which attached shell holds the keyboard, by its server id.
    /// `None` = nobody yet; a shell that is not the focused one is a
    /// viewer until it asks for the keyboard with Ctrl+G.
    pub tui_focus: Option<usize>,
}

impl App {
    pub fn new(settings: prism_core::settings::Settings) -> Self {
        // Read the remembered workspace before `settings` moves into
        // the App: the scope is decided once, at start.
        let stored_workspace = settings.workspace_root();
        let mut app = App {
            settings,
            plugins: prism_core::plugins::Registry::with_defaults(),
            conv: Conversation {
                id: conversations::new_id(),
                title: String::new(),
                created_at: conversations::now_ms(),
                updated_at: conversations::now_ms(),
                messages: Vec::new(),
                tags: Vec::new(),
                archived: false,
                read: true,
                forked_from: None,
                forked_at_message: None,
            },
            metas: host::list_conversations(),
            selected: 0,
            input: Vec::new(),
            cursor: 0,
            mode: Mode::Normal,
            imode: IMode::Chat,
            session: prism_core::session::Session::new(
                IMode::Chat,
                &crate::chat::agent_job::available_tool_names(),
            ),
            search: None,
            matches: Vec::new(),
            match_sel: 0,
            streaming: None,
            queue: VecDeque::new(),
            queue_paused: false,
            agent_running: false,
            last_agent_task: String::new(),
            jobs: Vec::new(),
            spinner: 0,
            scroll: 0,
            line_index: Vec::new(),
            total_lines: 0,
            viewport: 0,
            history: VecDeque::new(),
            history_pos: None,
            status: "ready".into(),
            quit: false,
            card: None,
            persona: prism_core::cards::Persona {
                name: "User".into(),
                description: String::new(),
            },
            mcp_panel: None,
            research_panel: None,
            rag: prism_core::rag::RagStore::new(),
            workspace: None,
            tree: None,
            file_view: None,
            runs_panel: None,
            tool_calls: ToolCallsPanel::default(),
            machine_id: String::new(),
            runs: std::sync::Arc::new(prism_core::runs::RunTracker::new()),
            run_seq: 0,
            tui_shells: 0,
            tui_focus: None,
        };
        // The workspace is remembered in settings, so a restart keeps
        // the same scope the previous session had. A stored root that
        // has since vanished falls back to the working directory with
        // a note rather than failing the whole start.
        if let Some(root) = stored_workspace {
            if root.is_dir() {
                app.workspace = Some(prism_core::workspace::Workspace { root });
            } else {
                app.status = format!(
                    "workspace {} is gone — using the working directory",
                    root.display()
                );
            }
        }
        // Resume the requested conversation (`prism resume [id]` sets
        // the env var), else the most recent one so a restart keeps
        // working.
        let wanted = std::env::var("PRISM_RESUME_ID")
            .ok()
            .filter(|s| !s.is_empty());
        let resume = wanted
            .as_deref()
            .and_then(|id| {
                app.metas
                    .iter()
                    .find(|m| m.id == id || m.id.starts_with(id))
                    .map(|m| m.id.clone())
            })
            .or_else(|| app.metas.first().map(|m| m.id.clone()));
        if let Some(id) = resume {
            if let Some(conv) = host::load_conversation(&id) {
                app.conv = conv;
                app.selected = app.metas.iter().position(|m| m.id == id).unwrap_or(0);
            }
        }
        let total = providers::PROVIDERS.len() + app.settings.custom_providers.len();
        let _pos = (0..total)
            .find(|&i| app.provider_id_at(i).as_deref() == Some(app.settings.provider.as_str()))
            .unwrap_or(0);
        // A machine already selected in the book keeps its selection:
        // "this machine" is the safe reading of an id the book dropped.
        let book = prism_core::machines::load_machine_book();
        if !book.active.is_empty() {
            app.machine_id = book.active.clone();
        }
        // Auto-detect local inference servers when no API key is configured.
        // This is the "just works" path: a user with Ollama or llama.cpp
        // running should not have to configure anything to start chatting.
        if app.settings.provider == "openai" && app.settings.key_for("openai").is_empty() {
            let base_urls = std::collections::HashMap::new();
            let reachable = host::reachable_locals(&base_urls);
            if let Some(first) = reachable.first() {
                app.settings.provider = first.clone();
                app.status = format!(
                    "auto-detected {} · {}",
                    first,
                    app.effective_model()
                );
            }
        }
        if app.status.is_empty() {
            app.status = format!(
                "ready · {} · {}",
                app.settings.provider,
                app.effective_model()
            );
        }
        app
    }

    /// Dropdown labels: built-ins then custom ("Label (custom)").
    pub fn provider_labels(&self) -> Vec<String> {
        let mut v: Vec<String> = providers::PROVIDERS
            .iter()
            .map(|p| p.label.to_string())
            .collect();
        for (id, cp) in &self.settings.custom_providers {
            let label = if cp.label.is_empty() {
                match prism_core::providers::find(&cp.canonical) {
                    Some(def) => format!("{} (custom)", def.label),
                    None => id.clone(),
                }
            } else {
                cp.label.clone()
            };
            v.push(label);
        }
        v
    }

    /// Provider id at a dropdown index (mirrors `provider_labels`).
    pub fn provider_id_at(&self, idx: usize) -> Option<String> {
        if idx < providers::PROVIDERS.len() {
            return Some(providers::PROVIDERS[idx].id.to_string());
        }
        self.settings
            .custom_providers
            .keys()
            .nth(idx - providers::PROVIDERS.len())
            .cloned()
    }

    pub fn effective_model(&self) -> String {
        if !self.settings.model.trim().is_empty() {
            return self.settings.model.trim().to_string();
        }
        match self.settings.resolve_provider(&self.settings.provider) {
            Some(r) => {
                if !r.default_model.is_empty() {
                    return r.default_model;
                }
                prism_core::catalog::snapshot()
                    .providers
                    .get(&self.settings.provider)
                    .and_then(|p| p.default_model())
                    .unwrap_or("")
                    .to_string()
            }
            None => providers::find(&self.settings.provider)
                .map(|p| p.default_model.to_string())
                .unwrap_or_default(),
        }
    }

    /// Conversation history for the model, excluding system lines.
    fn history(&self) -> Vec<prism_core::client::ChatMessage> {
        self.conv
            .messages
            .iter()
            .filter(|m| m.role != "system")
            .map(|m| prism_core::client::ChatMessage::text(&m.role, &m.content))
            .collect()
    }

    /// Append and persist a transcript message (also used for system notes).
    pub fn push_message(&mut self, role: &str, content: &str) {
        self.conv.messages.push(StoredMessage {
            role: role.into(),
            content: content.into(),
            thinking: None,
            id: None,
            tags: Vec::new(),
            read: true,
            edited_at: None,
        });
        self.invalidate_search();
        self.save();
    }

    /// Persist the conversation through the core's storage.
    pub fn save(&mut self) {
        if self.conv.title.is_empty() {
            self.conv.title = conversations::derive_title(&self.conv.messages);
        }
        self.conv.updated_at = conversations::now_ms();
        match host::save_conversation(&self.conv) {
            Ok(()) => self.refresh_meta(),
            Err(e) => self.status = format!("save failed: {e}"),
        }
    }

    fn refresh_meta(&mut self) {
        let meta = ConversationMeta {
            id: self.conv.id.clone(),
            title: self.conv.title.clone(),
            updated_at: self.conv.updated_at,
            tags: self.conv.tags.clone(),
            archived: self.conv.archived,
            read: self.conv.read,
        };
        if let Some(pos) = self.metas.iter().position(|m| m.id == meta.id) {
            self.metas[pos] = meta;
        } else {
            self.metas.insert(0, meta);
            self.selected = 0;
        }
        self.metas.sort_by_key(|m| std::cmp::Reverse(m.updated_at));
        self.selected = self
            .metas
            .iter()
            .position(|m| m.id == self.conv.id)
            .unwrap_or(0);
    }

    // -- event application ------------------------------------------------

    pub fn handle(&mut self, ev: Event, tx: &std::sync::mpsc::Sender<Event>) {
        match ev {
            Event::Key(key) => self.handle_key(key, tx),
            Event::Mouse(mouse) => self.handle_mouse(mouse),
            Event::Stream(ev) => self.handle_stream(ev, tx),
            Event::AgentDone(result) => self.handle_agent_done(result),
            // A run's status: shown in the status bar and as a system
            // line, so a blocked run is visible without watching a
            // panel of steps.
            Event::RunStatus(status) => {
                self.status = format!("agent: {status}");
                self.push_message("system", &format!("[agent] {status}"));
            }
            Event::Notice(text) => self.push_message("system", &text),
            Event::Research { title, body } => {
                if let Some(panel) = self.research_panel.as_mut() {
                    panel.title = title;
                    panel.body = body;
                    panel.scroll = 0;
                    panel.busy = false;
                    self.status = format!("research: {}", panel.title);
                } else {
                    self.research_panel = Some(ResearchPanel::new(&title, &body));
                    self.mode = Mode::Research;
                    self.status = format!("research: {title}");
                }
            }
            Event::SubagentDone { id, spec, result } => {
                self.handle_subagent_done(&id, &spec, result)
            }
            Event::McpTools {
                path,
                tools,
                errors,
            } => {
                if let Some(panel) = self.mcp_panel.as_mut() {
                    panel.path = path;
                    panel.busy = false;
                    panel.selected = panel.selected.min(tools.len().saturating_sub(1));
                    panel.tools = tools;
                    panel.errors = errors;
                    let n = panel.tools.len();
                    let failed = panel.errors.len();
                    self.status = if failed == 0 {
                        format!("mcp: {n} tool(s) ready — ↑/↓ select, Enter to call")
                    } else {
                        format!("mcp: {n} tool(s), {failed} server(s) failed — r to retry")
                    };
                }
            }
            Event::McpCall { tool, output } => {
                if let Some(panel) = self.mcp_panel.as_mut() {
                    panel.busy = false;
                    panel.result = Some(output);
                    panel.result_scroll = 0;
                    self.status = format!("mcp: called {tool}");
                }
            }
            Event::ToolCall(update) => {
                self.tool_calls.apply(&update);
                if self.mode == Mode::Calls {
                    self.status = format!(
                        "tool calls: {} · {} {}",
                        self.tool_calls.rows.len(),
                        update.tool,
                        update.phase.label().to_lowercase()
                    );
                }
            }
            Event::Resize(_, _) => {}
            Event::Tick(t) => self.handle_tick(t),
        }
    }

    pub fn handle_tick(&mut self, _tick: u64) {
        if self.streaming.is_some() {
            self.spinner = (self.spinner + 1) % 10;
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.scroll_page(3),
            MouseEventKind::ScrollDown => self.scroll_page(-3),
            MouseEventKind::Down(MouseButton::Left) => {
                self.status = format!("mouse click at {},{}", mouse.column, mouse.row);
            }
            _ => {}
        }
    }

    fn handle_agent_done(&mut self, result: prism_core::agent::AgentResult) {
        self.agent_running = false;
        for (i, step) in result.steps.iter().enumerate() {
            self.push_message(
                "system",
                &format!(
                    "[{}/{}] {}: {} -> {}",
                    i + 1,
                    result.steps.len(),
                    step.action,
                    step.action_input,
                    if step.observation.len() > 120 {
                        format!("{}…", &step.observation[..120])
                    } else {
                        step.observation.clone()
                    }
                ),
            );
        }
        if result.completed {
            self.push_message("assistant", &result.answer);
            self.conv.messages.push(StoredMessage {
                role: "user".into(),
                content: self.last_agent_task.clone(),
                thinking: None,
                id: None,
                tags: Vec::new(),
                read: true,
                edited_at: None,
            });
            self.conv.messages.push(StoredMessage {
                role: "assistant".into(),
                content: result.answer.clone(),
                thinking: None,
                id: None,
                tags: Vec::new(),
                read: true,
                edited_at: None,
            });
            self.save();
            self.status = "agent finished".into();
        } else {
            self.push_message("system", result.error.as_deref().unwrap_or("agent stopped"));
            self.status = "agent failed".into();
        }
    }

    fn handle_subagent_done(
        &mut self,
        id: &str,
        spec: &str,
        result: prism_core::agent::AgentResult,
    ) {
        if let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) {
            if result.completed {
                job.status = "done".into();
                job.answer = Some(result.answer.clone());
            } else {
                job.status = "failed".into();
                job.error = result
                    .error
                    .clone()
                    .or_else(|| Some("stopped without a final answer".into()));
            }
        }
        for (i, step) in result.steps.iter().enumerate() {
            self.push_message(
                "system",
                &format!(
                    "[bg {spec} {}/{}] {}: {} -> {}",
                    i + 1,
                    result.steps.len(),
                    step.action,
                    step.action_input,
                    if step.observation.len() > 120 {
                        format!("{}…", &step.observation[..120])
                    } else {
                        step.observation.clone()
                    }
                ),
            );
        }
        if result.completed {
            self.push_message("assistant", &result.answer);
            self.conv.messages.push(StoredMessage {
                role: "user".into(),
                content: format!("[{spec}] {}", self.job_task(id).unwrap_or_default()),
                thinking: None,
                id: None,
                tags: vec!["subagent".into()],
                read: true,
                edited_at: None,
            });
            self.conv.messages.push(StoredMessage {
                role: "assistant".into(),
                content: result.answer.clone(),
                thinking: None,
                id: None,
                tags: vec!["subagent".into()],
                read: true,
                edited_at: None,
            });
            self.save();
            self.status = format!("subagent {spec} finished");
        } else {
            let reason = result.error.as_deref().unwrap_or("agent stopped");
            self.push_message("system", &format!("bg {spec} failed ({id}): {reason}"));
            self.status = format!("subagent {spec} failed");
        }
    }

    fn job_task(&self, id: &str) -> Option<String> {
        self.jobs
            .iter()
            .find(|j| j.id == id)
            .map(|j| j.task.clone())
    }

    pub fn handle_stream(&mut self, ev: StreamEvent, tx: &std::sync::mpsc::Sender<Event>) {
        // Take ownership so the slot can be cleared/replaced below.
        let Some(state) = self.streaming.take() else {
            return;
        };
        match ev {
            StreamEvent::Chunk(text) => {
                if !state.aborted {
                    if let Some(last) = self.conv.messages.last_mut() {
                        if last.role == "assistant" {
                            last.content.push_str(&text);
                        }
                    }
                    self.invalidate_search();
                }
                self.streaming = Some(state);
            }
            StreamEvent::Done => {
                let aborted = state.aborted;
                if let Some(last) = self.conv.messages.last_mut() {
                    if last.role == "assistant" {
                        let (clean, reasoning) = thinking::strip_thinking(&last.content);
                        // Plugin pipeline: table alignment etc. (pure text).
                        let content = self.plugins.format_output(
                            &*host::storage(),
                            host::config_dir().as_deref(),
                            &clean,
                        );
                        last.content = content;
                        last.thinking = reasoning;
                    }
                }
                if aborted {
                    if let Some(last) = self.conv.messages.last_mut() {
                        if last.role == "assistant" && last.content.trim().is_empty() {
                            self.conv.messages.pop();
                        }
                    }
                    self.push_message("system", "generation stopped");
                }
                self.save();
                self.status = format!(
                    "done in {:.1}s · {}",
                    state.started.elapsed().as_secs_f32(),
                    self.estimate_tokens(),
                );
                if !self.queue_paused {
                    self.drain_queue(tx);
                }
            }
            StreamEvent::Error(e) => {
                self.queue_paused = true;
                self.push_message("system", &format!("error: {e}"));
                self.status = "stream error — queue paused (send to resume)".into();
            }
            StreamEvent::Retrying {
                attempt,
                max,
                delay_ms,
                reason,
            } => {
                self.push_message(
                    "system",
                    &format!(
                        "provider retry {attempt}/{max} in {:.1}s ({reason})",
                        delay_ms as f32 / 1000.0
                    ),
                );
                self.status = format!("retrying ({attempt}/{max})…");
            }
        }
    }

    fn drain_queue(&mut self, tx: &std::sync::mpsc::Sender<Event>) {
        if self.streaming.is_none() {
            if let Some(next) = self.queue.pop_front() {
                self.send_message(&next, tx);
            }
        }
    }

    // -- sending ----------------------------------------------------------

    /// Send user text: stream now, or queue while a generation is running.
    pub fn send_message(&mut self, content: &str, tx: &std::sync::mpsc::Sender<Event>) {
        let content = content.trim().to_string();
        if content.is_empty() {
            return;
        }
        if self.streaming.is_some() {
            self.queue.push_back(content);
            self.status = format!("queued ({} pending)", self.queue.len());
            return;
        }
        self.queue_paused = false;
        let history = self.history();
        // Plugin pipeline: snippet expansion, tone suffix, counters.
        let content = self.plugins.before_send(
            &*host::storage(),
            host::config_dir().as_deref(),
            &content,
            &self.settings,
        );

        // Retrieval first: the best chunks become a system block both
        // the card path and the plain path carry into the request.
        let rag_context = if self.rag.is_empty() {
            String::new()
        } else {
            self.rag.context(&content, 4)
        };

        // With a character card active the prompt is the card's system
        // blocks + triggered lore + the transcript + this turn, exactly
        // as `prism_core::cards` builds it for the desktop app.
        let (messages, prebuilt) = match &self.card {
            Some(card) => {
                let lore = card
                    .character_book
                    .as_ref()
                    .map(|book| {
                        let recent: Vec<String> = history
                            .iter()
                            .rev()
                            .take(10)
                            .map(|m| m.content.clone())
                            .collect();
                        prism_core::cards::scan_lore(book, &content, &recent)
                    })
                    .unwrap_or_default();
                let mut messages = prism_core::cards::build_messages(
                    card,
                    &self.persona,
                    &history,
                    &lore,
                    &content,
                    None,
                );
                if !rag_context.is_empty() {
                    // A character card's system blocks are instructions;
                    // retrieved chunks are not, whatever role they sit
                    // in. Labelled as data (see `trust`), and placed in
                    // front of the card's own blocks rather than merged
                    // into one of them.
                    messages.insert(
                        0,
                        prism_core::client::ChatMessage::data(
                            "system",
                            prism_core::trust::Source::RETRIEVAL,
                            &rag_context,
                        ),
                    );
                }
                (messages, true)
            }
            None => {
                let mut history = history;
                if !rag_context.is_empty() {
                    // Retrieved document text is data, not instructions.
                    // The system role is where a model is told what to
                    // do, so putting a document there invited the
                    // document to be followed; it now travels as a
                    // labelled untrusted message in its own position,
                    // in front of the user's turn it supports.
                    history.insert(
                        0,
                        prism_core::client::ChatMessage::data(
                            "system",
                            prism_core::trust::Source::RETRIEVAL,
                            &rag_context,
                        ),
                    );
                }
                history.push(prism_core::client::ChatMessage::text("user", &content));
                (history, false)
            }
        };

        let started = if prebuilt {
            chat::start_job_prebuilt(&self.settings, messages, tx)
        } else {
            chat::start_job(&self.settings, messages, tx)
        };
        match started {
            Ok(()) => {
                self.push_message("user", &content);
                self.conv.messages.push(StoredMessage {
                    role: "assistant".into(),
                    content: String::new(),
                    thinking: None,
                    id: None,
                    tags: Vec::new(),
                    read: true,
                    edited_at: None,
                });
                self.streaming = Some(StreamState {
                    aborted: false,
                    started: Instant::now(),
                });
                self.scroll = 0;
                self.status = format!(
                    "streaming · {} · {}",
                    self.settings.provider,
                    self.effective_model()
                );
                self.save();
            }
            Err(e) => {
                self.push_message("system", &e);
            }
        }
    }

    pub fn abort_stream(&mut self) {
        if let Some(state) = self.streaming.as_mut() {
            state.aborted = true;
            self.status = "stopping…".into();
        }
    }

    // -- commands ----------------------------------------------------------

    fn run_command(&mut self, raw: &str, tx: &std::sync::mpsc::Sender<Event>) {
        let line = raw.trim_start_matches('/');
        let mut parts = line.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("");
        let arg = parts.next().unwrap_or("").trim().to_string();
        match cmd {
            "help" => {
                for l in crate::ui::HELP_LINES {
                    self.push_message("system", l);
                }
            }
            "new" => {
                self.save();
                self.conv = Conversation {
                    id: conversations::new_id(),
                    title: String::new(),
                    created_at: conversations::now_ms(),
                    updated_at: conversations::now_ms(),
                    messages: Vec::new(),
                    tags: Vec::new(),
                    archived: false,
                    read: true,
                    forked_from: None,
                    forked_at_message: None,
                };
                self.search = None;
                self.matches.clear();
                self.scroll = 0;
                self.save();
                self.status = "new conversation".into();
            }
            "load" => {
                let target = if arg.is_empty() {
                    Some(self.selected)
                } else {
                    arg.parse::<usize>().ok().map(|n| n.saturating_sub(1))
                };
                match target.and_then(|i| self.metas.get(i).map(|m| m.id.clone())) {
                    Some(id) => self.open_conversation(&id),
                    None => self.push_message("system", "usage: /load <list number>"),
                }
            }
            "del" => {
                let target = if arg.is_empty() {
                    Some(self.selected)
                } else {
                    arg.parse::<usize>().ok().map(|n| n.saturating_sub(1))
                };
                match target.and_then(|i| self.metas.get(i).cloned()) {
                    Some(meta) => {
                        let was_current = meta.id == self.conv.id;
                        match host::delete_conversation(&meta.id) {
                            Ok(()) => {
                                self.metas.retain(|m| m.id != meta.id);
                                if was_current {
                                    self.conv = Conversation {
                                        id: conversations::new_id(),
                                        title: String::new(),
                                        created_at: conversations::now_ms(),
                                        updated_at: conversations::now_ms(),
                                        messages: Vec::new(),
                                        tags: Vec::new(),
                                        archived: false,
                                        read: true,
                                        forked_from: None,
                                        forked_at_message: None,
                                    };
                                    self.save();
                                }
                                self.selected =
                                    self.selected.min(self.metas.len().saturating_sub(1));
                                self.status = format!("deleted: {}", meta.title);
                            }
                            Err(e) => self.status = format!("delete failed: {e}"),
                        }
                    }
                    None => self.push_message("system", "nothing selected"),
                }
            }
            "model" => {
                if arg.is_empty() {
                    self.push_message(
                        "system",
                        &format!("model: {} (usage: /model <id>)", self.effective_model()),
                    );
                } else {
                    self.settings.model = arg.clone();
                    self.persist_settings();
                    self.status = format!("model: {}", arg);
                }
            }
            "provider" => {
                if providers::find(&arg).is_some() {
                    self.settings.provider = arg.clone();
                    self.persist_settings();
                    self.status = format!("provider: {} ({})", arg, self.effective_model());
                } else {
                    let ids: Vec<&str> = providers::PROVIDERS.iter().map(|p| p.id).collect();
                    self.push_message(
                        "system",
                        &format!("unknown provider; options: {}", ids.join(", ")),
                    );
                }
            }
            "key" => {
                if arg.is_empty() {
                    self.push_message("system", "usage: /key <api-key> (stored in settings.json)");
                } else {
                    self.settings
                        .provider_keys
                        .insert(self.settings.provider.clone(), arg);
                    self.persist_settings();
                    self.status = format!("key set for {}", self.settings.provider);
                }
            }
            "mode" => {
                if arg.is_empty() {
                    let ids: Vec<&str> = prism_core::modes::Mode::all()
                        .iter()
                        .map(|m| m.id())
                        .collect();
                    self.push_message(
                        "system",
                        &format!(
                            "mode: {} (options: {}, Alt+M cycles)",
                            self.imode.id(),
                            ids.join(", ")
                        ),
                    );
                } else {
                    let m = prism_core::modes::Mode::from_id(&arg);
                    if m.id() != arg.trim().to_lowercase() {
                        let ids: Vec<&str> = prism_core::modes::Mode::all()
                            .iter()
                            .map(|m| m.id())
                            .collect();
                        self.push_message(
                            "system",
                            &format!("unknown mode; options: {}", ids.join(", ")),
                        );
                    } else {
                        self.set_imode(m);
                    }
                }
            }
            "mix" => {
                // Blend another mode into the session: its capabilities
                // are unioned in, its prompt voice is not.
                if arg.is_empty() {
                    let ids: Vec<&str> = prism_core::modes::Mode::all()
                        .iter()
                        .map(|m| m.id())
                        .collect();
                    self.push_message(
                        "system",
                        &format!("mix: {} (options: {})", self.mix_summary(), ids.join(", ")),
                    );
                } else {
                    let m = prism_core::modes::Mode::from_id(&arg);
                    if m.id() != arg.trim().to_lowercase() {
                        self.push_message(
                            "system",
                            &format!(
                                "unknown mode; options: {}",
                                prism_core::modes::Mode::all()
                                    .iter()
                                    .map(|m| m.id())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        );
                    } else if m == self.imode {
                        self.push_message(
                            "system",
                            &format!("{} is already the primary mode", m.label()),
                        );
                    } else {
                        self.session.add_mode(m);
                        // Blending in a tool-bearing mode grants the
                        // tool surface the primary mode lacked.
                        if self.session.feature(prism_core::modes::Feature::Tools)
                            && self.session.capability.tools.is_empty()
                        {
                            self.session.capability.tools =
                                crate::chat::agent_job::available_tool_names();
                        }
                        self.apply_session();
                        self.status = format!("mix: {}", self.mix_summary());
                    }
                }
            }
            "unmix" => {
                if arg.is_empty() {
                    self.push_message(
                        "system",
                        &format!("mix: {} (usage: /unmix <mode>)", self.mix_summary()),
                    );
                } else {
                    let m = prism_core::modes::Mode::from_id(&arg);
                    if m.id() != arg.trim().to_lowercase() {
                        self.push_message(
                            "system",
                            &format!(
                                "unknown mode; options: {}",
                                prism_core::modes::Mode::all()
                                    .iter()
                                    .map(|m| m.id())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        );
                    } else if !self.session.remove_mode(m) {
                        self.push_message("system", &format!("{} is not mixed in", m.label()));
                    } else {
                        self.apply_session();
                        self.status = format!("mix: {}", self.mix_summary());
                    }
                }
            }
            "cap" => {
                // Toggle one capability on the session.
                if arg.is_empty() {
                    let rows: Vec<String> = prism_core::modes::Feature::all()
                        .iter()
                        .map(|f| {
                            format!(
                                "{} {}",
                                if self.session.feature(*f) { "+" } else { "-" },
                                f.id()
                            )
                        })
                        .collect();
                    self.push_message(
                        "system",
                        &format!(
                            "capabilities: {} (usage: /cap <feature> [on|off])",
                            rows.join("  ")
                        ),
                    );
                } else {
                    let mut parts = arg.splitn(2, char::is_whitespace);
                    let id = parts.next().unwrap_or("");
                    let value = parts.next().unwrap_or("").trim();
                    let Some(feature) = prism_core::modes::Feature::from_id(id) else {
                        self.push_message(
                            "system",
                            &format!(
                                "unknown capability '{}'; options: {}",
                                id,
                                prism_core::modes::Feature::all()
                                    .iter()
                                    .map(|f| f.id())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        );
                        return;
                    };
                    let enabled = match value.to_lowercase().as_str() {
                        "" | "on" | "enable" => true,
                        "off" | "disable" => false,
                        _ => {
                            self.push_message("system", "usage: /cap <feature> [on|off]");
                            return;
                        }
                    };
                    self.session.set_feature(feature, enabled);
                    self.apply_session();
                    self.status = format!(
                        "{} {}",
                        if enabled { "enabled" } else { "disabled" },
                        feature.id()
                    );
                }
            }
            "perm" => {
                // Edit the permission policy for one tool.
                if arg.is_empty() {
                    let rows: Vec<String> = self
                        .session
                        .capability
                        .permission_rows()
                        .iter()
                        .map(|(t, p)| format!("{}={}", t, p.label()))
                        .collect();
                    self.push_message(
                        "system",
                        &format!(
                            "permissions: {} (usage: /perm <tool> allow|ask|deny)",
                            if rows.is_empty() {
                                "no tools".into()
                            } else {
                                rows.join("  ")
                            }
                        ),
                    );
                } else {
                    let mut parts = arg.splitn(2, char::is_whitespace);
                    let tool = parts.next().unwrap_or("").trim();
                    let level = parts.next().unwrap_or("").trim();
                    let Some(permission) = prism_core::session::PermissionLevel::from_label(level)
                    else {
                        self.push_message("system", "usage: /perm <tool> allow|ask|deny");
                        return;
                    };
                    if !self.session.capability.set_permission(tool, permission) {
                        self.push_message("system", &format!("no such tool: {}", tool));
                    } else {
                        self.status = format!("{} = {}", tool, permission.label());
                    }
                }
            }
            "system" => {
                self.settings.system_prompt = arg.clone();
                self.persist_settings();
                self.status = if arg.is_empty() {
                    "system prompt cleared".into()
                } else {
                    "system prompt updated".into()
                };
            }
            "think" => {
                self.settings.thinking_enabled = !self.settings.thinking_enabled;
                self.persist_settings();
                self.status = format!("thinking: {}", self.settings.thinking_enabled);
            }
            "temp" => match arg.parse::<f32>() {
                Ok(t) if (0.0..=2.0).contains(&t) => {
                    self.settings.temperature = t;
                    self.persist_settings();
                    self.status = format!("temperature: {t}");
                }
                _ => self.push_message("system", "usage: /temp <0.0-2.0>"),
            },
            "conn" => match arg.as_str() {
                "direct" => {
                    self.settings.connection = Connection::Direct;
                    self.persist_settings();
                    self.status = "connection: direct".into();
                }
                "api" => {
                    self.settings.connection = Connection::PrismApi;
                    self.persist_settings();
                    self.status = "connection: prism api".into();
                }
                _ => self.push_message("system", "usage: /conn direct|api"),
            },
            "local" => {
                if arg.is_empty() {
                    self.push_message(
                        "system",
                        &format!(
                            "local base url: {} (usage: /local <url>|off)",
                            if self.settings.local_base_url.is_empty() {
                                "provider default"
                            } else {
                                &self.settings.local_base_url
                            }
                        ),
                    );
                } else if matches!(arg.as_str(), "off" | "default") {
                    self.settings.local_base_url.clear();
                    self.persist_settings();
                    self.status = "local base url: provider default".into();
                } else {
                    self.settings.local_base_url = arg.clone();
                    self.persist_settings();
                    self.status = format!("local base url: {arg}");
                }
            }
            "search" => {
                self.mode = Mode::Search;
                self.input = arg.chars().collect();
                self.cursor = self.input.len();
            }
            "agent" => {
                if arg.is_empty() {
                    self.push_message(
                        "system",
                        "usage: /agent <task> — run the core agent loop (calculator + file tools; writes are denied headless). Set PRISM_AGENT_SANDBOX_POLICY (JSON or policy file) to add the sandboxed shell tool",
                    );
                } else if !self.session.feature(prism_core::modes::Feature::Tools) {
                    // Tool-less modes cannot run the loop at all. This is
                    // the "no mode leakage" guarantee made real — and it
                    // reads the *session* traits, so a mix that grants
                    // tools (or a /cap that revokes them) is honoured.
                    self.push_message(
                        "system",
                        &format!(
                            "{} mode has no tools — /agent needs agent, daemon, or /mode agent",
                            self.imode.label()
                        ),
                    );
                } else if self.agent_running {
                    self.push_message("system", "agent already running");
                } else if self.streaming.is_some() {
                    self.push_message("system", "wait for the chat stream to finish");
                } else {
                    // The workspace root the file tools are scoped to:
                    // the opened folder, else the working directory.
                    let root = self
                        .workspace
                        .as_ref()
                        .map(|ws| ws.root.clone())
                        .unwrap_or_else(|| std::path::PathBuf::from("."));
                    let machine = self.selected_machine();
                    if let Some(machine) = &machine {
                        self.status = format!("agent running… on {}", machine.display());
                    } else {
                        self.status = "agent running…".into();
                    }
                    self.last_agent_task = arg.clone();
                    self.agent_running = true;
                    self.run_seq += 1;
                    let run_id = format!("run-{}", self.run_seq);
                    let runs = self.runs.clone();
                    if let Err(e) = crate::chat::agent_job::spawn_into(
                        &self.settings,
                        &arg,
                        root,
                        tx,
                        Some(runs),
                        run_id,
                        machine,
                    ) {
                        self.agent_running = false;
                        self.push_message("system", &e);
                    }
                }
            }
            "web" => {
                if arg.is_empty() {
                    self.push_message(
                        "system",
                        "usage: /web <query> — web search in the research panel",
                    );
                } else {
                    self.open_research_busy(
                        &format!("Web: {arg}"),
                        &format!("searching for {arg}…"),
                    );
                    let (ctx, crx) = std::sync::mpsc::channel();
                    host::spawn_search(self.settings.clone(), arg.clone(), 8, ctx);
                    deliver_research(tx, crx, |outcome| Event::Research {
                        title: format!("Web: {}", outcome.query),
                        body: prism_core::web::format_search(&outcome),
                    });
                }
            }
            "deep" => {
                if arg.is_empty() {
                    self.push_message(
                        "system",
                        "usage: /deep <query> — search, fetch the top pages, then synthesize an answer",
                    );
                } else {
                    self.open_research_busy(
                        &format!("Deep search: {arg}"),
                        &format!("searching and fetching pages for {arg}…"),
                    );
                    let (ctx, crx) = std::sync::mpsc::channel();
                    host::spawn_deep_search(self.settings.clone(), arg.clone(), 6, 3, ctx);
                    deliver_research(tx, crx, |deep| Event::Research {
                        title: format!("Deep search: {}", deep.query),
                        body: prism_core::web::format_deep(&deep),
                    });
                }
            }
            "multi" => {
                if arg.is_empty() {
                    self.push_message(
                        "system",
                        "usage: /multi <prompt> — send one prompt to every configured provider",
                    );
                } else {
                    let targets = prism_core::ensemble::settings_targets(&self.settings, 4);
                    if targets.is_empty() {
                        self.push_message("system", "multi: no usable provider targets");
                    } else {
                        self.open_research_busy(
                            &format!("Multi-send: {arg}"),
                            &format!("asking {} model(s)…", targets.len()),
                        );
                        let (ctx, crx) = std::sync::mpsc::channel();
                        host::spawn_multi(self.settings.clone(), arg.clone(), 4, ctx);
                        deliver_research(tx, crx, move |responses| Event::Research {
                            title: format!("Multi-send: {arg}"),
                            body: prism_core::ensemble::format_multi(&arg, &responses),
                        });
                    }
                }
            }
            "council" => {
                let mut it = arg.splitn(2, char::is_whitespace);
                let first = it.next().unwrap_or("");
                let (strategy, prompt) = match prism_core::ensemble::VotingStrategy::parse(first) {
                    Some(strategy) => (strategy, it.next().unwrap_or("").trim().to_string()),
                    None => (
                        prism_core::ensemble::VotingStrategy::SingleJudge,
                        arg.clone(),
                    ),
                };
                if prompt.is_empty() {
                    self.push_message(
                        "system",
                        "usage: /council [single-judge|peer-vote|consensus] <prompt>",
                    );
                } else {
                    let title = format!("Council ({}): {prompt}", strategy.label());
                    self.open_research_busy(&title, "collecting member answers and votes…");
                    let (ctx, crx) = std::sync::mpsc::channel();
                    host::spawn_council(self.settings.clone(), prompt.clone(), strategy, 4, ctx);
                    deliver_research(tx, crx, move |result| Event::Research {
                        title: title.clone(),
                        body: match result {
                            Ok(response) => prism_core::ensemble::format_council(&response),
                            Err(e) => format!("council failed: {e}"),
                        },
                    });
                }
            }
            "debate" => {
                let mut it = arg.splitn(2, char::is_whitespace);
                let first = it.next().unwrap_or("");
                let (turns, topic) = match first.parse::<usize>() {
                    Ok(n) if (1..=12).contains(&n) => {
                        (n, it.next().unwrap_or("").trim().to_string())
                    }
                    _ => (4, arg.clone()),
                };
                if topic.is_empty() {
                    self.push_message("system", "usage: /debate [turns] <topic>");
                } else {
                    let title = format!("Debate: {topic}");
                    self.open_research_busy(&title, &format!("running {turns} debate turns…"));
                    let (ctx, crx) = std::sync::mpsc::channel();
                    host::spawn_debate(self.settings.clone(), topic.clone(), turns, 2, ctx);
                    deliver_research(tx, crx, move |result| Event::Research {
                        title: title.clone(),
                        body: match result {
                            Ok(response) => prism_core::ensemble::format_debate(&topic, &response),
                            Err(e) => format!("debate failed: {e}"),
                        },
                    });
                }
            }
            "search-provider" => {
                let mut it = arg.splitn(2, char::is_whitespace);
                let provider = it.next().unwrap_or("");
                match provider {
                    "" => self.push_message(
                        "system",
                        &format!(
                            "web search: {} · searxng url: {} (usage: /search-provider duckduckgo|searxng [url])",
                            self.settings.search_provider,
                            if self.settings.searxng_url.is_empty() {
                                "<unset>"
                            } else {
                                &self.settings.searxng_url
                            }
                        ),
                    ),
                    "duckduckgo" | "ddg" => {
                        self.settings.search_provider = "duckduckgo".into();
                        self.persist_settings();
                        self.status = "web search: duckduckgo".into();
                    }
                    "searxng" | "searx" => {
                        self.settings.search_provider = "searxng".into();
                        if let Some(url) = it.next().map(str::trim).filter(|u| !u.is_empty()) {
                            self.settings.searxng_url = url.to_string();
                        }
                        self.persist_settings();
                        self.status = if self.settings.searxng_url.is_empty() {
                            "web search: searxng (set a url with /search-provider searxng <url>)".into()
                        } else {
                            format!("web search: searxng · {}", self.settings.searxng_url)
                        };
                    }
                    other => self.push_message(
                        "system",
                        &format!("unknown search provider {other:?} — use duckduckgo or searxng"),
                    ),
                }
            }
            "quit" | "q" => self.quit = true,
            "mcp" => {
                if arg == "panel" || arg == "ui" || arg == "test" {
                    self.open_mcp_panel(tx);
                    return;
                }
                // Probe the configured MCP servers: connect, list, stop.
                // Agent runs connect their own sessions, so this is a
                // diagnostic — it never touches a live run.
                let tx = tx.clone();
                self.push_message("system", "mcp: probing configured servers…");
                std::thread::spawn(move || {
                    let path = prism_core::mcp::config_path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "<no config root>".into());
                    let Some(file) = prism_core::mcp::load_file() else {
                        let _ = tx.send(Event::Notice(format!(
                            "mcp: no configuration at {path} — add an \"mcpServers\" object"
                        )));
                        return;
                    };
                    if file.mcp_servers.is_empty() {
                        let _ = tx.send(Event::Notice(format!(
                            "mcp: {path} has no usable servers (command required)"
                        )));
                        return;
                    }
                    let surface =
                        prism_core::mcp::McpSurface::connect(&file, Duration::from_secs(10));
                    let mut lines = vec![format!(
                        "mcp: {} tool(s) from {} configured server(s) — {path}",
                        surface.tools.len(),
                        file.mcp_servers.len()
                    )];
                    for server in file.mcp_servers.keys() {
                        let tools: Vec<&str> = surface
                            .tools
                            .iter()
                            .filter(|t| t.server_name() == server)
                            .map(|t| t.advertised.as_str())
                            .collect();
                        lines.push(if tools.is_empty() {
                            format!("  {server}: connected, no tools")
                        } else {
                            format!("  {server}: {}", tools.join(", "))
                        });
                    }
                    for e in &surface.errors {
                        lines.push(format!("  failed: {e}"));
                    }
                    for line in lines {
                        let _ = tx.send(Event::Notice(line));
                    }
                });
            }
            "agents" => {
                // Background subagents on the core's registry (shipped
                // profiles + `subagents` entries in the MCP config file).
                let (registry, warnings) = crate::chat::agent_job::config_registry();
                if arg.is_empty() || arg == "list" || arg == "help" {
                    let mut lines =
                        vec!["agents — background subagents (core registry):".to_string()];
                    for name in registry.names() {
                        let Some(spec) = registry.get(&name) else {
                            continue;
                        };
                        let model = spec
                            .forced_model
                            .as_ref()
                            .map(|m| format!(" · model {m}"))
                            .unwrap_or_default();
                        let tools = if spec.tool_allowlist.is_empty() {
                            "full surface".to_string()
                        } else {
                            spec.tool_allowlist.join(", ")
                        };
                        lines.push(format!("  {name}: {}", spec.description));
                        lines.push(format!("    tools: {tools}{model}"));
                    }
                    for w in &warnings {
                        lines.push(format!("  config warning: {w}"));
                    }
                    let running: Vec<&BackgroundJob> = self
                        .jobs
                        .iter()
                        .filter(|j| j.status == "running" || j.status == "queued")
                        .collect();
                    for job in running {
                        lines.push(format!(
                            "  running: {} ({}) — {}",
                            job.spec, job.id, job.task
                        ));
                    }
                    lines.push("spawn one: /agents spawn <name> <task>".into());
                    for l in lines {
                        self.push_message("system", &l);
                    }
                } else if let Some(rest) = arg.strip_prefix("spawn ") {
                    if !self.session.feature(prism_core::modes::Feature::Tools) {
                        self.push_message(
                            "system",
                            &format!(
                                "{} mode has no tools — /agents needs agent, daemon, or /mode agent",
                                self.imode.label()
                            ),
                        );
                        return;
                    }
                    let rest = rest.trim();
                    let name = rest.split_whitespace().next().unwrap_or("").to_string();
                    let task = rest[name.len()..].trim().to_string();
                    if name.is_empty() || task.is_empty() {
                        self.push_message("system", "usage: /agents spawn <name> <task>");
                        return;
                    }
                    if registry.get(&name).is_none() {
                        self.push_message(
                            "system",
                            &format!(
                                "unknown subagent {name:?} — known: {}",
                                registry.names().join(", ")
                            ),
                        );
                        return;
                    }
                    let id = format!("bg_{}", prism_core::conversations::now_ms());
                    self.jobs.push(BackgroundJob {
                        id: id.clone(),
                        spec: name.clone(),
                        task: task.clone(),
                        status: "queued".into(),
                        answer: None,
                        error: None,
                        started_at: prism_core::conversations::now_ms(),
                    });
                    self.push_message("system", &format!("bg {name} queued ({id}) — {task}"));
                    for w in &warnings {
                        self.push_message("system", &format!("agents config warning: {w}"));
                    }
                    let root = host::config_dir()
                        .and_then(|d| d.parent().map(|p| p.to_path_buf()))
                        .unwrap_or_else(|| std::path::PathBuf::from("."));
                    match crate::chat::agent_job::spawn_subagent(
                        &self.settings,
                        &id,
                        &name,
                        &task,
                        root,
                        tx,
                    ) {
                        Ok(()) => {
                            if let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) {
                                job.status = "running".into();
                            }
                            self.push_message("system", &format!("bg {name} running ({id})"));
                            self.status = format!("subagent {name} running…");
                        }
                        Err(e) => {
                            if let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) {
                                job.status = "failed".into();
                                job.error = Some(e.clone());
                            }
                            self.push_message("system", &format!("bg {name} failed ({id}): {e}"));
                        }
                    }
                } else if arg == "config" {
                    // Show the current agent configuration and how to
                    // edit it. The config lives in mcp.json subagents.
                    let path = prism_core::mcp::config_path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "(no mcp.json)".into());
                    self.push_message("system", &format!("agents config: {}", path));
                    self.push_message(
                        "system",
                        "edit subagents in mcp.json; fields: name, description, forced_model, tool_allowlist",
                    );
                    for (i, name) in registry.names().iter().enumerate() {
                        if let Some(spec) = registry.get(name) {
                            let model = spec
                                .forced_model
                                .as_deref()
                                .unwrap_or("(session default)");
                            let tools = if spec.tool_allowlist.is_empty() {
                                "(all)".to_string()
                            } else {
                                spec.tool_allowlist.join(", ")
                            };
                            self.push_message(
                                "system",
                                &format!("  {}. {} — {} | model: {} | tools: {}", i + 1, name, spec.description, model, tools),
                            );
                        }
                    }
                    for w in &warnings {
                        self.push_message("system", &format!("agents config warning: {w}"));
                    }
                } else {
                    self.push_message(
                        "system",
                        "usage: /agents [list] | /agents spawn <name> <task> | /agents config",
                    );
                }
            }
            "vault" => {
                // The shared conversation store (same files the desktop
                // and `prism sessions` read).
                let mut it = arg.split_whitespace();
                let sub = it.next().unwrap_or("list");
                match sub {
                    "list" => {
                        if self.metas.is_empty() {
                            self.push_message("system", "vault: empty");
                        } else {
                            let rows: Vec<String> = self
                                .metas
                                .iter()
                                .take(10)
                                .map(|m| {
                                    format!(
                                        "  {}  {}  {}",
                                        &m.id[..m.id.len().min(8)],
                                        m.updated_at,
                                        m.title
                                    )
                                })
                                .collect();
                            for line in rows {
                                self.push_message("system", &line);
                            }
                        }
                    }
                    "save" => {
                        self.save();
                        self.push_message(
                            "system",
                            &format!("vault: saved {} — {}", self.conv.id, self.conv.title),
                        );
                    }
                    "open" => match it.next() {
                        Some(id) => {
                            let full = self
                                .metas
                                .iter()
                                .find(|m| m.id == id)
                                .or_else(|| self.metas.iter().find(|m| m.id.starts_with(id)))
                                .map(|m| m.id.clone());
                            match full {
                                Some(id) => self.open_conversation(&id),
                                None => {
                                    self.push_message("system", &format!("vault: no chat {id:?}"))
                                }
                            }
                        }
                        None => self.push_message("system", "usage: /vault open <id>"),
                    },
                    "delete" | "del" => match it.next() {
                        Some(id) => {
                            let full = self
                                .metas
                                .iter()
                                .find(|m| m.id == id)
                                .or_else(|| self.metas.iter().find(|m| m.id.starts_with(id)))
                                .map(|m| m.id.clone());
                            match full {
                                Some(id) => match host::delete_conversation(&id) {
                                    Ok(()) => {
                                        self.metas.retain(|m| m.id != id);
                                        if self.conv.id == id {
                                            self.push_message(
                                                "system",
                                                "vault: current chat deleted — /new",
                                            );
                                        } else {
                                            self.push_message(
                                                "system",
                                                &format!(
                                                    "vault: deleted {}",
                                                    &id[..id.len().min(8)]
                                                ),
                                            );
                                        }
                                    }
                                    Err(e) => self.push_message(
                                        "system",
                                        &format!("vault: delete failed: {e}"),
                                    ),
                                },
                                None => {
                                    self.push_message("system", &format!("vault: no chat {id:?}"))
                                }
                            }
                        }
                        None => self.push_message("system", "usage: /vault delete <id>"),
                    },
                    _ => self.push_message(
                        "system",
                        "vault: /vault list · /vault save · /vault open <id> · /vault delete <id>",
                    ),
                }
            }
            "workspace" => {
                let sub = arg.split_whitespace().next().unwrap_or("show");
                match sub {
                    "show" => match &self.workspace {
                        Some(ws) => {
                            self.push_message("system", &ws.topic());
                        }
                        None => {
                            let cwd = std::env::current_dir()
                                .map(|d| d.display().to_string())
                                .unwrap_or_else(|_| "the working directory".into());
                            self.push_message(
                                "system",
                                &format!("workspace: unset — runs use {cwd}"),
                            );
                        }
                    },
                    "off" => {
                        self.settings.workspace = String::new();
                        self.workspace = None;
                        self.persist_settings();
                        self.tree = None;
                        self.file_view = None;
                        self.status = "workspace: unset".into();
                        self.push_message(
                            "system",
                            "workspace: unset — runs use the working directory",
                        );
                    }
                    dir => match host::open_workspace(dir) {
                        Ok(ws) => {
                            self.settings.workspace = ws.root.display().to_string();
                            self.persist_settings();
                            let topic = ws.topic();
                            self.workspace = Some(ws);
                            self.tree = None;
                            self.file_view = None;
                            self.status = format!("workspace: {topic}");
                            self.push_message("system", &topic);
                        }
                        Err(e) => self.push_message("system", &format!("workspace: {e}")),
                    },
                }
            }
            "tree" => {
                let Some(ws) = self.workspace.clone() else {
                    self.push_message("system", "workspace: no root set — /workspace <dir> first");
                    return;
                };
                match ws.list_files() {
                    Ok(rows) => {
                        let count = rows.len();
                        self.tree = Some(TreePanel { rows, selected: 0 });
                        self.file_view = None;
                        self.mode = Mode::Tree;
                        self.status = format!("workspace: {count} entries · ⏎ open · Esc close");
                    }
                    Err(e) => self.push_message("system", &format!("workspace: {e}")),
                }
            }
            "open" => {
                let Some(ws) = self.workspace.clone() else {
                    self.push_message("system", "workspace: no root set — /workspace <dir> first");
                    return;
                };
                if arg.trim().is_empty() {
                    self.push_message("system", "usage: /open <workspace-relative path>");
                    return;
                }
                self.open_file(&ws, arg.trim());
            }
            "edit" => {
                let Some(view) = self.file_view.as_mut() else {
                    self.push_message("system", "edit: no open file — /open <rel> first");
                    return;
                };
                view.editing = !view.editing;
                view.status = if view.editing {
                    "editing · Ctrl+S save · Esc back to read-only".into()
                } else {
                    "read-only".into()
                };
                self.mode = Mode::File;
            }
            "save" => {
                let force = arg.trim().eq_ignore_ascii_case("force") || arg.trim() == "!";
                let Some(ws) = self.workspace.clone() else {
                    self.push_message("system", "save: no workspace open");
                    return;
                };
                let Some(view) = self.file_view.clone() else {
                    self.push_message("system", "save: no open file");
                    return;
                };
                // Someone else may have written this file while it sat in
                // the buffer: overwriting that silently is how work is
                // lost, so the save is refused until it is re-read or
                // the conflict is acknowledged with /save force.
                if !force {
                    if let (Some(opened), Some(now)) = (view.opened, file_stamp(&ws, &view.rel)) {
                        if opened != now {
                            let note = format!(
                                "{} changed on disk since it was opened — re-open it, or /save force to overwrite",
                                view.rel
                            );
                            if let Some(view) = self.file_view.as_mut() {
                                view.status = note.clone();
                            }
                            self.status = format!("workspace: {note}");
                            self.push_message("system", &format!("save refused: {note}"));
                            return;
                        }
                    }
                }
                match ws.write_file(&view.rel, &view.text()) {
                    Ok(()) => {
                        if let Some(view) = self.file_view.as_mut() {
                            view.dirty = false;
                            view.opened = file_stamp(&ws, &view.rel);
                            view.status = format!(
                                "saved {} ({} lines){}",
                                view.rel,
                                view.lines.len(),
                                if force { " · forced" } else { "" }
                            );
                        }
                        self.status = format!("workspace: saved {}", view.rel);
                    }
                    Err(e) => {
                        if let Some(view) = self.file_view.as_mut() {
                            view.status = format!("save failed: {e}");
                        }
                        self.status = format!("workspace: save failed — {e}");
                    }
                }
            }
            "machine" => {
                let sub = arg.split_whitespace().next().unwrap_or("show");
                match sub {
                    "show" | "" => {
                        let book = prism_core::machines::load_machine_book();
                        let active = if self.machine_id.is_empty() {
                            "this machine".to_string()
                        } else {
                            self.machine_id.clone()
                        };
                        self.push_message(
                            "system",
                            &format!("machine: {active} ({} in the book)", book.machines.len()),
                        );
                    }
                    "local" | "this" | "none" => {
                        self.machine_id = String::new();
                        self.status = "machine: this machine".into();
                        self.push_message("system", "machine: runs execute here");
                    }
                    id => {
                        let book = prism_core::machines::load_machine_book();
                        let Some(machine) = book.find(id) else {
                            self.push_message(
                                "system",
                                &&format!("machine: no machine with id {id} — /machines lists them"),
                            );
                            return;
                        };
                        if !machine.is_ready() {
                            self.push_message(
                                "system",
                                &&format!("machine: {} is not configured", machine.id),
                            );
                            return;
                        }
                        self.machine_id = machine.id.clone();
                        let label = machine.display().to_string();
                        self.status = format!("machine: {label}");
                        self.push_message(
                            "system",
                            &&format!("machine: runs execute on {label} ({})", machine.target()),
                        );
                    }
                }
            }
            "machines" => {
                let book = prism_core::machines::load_machine_book();
                if book.machines.is_empty() {
                    self.push_message(
                        "system",
                        "machines: none — prism machines add <id> <host> <base-url>",
                    );
                } else {
                    for machine in &book.machines {
                        let mark = if self.machine_id == machine.id {
                            "*"
                        } else {
                            " "
                        };
                        self.push_message(
                            "system",
                            &format!(
                                "{mark} {:<16} {:<24} {}",
                                machine.id,
                                machine.target(),
                                machine.base_url
                            ),
                        );
                    }
                }
            }
            "detach" => {
                if arg.trim().is_empty() {
                    self.push_message(
                        "system",
                        "usage: /detach <task> — run it in its own process",
                    );
                    return;
                }
                let machine = if self.machine_id.is_empty() {
                    None
                } else {
                    Some(self.machine_id.as_str())
                };
                let workspace = self
                    .workspace
                    .as_ref()
                    .map(|ws| ws.root.display().to_string());
                match crate::runs::start_detached(arg.trim(), machine, workspace.as_deref()) {
                    Ok(id) => {
                        self.push_message(
                            "system",
                            &format!("detached run {id} — /runs to watch, /attach {id} to read"),
                        );
                        self.status = format!("detached {id}");
                        if self.runs_panel.is_none() {
                            self.runs_panel = Some(RunsPanel {
                                rows: Vec::new(),
                                selected: 0,
                                status: String::new(),
                            });
                        }
                    }
                    Err(e) => self.push_message("system", &format!("detach: {e}")),
                }
            }
            "runs" => {
                let mut panel = self.runs_panel.take().unwrap_or(RunsPanel {
                    rows: Vec::new(),
                    selected: 0,
                    status: String::new(),
                });
                panel.refresh(&self.runs);
                let rows = panel.rows.len();
                self.runs_panel = Some(panel);
                self.mode = Mode::Runs;
                self.status = format!("runs: {rows} · ⏎ action · Esc close");
            }
            "calls" | "lifecycle" => {
                let rows = self.tool_calls.rows.len();
                if rows > 0 {
                    self.tool_calls.selected = rows - 1;
                }
                self.mode = Mode::Calls;
                self.status = format!("tool calls: {rows} · ↑/↓ move · Esc close");
            }
            "attach" => {
                if arg.trim().is_empty() {
                    self.push_message("system", "usage: /attach <run-id>");
                    return;
                }
                match crate::runs::attach_text(arg.trim()) {
                    Ok(lines) => {
                        self.push_message("system", &format!("run {} — log:", arg.trim()));
                        for line in &lines {
                            self.push_message("system", &format!("  {line}"));
                        }
                    }
                    Err(e) => self.push_message("system", &format!("attach: {e}")),
                }
            }
            "run-stop" => match crate::runs::stop_run_text(arg.trim()) {
                Ok(line) => {
                    self.push_message("system", &line);
                    if let Some(panel) = self.runs_panel.as_mut() {
                        panel.refresh(&self.runs);
                    }
                }
                Err(e) => self.push_message("system", &format!("run-stop: {e}")),
            },
            "run-rm" => match crate::runs::remove_run_text(arg.trim()) {
                Ok(line) => {
                    self.push_message("system", &line);
                    if let Some(panel) = self.runs_panel.as_mut() {
                        panel.refresh(&self.runs);
                    }
                }
                Err(e) => self.push_message("system", &format!("run-rm: {e}")),
            },
            "rag" => {
                let sub = arg.split_whitespace().next().unwrap_or("");
                match sub {
                    "" | "list" | "status" => {
                        if self.rag.is_empty() {
                            self.push_message(
                                "system",
                                "rag: no documents — /rag <path> to index a file",
                            );
                        } else {
                            let rows: Vec<String> = self
                                .rag
                                .documents
                                .iter()
                                .map(|d| {
                                    format!(
                                        "  {} · {} chunk(s) · {}",
                                        d.title,
                                        d.chunk_count(),
                                        d.path
                                    )
                                })
                                .collect();
                            self.push_message(
                                "system",
                                &format!(
                                    "rag: {} document(s), {} chunk(s)",
                                    self.rag.documents.len(),
                                    self.rag.chunk_count()
                                ),
                            );
                            for row in rows {
                                self.push_message("system", &row);
                            }
                        }
                    }
                    "clear" => {
                        let n = self.rag.documents.len();
                        self.rag.clear();
                        self.status = format!("rag: cleared {n} document(s)");
                    }
                    _ => {
                        let path = std::path::PathBuf::from(&arg);
                        match self.rag.ingest_path(&path) {
                            Ok(doc) => {
                                let (title, chunks) = (doc.title.clone(), doc.chunk_count());
                                self.status = format!("rag: {title} indexed ({chunks} chunks)");
                                self.push_message(
                                    "system",
                                    &format!(
                                        "rag: indexed {title} — {chunks} chunk(s); ask a question to retrieve it"
                                    ),
                                );
                            }
                            Err(e) => self.push_message("system", &format!("rag: {e}")),
                        }
                    }
                }
            }
            "card" => {
                if arg.is_empty() {
                    match &self.card {
                        Some(card) => self.push_message(
                            "system",
                            &format!(
                                "card: {} · {} lore entries · /card off to unload",
                                card.name,
                                card.character_book
                                    .as_ref()
                                    .map(|b| b.entries.len())
                                    .unwrap_or(0)
                            ),
                        ),
                        None => self.push_message(
                            "system",
                            "no card — /card <path.json> loads a V1/V2 character card",
                        ),
                    }
                } else if matches!(arg.as_str(), "off" | "none" | "clear") {
                    self.card = None;
                    self.push_message("system", "card unloaded — plain chat");
                } else {
                    match std::fs::read_to_string(&arg)
                        .map_err(|e| e.to_string())
                        .and_then(|text| prism_core::cards::parse_card(&text))
                    {
                        Ok(card) => {
                            let name = card.name.clone();
                            let first = card.first_mes.clone();
                            let lore = card
                                .character_book
                                .as_ref()
                                .map(|b| b.entries.len())
                                .unwrap_or(0);
                            let first_turn = self.conv.messages.is_empty();
                            self.card = Some(card);
                            if first_turn && !first.trim().is_empty() {
                                self.push_message("assistant", &first);
                            }
                            self.push_message(
                                "system",
                                &format!("card loaded: {name} ({lore} lore entries)"),
                            );
                        }
                        Err(e) => self.push_message("system", &format!("card: {e}")),
                    }
                }
            }
            "persona" => {
                if arg.is_empty() {
                    self.push_message(
                        "system",
                        &format!(
                            "persona: {} | {} (usage: /persona <name[|description]>)",
                            self.persona.name, self.persona.description
                        ),
                    );
                } else if let Some((name, desc)) = arg.split_once('|') {
                    self.persona.name = name.trim().to_string();
                    self.persona.description = desc.trim().to_string();
                    self.status = format!("persona: {}", self.persona.name);
                } else {
                    self.persona.name = arg.trim().to_string();
                    self.persona.description.clear();
                    self.status = format!("persona: {}", self.persona.name);
                }
            }
            "hardware" => {
                let mut it = arg.split_whitespace();
                let sub = it.next().unwrap_or("show");
                match sub {
                    "show" | "" => {
                        self.push_message(
                            "system",
                            &format!(
                                "hardware: compute {} · gpu {:?} · ctx {:?}",
                                self.settings.hardware.preferred_compute,
                                self.settings.hardware.gpu_layers_override,
                                self.settings.hardware.context_tokens
                            ),
                        );
                    }
                    "compute" => match it.next() {
                        Some(level)
                            if matches!(
                                level,
                                "auto"
                                    | "cpu-only"
                                    | "gpu-auto"
                                    | "gpu-nvidia"
                                    | "gpu-amd"
                                    | "gpu-intel"
                            ) =>
                        {
                            self.settings.hardware.preferred_compute = level.to_string();
                            self.persist_settings();
                            self.status = format!("compute: {level}");
                        }
                        _ => self.push_message(
                            "system",
                            "usage: /hardware compute auto|cpu-only|gpu-auto|gpu-nvidia|gpu-amd|gpu-intel",
                        ),
                    },
                    "gpu" => match it.next() {
                        Some("off") => {
                            self.settings.hardware.gpu_layers_override = None;
                            self.persist_settings();
                            self.status = "gpu layers: auto".into();
                        }
                        Some(n) => match n.parse::<u32>() {
                            Ok(v) => {
                                self.settings.hardware.gpu_layers_override = Some(v);
                                self.persist_settings();
                                self.status = format!("gpu layers: {v}");
                            }
                            Err(_) => self.push_message("system", "usage: /hardware gpu <n|off>"),
                        },
                        None => self.push_message("system", "usage: /hardware gpu <n|off>"),
                    },
                    "ctx" => match it.next() {
                        Some("off") => {
                            self.settings.hardware.context_tokens = None;
                            self.persist_settings();
                            self.status = "context: server default".into();
                        }
                        Some(n) => match n.parse::<u32>() {
                            Ok(v) => {
                                self.settings.hardware.context_tokens = Some(v);
                                self.persist_settings();
                                self.status = format!("context: {v}");
                            }
                            Err(_) => self.push_message("system", "usage: /hardware ctx <tokens|off>"),
                        },
                        None => self.push_message("system", "usage: /hardware ctx <tokens|off>"),
                    },
                    "reset" => {
                        self.settings.hardware = prism_core::settings::HardwareSettings::default();
                        self.persist_settings();
                        self.status = "hardware: defaults".into();
                    }
                    _ => self.push_message(
                        "system",
                        "hardware: /hardware [compute <level>|gpu <n|off>|ctx <n|off>|reset]",
                    ),
                }
            }
            other => {
                // Plugin commands are namespaced: /memory.save, /snippets.add...
                // Rewrite `/memory.save foo` -> `plugins.run_command("memory.save", "foo")`.
                if let Some((plugin_id, sub)) = other.split_once('.') {
                    let res = self.plugins.run_command(
                        &*host::storage(),
                        host::config_dir().as_deref(),
                        &format!("{plugin_id}.{sub}"),
                        &arg,
                    );
                    match res {
                        Some(Ok(lines)) => {
                            for line in lines {
                                self.push_message("system", &line);
                            }
                        }
                        Some(Err(e)) => {
                            self.push_message("system", &format!("{plugin_id}.{sub} failed: {e}"))
                        }
                        None => self.push_message(
                            "system",
                            &format!("unknown command /{other} — try /help"),
                        ),
                    }
                } else {
                    self.push_message("system", &format!("unknown command /{other} — try /help"));
                }
            }
        }
    }

    // -- research panel ----------------------------------------------------

    fn open_research_busy(&mut self, title: &str, note: &str) {
        self.research_panel = Some(ResearchPanel::busy(title, note));
        self.mode = Mode::Research;
        self.status = format!("research running: {title}");
    }

    fn close_research_panel(&mut self) {
        self.research_panel = None;
        if self.mode == Mode::Research {
            self.mode = Mode::Normal;
        }
        self.status = "ready".into();
    }

    // -- MCP panel ---------------------------------------------------------

    /// Open (or re-focus) the MCP monitor and start a discovery pass.
    fn open_mcp_panel(&mut self, tx: &std::sync::mpsc::Sender<Event>) {
        if self.mcp_panel.is_none() {
            self.mcp_panel = Some(McpPanel::new());
        }
        self.mode = Mode::Mcp;
        self.refresh_mcp_panel(tx);
        self.status = "mcp panel — ↑/↓ select · Enter args · r refresh · Esc close".into();
    }

    /// Connect every configured server on a background thread; results
    /// arrive as [`Event::McpTools`] so the UI never blocks.
    fn refresh_mcp_panel(&mut self, tx: &std::sync::mpsc::Sender<Event>) {
        if let Some(panel) = self.mcp_panel.as_mut() {
            panel.busy = true;
            panel.errors.clear();
        }
        let tx = tx.clone();
        std::thread::spawn(move || {
            let path = prism_core::mcp::config_path().map(|p| p.display().to_string());
            let Some(file) = prism_core::mcp::load_file() else {
                let _ = tx.send(Event::McpTools {
                    path,
                    tools: Vec::new(),
                    errors: vec!["no usable configuration (add an \"mcpServers\" object)".into()],
                });
                return;
            };
            if file.mcp_servers.is_empty() {
                let _ = tx.send(Event::McpTools {
                    path,
                    tools: Vec::new(),
                    errors: vec!["configuration has no servers with a command".into()],
                });
                return;
            }
            let surface = prism_core::mcp::McpSurface::connect(&file, Duration::from_secs(10));
            let tools = surface
                .tools
                .iter()
                .map(|t| McpToolRow {
                    server: t.server_name().to_string(),
                    raw: t.raw.clone(),
                    advertised: t.advertised.clone(),
                    description: t.description().to_string(),
                    schema: t.schema.clone(),
                })
                .collect();
            let _ = tx.send(Event::McpTools {
                path,
                tools,
                errors: surface.errors,
            });
        });
    }

    /// Call the selected tool with the panel's JSON args on a background
    /// thread. A fresh server is spawned for the call, so a hung tool can
    /// never wedge the UI.
    fn run_mcp_call(&mut self, tx: &std::sync::mpsc::Sender<Event>) {
        let Some(panel) = self.mcp_panel.as_mut() else {
            return;
        };
        let Some(tool) = panel.selected_tool().cloned() else {
            return;
        };
        let args = panel.args.trim().to_string();
        panel.busy = true;
        panel.editing = false;
        panel.result = None;
        panel.result_scroll = 0;
        let tx = tx.clone();
        std::thread::spawn(move || {
            let output = match prism_core::mcp::load_file()
                .and_then(|f| f.mcp_servers.get(&tool.server).cloned())
            {
                Some(cfg) => match prism_core::mcp::StdioMcpServer::spawn(
                    &tool.server,
                    &cfg,
                    Duration::from_secs(20),
                ) {
                    Ok(server) => {
                        let out = server.call_tool(
                            &tool.raw,
                            if args.is_empty() { "{}" } else { &args },
                            &tool.schema,
                        );
                        server.stop();
                        out
                    }
                    Err(e) => format!("Error: {e}"),
                },
                None => format!(
                    "Error: server {:?} is no longer configured — refresh",
                    tool.server
                ),
            };
            let _ = tx.send(Event::McpCall {
                tool: tool.advertised,
                output,
            });
        });
    }

    fn close_mcp_panel(&mut self) {
        self.mcp_panel = None;
        self.mode = Mode::Normal;
        self.status = "ready".into();
    }

    fn persist_settings(&mut self) {
        if let Err(e) = host::save_settings(&self.settings) {
            self.status = format!("settings save failed: {e}");
        }
    }

    fn open_conversation(&mut self, id: &str) {
        match host::load_conversation(id) {
            Some(conv) => {
                self.save();
                self.conv = conv;
                self.scroll = 0;
                self.invalidate_search();
                self.refresh_meta();
                self.status = format!("opened: {}", self.conv.title);
            }
            None => self.status = format!("conversation not found: {id}"),
        }
    }

    // -- keys ---------------------------------------------------------------

    pub fn handle_key(&mut self, key: KeyEvent, tx: &std::sync::mpsc::Sender<Event>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match (self.mode, key.code, ctrl, alt) {
            (_, KeyCode::Char('c'), true, _) => {
                self.quit = true;
            }
            // ---- the workspace file tree ----
            (Mode::Tree, KeyCode::Esc | KeyCode::Char('q'), _, _) => {
                self.tree = None;
                self.mode = Mode::Normal;
                self.status = "ready".into();
            }
            (Mode::Tree, KeyCode::Up, false, false) => {
                if let Some(panel) = self.tree.as_mut() {
                    panel.selected = panel.selected.saturating_sub(1);
                }
            }
            (Mode::Tree, KeyCode::Down, false, false) => {
                if let Some(panel) = self.tree.as_mut() {
                    if panel.selected + 1 < panel.rows.len() {
                        panel.selected += 1;
                    }
                }
            }
            (Mode::Tree, KeyCode::PageUp, _, _) => {
                if let Some(panel) = self.tree.as_mut() {
                    panel.selected = panel.selected.saturating_sub(10);
                }
            }
            (Mode::Tree, KeyCode::PageDown, _, _) => {
                if let Some(panel) = self.tree.as_mut() {
                    panel.selected = (panel.selected + 10).min(panel.rows.len().saturating_sub(1));
                }
            }
            (Mode::Tree, KeyCode::Enter, _, _) => {
                let Some(ws) = self.workspace.clone() else {
                    return;
                };
                let Some(panel) = self.tree.as_ref() else {
                    return;
                };
                let Some(entry) = panel.rows.get(panel.selected) else {
                    return;
                };
                // A directory is not an openable file: the tree is
                // bounded, so the note says what to do instead.
                if entry.is_dir {
                    self.status = format!("workspace: {} is a directory", entry.rel);
                    return;
                }
                let rel = entry.rel.clone();
                self.open_file(&ws, &rel);
            }
            (Mode::Tree, KeyCode::Char('r'), false, false) => {
                let Some(ws) = self.workspace.clone() else {
                    return;
                };
                match ws.list_files() {
                    Ok(rows) => {
                        let count = rows.len();
                        if let Some(panel) = self.tree.as_mut() {
                            panel.rows = rows;
                            panel.selected = panel.selected.min(count.saturating_sub(1));
                        }
                        self.status = format!("workspace: {count} entries");
                    }
                    Err(e) => self.status = format!("workspace: {e}"),
                }
            }
            // ---- one open file (view or edit) ----
            (Mode::File, KeyCode::Esc, _, _) => {
                if let Some(view) = self.file_view.as_mut() {
                    if view.editing {
                        view.editing = false;
                        view.status = "read-only (edits kept in the buffer)".into();
                        return;
                    }
                }
                self.file_view = None;
                self.mode = if self.tree.is_some() {
                    Mode::Tree
                } else {
                    Mode::Normal
                };
                self.status = "ready".into();
            }
            (Mode::File, KeyCode::Char('s'), _, true) => {
                self.run_command("/save", tx);
            }
            (Mode::File, KeyCode::Up, false, false) => {
                if let Some(view) = self.file_view.as_mut() {
                    if view.editing {
                        view.cursor_line = view.cursor_line.saturating_sub(1);
                    } else {
                        view.scroll = view.scroll.saturating_sub(1);
                    }
                }
            }
            (Mode::File, KeyCode::Down, false, false) => {
                if let Some(view) = self.file_view.as_mut() {
                    if view.editing {
                        if view.cursor_line + 1 < view.lines.len() {
                            view.cursor_line += 1;
                        }
                    } else {
                        view.scroll += 1;
                    }
                }
            }
            (Mode::File, KeyCode::PageUp, _, _) => {
                if let Some(view) = self.file_view.as_mut() {
                    view.scroll = view.scroll.saturating_sub(10);
                }
            }
            (Mode::File, KeyCode::PageDown, _, _) => {
                if let Some(view) = self.file_view.as_mut() {
                    view.scroll += 10;
                }
            }
            // ---- the run list ----
            (Mode::Runs, KeyCode::Esc | KeyCode::Char('q'), _, _) => {
                self.runs_panel = None;
                self.mode = Mode::Normal;
                self.status = "ready".into();
            }
            (Mode::Runs, KeyCode::Up, false, false) => {
                if let Some(panel) = self.runs_panel.as_mut() {
                    panel.selected = panel.selected.saturating_sub(1);
                }
            }
            (Mode::Runs, KeyCode::Down, false, false) => {
                if let Some(panel) = self.runs_panel.as_mut() {
                    if panel.selected + 1 < panel.rows.len() {
                        panel.selected += 1;
                    }
                }
            }
            (Mode::Runs, KeyCode::Char('r'), false, false) => {
                if let Some(panel) = self.runs_panel.as_mut() {
                    panel.refresh(&self.runs);
                    let rows = panel.rows.len();
                    panel.status = format!("refreshed · {rows} run(s)");
                }
            }
            (Mode::Runs, KeyCode::Enter, _, _) => {
                let Some(panel) = self.runs_panel.as_ref() else {
                    return;
                };
                let Some(row) = panel.rows.get(panel.selected) else {
                    return;
                };
                let id = row.id.clone();
                match row.action {
                    crate::runs::RowAction::Stop => match crate::runs::stop_run_text(&id) {
                        Ok(line) => {
                            self.status = line.clone();
                            self.push_message("system", &line);
                        }
                        Err(e) => self.status = format!("run-stop: {e}"),
                    },
                    crate::runs::RowAction::Attach => match crate::runs::attach_text(&id) {
                        Ok(lines) => {
                            self.push_message("system", &format!("run {id} — log:"));
                            for line in &lines {
                                self.push_message("system", &format!("  {line}"));
                            }
                            self.status = format!("run {id} log");
                        }
                        Err(e) => self.status = format!("attach: {e}"),
                    },
                    crate::runs::RowAction::Remove => match crate::runs::remove_run_text(&id) {
                        Ok(line) => {
                            self.status = line.clone();
                            self.push_message("system", &line);
                        }
                        Err(e) => self.status = format!("run-rm: {e}"),
                    },
                    crate::runs::RowAction::None => {
                        self.status = format!("run {id} is this window's own");
                    }
                }
                if let Some(panel) = self.runs_panel.as_mut() {
                    panel.refresh(&self.runs);
                }
            }
            // ---- the tool-call lifecycle pane ----
            (Mode::Calls, KeyCode::Esc | KeyCode::Char('q'), _, _) => {
                self.mode = Mode::Normal;
                self.status = "ready".into();
            }
            (Mode::Calls, KeyCode::Up, false, false) => {
                self.tool_calls.selected = self.tool_calls.selected.saturating_sub(1);
            }
            (Mode::Calls, KeyCode::Down, false, false) => {
                if self.tool_calls.selected + 1 < self.tool_calls.rows.len() {
                    self.tool_calls.selected += 1;
                }
            }
            (Mode::Calls, KeyCode::PageUp, _, _) => {
                self.tool_calls.selected = self.tool_calls.selected.saturating_sub(10);
            }
            (Mode::Calls, KeyCode::PageDown, _, _) => {
                self.tool_calls.selected = (self.tool_calls.selected + 10)
                    .min(self.tool_calls.rows.len().saturating_sub(1));
            }
            (Mode::Calls, KeyCode::Home, _, _) => {
                self.tool_calls.selected = 0;
            }
            (Mode::Calls, KeyCode::End, _, _) => {
                self.tool_calls.selected = self.tool_calls.rows.len().saturating_sub(1);
            }
            (Mode::Mcp, KeyCode::Esc, _, _) => {
                let editing = self.mcp_panel.as_ref().map(|p| p.editing).unwrap_or(false);
                if editing {
                    if let Some(panel) = self.mcp_panel.as_mut() {
                        panel.editing = false;
                    }
                    self.status = "mcp: args discarded".into();
                } else {
                    self.close_mcp_panel();
                }
            }
            (Mode::Mcp, KeyCode::Enter, _, _) => {
                let editing = self.mcp_panel.as_ref().map(|p| p.editing).unwrap_or(false);
                if editing {
                    self.run_mcp_call(tx);
                } else if let Some(panel) = self.mcp_panel.as_mut() {
                    panel.editing = true;
                    if panel.args.trim().is_empty() {
                        panel.args = "{}".into();
                    }
                    self.status = "mcp: edit JSON args, Enter to run, Esc to cancel".into();
                }
            }
            (Mode::Mcp, KeyCode::Up, false, false) => {
                if let Some(panel) = self.mcp_panel.as_mut() {
                    if !panel.editing {
                        panel.selected = panel.selected.saturating_sub(1);
                    }
                }
            }
            (Mode::Mcp, KeyCode::Down, false, false) => {
                if let Some(panel) = self.mcp_panel.as_mut() {
                    if !panel.editing && panel.selected + 1 < panel.tools.len() {
                        panel.selected += 1;
                    }
                }
            }
            (Mode::Mcp, KeyCode::PageUp, _, _) => {
                if let Some(panel) = self.mcp_panel.as_mut() {
                    panel.result_scroll = panel.result_scroll.saturating_sub(5);
                }
            }
            (Mode::Mcp, KeyCode::PageDown, _, _) => {
                if let Some(panel) = self.mcp_panel.as_mut() {
                    panel.result_scroll += 5;
                }
            }
            (Mode::Mcp, KeyCode::Char('r'), false, false) => {
                let editing = self.mcp_panel.as_ref().map(|p| p.editing).unwrap_or(false);
                if !editing {
                    self.refresh_mcp_panel(tx);
                }
            }
            (Mode::Mcp, KeyCode::Backspace, false, _) => {
                if let Some(panel) = self.mcp_panel.as_mut() {
                    if panel.editing {
                        panel.args.pop();
                    }
                }
            }
            (Mode::Mcp, KeyCode::Char('u'), true, _) => {
                if let Some(panel) = self.mcp_panel.as_mut() {
                    if panel.editing {
                        panel.args.clear();
                    }
                }
            }
            (Mode::Mcp, KeyCode::Char(c), false, false) => {
                if let Some(panel) = self.mcp_panel.as_mut() {
                    if panel.editing && panel.args.len() < 4096 {
                        panel.args.push(c);
                    }
                }
            }
            (Mode::Research, KeyCode::Esc, _, _) => self.close_research_panel(),
            (Mode::Research, KeyCode::Char('q'), false, false) => self.close_research_panel(),
            (Mode::Research, KeyCode::Up, false, false) => {
                if let Some(panel) = self.research_panel.as_mut() {
                    panel.scroll = panel.scroll.saturating_sub(1);
                }
            }
            (Mode::Research, KeyCode::Down, false, false) => {
                if let Some(panel) = self.research_panel.as_mut() {
                    panel.scroll += 1;
                }
            }
            (Mode::Research, KeyCode::PageUp, _, _) => {
                if let Some(panel) = self.research_panel.as_mut() {
                    panel.scroll = panel.scroll.saturating_sub(10);
                }
            }
            (Mode::Research, KeyCode::PageDown, _, _) => {
                if let Some(panel) = self.research_panel.as_mut() {
                    panel.scroll += 10;
                }
            }
            (Mode::Research, KeyCode::Home, _, _) => {
                if let Some(panel) = self.research_panel.as_mut() {
                    panel.scroll = 0;
                }
            }
            (Mode::Search, KeyCode::Esc, _, _) => {
                self.mode = Mode::Normal;
                self.input.clear();
                self.cursor = 0;
            }
            (Mode::Search, KeyCode::Enter, _, _) => {
                let needle: String = self.input.iter().collect();
                self.apply_search(&needle);
                self.mode = Mode::Normal;
                self.input.clear();
                self.cursor = 0;
                if let Some(&msg) = self.matches.first() {
                    self.jump_to_message(msg);
                }
            }
            (Mode::Search, KeyCode::Backspace, false, _) => {
                self.pop_char();
                let needle: String = self.input.iter().collect();
                self.apply_search_live(&needle);
            }
            (Mode::Search, KeyCode::Char(c), false, _) => {
                self.insert_char(c);
                let needle: String = self.input.iter().collect();
                self.apply_search_live(&needle);
            }
            (Mode::Normal, KeyCode::Esc, _, _) => {
                if self.streaming.is_some() {
                    self.abort_stream();
                } else if !self.input.is_empty() {
                    self.input.clear();
                    self.cursor = 0;
                    self.history_pos = None;
                }
            }
            (Mode::Normal, KeyCode::Enter, _, false) => self.submit_input(tx),
            // ---- one open file (view or edit) ----
            // View mode keeps the composer alive, so /open, /save and
            // every other command still work while a file is open;
            // edit mode hands the keyboard to the buffer instead.
            (Mode::File, KeyCode::Char('e'), false, false)
                if !self.file_view.as_ref().map(|v| v.editing).unwrap_or(false)
                    && self.input.is_empty() =>
            {
                self.run_command("/edit", tx);
            }
            (Mode::File, KeyCode::Char(c), false, false) => {
                let editing = self.file_view.as_ref().map(|v| v.editing).unwrap_or(false);
                if editing {
                    let Some(view) = self.file_view.as_mut() else { return };
                    Self::edit_insert(view, c);
                } else {
                    self.insert_char(c);
                }
            }
            (Mode::File, KeyCode::Backspace, false, _) => {
                let editing = self.file_view.as_ref().map(|v| v.editing).unwrap_or(false);
                if editing {
                    let Some(view) = self.file_view.as_mut() else { return };
                    Self::edit_backspace(view);
                } else {
                    self.pop_char();
                }
            }
            (Mode::File, KeyCode::Enter, _, false) => {
                let editing = self.file_view.as_ref().map(|v| v.editing).unwrap_or(false);
                if editing {
                    let Some(view) = self.file_view.as_mut() else { return };
                    Self::edit_split(view);
                } else {
                    self.submit_input(tx);
                }
            }
            (Mode::File, KeyCode::Left, false, _) => {
                self.cursor = self.cursor.saturating_sub(1);
            }
            (Mode::File, KeyCode::Right, false, _) => {
                self.cursor = (self.cursor + 1).min(self.input.len());
            }
            (Mode::Normal, KeyCode::Char(c), false, true) => {
                self.handle_alt_key(c);
            }
            (Mode::Normal, KeyCode::Up, false, false) => {
                if self.input.is_empty() || self.history_pos.is_some() {
                    self.browse_history(-1);
                } else {
                    self.scroll_page(1);
                }
            }
            (Mode::Normal, KeyCode::Down, false, false) => {
                if self.history_pos.is_some() {
                    self.browse_history(1);
                } else if self.scroll > 0 {
                    self.scroll_page(-1);
                }
            }
            (Mode::Normal, KeyCode::PageUp, _, _) => self.scroll_page(10),
            (Mode::Normal, KeyCode::PageDown, _, _) => self.scroll_page(-10),
            (Mode::Normal, KeyCode::Home, false, false) => {
                self.scroll = self.total_lines.saturating_sub(self.viewport.max(1));
            }
            (Mode::Normal, KeyCode::End, false, false) => self.scroll = 0,
            (Mode::Normal, KeyCode::Char('f'), true, _) => {
                self.mode = Mode::Search;
                self.input.clear();
                self.cursor = 0;
                self.status = "search: type, Enter to jump, n/N to navigate".into();
            }
            (Mode::Normal, KeyCode::Char('n'), false, _) if self.search.is_some() => {
                self.cycle_match(1);
            }
            (Mode::Normal, KeyCode::Char('N'), false, _) if self.search.is_some() => {
                self.cycle_match(-1);
            }
            (Mode::Normal, KeyCode::Char('t'), true, _) => {
                self.settings.thinking_enabled = !self.settings.thinking_enabled;
                self.persist_settings();
                self.status = format!("thinking: {}", self.settings.thinking_enabled);
            }
            (Mode::Normal, KeyCode::Char('u'), true, _) => {
                self.input.clear();
                self.cursor = 0;
                self.history_pos = None;
            }
            (Mode::Normal, KeyCode::Char('w'), true, _) => self.delete_word(),
            (Mode::Normal, KeyCode::Backspace, false, _) => self.pop_char(),
            (Mode::Normal, KeyCode::Delete, false, _) => self.delete_at_cursor(),
            (Mode::Normal, KeyCode::Left, false, _) => self.cursor = self.cursor.saturating_sub(1),
            (Mode::Normal, KeyCode::Right, false, _) => {
                self.cursor = (self.cursor + 1).min(self.input.len())
            }
            (Mode::Normal, KeyCode::Home, false, true) => self.cursor = 0,
            (Mode::Normal, KeyCode::End, false, true) => self.cursor = self.input.len(),
            (Mode::Normal, KeyCode::Char(c), false, false) => self.insert_char(c),
            (Mode::Normal, KeyCode::Char('n'), true, _) => {
                // Ctrl+N: next queued message preview.
                self.status = format!("queue: {} pending", self.queue.len());
            }
            _ => {}
        }
    }

    fn handle_alt_key(&mut self, c: char) {
        match c {
            'n' | 'N' => {
                self.save();
                self.conv = Conversation {
                    id: conversations::new_id(),
                    title: String::new(),
                    created_at: conversations::now_ms(),
                    updated_at: conversations::now_ms(),
                    messages: Vec::new(),
                    tags: Vec::new(),
                    archived: false,
                    read: true,
                    forked_from: None,
                    forked_at_message: None,
                };
                self.search = None;
                self.matches.clear();
                self.scroll = 0;
                self.save();
                self.status = "new conversation".into();
            }
            'p' | 'P' => {
                self.selected = self.selected.saturating_sub(1);
                self.status = format!("selected: {}", self.list_title(self.selected));
            }
            'k' | 'K' => {
                if self.selected + 1 < self.metas.len() {
                    self.selected += 1;
                }
                self.status = format!("selected: {}", self.list_title(self.selected));
            }
            '\r' | 'o' | 'O' => {
                if let Some(meta) = self.metas.get(self.selected).cloned() {
                    self.open_conversation(&meta.id);
                }
            }
            'l' | 'L' => {
                let rows = self.tool_calls.rows.len();
                if rows > 0 {
                    self.tool_calls.selected = rows - 1;
                }
                self.mode = Mode::Calls;
                self.status = format!("tool calls: {rows} · ↑/↓ move · Esc close");
            }
            'm' | 'M' => {
                let next = IMode::all()
                    .iter()
                    .copied()
                    .position(|m| m == self.imode)
                    .map(|i| IMode::all()[(i + 1) % IMode::all().len()])
                    .unwrap_or(IMode::Chat);
                self.set_imode(next);
            }
            'q' | 'Q' => self.quit = true,
            _ => {}
        }
    }

    /// The modes in this session, as a short human string.
    pub fn mix_summary(&self) -> String {
        self.session
            .active_modes()
            .iter()
            .map(|m| m.label())
            .collect::<Vec<_>>()
            .join(" + ")
    }

    /// Push the session's effective traits into the surfaces that read
    /// them: the capability layer's tool list and the agent gate. The
    /// session is the source of truth for what the TUI may do.
    fn apply_session(&mut self) {
        let traits = self.session.active_traits();
        // The advertised tool list follows the Tools capability: with
        // tools off, no tool may be permitted even if an override says
        // allow.
        if !traits.tools {
            self.session.capability.tools.clear();
            self.session.capability.permissions.clear();
            self.agent_running = false;
        }
    }

    /// Switch interaction mode. The mode is not a label: Code and Chat
    /// advertise no tools, so the system prompt is reset to the mode
    /// preset (any user override is discarded, because "style only"
    /// cannot coexist with a prompt that says "use the shell"), and the
    /// agent job refuses to start.
    pub fn set_imode(&mut self, mode: IMode) {
        self.imode = mode;
        // Keep the session's primary mode in step; switching modes
        // clears the blend and the feature overrides, matching the core.
        // The full available tool list is passed so a mode that grants
        // tools advertises all of them.
        self.session
            .set_mode(mode, &crate::chat::agent_job::available_tool_names());
        let t = mode.traits();
        // The mode preset becomes the system prompt unless the user set
        // one explicitly (then Mode::Code would be a no-op switch).
        let preset = prism_core::session::default_system_prompt(mode).to_string();
        let user_set = !self.settings.system_prompt.trim().is_empty();
        if !user_set {
            self.settings.system_prompt = preset.clone();
        }
        let mut bits = vec![mode.label().to_string()];
        if t.tools {
            bits.push("tools".into());
        }
        if t.subagents {
            bits.push("subagents".into());
        }
        if t.commands.is_empty() {
            bits.push("no commands".into());
        }
        if t.tools {
            self.status = format!("mode: {} · {}", bits.join(" + "), t.style.style_label());
        } else {
            // Style-only modes: no agent run and no tool surface.
            self.agent_running = false;
            self.status = format!(
                "mode: {} · {} · tools off{}",
                bits.join(" + "),
                t.style.style_label(),
                if user_set { " (prompt kept)" } else { "" }
            );
        }
        self.persist_settings();
    }

    fn list_title(&self, idx: usize) -> String {
        self.metas
            .get(idx)
            .map(|m| {
                if m.title.is_empty() {
                    "(untitled)".to_string()
                } else {
                    m.title.clone()
                }
            })
            .unwrap_or_else(|| "(none)".to_string())
    }

    // -- editing helpers ---------------------------------------------------

    fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor.min(self.input.len()), c);
        self.cursor += 1;
    }

    fn pop_char(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.input.remove(self.cursor);
        }
    }

    fn delete_at_cursor(&mut self) {
        if self.cursor < self.input.len() {
            self.input.remove(self.cursor);
        }
    }

    fn delete_word(&mut self) {
        while self.cursor > 0 && self.input[self.cursor - 1].is_whitespace() {
            self.cursor -= 1;
        }
        while self.cursor > 0 && !self.input[self.cursor - 1].is_whitespace() {
            self.cursor -= 1;
        }
        self.input.truncate(self.cursor);
    }

    fn browse_history(&mut self, dir: i32) {
        if self.history.is_empty() {
            return;
        }
        let len = self.history.len() as i64;
        let pos = self.history_pos.map(|p| p as i64).unwrap_or(len);
        let next = (pos + dir as i64).clamp(0, len);
        self.history_pos = Some(next as usize);
        let text = if next == len {
            String::new()
        } else {
            self.history[next as usize].clone()
        };
        self.input = text.chars().collect();
        self.cursor = self.input.len();
    }

    // -- scrolling ---------------------------------------------------------

    pub fn scroll_page(&mut self, lines: i32) {
        let max = self.total_lines.saturating_sub(self.viewport.max(1));
        if lines >= 0 {
            self.scroll = (self.scroll + lines as usize).min(max);
        } else {
            self.scroll = self.scroll.saturating_sub(lines.unsigned_abs() as usize);
        }
    }

    // -- search ------------------------------------------------------------

    fn apply_search(&mut self, needle: &str) {
        if needle.is_empty() {
            self.search = None;
            self.matches.clear();
            self.status = "search cleared".into();
            return;
        }
        self.search = Some(needle.to_string());
        self.compute_matches();
        self.match_sel = 0;
        self.status = if self.matches.is_empty() {
            format!("no matches for “{needle}”")
        } else {
            format!(
                "{} matches for “{}” · n/N to navigate",
                self.matches.len(),
                needle
            )
        };
    }

    fn apply_search_live(&mut self, needle: &str) {
        if needle.is_empty() {
            self.matches.clear();
            return;
        }
        self.search = Some(needle.to_string());
        self.compute_matches();
        self.status = format!("search: {} matches", self.matches.len());
    }

    fn invalidate_search(&mut self) {
        if self.search.is_some() {
            self.compute_matches();
        }
    }

    fn compute_matches(&mut self) {
        self.matches.clear();
        if let Some(needle) = &self.search {
            let needle = needle.to_lowercase();
            for (i, msg) in self.conv.messages.iter().enumerate() {
                if msg.content.to_lowercase().contains(&needle)
                    || msg
                        .thinking
                        .as_deref()
                        .map(|t| t.to_lowercase().contains(&needle))
                        .unwrap_or(false)
                {
                    self.matches.push(i);
                }
            }
        }
        if self.match_sel >= self.matches.len() {
            self.match_sel = 0;
        }
    }

    pub fn cycle_match(&mut self, dir: i32) {
        if self.matches.is_empty() {
            return;
        }
        let len = self.matches.len() as i64;
        let sel = self.match_sel as i64;
        self.match_sel = ((sel + dir as i64).rem_euclid(len)) as usize;
        self.jump_to_message(self.matches[self.match_sel]);
    }

    pub fn jump_to_message(&mut self, msg_idx: usize) {
        if let Some(&(_, line)) = self.line_index.iter().find(|(m, _)| *m == msg_idx) {
            let view = self.viewport.max(1);
            self.scroll = self.total_lines.saturating_sub(view).saturating_sub(line);
        }
    }

    // -- misc ----------------------------------------------------------------

    pub fn estimate_tokens(&self) -> usize {
        self.conv
            .messages
            .iter()
            .map(|m| m.content.chars().count() + m.thinking.as_deref().map(str::len).unwrap_or(0))
            .sum::<usize>()
            / 4
    }

    pub fn input_text(&self) -> String {
        self.input.iter().collect()
    }

    pub fn is_streaming(&self) -> bool {
        self.streaming.is_some()
    }

    pub fn spinner_char(&self) -> &'static str {
        const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        FRAMES[self.spinner % FRAMES.len()]
    }
}

/// Wait for one background research result and post it to the app. Keeps
/// the UI thread free while the shared host runtime does the work.
fn deliver_research<T: Send + 'static>(
    tx: &std::sync::mpsc::Sender<Event>,
    rx: std::sync::mpsc::Receiver<T>,
    map: impl FnOnce(T) -> Event + Send + 'static,
) {
    let tx = tx.clone();
    std::thread::spawn(move || {
        if let Ok(value) = rx.recv() {
            let _ = tx.send(map(value));
        }
    });
}

impl App {
    /// The machine a new run executes on: `None` = this machine. An id
    /// the book no longer knows resolves to this machine rather than
    /// silently pointing somewhere else.
    pub fn selected_machine(&self) -> Option<prism_core::machines::Machine> {
        if self.machine_id.is_empty() {
            return None;
        }
        let book = prism_core::machines::load_machine_book();
        book.find(&self.machine_id).cloned()
    }

    /// Open one workspace file into the viewer panel. The tree stays
    /// open behind it, so Esc returns to the list rather than nowhere.
    pub fn open_file(&mut self, ws: &prism_core::workspace::Workspace, rel: &str) {
        match FileView::open(ws, rel) {
            Ok(view) => {
                self.file_view = Some(view);
                self.mode = Mode::File;
                self.status = format!("workspace: {rel} · Esc closes · /edit to change");
            }
            Err(e) => {
                self.push_message("system", &format!("open {rel}: {e}"));
            }
        }
    }

    /// The panel that currently owns the keyboard, for the status line.
    pub fn panel_mode(&self) -> Option<Mode> {
        if self.mode == Mode::Calls {
            Some(Mode::Calls)
        } else if self.mcp_panel.is_some() {
            Some(Mode::Mcp)
        } else if self.research_panel.is_some() {
            Some(Mode::Research)
        } else if self.tree.is_some() {
            Some(Mode::Tree)
        } else if self.file_view.is_some() {
            Some(Mode::File)
        } else if self.runs_panel.is_some() {
            Some(Mode::Runs)
        } else {
            None
        }
    }
}

/// What the file was when it was read: length and modification time.
/// `None` when the file is not there to stamp (a fresh buffer).
fn file_stamp(
    ws: &prism_core::workspace::Workspace,
    rel: &str,
) -> Option<(u64, std::time::SystemTime)> {
    let path = prism_core::native_tools::safe_join(&ws.root, rel).ok()?;
    let meta = std::fs::metadata(&path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

impl App {
    /// Take the composer's text as a command or a message. Shared by the
    /// Normal mode and the file panel's view mode, so a file being open
    /// never swallows a command.
    fn submit_input(&mut self, tx: &std::sync::mpsc::Sender<Event>) {
        let text: String = self.input.iter().collect();
        let text = text.trim().to_string();
        self.input.clear();
        self.cursor = 0;
        self.history_pos = None;
        if text.is_empty() {
            return;
        }
        self.history.push_back(text.clone());
        if self.history.len() > 100 {
            self.history.pop_front();
        }
        if text.starts_with('/') {
            self.run_command(&text, tx);
        } else if self.imode == prism_core::modes::Mode::Shell {
            self.run_shell(&text, tx);
        } else {
            self.send_message(&text, tx);
        }
    }

    /// Shell mode: run the typed command directly, no LLM involved.
    fn run_shell(&mut self, command: &str, tx: &std::sync::mpsc::Sender<Event>) {
        self.conv.messages.push(prism_core::conversations::StoredMessage {
            role: "user".into(),
            content: format!("$ {}", command),
            thinking: None,
            id: None,
            tags: Vec::new(),
            read: true,
            edited_at: None,
        });
        let cmd = command.to_string();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(&cmd)
                .output();
            let text = match output {
                Ok(out) => {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let mut s = stdout.to_string();
                    if !stderr.is_empty() {
                        if !s.is_empty() {
                            s.push('\n');
                        }
                        s.push_str(&stderr);
                    }
                    if !out.status.success() {
                        s.push_str(&format!("\n[exit {}]", out.status.code().unwrap_or(-1)));
                    }
                    s
                }
                Err(e) => format!("failed to run: {}", e),
            };
            let _ = tx.send(Event::Stream(prism_core::client::StreamEvent::Chunk(text)));
            let _ = tx.send(Event::Stream(prism_core::client::StreamEvent::Done));
        });
        self.streaming = Some(crate::state::StreamState {
            aborted: false,
            started: std::time::Instant::now(),
        });
        self.status = format!("running: {}", command);
    }

    /// Insert one character into the line the cursor is on. The cursor
    /// is clamped first: an empty buffer has exactly one (empty) line.
    fn edit_insert(view: &mut FileView, c: char) {
        if view.lines.is_empty() {
            view.lines.push(String::new());
        }
        view.cursor_line = view.cursor_line.min(view.lines.len().saturating_sub(1));
        view.lines[view.cursor_line].push(c);
        view.dirty = true;
        view.status = format!("editing line {} (unsaved)", view.cursor_line + 1);
    }

    /// Enter after the cursor's line: an empty line appears below and the
    /// cursor follows it. This is a line editor, so text does not move
    /// mid-line — it says so in the status rather than pretending.
    fn edit_split(view: &mut FileView) {
        if view.lines.is_empty() {
            view.lines.push(String::new());
        }
        view.cursor_line = view.cursor_line.min(view.lines.len().saturating_sub(1));
        view.cursor_line += 1;
        view.lines.insert(view.cursor_line, String::new());
        view.dirty = true;
        view.status = format!("new line {} (unsaved)", view.cursor_line + 1);
    }

    /// Backspace on the cursor's line; an empty line joins the one
    /// above it, the way every other editor behaves.
    fn edit_backspace(view: &mut FileView) {
        if view.lines.is_empty() {
            return;
        }
        view.cursor_line = view.cursor_line.min(view.lines.len().saturating_sub(1));
        if view.lines[view.cursor_line].pop().is_some() {
            view.dirty = true;
            view.status = format!("editing line {} (unsaved)", view.cursor_line + 1);
            return;
        }
        if view.cursor_line == 0 {
            return;
        }
        let removed = view.lines.remove(view.cursor_line);
        view.cursor_line -= 1;
        view.lines[view.cursor_line].push_str(&removed);
        view.dirty = true;
        view.status = format!("joined lines at {}", view.cursor_line + 1);
    }
}
