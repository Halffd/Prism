//! Native host glue shared by all native Prism frontends (egui today,
//! Slint tomorrow). Decides WHERE files go and HOW requests execute;
//! contains no AI logic.
//!
//! Env overrides: `$PRISM_CONFIG_DIR` (config root) and
//! `$PRISM_CONVERSATIONS_DIR` (conversation storage).

use crate::client::{
    run_api_chat, run_models_fetch, run_ollama_chat, run_stream, ApiChatRequest, ModelsEvent,
    ModelsRequest, OllamaChatRequest, StreamEvent, StreamRequest,
};
use crate::conversations::{self, Conversation, ConversationMeta};
use crate::settings::{self, Settings};
use crate::storage::{FsStorage, Storage};
use crate::transport::{ReqwestTransport, Transport};
use std::future::Future;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::OnceLock;
use tokio::runtime::Runtime;

/// Shared tokio runtime for background HTTP work. Built lazily on
/// first use; frontends drive their own UI thread, requests run here.
pub fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("failed to build tokio runtime")
    })
}

pub fn storage() -> &'static FsStorage {
    static S: OnceLock<FsStorage> = OnceLock::new();
    S.get_or_init(|| FsStorage)
}

/// Config root: `$PRISM_CONFIG_DIR` overrides the platform config dir
/// (portable setups / tests).
pub fn config_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("PRISM_CONFIG_DIR") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    dirs::config_dir().map(|d| d.join("prism"))
}

pub fn settings_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("settings.json"))
}

/// Prompt input history file (`history.jsonl` in the config root).
pub fn prompt_history_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("history.jsonl"))
}

/// Load sent-prompt history, oldest first (callers index from the end).
pub fn load_prompt_history() -> Vec<crate::prompt_history::PromptEntry> {
    match prompt_history_path() {
        Some(path) => crate::prompt_history::load_history(storage(), &path),
        None => Vec::new(),
    }
}

/// Remember a sent prompt (dedupe + cap 50, self-healing rewrite).
pub fn record_prompt(text: &str) {
    if let Some(path) = prompt_history_path() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let _ = crate::prompt_history::record_prompt(
            storage(),
            &path,
            text,
            now,
            crate::prompt_history::MAX_HISTORY_ENTRIES,
        );
    }
}

/// Path of the random-prompt pool (`prompts.json` in the config root).
/// A curated list of starter prompts the "surprise me" surface draws
/// from. Absent/empty = fall back to the prompt history itself.
pub fn prompt_pool_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("prompts.json"))
}

/// The random-prompt pool, or the recent history when no pool file
/// exists (so the picker is useful on a fresh install).
pub fn prompt_pool() -> Vec<String> {
    if let Some(path) = prompt_pool_path() {
        if let Ok(text) = storage().read_to_string(&path) {
            if let Ok(list) = serde_json::from_str::<Vec<String>>(&text) {
                let pool: Vec<String> = list
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if !pool.is_empty() {
                    return pool;
                }
            }
        }
    }
    load_prompt_history().into_iter().map(|e| e.text).collect()
}

/// One random prompt from the pool, avoiding `avoid` (the last pick).
/// `seed` comes from the caller (a clock or counter) so the choice is
/// reproducible in tests and varied in use.
pub fn random_prompt(avoid: Option<&str>, seed: u64) -> Option<String> {
    let pool = prompt_pool();
    if pool.is_empty() {
        return None;
    }
    let refs: Vec<&str> = pool.iter().map(String::as_str).collect();
    crate::prompt_picker::pick(&refs, seed, avoid).map(String::from)
}

/// Conversation storage dir; `$PRISM_CONVERSATIONS_DIR` overrides.
pub fn conversations_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("PRISM_CONVERSATIONS_DIR") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    config_dir().map(|d| d.join("conversations"))
}

pub fn load_settings() -> Settings {
    match settings_path() {
        Some(path) => {
            let settings = settings::load_settings(storage(), &path);
            tighten_if_plaintext(&path);
            settings
        }
        None => Settings::default(),
    }
}

