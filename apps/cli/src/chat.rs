//! Turn settings + history into a background chat job.
//!
//! Mirrors the proven egui host recipe: system prompt first, thinking
//! instruction applied to messages, hardware overrides only on Ollama's
//! native endpoint, Prism API sends only the latest user content.

use crate::events::{self, Event};
use prism_core::client::{
    ApiChatRequest, ChatMessage, OllamaChatRequest, StreamEvent, StreamRequest,
};
use prism_core::host;
use prism_core::providers;
use prism_core::settings::{Connection, Settings};
use prism_core::thinking;
use std::sync::mpsc::Sender;

/// Start a generation in the background. `tx` receives `Event::Stream`
/// updates. Returns `Err` with a user-facing message for missing keys.
pub fn start_job(
    settings: &Settings,
    history: Vec<ChatMessage>,
    tx: &Sender<Event>,
) -> Result<(), String> {
    start_job_inner(settings, history, tx, true)
}

/// Like [`start_job`], but the caller already built the full message
/// list (a character card's system blocks and lore). Settings prompt
/// injection is skipped; transport, thinking and plugins still apply.
pub fn start_job_prebuilt(
    settings: &Settings,
    history: Vec<ChatMessage>,
    tx: &Sender<Event>,
) -> Result<(), String> {
    start_job_inner(settings, history, tx, false)
}

fn start_job_inner(
    settings: &Settings,
    mut history: Vec<ChatMessage>,
    tx: &Sender<Event>,
    inject_system: bool,
) -> Result<(), String> {
    let (stx, srx) = std::sync::mpsc::channel::<StreamEvent>();
    match settings.connection {
        Connection::Direct => {
            let resolved = settings.resolve_provider(&settings.provider);
            let needs_key = resolved.as_ref().map(|r| r.needs_key).unwrap_or(false);
            let key = settings.key_for(&settings.provider);
            if needs_key && key.trim().is_empty() {
                let label = resolved
                    .as_ref()
                    .map(|r| r.label.as_str())
                    .unwrap_or("provider");
                return Err(format!("API key required for {label} — /key <key>"));
            }
            if inject_system && !settings.system_prompt.trim().is_empty() {
                history.insert(
                    0,
                    ChatMessage::text("system", settings.system_prompt.trim()),
                );
            }
            // Plugin system-prompt suffixes (communication tone, skills).
            let registry = prism_core::plugins::Registry::with_defaults();
            let suffix = registry.system_prompt_suffix(
                &*host::storage(),
                host::config_dir().as_deref(),
                settings,
            );
            if !suffix.trim().is_empty() {
                let base = if inject_system {
                    settings.system_prompt.trim()
                } else {
                    ""
                };
                let combined = if base.is_empty() {
                    suffix.trim().to_string()
                } else {
                    format!("{base}\n\n{}", suffix.trim())
                };
                history.insert(0, ChatMessage::text("system", &combined));
            }
            if settings.thinking_enabled {
                history = thinking::apply_thinking_to_messages(&history);
            }
            // Hardware overrides only reach Ollama through its native
            // endpoint; the OpenAI-compat path ignores them.
            let hw = &settings.hardware;
            if settings.provider == "ollama" && hw.has_overrides() {
                let root = providers::ollama_root_url(&settings.local_base_url);
                let num_gpu = if hw.preferred_compute == "cpu-only" {
                    Some(0)
                } else {
                    hw.gpu_layers_override
                };
                let req = OllamaChatRequest {
                    base_url: root,
                    model: effective_model(settings),
                    temperature: settings.temperature,
                    messages: history,
                    num_ctx: hw.context_tokens,
                    num_gpu,
                    max_tokens: settings.max_tokens,
                };
                host::spawn_ollama_chat(req, stx);
            } else {
                let base_url = resolved
                    .as_ref()
                    .map(|r| r.base_url.clone())
                    .unwrap_or_default();
                let req = StreamRequest {
                    base_url,
                    api_key: key.trim().to_string(),
                    model: effective_model(settings),
                    temperature: settings.temperature,
                    messages: history,
                    max_tokens: settings.max_tokens,
                    top_p: settings.top_p,
                    frequency_penalty: settings.frequency_penalty,
                    presence_penalty: settings.presence_penalty,
                };
                host::spawn_stream(req, stx);
            }
        }
        Connection::PrismApi => {
            if settings.prism_api_token.trim().is_empty() {
                return Err("Prism API token required — set prism_api_token in settings".into());
            }
            let req = ApiChatRequest {
                server_url: settings.prism_api_url.trim().to_string(),
                token: settings.prism_api_token.trim().to_string(),
                content: history
                    .last()
                    .map(|m| m.content.clone())
                    .unwrap_or_default(),
            };
            host::spawn_api_chat(req, stx);
        }
    }
    events::spawn_stream_forward(srx, tx.clone());
    Ok(())
}

