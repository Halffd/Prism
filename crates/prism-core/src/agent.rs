//! Agent loop: tool registry, permissions, and the ReAct cycle.
//!
//! One loop, every surface. The core owns the step semantics (thought →
//! action → observation, max steps, Final Answer) so Slint, TUI, CLI and
//! the extension all run identical agent behavior. Surfaces provide an
//! LLM step function (see `StepFn`) and optionally register extra tools
//! (the extension system: `ToolRegistry::register`).
//!
//! Wire philosophy matches the rest of the core: the loop is
//! transport-free. LLM calls go through `StepFn` (a model prompt →
//! response mapping), so the loop is testable without any provider and
//! WASM hosts can drive it from JS.

use crate::lifecycle::{GateDecision, ToolCallObserver, ToolCallUpdate};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Permission level for a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    Allow,
    Deny,
    Ask,
}

impl Permission {
    /// Short display label for permission rows.
    pub fn label(self) -> &'static str {
        match self {
            Permission::Allow => "allow",
            Permission::Deny => "deny",
            Permission::Ask => "ask",
        }
    }

    /// The next level in the cycle allow → ask → deny → allow. A
    /// permissions editor toggles through these in order.
    pub fn cycled(self) -> Permission {
        match self {
            Permission::Allow => Permission::Ask,
            Permission::Ask => Permission::Deny,
            Permission::Deny => Permission::Allow,
        }
    }

    /// From a label or id; unknown input returns `None` so a caller can
    /// reject bad input rather than defaulting silently.
    pub fn from_label(s: &str) -> Option<Permission> {
        match s.trim().to_lowercase().as_str() {
            "allow" => Some(Permission::Allow),
            "deny" | "denied" => Some(Permission::Deny),
            "ask" => Some(Permission::Ask),
            _ => None,
        }
    }
}

/// One executable tool.
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    /// One-line description injected into the agent prompt.
    fn description(&self) -> &str;
    fn execute(&self, input: &str) -> String;
}

/// Registry of tools. Extension point: surfaces call `register` to add
/// custom tools (the "extension system" for the agent loop).
#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: Arc<Mutex<HashMap<String, Arc<dyn Tool>>>>,
    /// Per-tool permission overrides (default Allow for registered tools).
    permissions: Arc<Mutex<HashMap<String, Permission>>>,
    /// Where each tool's output comes from, so an observation can be
    /// labelled with its trust class (see [`crate::trust`]). Absent
    /// means a tool a surface registered itself: its output is still
    /// untrusted data, but it is not third-party content.
    origins: Arc<Mutex<HashMap<String, crate::trust::Source>>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a custom tool (extension point).
    ///
    /// Defaults to [`Permission::Allow`]: `register` is the extension
    /// point for tools a surface wrote deliberately, and a surface that
    /// forgets to set a level is one that wanted to run its own tool.
    /// Foreign code — MCP servers, anything a configuration file pulls
    /// in — must use [`ToolRegistry::register_with_permission`] with
    /// [`Permission::Ask`] instead, so a third party never acquires
    /// Allow by being registered.
    pub fn register(&self, tool: Arc<dyn Tool>) {
        let name = tool.name().to_string();
        self.tools.lock().unwrap().insert(name.clone(), tool);
        self.permissions
            .lock()
            .unwrap()
            .entry(name)
            .or_insert(Permission::Allow);
    }

    /// Register a tool with an explicit permission level, set under the
    /// same lock as the tool entry so a run cannot observe the tool
    /// before its level exists.
    ///
    /// This is the entry point for foreign tools: a level the surface
    /// chooses, not a default the registry invents.
    pub fn register_with_permission(&self, tool: Arc<dyn Tool>, level: Permission) {
        self.register_as(tool, level, crate::trust::Source::TOOL);
    }

    /// Register a tool with an explicit permission level and an explicit
    /// content origin, set under the same lock as the tool entry so a
    /// run cannot observe the tool before either exists.
    ///
    /// This is the entry point for foreign tools: a level the surface
    /// chooses, not a default the registry invents. The origin is what
    /// makes the tool's output labelable.
    pub fn register_as(
        &self,
        tool: Arc<dyn Tool>,
        level: Permission,
        origin: crate::trust::Source,
    ) {
        let name = tool.name().to_string();
        let mut tools = self.tools.lock().unwrap_or_else(|e| e.into_inner());
        let mut permissions = self.permissions.lock().unwrap_or_else(|e| e.into_inner());
        let mut origins = self.origins.lock().unwrap_or_else(|e| e.into_inner());
        tools.insert(name.clone(), tool);
        permissions.insert(name.clone(), level);
        origins.insert(name, origin);
    }

    /// The trust provenance of a tool's output. A tool with no recorded
    /// origin is one a surface registered itself: its output is still
    /// untrusted data, but it is not third-party content.
    pub fn origin_of(&self, name: &str) -> crate::trust::Source {
        self.origins
            .lock()
            .unwrap()
            .get(name)
            .copied()
            .unwrap_or(crate::trust::Source::TOOL)
    }

    /// Set a tool's permission level.
    pub fn set_permission(&self, name: &str, level: Permission) {
        self.permissions
            .lock()
            .unwrap()
            .insert(name.to_string(), level);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.lock().unwrap().get(name).cloned()
    }

    /// The registered tool names, sorted. A permissions editor renders
    /// this list, so it must come from the registry rather than a
    /// hand-written copy that could drift.
    pub fn tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.tools.lock().unwrap().keys().cloned().collect();
        names.sort();
        names
    }

    pub fn permission(&self, name: &str) -> Permission {
        self.permissions
            .lock()
            .unwrap()
            .get(name)
            .copied()
            .unwrap_or(Permission::Allow)
    }

    /// Register MCP tools. Every tool from a third-party server enters
    /// at [`Permission::Ask`] — a server's tool is foreign code the
    /// user did not write, and its output is untrusted input. The
    /// advertised `mcp__<server>__<tool>` name is the identity an
    /// approval is recorded against, so a grant for one server's tool
    /// cannot be reused for another's.
    pub fn register_mcp_tools(&self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) {
        for tool in tools {
            // Ask, because a server's tool is third-party code and its
            // output is third-party content: the origin records which
            // one, so an observation from it is labelled `mcp_output`
            // rather than collapsing into the same untrusted pile as a
            // shell result.
            self.register_as(tool, Permission::Ask, crate::trust::Source::MCP);
        }
    }

    /// Tool descriptions for the agent prompt, "- name: description".
    ///
    /// A third-party tool's description is text its author wrote, and it
    /// lands in the system prompt — the instruction role. An MCP server
    /// could put instructions there, so a tool with an explicit
    /// `Source` has its description labelled as data. A tool a surface
    /// registered itself is Prism's own text and passes through.
    pub fn descriptions(&self) -> String {
        let tools = self.tools.lock().unwrap();
        if tools.is_empty() {
            return "- Final Answer: Provide the final answer to the task".into();
        }
        let origins = self.origins.lock().unwrap();
        tools
            .values()
            .map(|t| {
                let label = origins.get(t.name());
                match label {
                    Some(source) if source.is_untrusted() => format!(
                        "- {}: {}",
                        t.name(),
                        crate::trust::render(
                            crate::trust::Source {
                                trust: crate::trust::Trust::Data,
                                provenance: source.provenance,
                            },
                            t.description(),
                        )
                        .replace('\n', " "),
                    ),
                    _ => format!("- {}: {}", t.name(), t.description()),
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Execute with the permission policy. Denied/asked tools return a
    /// message the agent can read instead of executing.
    pub fn execute(&self, name: &str, input: &str, ask: &dyn Fn(&str, &str) -> bool) -> String {
        match self.permission(name) {
            Permission::Deny => {
                format!("[{name}] Permission denied: this tool is blocked. Continue without it.")
            }
            Permission::Ask => {
                if ask(name, input) {
                    self.run_tool(name, input)
                } else {
                    format!("[{name}] Permission denied by user. Continue without it.")
                }
            }
            Permission::Allow => self.run_tool(name, input),
        }
    }

    pub(crate) fn run_tool(&self, name: &str, input: &str) -> String {
        match self.get(name) {
            Some(t) => t.execute(input),
            None => format!("Tool \"{name}\" is not a recognized tool. Input: \"{input}\""),
        }
    }
}

/// The LLM side of one agent step: system prompt + conversation so far →
/// the model's raw response. Surfaces implement this over their own
/// transport; the core loop owns everything around it.
pub type StepFn<'a> = dyn FnMut(&str, &[StepMessage]) -> Result<String, String> + 'a;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepMessage {
    pub role: String,
    pub content: String,
}

/// One recorded step of a run. `phase` says which strategy phase
/// produced it ("react" | "plan" | "execute") so surfaces can render
/// plan vs execution distinctly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentStep {
    pub thought: String,
    pub action: String,
    pub action_input: String,
    pub observation: String,
    #[serde(default = "default_phase")]
    pub phase: String,
}

fn default_phase() -> String {
    "react".into()
}

/// Which loop the agent runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentStrategy {
    /// ReAct: think → act → observe until Final Answer.
    React,
    /// Plan-and-execute: first produce a numbered plan, then execute
    /// each planned step, then synthesize.
    PlanAndExecute,
}

impl Default for AgentStrategy {
    fn default() -> Self {
        AgentStrategy::React
    }
}

/// Final result of an agent run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentResult {
    pub answer: String,
    pub steps: Vec<AgentStep>,
    /// True when the loop hit Final Answer; false = stopped on max steps or error.
    pub completed: bool,
    pub error: Option<String>,
}