/// Settings hold provider keys in plaintext, and the file was written
/// with the process umask until now — commonly 0644, readable by every
/// user of the machine. Load is the moment Prism is already running as
/// the owner, so a file that is still loose gets tightened here rather
/// than waiting for the next save.
///
/// This changes the file's mode, not its contents, so a mid-write
/// reader still sees valid JSON. A failure is left silent: a read-only
/// config directory or a filesystem without permission support must
/// not stop Prism from starting, and the failure is recoverable by
/// hand.
///
/// The path is followed if it is a symlink, and the mode is set on what
/// it resolves to — which is the file Prism actually reads. That is a
/// deliberate choice over `symlink_metadata`: leaving a symlinked
/// config world-readable because the link itself was owned would miss
/// the exposure. It also means a symlink pointing outside the config
/// directory gets tightened too, which is not a boundary violation
/// because the mode change only ever removes group/other access.
fn tighten_if_plaintext(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Follow the link: `metadata` reports the target, which is the
        // file the keys are actually read from.
        let Ok(meta) = std::fs::metadata(path) else {
            return;
        };
        let mode = meta.permissions().mode();
        // Already owner-only, or a non-regular file (a fifo or device
        // someone pointed the config path at).
        if mode & 0o077 == 0 || !meta.is_file() {
            return;
        }
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & !0o077));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_world_readable_settings_file_is_tightened_on_load() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{\"provider\":\"openai\"}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        tighten_if_plaintext(&path);

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "no group or other access survives, got {mode:o}");
        // The contents are untouched — only the mode changed.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"provider\":\"openai\"}"
        );
    }

    /// A settings file that is already owner-only must keep its exact
    /// mode: `mode & !0o077` also clears owner bits like the setuid bit,
    /// which would silently change semantics rather than just removing
    /// exposure.
    #[cfg(unix)]
    #[test]
    fn an_already_tight_file_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        tighten_if_plaintext(&path);

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "got {mode:o}");
    }

    /// A symlinked config path is followed and the target is tightened:
    /// the target is the file the keys are read from, so leaving it
    /// world-readable because the link was owned would miss the
    /// exposure. This is the counterpart of the deliberate
    /// `metadata`-over-`symlink_metadata` choice above.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_settings_file_is_followed_to_its_target() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        let link = dir.path().join("settings.json");
        std::fs::write(&real, "{}").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        tighten_if_plaintext(&link);

        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "the target lost its group/other access, got {mode:o}");
    }

    /// A missing file is a no-op: a fresh install has no settings yet
    /// and must not be reported as an error.
    #[test]
    fn a_missing_path_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        tighten_if_plaintext(&dir.path().join("absent.json"));
    }
}

/// Save settings; `Err` carries a human-readable message.
pub fn save_settings(s: &Settings) -> Result<(), String> {
    let Some(path) = settings_path() else {
        return Err("no config dir on this platform".into());
    };
    settings::save_settings(storage(), &path, s).map_err(|e| e.to_string())
}

// --- workspace (the root the agent's file tools are scoped to) ---

/// Open `input` as the workspace root and remember it in settings, so
/// every host (CLI, TUI, desktop) and every later run executes against
/// the same folder. A path that is not a directory fails with the
/// reason, leaving the previous workspace in place.
pub fn open_workspace(input: &str) -> Result<crate::workspace::Workspace, String> {
    let workspace = crate::workspace::Workspace::open(input)?;
    let mut settings = load_settings();
    settings.workspace = workspace.root.display().to_string();
    save_settings(&settings)?;
    Ok(workspace)
}

/// The workspace this host is scoped to, or `None` when no root is
/// set (the working directory stands in).
pub fn load_workspace() -> Option<crate::workspace::Workspace> {
    let root = load_settings().workspace_root()?;
    Some(crate::workspace::Workspace { root })
}

pub fn list_conversations() -> Vec<ConversationMeta> {
    match conversations_dir() {
        Some(dir) => conversations::list_conversations(storage(), &dir),
        None => Vec::new(),
    }
}

pub fn load_conversation(id: &str) -> Option<Conversation> {
    conversations_dir().and_then(|dir| conversations::load_conversation(storage(), &dir, id))
}

// --- data sync (export / import / clear) ---

/// Path of the export envelope file (config dir root).
pub fn sync_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("prism-data.json"))
}

/// Build the export envelope from settings + all conversations.
pub fn export_envelope() -> crate::sync::SyncEnvelope {
    let convs = list_conversations()
        .iter()
        .filter_map(|m| load_conversation(&m.id))
        .collect::<Vec<_>>();
    crate::sync::SyncEnvelope::from_core(&convs, &load_settings())
}

/// Write the envelope to disk (pretty JSON).
pub fn export_data(path: Option<&std::path::Path>) -> Result<(), String> {
    let path = match path {
        Some(p) => p.to_path_buf(),
        None => sync_path().ok_or("no config dir")?,
    };
    let env = export_envelope();
    if let Some(parent) = path.parent() {
        storage()
            .create_dir_all(parent)
            .map_err(|e| e.to_string())?;
    }
    storage()
        .write_atomic(&path, &env.to_json())
        .map_err(|e| e.to_string())
}