pub fn effective_model(settings: &Settings) -> String {
    if !settings.model.trim().is_empty() {
        settings.model.trim().to_string()
    } else {
        providers::find(&settings.provider)
            .map(|p| p.default_model.to_string())
            .unwrap_or_default()
    }
}

/// Run the core agent loop in a background thread and forward steps as
/// events. Uses `prism_core::agent::run_agent` with a blocking LLM step
/// over the shared reqwest transport; native file tools are registered
/// against the workspace root. Streaming surfaces drive the same loop
/// via their own StepFn — loop semantics live in the core only.
pub mod agent_job {
    use super::*;
    use prism_core::agent::{AgentResult, CalculatorTool, StepMessage, ToolRegistry};
    use prism_core::native_tools::{self};
    use prism_core::runs::RunObserver;
    use prism_core::sandbox::{resolve_policy, ResolvedSandbox, SandboxPolicy};
    use prism_core::subagents::SubagentRegistry;
    use prism_core::transport::{HttpRequest, ReqwestTransport, Transport};
    use std::time::Duration;

    struct FilelessLlmStep<'a> {
        /// Local or remote: the step never learns which, because both
        /// are `Transport`s to it.
        transport: &'a dyn Transport,
        base_url: String,
        api_key: String,
        model: String,
        temperature: f32,
        max_tokens: Option<u32>,
    }

    /// Forwards each tool-call lifecycle snapshot to the UI event channel.
    /// Detached runs have no channel (`tx: None`), so their calls are
    /// simply not reported to a window.
    struct EventToolObserver {
        tx: Option<Sender<Event>>,
    }

    impl prism_core::lifecycle::ToolCallObserver for EventToolObserver {
        fn observe(&self, update: &prism_core::lifecycle::ToolCallUpdate) {
            if let Some(tx) = &self.tx {
                let _ = tx.send(Event::ToolCall(update.clone()));
            }
        }
    }

    /// A live tracker and a durable file both want the transitions.
    /// The loop reports once; this hands one update to each.
    struct FanOut<'a> {
        durable: &'a dyn RunObserver,
        live: &'a prism_core::runs::RunTracker,
    }

    impl RunObserver for FanOut<'_> {
        fn observe(&self, id: &str, update: prism_core::runs::RunUpdate) {
            self.durable.observe(id, update.clone());
            // The tracker refuses an illegal transition by returning
            // Err; a status list is not worth failing a run over.
            let _ = self.live.update(id, update);
        }
    }

    impl<'a> FilelessLlmStep<'a> {
        /// One blocking completion over the OpenAI-compat endpoint.
        fn complete(&self, system: &str, history: &[StepMessage]) -> Result<String, String> {
            let body = serde_json::json!({
                "model": self.model,
                "temperature": self.temperature,
                "max_tokens": self.max_tokens.unwrap_or(2048),
                "messages": std::iter::once(serde_json::json!({
                    "role": "system", "content": system,
                }))
                .chain(history.iter().map(|m| serde_json::json!({
                    "role": m.role, "content": m.content,
                })))
                .collect::<Vec<_>>(),
            });
            let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
            if !self.api_key.is_empty() {
                headers.push((
                    "Authorization".to_string(),
                    format!("Bearer {}", self.api_key),
                ));
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("runtime: {e}"))?;
            rt.block_on(async {
                let bytes = self
                    .transport
                    .post_body(HttpRequest {
                        url: prism_core::providers::chat_completions_url(&self.base_url),
                        headers,
                        body: Some(body.to_string()),
                    })
                    .await?;
                let v: serde_json::Value =
                    serde_json::from_slice(&bytes).map_err(|e| format!("json: {e}"))?;
                v["choices"][0]["message"]["content"]
                    .as_str()
                    .map(String::from)
                    .ok_or_else(|| "missing choices[0].message.content in response".into())
            })
        }
    }

    /// Load the sandbox policy: a path to a policy JSON file, or inline
    /// JSON (`PRISM_AGENT_SANDBOX_POLICY` accepts both).
    fn load_sandbox_policy(source: &str) -> Result<ResolvedSandbox, String> {
        let text = match std::fs::read_to_string(source) {
            Ok(text) => text,
            Err(_) if source.contains('{') => source.to_string(),
            Err(e) => {
                return Err(match std::fs::exists(source) {
                    Ok(true) => format!("sandbox policy {source}: {e}"),
                    _ => format!("sandbox policy: could not open {source} ({e})"),
                })
            }
        };
        let policy: SandboxPolicy =
            prism_core::sandbox::parse_policy(&text).map_err(|e| format!("policy: {e}"))?;
        Ok(resolve_policy(&policy))
    }

    /// Spawn the agent loop; `tx` receives `Event::Stream` updates keyed
    /// as system lines (step thoughts/actions) plus the final answer.
    ///
    /// The loop's status lands in a tracker the caller supplies (or a
    /// private one when it does not), so a host can render a run list
    /// while the loop runs. `id` names the run in that tracker.
    pub fn spawn(
        settings: &Settings,
        task: &str,
        workspace_root: std::path::PathBuf,
        tx: &Sender<Event>,
    ) -> Result<(), String> {
        spawn_into(
            settings,
            task,
            workspace_root,
            tx,
            None,
            "foreground".to_string(),
            None,
        )
    }

    /// Spawn with the caller's own run tracker, id and machine — the
    /// form an interactive host (the TUI, the desktop) uses, because it
    /// wants to show the run while it runs.
    pub fn spawn_into(
        settings: &Settings,
        task: &str,
        workspace_root: std::path::PathBuf,
        tx: &Sender<Event>,
        runs: Option<std::sync::Arc<prism_core::runs::RunTracker>>,
        id: String,
        machine: Option<prism_core::machines::Machine>,
    ) -> Result<(), String> {
        spawn_inner(
            settings,
            task,
            workspace_root,
            Some(tx.clone()),
            // No durable observer: nothing outlives the window to read a
            // file, so the live tracker is the whole record.
            &prism_core::runs::NoRunObserver,
            id,
            machine,
            None,
            runs,
            0,
        )
    }

    /// Spawn a detached run: the same loop, the same tools, but the
    /// status lives in a durable file rather than in a window, and the
    /// model calls may go through a remote machine's transport.
    ///
    /// Returns the channel the loop's result arrives on. The detached
    /// caller is a child process waiting to exit, so it reads the one
    /// result and then ends.
    pub fn spawn_detached(
        settings: &Settings,
        task: &str,
        workspace_root: std::path::PathBuf,
        observer: &'static dyn RunObserver,
        id: &'static str,
        machine: Option<prism_core::machines::Machine>,
    ) -> Result<std::sync::mpsc::Receiver<AgentResult>, String> {
        spawn_detached_resuming(settings, task, workspace_root, observer, id, machine, 0)
    }

    /// [`Self::spawn_detached`] continuing an interrupted run.
    ///
    /// `resume_from` is the step the previous execution reached: the
    /// status counter keeps counting from there, and the run's first
    /// report claims the resume so the run's own record — left in
    /// `Working` by the killed process — accepts it instead of
    /// dropping every step this one reports.
    pub fn spawn_detached_resuming(
        settings: &Settings,
        task: &str,
        workspace_root: std::path::PathBuf,
        observer: &'static dyn RunObserver,
        id: &'static str,
        machine: Option<prism_core::machines::Machine>,
        resume_from: usize,
    ) -> Result<std::sync::mpsc::Receiver<AgentResult>, String> {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        spawn_inner(
            settings,
            task,
            workspace_root,
            None,
            observer,
            id.to_string(),
            machine,
            Some(done_tx),
            None,
            resume_from,
        )?;
        Ok(done_rx)
    }

    /// One spawn path for both callers: the loop is identical, only
    /// where its status goes differs.
    fn spawn_inner(
        settings: &Settings,
        task: &str,
        workspace_root: std::path::PathBuf,
        tx: Option<Sender<Event>>,
        observer: &'static dyn RunObserver,
        id: String,
        machine: Option<prism_core::machines::Machine>,
        done: Option<Sender<AgentResult>>,
        live_runs: Option<std::sync::Arc<prism_core::runs::RunTracker>>,
        resume_from: usize,
    ) -> Result<(), String> {
        let (resolved, api_key) = credentials(settings)?;
        // A remote machine is reached through SSH to an endpoint on
        // that machine; the local path is the provider's own base URL.
        let (base_url, transport): (String, &'static dyn Transport) = match machine {
            Some(machine) => {
                if !machine.is_ready() {
                    return Err(format!("machine {} is not configured", machine.id));
                }
                let base_url = machine.base_url.clone();
                let transport: &'static dyn Transport =
                    Box::leak(Box::new(prism_core::machines::MachineTransport::new(machine)));
                (base_url, transport)
            }
            None => (
                resolved.base_url.clone(),
                Box::leak(Box::new(ReqwestTransport::new())),
            ),
        };
        let step_impl = FilelessLlmStep {
            transport,
            base_url,
            api_key: api_key.trim().to_string(),
            model: if settings.model.trim().is_empty() {
                resolved.default_model.clone()
            } else {
                settings.model.trim().to_string()
            },
            temperature: settings.temperature,
            max_tokens: settings.max_tokens,
        };
        let sandbox = sandbox_posture()?;
        let task = task.to_string();
        let settings = settings.clone();

        // Agent loop runs on its own thread (blocking LLM steps), tools
        // scoped to the workspace root. Mutating tools stay on Ask =>
        // headless deny unless the user flips them with /agent-perms.
        std::thread::spawn(move || {
            let registry = build_registry(&workspace_root, &sandbox);
            if let Some(tx) = &tx {
                register_mcp(&registry, tx);
            }
            apply_permissions(&registry, &settings);

            let result: AgentResult = {
                let mut step_fn =
                    |system: &str, hist: &[StepMessage]| step_impl.complete(system, hist);
                // Status flows two ways at once: the caller's observer
                // (a durable file for a detached run) and the live
                // tracker a foreground window renders. A caller that
                // supplied no tracker gets a private one, so the loop
                // still reports through the same path.
                let owned = live_runs
                    .clone()
                    .unwrap_or_else(|| std::sync::Arc::new(prism_core::runs::RunTracker::new()));
                let runs = owned;
                if let Some(tx) = &tx {
                    let _ = tx.send(Event::RunStatus("working".into()));
                }
                let observer = FanOut {
                    durable: observer,
                    live: runs.as_ref(),
                };
                // `resume_from` > 0 means this process continues a run
                // a killed one left behind: the step counter continues
                // rather than restarting, and the first report claims
                // the resume so the run's record accepts it.
                let tool_observer = EventToolObserver { tx: tx.clone() };
                let result = prism_core::agent::run_with_strategy_resuming_lifecycle(
                    &task,
                    &mut step_fn,
                    &registry,
                    12,
                    &|_, _| false,
                    prism_core::agent::AgentStrategy::React,
                    &id,
                    &observer,
                    resume_from,
                    &tool_observer,
                );
                if let Some(tx) = &tx {
                    let row = runs.record(&id);
                    let _ = tx.send(Event::RunStatus(match row {
                        Some(row) if row.status == prism_core::runs::RunStatus::Done => "done".into(),
                        _ => "failed".into(),
                    }));
                }
                if let Some(done) = &done {
                    let _ = done.send(result.clone());
                }
                result
            };

            if let Some(tx) = &tx {
                let _ = tx.send(Event::AgentDone(result));
            }
        });
        Ok(())
    }

    /// Spawn one background subagent run. The model comes from the
    /// core's forced order (spec → session → provider default) and the
    /// tool surface is the core's allowlist clamp over this host's
    /// registry (with MCP tools when the config provides them).
    pub fn spawn_subagent(
        settings: &Settings,
        id: &str,
        spec_name: &str,
        task: &str,
        workspace_root: std::path::PathBuf,
        tx: &Sender<Event>,
    ) -> Result<(), String> {
        let (resolved, api_key) = credentials(settings)?;
        let (registry_specs, _warnings) = config_registry();
        // Unknown name fails here, before any thread spawns.
        registry_specs
            .get(spec_name)
            .ok_or_else(|| format!("unknown subagent {spec_name:?}"))?;
        let session_model = if settings.model.trim().is_empty() {
            resolved.default_model.clone()
        } else {
            settings.model.trim().to_string()
        };
        let model = registry_specs
            .resolve_model(
                spec_name,
                &session_model,
                Some(resolved.default_model.clone()),
            )
            .map_err(|e| format!("subagent model: {e}"))?
            .model;
        let step_impl = FilelessLlmStep {
            transport: Box::leak(Box::new(ReqwestTransport::new())),
            base_url: resolved.base_url.clone(),
            api_key: api_key.trim().to_string(),
            model,
            temperature: settings.temperature,
            max_tokens: settings.max_tokens,
        };
        let sandbox = sandbox_posture()?;
        let id = id.to_string();
        let spec_name = spec_name.to_string();
        let task = task.to_string();
        let settings = settings.clone();
        let tx = tx.clone();

        std::thread::spawn(move || {
            let registry = build_registry(&workspace_root, &sandbox);
            register_mcp(&registry, &tx);
            apply_permissions(&registry, &settings);
            // Clamp: the allowlist intersected with what this host
            // actually advertises (empty allowlist = full surface).
            let effective = registry_specs.clamp_tools(&spec_name, &registry.tool_names());
            let registry = match effective {
                Ok(names) => filter_registry(&registry, &names),
                Err(e) => {
                    let _ = tx.send(Event::SubagentDone {
                        id,
                        spec: spec_name,
                        result: AgentResult {
                            answer: String::new(),
                            steps: Vec::new(),
                            completed: false,
                            error: Some(e),
                        },
                    });
                    return;
                }
            };

            let result: AgentResult = {
                let mut step_fn =
                    |system: &str, hist: &[StepMessage]| step_impl.complete(system, hist);
                let tool_observer = EventToolObserver {
                    tx: Some(tx.clone()),
                };
                prism_core::agent::run_with_strategy_lifecycle(
                    &task,
                    &mut step_fn,
                    &registry,
                    12,
                    &|_, _| false,
                    prism_core::agent::AgentStrategy::React,
                    &id,
                    &prism_core::NoRunObserver,
                    &tool_observer,
                )
            };
            let _ = tx.send(Event::SubagentDone {
                id,
                spec: spec_name,
                result,
            });
        });
        Ok(())
    }

    /// Provider resolution + key check shared by the mainline and
    /// subagent spawn paths.
    fn credentials(
        settings: &Settings,
    ) -> Result<(prism_core::settings::ResolvedProvider, String), String> {
        let resolved = settings
            .resolve_provider(&settings.provider)
            .ok_or_else(|| format!("unknown provider {}", settings.provider))?;
        let api_key = settings.key_for(&settings.provider);
        if resolved.needs_key && api_key.trim().is_empty() {
            return Err(format!(
                "API key required for {} — /key <key>",
                resolved.label
            ));
        }
        Ok((resolved, api_key))
    }

    /// The sandbox posture before anything spawns
    /// (`PRISM_AGENT_SANDBOX_POLICY` = inline policy JSON or a path).
    /// A strict policy this host cannot enforce fails the job instead
    /// of silently weakening; `auto` keeps running with the record kept
    /// in each shell observation.
    fn sandbox_posture(
    ) -> Result<Option<(ResolvedSandbox, prism_core::sandbox::SandboxUsed)>, String> {
        let Ok(source) = std::env::var("PRISM_AGENT_SANDBOX_POLICY") else {
            return Ok(None);
        };
        let resolved = load_sandbox_policy(&source)?;
        match prism_core::sandbox::plan_spawn(&resolved) {
            Ok(used) => Ok(Some((resolved, used))),
            Err(outcome) => {
                let reason = prism_core::sandbox::outcome_str(&outcome);
                Err(format!("sandbox preflight: {reason}"))
            }
        }
    }

    /// Connect every configured MCP server and register its tools in
    /// this run's registry. Failures are reported as system lines; a
    /// dead server never stops the run (Cursor behaves the same).
    fn register_mcp(registry: &ToolRegistry, tx: &Sender<Event>) {
        let Some(file) = prism_core::mcp::load_file() else {
            return;
        };
        if file.mcp_servers.is_empty() {
            return;
        }
        let surface = prism_core::mcp::McpSurface::connect(&file, Duration::from_secs(10));
        // Foreign tools: Ask by default. A persisted override in
        // settings can raise a specific tool to Allow (see
        // `apply_permissions`), which is the only way one gets Allow.
        registry.register_mcp_tools(
            surface
                .tools
                .iter()
                .map(|t| t.clone() as std::sync::Arc<dyn prism_core::agent::Tool>),
        );
        if !surface.tools.is_empty() {
            let _ = tx.send(Event::Notice(format!(
                "mcp: {} tool(s) registered from {} server config(s)",
                surface.tools.len(),
                file.mcp_servers.len()
            )));
        }
        for e in &surface.errors {
            let _ = tx.send(Event::Notice(format!("mcp: {e}")));
        }
    }

    /// The subagent registry this host runs with: the shipped profiles
    /// plus the `subagents` entries in the shared MCP config file.
    pub fn config_registry() -> (SubagentRegistry, Vec<String>) {
        let mut reg = SubagentRegistry::default();
        let warnings = match prism_core::mcp::load_file() {
            Some(file) => reg.upsert_config_specs(&file.subagents).1,
            None => Vec::new(),
        };
        (reg, warnings)
    }

    /// A registry with only the named tools (the subagent clamp).
    fn filter_registry(registry: &ToolRegistry, names: &[String]) -> ToolRegistry {
        let filtered = ToolRegistry::new();
        for name in names {
            if let Some(tool) = registry.get(name) {
                filtered.register(tool);
            }
        }
        filtered
    }

    /// Build the tool registry the agent loop runs with. Shared by the
    /// spawn path and the permission editor so the editor lists exactly
    /// the tools the loop will have.
    fn build_registry(
        workspace_root: &std::path::Path,
        sandbox: &Option<(ResolvedSandbox, prism_core::sandbox::SandboxUsed)>,
    ) -> ToolRegistry {
        let registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(CalculatorTool));
        native_tools::register_all(&registry, workspace_root);

        // Opted-in guarded shell: the sandbox policy is the permission
        // boundary, so the tool registers at the default Allow and every
        // call runs guard → denylist → enforced subprocess.
        //
        // `native-transport` is a prism-core feature, not a prism-cli
        // feature. `#[cfg(feature = "native-transport")]` here was always
        // false because apps/cli/Cargo.toml declares no such feature, so
        // GuardedShellTool never registered and the agent could not run
        // shell commands. Checking the target OS alone is correct: the
        // dependency's native-transport is enabled in Cargo.toml.
        #[cfg(target_os = "linux")]
        if let Some((res, _used)) = sandbox {
            registry.register(std::sync::Arc::new(prism_core::sandbox::GuardedShellTool {
                res: res.clone(),
            }));
        }
        #[cfg(not(target_os = "linux"))]
        {
            // Policy posture was validated before spawn; neither the
            // guard nor the enforcement layer exists on this host, so
            // no shell tool is registered.
            let _ = sandbox;
        }
        registry
    }

    /// Persisted permission overrides from settings (`/permissions`,
    /// `prism permissions set`). Explicit entries only; the registry's
    /// own defaults stand for everything else.
    fn apply_permissions(registry: &ToolRegistry, settings: &Settings) {
        for tool in settings.tool_permissions.keys() {
            if let Some(level) = settings.tool_permission(tool) {
                registry.set_permission(tool, level);
            }
        }
    }

    /// The tool names the agent loop would run with on this host. The
    /// permission editor renders this list.
    pub fn available_tool_names() -> Vec<String> {
        let root = std::path::PathBuf::from(".");
        // No sandbox policy here: the list is the same either way, and
        // probing the policy would read the environment for no reason.
        build_registry(&root, &None).tool_names()
    }
}