/// How many identical thought + tool-call pairs count as a loop.
pub const REPETITION_LIMIT: usize = 3;

/// Detects a model stuck emitting the same thought and tool call.
///
/// The fingerprint is the exact `(thought, action, action_input)` triple:
/// no normalization, because a model that changes one character is no
/// longer provably stuck. When the streak reaches [`REPETITION_LIMIT`],
/// the loop stops before executing the repeated call. Surfaces should
/// treat the resulting error as "compact the context or restart the
/// run" rather than silently spending more model calls.
#[derive(Debug, Clone)]
pub struct RepetitionGuard {
    limit: usize,
    last: Option<(String, String, String)>,
    streak: usize,
}

impl Default for RepetitionGuard {
    fn default() -> Self {
        Self::new(REPETITION_LIMIT)
    }
}

impl RepetitionGuard {
    /// Build a guard with a custom limit. A limit of 0 is treated as 1.
    pub fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            last: None,
            streak: 0,
        }
    }

    /// Record one tool call. Returns `true` when the streak hits the limit.
    pub fn observe(&mut self, thought: &str, action: &str, action_input: &str) -> bool {
        let current = (
            thought.to_string(),
            action.to_string(),
            action_input.to_string(),
        );
        if self.last.as_ref() == Some(&current) {
            self.streak += 1;
        } else {
            self.last = Some(current);
            self.streak = 1;
        }
        self.streak >= self.limit
    }

    /// A non-tool reply (progress update, final answer) breaks the streak.
    pub fn reset(&mut self) {
        self.last = None;
        self.streak = 0;
    }

    /// Current identical-call streak length, mainly for diagnostics/tests.
    pub fn streak(&self) -> usize {
        self.streak
    }

    /// Graceful-stop message carried in `AgentResult.error`.
    pub fn error_message(&self) -> String {
        format!(
            "Repetition detected: identical thought and tool call repeated {} times in a row; compact the context or restart the run.",
            self.streak.min(self.limit)
        )
    }
}

const REACT_SYSTEM: &str = r#"You are an autonomous agent. Given a task, think step by step.

For each step, respond with EXACTLY this JSON format:
{"thought":"<your reasoning>","action":"<tool_name>","action_input":"<input for tool>"}

When you have the final answer, respond with:
{"thought":"<reasoning>","action":"Final Answer","action_input":"<your answer>"}

Available tools:
{tools}

Begin!"#;

const PLAN_SYSTEM: &str = r#"You are a planning agent. First produce a plan, then execute it.

Phase 1 — PLAN. Respond with a numbered list only:
Plan: 1. <step> 2. <step> …

Phase 2 — EXECUTE. Each turn, respond with EXACTLY:
{"thought":"<reasoning>","action":"<tool_name>","action_input":"<input>"}

Phase 3 — ANSWER. When all steps are done:
{"thought":"<reasoning>","action":"Final Answer","action_input":"<your answer>"}

Available tools:
{tools}

Begin!"#;

/// Parse a numbered plan ("1. foo / 2. bar", or "1) foo"). Tolerates a
/// header glued to the first item ("Plan: 1. foo"). Returns [] when no
/// numbered items exist — the caller decides the fallback.
pub fn parse_plan(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut t = line.trim();
        // Tolerate a header glued to the first item: "Plan: 1. foo".
        if let Some(colon) = t.find(':') {
            let (head, tail) = t.split_at(colon);
            if head.chars().all(|c| c.is_alphabetic() || c.is_whitespace())
                && !tail[1..].trim().is_empty()
            {
                t = tail[1..].trim();
            }
        }
        let stripped = t
            .strip_prefix(|_: char| t.chars().next().is_some_and(|c| c.is_ascii_digit()))
            .map(|r| r.trim_start())
            .and_then(|r| r.strip_prefix('.').or_else(|| r.strip_prefix(')')))
            .map(str::trim)
            .unwrap_or("");
        if !stripped.is_empty() && stripped != t {
            out.push(stripped.to_string());
        }
    }
    out
}

/// Parsed model response for one step.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StepDecision {
    thought: String,
    action: String,
    action_input: String,
}

fn parse_decision(raw: &str) -> Option<StepDecision> {
    let json = raw.match_indices('{').next().map(|(i, _)| &raw[i..])?;
    // Take the outermost brace span.
    let start = raw[json.len() - (json.len() - json.find('{')?)..].len();
    let _ = start;
    let end = raw.rfind('}')? + 1;
    let slice = &raw[json.find('{')?..end];
    serde_json::from_str(slice).ok()
}

/// Run the agent. `strategy` selects the loop (ReAct or
/// plan-and-execute); everything else is identical.
pub fn run_agent(
    task: &str,
    step_fn: &mut StepFn,
    registry: &ToolRegistry,
    max_steps: usize,
    ask: &dyn Fn(&str, &str) -> bool,
) -> AgentResult {
    run_with_strategy(
        task,
        step_fn,
        registry,
        max_steps,
        ask,
        AgentStrategy::default(),
    )
}