/// Read + validate an envelope file.
pub fn load_envelope(path: &std::path::Path) -> Result<crate::sync::SyncEnvelope, String> {
    let text = storage()
        .read_to_string(path)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    crate::sync::SyncEnvelope::from_json(&text).ok_or_else(|| "not a Prism data envelope".into())
}

/// Apply an imported envelope: every conversation is written to the
/// conversations dir (overwrites by id). Settings are NOT touched —
/// keys/credentials stay local unless the user edits them.
pub fn import_data(path: &std::path::Path) -> Result<usize, String> {
    let env = load_envelope(path)?;
    let Some(dir) = conversations_dir() else {
        return Err("no config dir".into());
    };
    storage().create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut n = 0;
    for conv in env.to_core() {
        conversations::save_conversation(storage(), &dir, &conv).map_err(|e| e.to_string())?;
        n += 1;
    }
    Ok(n)
}

/// Delete every local conversation. Settings and prompt history untouched.
pub fn clear_data() -> Result<usize, String> {
    let metas = list_conversations();
    let n = metas.len();
    for m in metas {
        let _ = delete_conversation(&m.id);
    }
    Ok(n)
}

pub fn save_conversation(conv: &Conversation) -> Result<(), String> {
    let Some(dir) = conversations_dir() else {
        return Err("no config dir on this platform".into());
    };
    conversations::save_conversation(storage(), &dir, conv).map_err(|e| e.to_string())
}

pub fn delete_conversation(id: &str) -> Result<(), String> {
    let Some(dir) = conversations_dir() else {
        return Ok(());
    };
    conversations::delete_conversation(storage(), &dir, id).map_err(|e| e.to_string())
}

fn transport() -> &'static ReqwestTransport {
    static T: OnceLock<ReqwestTransport> = OnceLock::new();
    T.get_or_init(ReqwestTransport::new)
}

/// Probe one local server's health. Blocking; call from a worker thread.
/// `base_url` overrides the provider's default when the user typed one.
pub fn probe_local(id: &str, base_url: Option<&str>) -> crate::local::Health {
    let Some(provider) = crate::local::find(id) else {
        return crate::local::Health::Down {
            reason: format!("unknown local provider '{id}'"),
        };
    };
    let base = base_url.unwrap_or(provider.base_url).trim().to_string();
    let url = provider.health_url(&base);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string());
    let Ok(rt) = rt else {
        return crate::local::Health::Down {
            reason: rt.err().unwrap(),
        };
    };
    rt.block_on(async {
        let req = crate::transport::HttpRequest {
            url,
            headers: Vec::new(),
            body: None,
        };
        match transport().get_body(req).await {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                crate::local::health_from_body(provider, &text)
            }
            Err(e) => crate::local::Health::Down { reason: e },
        }
    })
}

/// Probe every local provider concurrently-ish (sequentially; each probe
/// is a fast TCP connect). Returns the reachable ids.
pub fn reachable_locals(base_urls: &std::collections::HashMap<String, String>) -> Vec<String> {
    crate::local::LOCAL_PROVIDERS
        .iter()
        .filter(|p| probe_local(p.id, base_urls.get(p.id).map(String::as_str)).reachable())
        .map(|p| p.id.to_string())
        .collect()
}

pub fn spawn_stream(req: StreamRequest, tx: Sender<StreamEvent>) {
    runtime().spawn(async move {
        let policy = RetryPolicy::from_env();
        let res: Result<(), anyhow::Error> = policy
            .run(
                &tx,
                || async {
                    run_stream(transport(), &req, &tx)
                        .await
                        .map_err(anyhow::Error::msg)
                },
                is_transient_error,
            )
            .await;
        if let Err(e) = res {
            let _ = tx.send(StreamEvent::Error(e.to_string()));
        }
    });
}

pub fn spawn_ollama_chat(req: OllamaChatRequest, tx: Sender<StreamEvent>) {
    runtime().spawn(async move {
        let policy = RetryPolicy::from_env();
        let res: Result<(), anyhow::Error> = policy
            .run(
                &tx,
                || async {
                    run_ollama_chat(transport(), &req, &tx)
                        .await
                        .map_err(anyhow::Error::msg)
                },
                is_transient_error,
            )
            .await;
        if let Err(e) = res {
            let _ = tx.send(StreamEvent::Error(e.to_string()));
        }
    });
}