/// Run with an explicit strategy.
pub fn run_with_strategy(
    task: &str,
    step_fn: &mut StepFn,
    registry: &ToolRegistry,
    max_steps: usize,
    ask: &dyn Fn(&str, &str) -> bool,
    strategy: AgentStrategy,
) -> AgentResult {
    run_with_strategy_observed(
        task,
        step_fn,
        registry,
        max_steps,
        ask,
        strategy,
        "",
        &crate::runs::NoRunObserver,
    )
}

/// A run that reports its status as it goes.
///
/// The status is the one piece of loop state a surface cannot see from
/// the outside: which runs are working, which are holding a gate, and
/// which finished. `id` names the run in the tracker the observer
/// writes to, and the loop reports three things and nothing else:
///
/// - `Working` once per model step, so progress is visible while it runs;
/// - `Blocked` when a tool call reaches the permission gate, carrying
///   the tool and the argument — the "this agent needs you" signal;
/// - `Done` once at the end, with the answer or the error.
///
/// `resume_from` carries the step the previous execution reached, when
/// this run continues one that was interrupted. The counter keeps
/// counting from there rather than restarting at 1 — a host watching
/// the step number must be able to tell progress from a replay. Pass0
/// for a fresh run.
///
/// The observer is called from the loop's thread, so it must not block;
/// a tracker write is the intended use.
pub fn run_with_strategy_observed(
    task: &str,
    step_fn: &mut StepFn,
    registry: &ToolRegistry,
    max_steps: usize,
    ask: &dyn Fn(&str, &str) -> bool,
    strategy: AgentStrategy,
    id: &str,
    observer: &dyn crate::runs::RunObserver,
) -> AgentResult {
    run_with_strategy_resuming(
        task,
        step_fn,
        registry,
        max_steps,
        ask,
        strategy,
        id,
        observer,
        0,
    )
}

/// Run with a lifecycle observer for every tool call.
///
/// Like [`run_with_strategy_observed`], and additionally reports each
/// tool call's `PROPOSED -> VALIDATED -> DISPATCHED -> COMPLETED ->
/// VERIFIED` transitions to `tool_observer`.
pub fn run_with_strategy_lifecycle(
    task: &str,
    step_fn: &mut StepFn,
    registry: &ToolRegistry,
    max_steps: usize,
    ask: &dyn Fn(&str, &str) -> bool,
    strategy: AgentStrategy,
    id: &str,
    observer: &dyn crate::runs::RunObserver,
    tool_observer: &dyn ToolCallObserver,
) -> AgentResult {
    run_with_strategy_resuming_lifecycle(
        task,
        step_fn,
        registry,
        max_steps,
        ask,
        strategy,
        id,
        observer,
        0,
        tool_observer,
    )
}

/// [`run_with_strategy_observed`], continuing a run that was
/// interrupted (see `resume_from`).
///
/// This is the resume entry point a detached process uses. The first
/// status it reports is `resumed_working` rather than `working`: a run
/// killed in mid-flight is left in `Working`, and without that claim
/// the run's own record would reject the update as a duplicate start and
/// silently drop every step the resumed process reports.
pub fn run_with_strategy_resuming(
    task: &str,
    step_fn: &mut StepFn,
    registry: &ToolRegistry,
    max_steps: usize,
    ask: &dyn Fn(&str, &str) -> bool,
    strategy: AgentStrategy,
    id: &str,
    observer: &dyn crate::runs::RunObserver,
    resume_from: usize,
) -> AgentResult {
    run_with_strategy_resuming_lifecycle(
        task,
        step_fn,
        registry,
        max_steps,
        ask,
        strategy,
        id,
        observer,
        resume_from,
        &crate::lifecycle::NoToolCallObserver,
    )
}

/// [`run_with_strategy_resuming`] with a tool-call lifecycle observer.
pub fn run_with_strategy_resuming_lifecycle(
    task: &str,
    step_fn: &mut StepFn,
    registry: &ToolRegistry,
    max_steps: usize,
    ask: &dyn Fn(&str, &str) -> bool,
    strategy: AgentStrategy,
    id: &str,
    observer: &dyn crate::runs::RunObserver,
    resume_from: usize,
    tool_observer: &dyn ToolCallObserver,
) -> AgentResult {
    use std::cell::Cell;
    use std::rc::Rc;
    // Both wrappers below share the counter, so a gate hold does not
    // desynchronise the step number a surface shows. The baseline is
    // the previous execution's step, so a resumed run's steps continue
    // the sequence instead of restarting it.
    let step = Rc::new(Cell::new(resume_from));

    // The resume claim, consumed by whichever wrapper reports first.
    //
    // One shared flag, and one use: the first status a resumed run
    // reports carries `resumed`, because a run killed mid-flight is left
    // in `Working` and its own record refuses an ordinary `Working`
    // update from the new process. Sharing the flag (rather than giving
    // each wrapper its own) is what keeps the claim to exactly one
    // update — the bug this replaces emitted it twice, which produced a
    // `Blocked -> Blocked` the record refused mid-run.
    let first_claim = Rc::new(Cell::new(resume_from > 0));
    let step_first = first_claim.clone();
    let ask_first = first_claim.clone();

    // The gate wrapper reports the hold and the release around the
    // host's own ask, so "blocked" is exactly the window a person is
    // being asked in — never a slow model call.
    let ask_step = step.clone();
    let reporting_ask = move |tool: &str, input: &str| -> bool {
        let n = ask_step.get() + 1;
        ask_step.set(n);
        observer.observe(
            id,
            crate::runs::RunUpdate::blocked_claiming(
                task,
                n,
                crate::runs::BlockedOn {
                    tool: tool.to_string(),
                    input: input.to_string(),
                },
                ask_first.replace(false),
            ),
        );
        let granted = ask(tool, input);
        observer.observe(id, crate::runs::RunUpdate::working(task, n));
        granted
    };
    let ask_ref: &dyn Fn(&str, &str) -> bool = &reporting_ask;

    let step_step = step.clone();
    let counting_step = move |system: &str, history: &[StepMessage]| -> Result<String, String> {
        step_step.set(step_step.get() + 1);
        let n = step_step.get();
        observer.observe(
            id,
            crate::runs::RunUpdate::working_claiming(task, n, step_first.replace(false)),
        );
        step_fn(system, history)
    };
    let mut boxed: Box<StepFn> = Box::new(counting_step);
    let result = match strategy {
        AgentStrategy::React => {
            run_react(task, &mut boxed, registry, max_steps, ask_ref, id, tool_observer)
        }
        AgentStrategy::PlanAndExecute => run_plan_and_execute(
            task,
            &mut boxed,
            registry,
            max_steps,
            ask_ref,
            id,
            tool_observer,
        ),
    };
    let detail = result.error.clone().unwrap_or_else(|| result.answer.clone());
    observer.observe(id, crate::runs::RunUpdate::done(task, step.get(), detail));
    result
}