pub fn spawn_api_chat(req: ApiChatRequest, tx: Sender<StreamEvent>) {
    runtime().spawn(async move {
        let policy = RetryPolicy::from_env();
        let res: Result<(), anyhow::Error> = policy
            .run(
                &tx,
                || async {
                    run_api_chat(transport(), &req, &tx)
                        .await
                        .map_err(anyhow::Error::msg)
                },
                is_transient_error,
            )
            .await;
        if let Err(e) = res {
            let _ = tx.send(StreamEvent::Error(e.to_string()));
        }
    });
}

/// Retry policy for provider requests, from env (all optional):
/// - `PRISM_RETRY_MAX` — attempts total (default 1 = disabled)
/// - `PRISM_RETRY_BASE_MS` — base backoff (default 2000)
/// - `PRISM_RETRY_MAX_MS` — cap (default 60000)
///
/// Port of the OpenCode rate-limit-retry plugin, native in the host:
/// the retry happens before the first chunk is acknowledged, so a
/// recoverable provider error never reaches the UI as a failed turn.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub attempts: u32,
    pub base_ms: u64,
    pub max_ms: u64,
    /// Marks errors transient (rate limit / 429 / 5xx / cloud 503).
    pub transient_only: bool,
}

impl RetryPolicy {
    /// Read the policy from env; default disabled (attempts = 1).
    pub fn from_env() -> Self {
        let attempts = std::env::var("PRISM_RETRY_MAX")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(1)
            .max(1);
        let base_ms = std::env::var("PRISM_RETRY_BASE_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(2000);
        let max_ms = std::env::var("PRISM_RETRY_MAX_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(60_000);
        Self {
            attempts,
            base_ms,
            max_ms: max_ms.max(base_ms),
            transient_only: true,
        }
    }

    /// Backoff for a 1-based attempt (attempt 1 = base, doubling, capped).
    fn delay_ms(&self, attempt: u32) -> u64 {
        let mut d = self
            .base_ms
            .saturating_mul(2u64.saturating_pow(attempt - 1));
        if d > self.max_ms {
            d = self.max_ms;
        }
        d
    }

    /// Run `job` under the policy. `job` is called fresh per attempt;
    /// `is_transient` filters which errors retry when
    /// `transient_only` is set.
    pub async fn run<T, F, Fut>(
        self,
        tx: &Sender<StreamEvent>,
        job: F,
        is_transient: impl Fn(&anyhow::Error) -> bool,
    ) -> Result<T, anyhow::Error>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<T, anyhow::Error>>, // edition 2021: `use std::future::Future` at top
    {
        let mut attempt = 1;
        loop {
            match job().await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let retryable = !self.transient_only || is_transient(&e);
                    if attempt >= self.attempts || !retryable {
                        return Err(e);
                    }
                    let delay = std::time::Duration::from_millis(self.delay_ms(attempt));
                    let _ = tx.send(StreamEvent::Retrying {
                        attempt: attempt + 1,
                        max: self.attempts,
                        delay_ms: delay.as_millis() as u64,
                        reason: e.to_string(),
                    });
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
            }
        }
    }
}

/// True for provider errors that are worth another attempt: rate limits,
/// overload, and transient transport failures (not 401/404/bad-config).
pub fn is_transient_error(e: &anyhow::Error) -> bool {
    let msg = e.to_string().to_lowercase();
    if msg.contains("rate limit")
        || msg.contains("rate_limit")
        || msg.contains("429")
        || msg.contains("too many requests")
        || msg.contains("quota")
        || msg.contains("overloaded")
        || msg.contains("503")
        || msg.contains("service unavailable")
        || msg.contains("timeout")
        || msg.contains("timed out")
    {
        return true;
    }
    false
}

/// Run a web search on the shared runtime. Never fails: errors arrive
/// inside the outcome so every surface shows them with the query.
pub fn spawn_search(
    settings: Settings,
    query: String,
    limit: usize,
    tx: Sender<crate::web::SearchOutcome>,
) {
    runtime().spawn(async move {
        let outcome = crate::web::search(transport(), &settings, &query, limit).await;
        let _ = tx.send(outcome);
    });
}

/// Run a deep search (search + fetch + model synthesis) on the shared
/// runtime. `target` empty means the settings' primary provider.
pub fn spawn_deep_search(
    settings: Settings,
    query: String,
    limit: usize,
    fetch_count: usize,
    tx: Sender<crate::web::DeepSearch>,
) {
    runtime().spawn(async move {
        let target = crate::ensemble::CompletionTarget::primary(&settings);
        let deep = crate::web::deep_search(
            transport(),
            &settings,
            target.as_ref(),
            &query,
            limit,
            fetch_count,
        )
        .await;
        let _ = tx.send(deep);
    });
}

/// Send one prompt to every available provider.
pub fn spawn_multi(
    settings: Settings,
    prompt: String,
    max: usize,
    tx: Sender<Vec<crate::ensemble::MemberResponse>>,
) {
    runtime().spawn(async move {
        let targets = crate::ensemble::settings_targets(&settings, max);
        let responses = crate::ensemble::multi_send(transport(), &targets, "", &[], &prompt).await;
        let _ = tx.send(responses);
    });
}

/// Run a council over the available providers; the primary provider
/// judges (unless `judge` is false, for peer-vote).
pub fn spawn_council(
    settings: Settings,
    prompt: String,
    strategy: crate::ensemble::VotingStrategy,
    max: usize,
    tx: Sender<Result<crate::ensemble::CouncilResponse, String>>,
) {
    runtime().spawn(async move {
        let targets = crate::ensemble::settings_targets(&settings, max);
        let judge = if strategy == crate::ensemble::VotingStrategy::PeerVote {
            None
        } else {
            crate::ensemble::CompletionTarget::primary(&settings)
        };
        let result =
            crate::ensemble::council(transport(), &targets, &prompt, strategy, judge.as_ref())
                .await;
        let _ = tx.send(result);
    });
}

/// Run a two-sided debate and a judge summary.
pub fn spawn_debate(
    settings: Settings,
    topic: String,
    turns: usize,
    max_speakers: usize,
    tx: Sender<Result<crate::ensemble::DebateResponse, String>>,
) {
    runtime().spawn(async move {
        let targets = crate::ensemble::settings_targets(&settings, max_speakers.max(1));
        let stances = ["support", "oppose", "alternative"];
        let participants: Vec<crate::ensemble::DebateParticipant> = targets
            .iter()
            .enumerate()
            .map(|(i, target)| crate::ensemble::DebateParticipant {
                target: target.clone(),
                stance: stances[i % stances.len()].to_string(),
            })
            .collect();
        let judge = crate::ensemble::CompletionTarget::primary(&settings);
        let result = crate::ensemble::debate(
            transport(),
            &participants,
            &topic,
            turns,
            judge.as_ref(),
        )
        .await;
        let _ = tx.send(result);
    });
}

pub fn spawn_models_fetch(req: ModelsRequest, tx: Sender<ModelsEvent>) {
    runtime().spawn(async move {
        if let Err(e) = run_models_fetch(transport(), &req, &tx).await {
            let _ = tx.send(ModelsEvent::Error(e));
        }
    });
}

/// Spawn a media request (image, inpaint, video, 3D model).
///
/// The outcome arrives on `tx`: a ready media URL, a task id to poll, or
/// the reason the request failed.
pub fn spawn_media(
    kind: crate::media::MediaKind,
    req: crate::media::MediaRequest,
    tx: Sender<crate::media::MediaOutcome>,
) {
    // The sidecar is the one provider whose daemon has to be alive before
    // the request can be answered, and whose lifecycle is Prism's to own
    // in prism-owned mode. An external daemon is never touched here —
    // it is the user's, and it is presumed already running.
    let lifecycle: Option<String> = if req.provider == crate::media::SIDECAR_ID {
        match crate::sidecar::preflight(&req) {
            Ok(()) => None,
            Err(e) => Some(e),
        }
    } else {
        None
    };
    if let Some(message) = lifecycle {
        let _ = tx.send(crate::media::MediaOutcome::Failed(message));
        return;
    }
    runtime().spawn(async move {
        match crate::media::run_media(transport(), kind, &req).await {
            Ok(outcome) => {
                let _ = tx.send(outcome);
            }
            Err(e) => {
                let _ = tx.send(crate::media::MediaOutcome::Failed(e));
            }
        }
    });
}

/// Spawn a poll of an asynchronous media task.
pub fn spawn_media_poll(
    provider: String,
    base_url: String,
    api_key: String,
    task_id: String,
    tx: Sender<crate::media::MediaOutcome>,
) {
    runtime().spawn(async move {
        match crate::media::poll_media(transport(), &provider, &base_url, &api_key, &task_id).await
        {
            Ok(outcome) => {
                let _ = tx.send(outcome);
            }
            Err(e) => {
                let _ = tx.send(crate::media::MediaOutcome::Failed(e));
            }
        }
    });
}