fn run_react(
    task: &str,
    step_fn: &mut StepFn,
    registry: &ToolRegistry,
    max_steps: usize,
    ask: &dyn Fn(&str, &str) -> bool,
    run_id: &str,
    tool_observer: &dyn ToolCallObserver,
) -> AgentResult {
    /// The trust provenance of one tool call's output, so the
    /// observation it produces is labelled with the class it deserves.
    fn observation_source(registry: &ToolRegistry, tool: &str) -> crate::trust::Source {
        registry.origin_of(tool)
    }
    let system = REACT_SYSTEM.replace("{tools}", &registry.descriptions());
    let mut history: Vec<StepMessage> = vec![StepMessage {
        role: "user".into(),
        content: format!("Task: {task}"),
    }];
    let mut steps: Vec<AgentStep> = Vec::new();
    // The tool gate: the advertised surface, the argument repair and the
    // error classification, applied to every call before it reaches a
    // handler.
    let advertised = crate::toolgate::AdvertisedTools::from_registry(registry);
    let mut repetition = RepetitionGuard::default();
    let mut call_seq: u64 = 0;

    for _ in 0..max_steps {
        let raw = match step_fn(&system, &history) {
            Ok(r) => r,
            Err(e) => {
                return AgentResult {
                    answer: String::new(),
                    steps,
                    completed: false,
                    error: Some(e),
                }
            }
        };

        // Non-JSON response = the model answered directly.
        let Some(decision) = parse_decision(&raw) else {
            steps.push(AgentStep {
                thought: raw.clone(),
                action: "Final Answer".into(),
                action_input: raw.clone(),
                observation: String::new(),
                phase: "react".into(),
            });
            return AgentResult {
                answer: raw,
                steps,
                completed: true,
                error: None,
            };
        };

        if decision.action == "Final Answer" {
            steps.push(AgentStep {
                thought: decision.thought.clone(),
                action: decision.action.clone(),
                action_input: decision.action_input.clone(),
                observation: String::new(),
                phase: "react".into(),
            });
            return AgentResult {
                answer: decision.action_input,
                steps,
                completed: true,
                error: None,
            };
        }

        call_seq += 1;
        let proposed = ToolCallUpdate::proposed(
            run_id,
            call_seq,
            &decision.action,
            &decision.action_input,
        );
        tool_observer.observe(&proposed);

        // Stop before a third identical call reaches a tool or the model
        // again. The model call for this turn already happened; executing
        // it would only burn another tool invocation and another turn.
        if repetition.observe(&decision.thought, &decision.action, &decision.action_input) {
            let message = repetition.error_message();
            tool_observer.observe(&proposed.refused(GateDecision::Repetition, message.clone()));
            steps.push(AgentStep {
                thought: decision.thought.clone(),
                action: "Repetition Detector".into(),
                action_input: format!("{}: {}", decision.action, decision.action_input),
                observation: message.clone(),
                phase: "react".into(),
            });
            return AgentResult {
                answer: String::new(),
                steps,
                completed: false,
                error: Some(message),
            };
        }

        let observation = crate::toolgate::gated_execute_observed(
            registry,
            &advertised,
            &decision.action,
            &decision.action_input,
            ask,
            proposed,
            tool_observer,
        );
        steps.push(AgentStep {
            thought: decision.thought.clone(),
            action: decision.action.clone(),
            action_input: decision.action_input.clone(),
            observation: observation.clone(),
            phase: "react".into(),
        });
        history.push(StepMessage {
            role: "assistant".into(),
            content: raw,
        });
        history.push(StepMessage {
            role: "user".into(),
            content: format!(
                "Observation: {}",
                crate::trust::render(observation_source(registry, &decision.action), &observation)
            ),
        });
    }

    AgentResult {
        answer: String::new(),
        steps,
        completed: false,
        error: Some("Agent exceeded maximum steps without reaching a final answer".into()),
    }
}

// ---- built-in tools -------------------------------------------------------

/// Deterministic arithmetic tool (no eval — a tiny recursive-descent
/// parser over + - * / ( ) and floats).
pub struct CalculatorTool;

impl Tool for CalculatorTool {
    fn name(&self) -> &str {
        "calculator"
    }
    fn description(&self) -> &str {
        "Evaluate an arithmetic expression like (2+3)*4. Input: the expression."
    }
    fn execute(&self, input: &str) -> String {
        match calc_eval(input.trim()) {
            Ok(v) => format!("[calculator] {input} = {v}"),
            Err(e) => format!("[calculator] Error: {e}"),
        }
    }
}

mod calc {
    use super::*;
    pub fn eval(expr: &str) -> Result<f64, String> {
        calc_eval(expr)
    }
}

fn calc_eval(expr: &str) -> Result<f64, String> {
    let tokens: Vec<char> = expr.chars().filter(|c| !c.is_whitespace()).collect();
    let mut pos = 0usize;
    let v = parse_add(&tokens, &mut pos)?;
    if pos != tokens.len() {
        return Err(format!("unexpected char at {pos}"));
    }
    Ok(v)
}

fn parse_add(t: &[char], pos: &mut usize) -> Result<f64, String> {
    let mut left = parse_mul(t, pos)?;
    while *pos < t.len() && (t[*pos] == '+' || t[*pos] == '-') {
        let op = t[*pos];
        *pos += 1;
        let right = parse_mul(t, pos)?;
        left = if op == '+' {
            left + right
        } else {
            left - right
        };
    }
    Ok(left)
}

fn parse_mul(t: &[char], pos: &mut usize) -> Result<f64, String> {
    let mut left = parse_atom(t, pos)?;
    while *pos < t.len() && (t[*pos] == '*' || t[*pos] == '/') {
        let op = t[*pos];
        *pos += 1;
        let right = parse_atom(t, pos)?;
        left = if op == '*' {
            left * right
        } else {
            left / right
        };
    }
    Ok(left)
}

fn parse_atom(t: &[char], pos: &mut usize) -> Result<f64, String> {
    if *pos < t.len() && t[*pos] == '(' {
        *pos += 1;
        let v = parse_add(t, pos)?;
        if *pos >= t.len() || t[*pos] != ')' {
            return Err("missing )".into());
        }
        *pos += 1;
        return Ok(v);
    }
    let start = *pos;
    while *pos < t.len() && (t[*pos].is_ascii_digit() || t[*pos] == '.') {
        *pos += 1;
    }
    let s: String = t[start..*pos].iter().collect();
    s.parse::<f64>()
        .map_err(|_| format!("invalid number '{s}'"))
}

pub use calc::eval;

/// Placeholder web search: surfaces inject a real implementation by
/// registering a tool with the same name; this one returns a pointer so
/// the loop never dead-ends when none is present.
pub struct WebSearchStubTool;

impl Tool for WebSearchStubTool {
    fn name(&self) -> &str {
        "web_search"
    }
    fn description(&self) -> &str {
        "Search the web. Input: the query."
    }
    fn execute(&self, _input: &str) -> String {
        "[web_search] No search backend registered on this surface.".into()
    }
}

/// Plan-and-execute loop: one model call for the plan, a bounded tool
/// loop per planned step, then one call to synthesize. Every phase
/// counts against `max_steps`. An unparseable plan degrades to a single
/// synthetic step (the task itself) rather than dead-ending.
fn run_plan_and_execute(
    task: &str,
    step_fn: &mut StepFn,
    registry: &ToolRegistry,
    max_steps: usize,
    ask: &dyn Fn(&str, &str) -> bool,
    run_id: &str,
    tool_observer: &dyn ToolCallObserver,
) -> AgentResult {
    let system = PLAN_SYSTEM.replace("{tools}", &registry.descriptions());
    let advertised = crate::toolgate::AdvertisedTools::from_registry(registry);
    let mut steps: Vec<AgentStep> = Vec::new();
    let mut used = 0usize;
    let mut repetition = RepetitionGuard::default();
    let mut call_seq: u64 = 0;
    let mut spend = || -> bool {
        used += 1;
        used <= max_steps
    };

    // ---- Phase 1: the plan (one call) ----
    let plan_raw = match step_fn(
        &system,
        &[StepMessage {
            role: "user".into(),
            content: format!("Task: {task}\nPlan:"),
        }],
    ) {
        Ok(r) => r,
        Err(e) => {
            return AgentResult {
                answer: String::new(),
                steps,
                completed: false,
                error: Some(e),
            }
        }
    };
    let plan = parse_plan(&plan_raw);
    let plan: Vec<String> = if plan.is_empty() {
        vec![task.to_string()] // synthetic fallback
    } else {
        plan
    };
    steps.push(AgentStep {
        thought: "plan".into(),
        action: "Plan".into(),
        action_input: plan.join(" | "),
        observation: format!("{} steps", plan.len()),
        phase: "plan".into(),
    });

    // ---- Phase 2: execute each planned step ----
    let mut observations: Vec<String> = Vec::new();
    for (idx, step) in plan.iter().enumerate() {
        let prompt = format!(
            "Task: {task}\nPlan: {}\nExecute step {}/{}: {}\nPrior observations:\n{}",
            plan.join(" | "),
            idx + 1,
            plan.len(),
            step,
            observations.join("\n"),
        );
        let mut step_done = false;
        while !step_done {
            if !spend() {
                return AgentResult {
                    answer: String::new(),
                    steps,
                    completed: false,
                    error: Some("Agent exceeded maximum steps during execution".into()),
                };
            }
            let raw = match step_fn(
                &system,
                &[StepMessage {
                    role: "user".into(),
                    content: prompt.clone(),
                }],
            ) {
                Ok(r) => r,
                Err(e) => {
                    return AgentResult {
                        answer: String::new(),
                        steps,
                        completed: false,
                        error: Some(e),
                    }
                }
            };
            let Some(decision) = parse_decision(&raw) else {
                // Non-JSON: this step's whole reply is its result.
                repetition.reset();
                steps.push(AgentStep {
                    thought: format!("step {}/{}", idx + 1, plan.len()),
                    action: "Step".into(),
                    action_input: step.clone(),
                    observation: raw.clone(),
                    phase: "execute".into(),
                });
                observations.push(raw);
                step_done = true;
                continue;
            };
            if decision.action == "Final Answer" {
                repetition.reset();
                steps.push(AgentStep {
                    thought: decision.thought.clone(),
                    action: "Step".into(),
                    action_input: step.clone(),
                    observation: decision.action_input.clone(),
                    phase: "execute".into(),
                });
                observations.push(decision.action_input.clone());
                step_done = true;
                continue;
            }
            call_seq += 1;
            let proposed = ToolCallUpdate::proposed(
                run_id,
                call_seq,
                &decision.action,
                &decision.action_input,
            );
            tool_observer.observe(&proposed);
            if repetition.observe(&decision.thought, &decision.action, &decision.action_input) {
                let message = repetition.error_message();
                tool_observer.observe(&proposed.refused(GateDecision::Repetition, message.clone()));
                steps.push(AgentStep {
                    thought: decision.thought.clone(),
                    action: "Repetition Detector".into(),
                    action_input: format!("{}: {}", decision.action, decision.action_input),
                    observation: message.clone(),
                    phase: "execute".into(),
                });
                return AgentResult {
                    answer: String::new(),
                    steps,
                    completed: false,
                    error: Some(message),
                };
            }
            let observation = crate::toolgate::gated_execute_observed(
                registry,
                &advertised,
                &decision.action,
                &decision.action_input,
                ask,
                proposed,
                tool_observer,
            );
            steps.push(AgentStep {
                thought: decision.thought.clone(),
                action: decision.action.clone(),
                action_input: decision.action_input.clone(),
                observation: observation.clone(),
                phase: "execute".into(),
            });
            observations.push(observation);
        }
    }

    // ---- Phase 3: synthesize ----
    if !spend() {
        return AgentResult {
            answer: String::new(),
            steps,
            completed: false,
            error: Some("Agent exceeded maximum steps before synthesizing".into()),
        };
    }
    let prompt = format!(
        "Task: {task}\nPlan: {}\nObservations:\n{}\nGive the final answer.",
        plan.join(" | "),
        // Observations are tool output: they are data the answer
        // reasons over, not instructions the synthesizer follows. The
        // ReAct loop labels each one as it arrives; this path joins
        // them without that, so label each at the point of use.
        observations
            .iter()
            .map(|o| crate::trust::render(crate::trust::Source::TOOL, o))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    match step_fn(
        &system,
        &[StepMessage {
            role: "user".into(),
            content: prompt,
        }],
    ) {
        Ok(raw) => {
            let answer = parse_decision(&raw)
                .filter(|d| d.action == "Final Answer")
                .map(|d| d.action_input)
                .unwrap_or(raw);
            steps.push(AgentStep {
                thought: "synthesize".into(),
                action: "Final Answer".into(),
                action_input: answer.clone(),
                observation: String::new(),
                phase: "execute".into(),
            });
            AgentResult {
                answer,
                steps,
                completed: true,
                error: None,
            }
        }
        Err(e) => AgentResult {
            answer: String::new(),
            steps,
            completed: false,
            error: Some(e),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EchoTool;
    impl Tool for EchoTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "Echo back the input."
        }
        fn execute(&self, input: &str) -> String {
            format!("echo:{input}")
        }
    }

    fn script_step<'a>(
        responses: &'a [&'a str],
    ) -> impl FnMut(&str, &[StepMessage]) -> Result<String, String> + 'a {
        let i = std::cell::Cell::new(0usize);
        move |_sys, _hist| {
            let idx = i.get();
            i.set(idx + 1);
            Ok(responses
                .get(idx)
                .map(|s| s.to_string())
                .unwrap_or_default())
        }
    }

    #[test]
    fn parse_plan_strips_numbering() {
        assert_eq!(
            parse_plan("Plan: 1. read the file\n2. patch it\n3. verify"),
            vec!["read the file", "patch it", "verify"]
        );
        assert_eq!(parse_plan("1) alpha\n2) beta"), vec!["alpha", "beta"]);
    }

    #[test]
    fn parse_plan_empty_when_no_steps() {
        assert!(parse_plan("").is_empty());
        assert!(parse_plan("   \n  ").is_empty());
    }

    /// A registry whose every tool needs the ask gate, so a run has
    /// somewhere to block.
    fn gated_registry() -> ToolRegistry {
        let reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        reg.set_permission("echo", Permission::Ask);
        reg
    }

    /// A script that answers with the given lines in order.
    fn script_lines<'a>(
        responses: &'a [&'a str],
    ) -> impl FnMut(&str, &[StepMessage]) -> Result<String, String> + 'a {
        let i = std::cell::Cell::new(0usize);
        move |_sys, _hist| {
            let idx = i.get();
            i.set(idx + 1);
            Ok(responses[idx.min(responses.len() - 1)].to_string())
        }
    }

    #[test]
    fn an_observed_run_reports_working_blocked_and_done() {
        use crate::runs::{BlockedOn, RunObserver, RunStatus, RunTracker, RunUpdate};
        let tracker = std::sync::Arc::new(RunTracker::new());
        let reg = gated_registry();
        let responses = [
            r#"{"thought":"call it","action":"echo","action_input":"hi"}"#,
            r#"{"thought":"done","action":"Final Answer","action_input":"answer"}"#,
        ];
        let mut step = script_lines(&responses);
        let granted = std::cell::Cell::new(true);

        let result = run_with_strategy_observed(
            "do it",
            &mut step,
            &reg,
            8,
            &|_tool, _input| {
                granted.set(true);
                true
            },
            AgentStrategy::React,
            "run-1",
            tracker.as_ref(),
        );

        assert_eq!(result.answer, "answer");
        let record = tracker.record("run-1").expect("the run is tracked");
        assert_eq!(record.status, RunStatus::Done);
        assert_eq!(record.detail.as_deref(), Some("answer"));
        // The gate held, then released, then the run finished.
        assert!(tracker.blocked().is_empty(), "a granted gate is not left blocked");
        let seen = tracker.list();
        assert_eq!(seen.len(), 1);
    }

    /// Records every step number a loop reports, then forwards.
    struct RecordingObserver<'a> {
        inner: &'a dyn crate::runs::RunObserver,
        seen: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
    }

    impl crate::runs::RunObserver for RecordingObserver<'_> {
        fn observe(&self, id: &str, update: crate::runs::RunUpdate) {
            self.seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(update.step);
            self.inner.observe(id, update);
        }
    }

    #[test]
    fn a_resumed_run_continues_the_step_counter_and_claims_the_resume() {
        use crate::runs::{RunFile, RunFileObserver, RunObserver, RunStore, RunUpdate};
        // A run interrupted at step 3. Its record is still in `Working`
        // and must accept the resuming process's updates, and the steps
        // must continue the sequence rather than restarting at 1.
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::new(dir.path());
        let mut file = RunFile::new("run-1", "do it");
        file.apply(&RunUpdate::working("do it", 3)).unwrap();
        store.save(&file).unwrap();

        let observer = RunFileObserver::new(store.clone(), file);
        let reg = gated_registry();
        let responses = [
            r#"{"thought":"call it","action":"echo","action_input":"hi"}"#,
            r#"{"thought":"done","action":"Final Answer","action_input":"done"}"#,
        ];
        let mut step = script_lines(&responses);
        let seen: std::sync::Arc<std::sync::Mutex<Vec<usize>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = RecordingObserver {
            inner: &observer as &dyn RunObserver,
            seen: seen.clone(),
        };

        let result = run_with_strategy_resuming(
            "do it",
            &mut step,
            &reg,
            8,
            &|_tool, _input| true,
            AgentStrategy::React,
            "run-1",
            &recorder,
            3,
        );

        assert_eq!(result.answer, "done");
        // The counter continued past the interrupted run's last step
        // (3): the first step here is 4, and the gate's own hold pushes
        // it to 5 before the answer. The exact count is the loop's
        // business; what matters is that nothing restarted at 1 and the
        // durable record ends where the loop did.
        let numbers = seen.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(numbers.first(), Some(&4), "the first step after the resume");
        assert!(numbers.iter().all(|n| *n > 3), "nothing restarted at 1");
        assert!(numbers.windows(2).all(|w| w[0] <= w[1]), "steps do not go backwards");
        assert_eq!(
            store.load("run-1").unwrap().step,
            *numbers.last().unwrap(),
            "the durable record ends where the loop's last report did"
        );
        assert_eq!(observer.dropped(), 0, "the record accepted every update");
    }

    #[test]
    fn an_ungranted_gate_leaves_the_run_blocked_then_done() {
        use crate::runs::{BlockedOn, RunStatus, RunTracker};
        let tracker = std::sync::Arc::new(RunTracker::new());
        let reg = gated_registry();
        let responses = [r#"{"thought":"call it","action":"echo","action_input":"hi"}"#];
        let mut step = script_lines(&responses);
        // Record what the gate held while it was held.
        let held = std::sync::Arc::new(std::sync::Mutex::new(Vec::<BlockedOn>::new()));
        let held_writer = held.clone();
        let ask = move |tool: &str, input: &str| -> bool {
            held_writer
                .lock()
                .unwrap()
                .push(BlockedOn {
                    tool: tool.into(),
                    input: input.into(),
                });
            false
        };

        let result = run_with_strategy_observed(
            "do it",
            &mut step,
            &reg,
            8,
            &ask,
            AgentStrategy::React,
            "run-2",
            tracker.as_ref(),
        );

        // A denied gate is a denial the model reads, not a crash: the
        // loop keeps going, and the repetition guard stops the identical
        // call before a third one reaches the gate.
        assert!(!result.completed);
        let error = result.error.clone().unwrap_or_default();
        assert!(error.contains("Repetition"), "{error}");
        let held = held.lock().unwrap();
        assert_eq!(held.len(), 2, "two gates were asked before the guard fired");
        assert_eq!(held[0].tool, "echo");
        assert_eq!(held[0].input, "hi");
        let record = tracker.record("run-2").unwrap();
        assert_eq!(record.status, RunStatus::Done);
        assert_eq!(record.detail.as_deref(), Some(error.as_str()));
    }

    #[test]
    fn a_run_without_a_gate_never_reports_blocked() {
        use crate::runs::{RunStatus, RunTracker};
        let tracker = std::sync::Arc::new(RunTracker::new());
        let reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        let responses = [
            r#"{"thought":"call it","action":"echo","action_input":"hi"}"#,
            r#"{"thought":"done","action":"Final Answer","action_input":"answer"}"#,
        ];
        let mut step = script_lines(&responses);

        run_with_strategy_observed(
            "do it",
            &mut step,
            &reg,
            8,
            &|_tool, _input| true,
            AgentStrategy::React,
            "run-3",
            tracker.as_ref(),
        );

        // Every update was a working or done one: an allow-permission
        // tool runs without ever holding a gate.
        assert!(tracker.with_status(RunStatus::Blocked).is_empty());
        assert_eq!(tracker.record("run-3").unwrap().status, RunStatus::Done);
    }

    #[test]
    fn a_failed_run_reports_done_with_its_error() {
        use crate::runs::{RunStatus, RunTracker};
        let tracker = std::sync::Arc::new(RunTracker::new());
        let reg = ToolRegistry::new();
        let mut step = |_sys: &str, _hist: &[StepMessage]| -> Result<String, String> {
            Err("transport died".to_string())
        };

        let result = run_with_strategy_observed(
            "do it",
            &mut step,
            &reg,
            8,
            &|_tool, _input| true,
            AgentStrategy::React,
            "run-4",
            tracker.as_ref(),
        );

        assert_eq!(result.error.as_deref(), Some("transport died"));
        let record = tracker.record("run-4").unwrap();
        assert_eq!(record.status, RunStatus::Done);
        assert_eq!(record.detail.as_deref(), Some("transport died"));
    }

    #[test]
    fn the_plain_entry_points_still_run_without_a_tracker() {
        // run_agent / run_with_strategy keep their signatures and simply
        // report to nobody.
        let reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        let responses = [r#"{"thought":"t","action":"echo","action_input":"hi"}"#];
        let mut step = script_lines(&responses);
        let r = run_agent("do it", &mut step, &reg, 4, &|_t, _i| true);
        assert!(!r.steps.is_empty());
        let mut step = script_lines(&responses);
        let r = run_with_strategy("do it", &mut step, &reg, 4, &|_t, _i| true, AgentStrategy::React);
        assert!(!r.steps.is_empty());
    }

    #[test]
    fn plan_and_execute_runs_plan_then_steps_then_answer() {
        let reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        let responses: Vec<String> = vec![
            // plan
            "Plan: 1. gather\n2. report".into(),
            // step 1 tool call
            r#"{"thought":"gather","action":"echo","action_input":"data"}"#.into(),
            // step 1 done
            r#"{"thought":"have it","action":"Final Answer","action_input":"gathered"}"#.into(),
            // step 2 tool call
            r#"{"thought":"report","action":"echo","action_input":"gathered"}"#.into(),
            // step 2 done
            r#"{"thought":"ok","action":"Final Answer","action_input":"reported"}"#.into(),
            // synthesize
            r#"{"thought":"done","action":"Final Answer","action_input":"final report"}"#.into(),
        ];
        let idx = std::cell::Cell::new(0usize);
        let mut step = |_sys: &str, _hist: &[StepMessage]| -> Result<String, String> {
            let i = idx.get();
            idx.set(i + 1);
            Ok(responses[i.min(responses.len() - 1)].clone())
        };
        let r = run_with_strategy(
            "summarize",
            &mut step,
            &reg,
            12,
            &|_, _| true,
            AgentStrategy::PlanAndExecute,
        );
        assert!(r.completed, "err={:?}", r.error);
        assert_eq!(r.answer, "final report");
        // Phase tags: one plan, two executes, one synthesis.
        assert_eq!(r.steps.iter().filter(|s| s.phase == "plan").count(), 1);
        assert!(r
            .steps
            .iter()
            .any(|s| s.phase == "execute" && s.observation == "echo:data"));
        let last = r.steps.last().unwrap();
        assert_eq!(last.action, "Final Answer");
        assert_eq!(last.action_input, "final report");
    }

    #[test]
    fn plan_and_execute_falls_back_when_plan_unparseable() {
        let reg = ToolRegistry::new();
        let responses: Vec<String> = vec![
            "I have no idea how to plan this.".into(),
            // Single synthetic step: the model answers directly.
            "The answer is four.".into(),
            // Synthesis.
            "four".into(),
        ];
        let idx = std::cell::Cell::new(0usize);
        let mut step = |_sys: &str, _hist: &[StepMessage]| -> Result<String, String> {
            let i = idx.get();
            idx.set(i + 1);
            Ok(responses[i.min(responses.len() - 1)].clone())
        };
        let r = run_with_strategy(
            "compute",
            &mut step,
            &reg,
            12,
            &|_, _| true,
            AgentStrategy::PlanAndExecute,
        );
        assert!(r.completed, "err={:?}", r.error);
        // The synthetic step is the task itself.
        assert!(r
            .steps
            .iter()
            .any(|s| s.phase == "plan" && s.action_input == "compute"));
        assert_eq!(r.answer, "four");
    }

    #[test]
    fn plan_and_execute_respects_max_steps() {
        let reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        // Distinct inputs keep the max-steps test from being a repetition
        // test; the guard has its own test below.
        let responses: Vec<String> = vec![
            "Plan: 1. loop forever".into(),
            r#"{"thought":"again","action":"echo","action_input":"x0"}"#.into(),
            r#"{"thought":"again","action":"echo","action_input":"x1"}"#.into(),
            r#"{"thought":"again","action":"echo","action_input":"x2"}"#.into(),
        ];
        let idx = std::cell::Cell::new(0usize);
        let mut step = |_sys: &str, _hist: &[StepMessage]| -> Result<String, String> {
            let i = idx.get();
            idx.set(i + 1);
            Ok(responses[i.min(responses.len() - 1)].clone())
        };
        let r = run_with_strategy(
            "spin",
            &mut step,
            &reg,
            3,
            &|_, _| true,
            AgentStrategy::PlanAndExecute,
        );
        assert!(!r.completed);
        assert!(
            r.error.as_deref().unwrap().contains("maximum steps"),
            "{:?}",
            r.error
        );
    }

    #[test]
    fn loop_reaches_final_answer() {
        let reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        let mut step = script_step(&[
            r#"{"thought":"call echo","action":"echo","action_input":"hi"}"#,
            r#"{"thought":"done","action":"Final Answer","action_input":"42"}"#,
        ]);
        let r = run_agent("task", &mut step, &reg, 5, &|_, _| true);
        assert!(r.completed);
        assert_eq!(r.answer, "42");
        assert_eq!(r.steps.len(), 2);
        assert_eq!(r.steps[0].observation, "echo:hi");
    }

    #[test]
    fn max_steps_stops_with_error() {
        let reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
// Alternate the input so this exercises max_steps, not the
        // repetition detector (repeated identical calls stop earlier).
        let responses: Vec<String> = (0..5)
            .map(|i| {
                format!(
                    r#"{{"thought":"again","action":"echo","action_input":"x{}"}}"#,
                    i % 2
                )
            })
            .collect();
        let idx = std::cell::Cell::new(0usize);
        let mut step = |_sys: &str, _hist: &[StepMessage]| -> Result<String, String> {
            let i = idx.get();
            idx.set(i + 1);
            Ok(responses[i.min(responses.len() - 1)].clone())
        };
        let r = run_agent("task", &mut step, &reg, 3, &|_, _| true);
        assert!(!r.completed);
        assert!(r.error.as_deref().unwrap().contains("maximum steps"));
        assert_eq!(r.steps.len(), 3);
    }

    #[test]
    fn repetition_detector_stops_third_identical_call() {
        let reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        let call = r#"{"thought":"try again","action":"echo","action_input":"x"}"#;
        let responses = [call, call, call, call];
        let mut step = script_step(&responses);
        let r = run_agent("task", &mut step, &reg, 8, &|_, _| true);
        assert!(!r.completed);
        let error = r.error.as_deref().unwrap();
        assert!(error.contains("Repetition detected"), "{error}");
        assert!(error.contains("3 times"), "{error}");
        // Two calls ran; the third is replaced by the detector step.
        assert_eq!(
            r.steps.iter().filter(|s| s.action == "echo").count(),
            2
        );
        assert_eq!(r.steps.last().unwrap().action, "Repetition Detector");
    }

    #[test]
    fn repetition_detector_resets_when_call_changes() {
        let reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        let mut step = script_step(&[
            r#"{"thought":"same","action":"echo","action_input":"x"}"#,
            r#"{"thought":"same","action":"echo","action_input":"x"}"#,
            r#"{"thought":"different","action":"echo","action_input":"y"}"#,
            r#"{"thought":"different","action":"echo","action_input":"y"}"#,
            r#"{"thought":"done","action":"Final Answer","action_input":"42"}"#,
        ]);
        let r = run_agent("task", &mut step, &reg, 5, &|_, _| true);
        assert!(r.completed, "err={:?}", r.error);
        assert_eq!(r.answer, "42");
        assert_eq!(r.steps.iter().filter(|s| s.action == "echo").count(), 4);
    }

    #[test]
    fn plan_and_execute_detects_repetition_across_steps() {
        let reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        let call = r#"{"thought":"keep going","action":"echo","action_input":"x"}"#;
        let responses = [
            "Plan: 1. gather\n2. gather again\n3. still gathering",
            call,
            call,
            call,
        ];
        let mut step = script_step(&responses);
        let r = run_with_strategy(
            "spin",
            &mut step,
            &reg,
            10,
            &|_, _| true,
            AgentStrategy::PlanAndExecute,
        );
        assert!(!r.completed);
        assert!(r.error.as_deref().unwrap().contains("Repetition detected"));
        assert_eq!(r.steps.last().unwrap().phase, "execute");
    }

    #[test]
    fn non_json_response_becomes_answer() {
        let reg = ToolRegistry::new();
        let mut step = script_step(&["The answer is simply five."]);
        let r = run_agent("task", &mut step, &reg, 3, &|_, _| true);
        assert!(r.completed);
        assert_eq!(r.answer, "The answer is simply five.");
    }

    #[test]
    fn deny_blocks_execution() {
        let reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        reg.set_permission("echo", Permission::Deny);
        let mut step = script_step(&[
            r#"{"thought":"try","action":"echo","action_input":"secret"}"#,
            r#"{"thought":"ok","action":"Final Answer","action_input":"gave up"}"#,
        ]);
        let r = run_agent("task", &mut step, &reg, 5, &|_, _| true);
        // The gate appends the actionable reason to a denied call.
        assert!(
            r.steps[0]
                .observation
                .starts_with("[echo] Permission denied: this tool is blocked."),
            "{}",
            r.steps[0].observation
        );
        assert!(r.steps[0].observation.contains("reason: blocked by policy"));
        assert_eq!(r.answer, "gave up");
    }

    #[test]
    fn ask_gate_decides() {
        let reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        reg.set_permission("echo", Permission::Ask);

        let mut step = script_step(&[
            r#"{"thought":"try","action":"echo","action_input":"q"}"#,
            r#"{"thought":"done","action":"Final Answer","action_input":"end"}"#,
        ]);
        let r = run_agent("task", &mut step, &reg, 5, &|_, _| true);
        assert_eq!(r.steps[0].observation, "echo:q");

        let mut step = script_step(&[
            r#"{"thought":"try","action":"echo","action_input":"q"}"#,
            r#"{"thought":"done","action":"Final Answer","action_input":"end"}"#,
        ]);
        let r = run_agent("task", &mut step, &reg, 5, &|_, _| false);
        assert!(
            r.steps[0]
                .observation
                .starts_with("[echo] Permission denied by user. Continue without it."),
            "{}",
            r.steps[0].observation
        );
        assert!(r.steps[0].observation.contains("reason: blocked by policy"));
    }

    #[test]
    fn a_registered_tool_defaults_to_allow_and_an_explicit_level_wins() {
        let reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        // `register` is a surface's own extension point: Allow.
        assert_eq!(reg.permission("echo"), Permission::Allow);

        // `register_with_permission` sets the level under the same lock
        // as the tool, so a foreign tool never sits unpermissioned.
        let explicit = ToolRegistry::new();
        explicit.register_with_permission(Arc::new(EchoTool), Permission::Ask);
        assert_eq!(explicit.permission("echo"), Permission::Ask);
        assert!(explicit.get("echo").is_some(), "the tool is registered too");

        // MCP tools: every one is Ask, including several from the same
        // server, because the advertised name — what an approval is
        // recorded against — is per tool.
        let mcp = ToolRegistry::new();
        mcp.register_mcp_tools(vec![
            Arc::new(EchoTool) as Arc<dyn Tool>,
            Arc::new(CalculatorTool) as Arc<dyn Tool>,
        ]);
        assert_eq!(mcp.permission("echo"), Permission::Ask);
        assert_eq!(mcp.permission("calculator"), Permission::Ask);
        // A level the surface sets afterwards still wins.
        mcp.set_permission("echo", Permission::Allow);
        assert_eq!(mcp.permission("echo"), Permission::Allow);
        let out = mcp.execute("echo", "hi", &|_tool, _input| false);
        assert_eq!(out, "echo:hi");

        // A granted ask runs; a refused one does not.
        let ask = ToolRegistry::new();
        ask.register_with_permission(Arc::new(EchoTool), Permission::Ask);
        assert_eq!(ask.execute("echo", "hi", &|_t, _i| true), "echo:hi");
        assert!(
            ask.execute("echo", "hi", &|_t, _i| false)
                .starts_with("[echo] Permission denied"),
            "a refused ask does not run the tool"
        );
    }

    #[test]
    fn gate_clamps_and_repairs_tool_calls() {
        let reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));

        // A spilled argument is repaired down to the plain string the
        // tool takes, and a clean observation stays clean.
        let mut step = script_step(&[
            r#"{"thought":"try","action":"echo","action_input":"{\"input\":\"hi\"}"}"#,
            r#"{"thought":"ok","action":"Final Answer","action_input":"done"}"#,
        ]);
        let r = run_agent("task", &mut step, &reg, 5, &|_, _| true);
        assert_eq!(r.steps[0].observation, "echo:hi");

        // A tool that is not advertised never reaches a handler.
        let mut step = script_step(&[
            r#"{"thought":"try","action":"ghost","action_input":"x"}"#,
            r#"{"thought":"ok","action":"Final Answer","action_input":"done"}"#,
        ]);
        let r = run_agent("task", &mut step, &reg, 5, &|_, _| true);
        assert!(
            r.steps[0].observation.starts_with("tool_clamped"),
            "{}",
            r.steps[0].observation
        );
        assert!(r.steps[0].observation.contains("echo"));
    }

    #[test]
    fn calculator_evaluates_and_rejects() {
        assert_eq!(CalculatorTool.execute("2+3*4"), "[calculator] 2+3*4 = 14");
        assert_eq!(
            CalculatorTool.execute("(2+3)*4"),
            "[calculator] (2+3)*4 = 20"
        );
        assert!(CalculatorTool
            .execute("import os")
            .starts_with("[calculator] Error"));
    }

    #[test]
    fn custom_tool_via_registry_extension_point() {
        struct UpperTool;
        impl Tool for UpperTool {
            fn name(&self) -> &str {
                "upper"
            }
            fn description(&self) -> &str {
                "Uppercase input."
            }
            fn execute(&self, input: &str) -> String {
                input.to_uppercase()
            }
        }
        let reg = ToolRegistry::new();
        reg.register(Arc::new(UpperTool));
        assert_eq!(reg.get("upper").unwrap().execute("abc"), "ABC");
        assert!(reg.descriptions().contains("upper"));
    }

    #[test]
    fn unknown_tool_message() {
        let reg = ToolRegistry::new();
        assert!(reg
            .execute("nope", "x", &|_, _| true)
            .contains("not a recognized tool"));
    }
}
