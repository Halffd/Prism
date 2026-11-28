/* tslint:disable */
/* eslint-disable */

/**
 * A registry instance the JS host drives across steps.
 */
export class AgentRegistry {
    free(): void;
    [Symbol.dispose](): void;
    /**
     * Execute a tool directly (permission-gated). `ask_fn` is a JS
     * function `(toolName, input) => bool`.
     */
    execute(name: string, input: string, ask_fn: Function): string;
    constructor();
    /**
     * Register (or replace) a tool. Extension point.
     */
    register(tool: JsTool): void;
    /**
     * Set a tool's permission: "allow" | "deny" | "ask".
     */
    set_permission(name: string, level: string): void;
}

/**
 * A JS-registered tool: the host supplies `execute(input) -> string`.
 * This is the extension point — surfaces register domain tools (page
 * context, snippets, editor state) and the core loop dispatches them.
 */
export class JsTool {
    free(): void;
    [Symbol.dispose](): void;
    /**
     * `execute` must be a JS function `(input: string) => string`.
     */
    constructor(name: string, description: string, execute: Function);
}

/**
 * Ollama native NDJSON decoder.
 */
export class NdjsonDecoder {
    free(): void;
    [Symbol.dispose](): void;
    feed(chunk: Uint8Array | number[]): string;
    finish(): string;
    is_done(): boolean;
    constructor();
}

/**
 * OpenAI-compatible SSE decoder. Feed response-body bytes; collect the
 * returned event JSON arrays; call `finish` when the stream ends.
 */
export class SseDecoder {
    free(): void;
    [Symbol.dispose](): void;
    feed(chunk: Uint8Array | number[]): string;
    finish(): string;
    is_done(): boolean;
    constructor();
}

/**
 * One complete agent run. `llm_step` is a JS function
 * `(system: string, historyJson: string) => string` returning the raw
 * model response (throw/reject to signal an error). `strategy` is
 * "react" (default) or "plan-and-execute". Returns JSON `AgentResult`
 * (`{answer, steps, completed, error}`).
 */
export function agent_run(task: string, registry: AgentRegistry, llm_step: Function, max_steps: number, strategy: string): string;

/**
 * Preflight + plan a sandbox policy without spawning anything. Input:
 * JSON `SandboxPolicy` (the helper's `--policy` shape). Returns JSON
 * `{ok, sandbox_used, error}` where `error` is the closed
 * `SpawnOutcome` (`sandbox_unsupported` on hosts without Landlock).
 * Identical to the CLI's `prism sandbox preflight --policy` gate.
 */
export function agent_sandbox_policy_check(policy_json: string): string;

/**
 * Effective tool surface for one subagent — the core's clamp: the
 * allowlist intersected with the advertised surface. An empty
 * allowlist means "the full surface"; a total miss is a JSON error.
 */
export function agent_subagent_clamp_tools(name: string, advertised: string[]): string;

/**
 * Forced-model resolution for one subagent — the daemon's documented
 * order: the spec's `forced_model`, then the session host model, then
 * the provider default. Returns `{model, tier: subagent_forced|session|
 * provider_default}` or JSON error when nothing resolves.
 */
export function agent_subagent_resolve_model(name: string, session_model: string, provider_default?: string | null): string;

/**
 * List the shipped subagent registry (names + tool allowlists). The
 * surfaces use it to advertise `task_*` tools.
 */
export function agent_subagents_list(): string;

/**
 * Clamp a tool call to the advertised surface. Input: JSON
 * `{"advertised": ["name", ...], "tool": "name"}`. Returns
 * `{"ok": true}` when the tool is advertised (or is `Final Answer`),
 * `{"ok": false, "error": "tool_clamped: ..."}` otherwise — the same
 * fail-closed answer the core's gated execution gives.
 */
export function agent_tool_clamp(req_json: string): string;

/**
 * Classify a tool observation and get the actionable detail appended
 * the way `gated_execute` does. Returns `{kind, detail: string|null}`.
 */
export function agent_tool_classify(observation: string): string;

/**
 * Repair a model-produced tool argument into the plain string input the
 * core tools take. Recommended to run before dispatching any tool call.
 * Returns JSON `{input, notes: [...]}` — notes name every normalisation
 * applied, so a surface can log the repair.
 */
export function agent_tool_repair(raw_input: string): string;

/**
 * Prepend the scratchpad instruction to the first user message.
 * Takes and returns a JSON array of `{"role": "...", "content": "..."}`.
 */
export function apply_thinking(messages_json: string): string;

/**
 * Build a backup envelope from conversations.
 *
 * Input: JSON `{"conversations": [...], "now_ms": n?}`.
 * Returns JSON `{"Ok": <BackupEnvelope>}` / `{"Err": message}`.
 */
export function backup_export(req_json: string): string;

/**
 * Import a backup file into an existing conversation list.
 *
 * Input: JSON `{"raw": "<file text>", "existing": [<Conversation>...],
 * "mode": "replace" | "merge"}`. Returns the merged list plus the
 * outcome.
 */
export function backup_import(req_json: string): string;

/**
 * Parse a backup file.
 *
 * Returns JSON `{"Ok": [<Conversation>...]}` on success, or
 * `{"Err": {"Corrupt": {"reason": "..."}}}` /
 * `{"Err": {"Unsupported": {"version": n}}}` on failure.
 */
export function backup_parse(raw: string): string;

/**
 * Build the prism-api `/api/chat` POST body.
 * Input: JSON `ApiChatRequest`. Returns `{"Ok": body}` / `{"Err": ...}`.
 */
export function build_api_chat_body(req_json: string): string;

/**
 * Build the Ollama native `/api/chat` POST body.
 * Input: JSON `OllamaChatRequest`. Returns `{"Ok": body}` / `{"Err": ...}`.
 */
export function build_ollama_body(req_json: string): string;

/**
 * Assemble the SillyTavern-style prompt.
 * Input: JSON `[CharacterCard, Persona, history: ChatMessage[],
 *              LoreScan|null, user_input, system_override|null]`.
 * Returns JSON `Vec<ChatMessage>`.
 */
export function build_prompt(request_json: string): string;

/**
 * Build the provider POST body for a direct stream request.
 * Input: JSON `StreamRequest` (base_url, api_key, model, temperature,
 * messages, max_tokens?, top_p?, frequency_penalty?, presence_penalty?).
 * Returns `{"Ok": body}` / `{"Err": message}`.
 */
export function build_stream_body(req_json: string): string;

/**
 * Trim context items to fit a token budget.
 *
 * Input: JSON `{"items": [<ContextItem>...], "max_tokens": n}`.
 * Returns JSON `{"Ok": [<ContextItem>...]}` / `{"Err": message}`.
 */
export function context_apply_budget(req_json: string): string;

/**
 * Default settings as JSON.
 */
export function default_settings_json(): string;

/**
 * Auto-title from the first user message (JSON array of messages in).
 */
export function derive_title(messages_json: string): string;

/**
 * Serialize an empty LoreScan (for callers that have no book yet).
 */
export function empty_lore_scan(): string;

/**
 * Estimate the token cost of a string.
 */
export function estimate_tokens(text: string): number;

/**
 * Expand SillyTavern macros in a template.
 * Input: JSON `[template, MacroContext]`. Returns the expanded string.
 */
export function expand_macros(template: string, context_json: string): string;

/**
 * Merge a document that arrived over the API into the local one.
 */
export function graph_merge(local_json: string, incoming_json: string): string;

/**
 * The node graph's palette: kinds, ports and knobs, straight from the
 * core so a browser renders the same definitions the desktop does.
 */
export function graph_node_defs(): string;

/**
 * Whether a document is renderable, and why not when it is not.
 */
export function graph_problems(doc_json: string): string;

/**
 * A starting drawing, for a host with nothing stored yet.
 */
export function graph_starter(): string;

/**
 * Flatten a graph document into the request a host would send. Returns
 * the `{"Ok":...}` / `{"Err":...}` envelope the JS bridge unwraps, so a
 * host fails as a value rather than an exception.
 */
export function graph_to_request(doc_json: string): string;

/**
 * Position labels for UI dropdowns: JSON array of
 * `[{"position":"before_char","label":"Before character"}, …]`.
 */
export function lore_position_labels(): string;

/**
 * Build the A1111 `/sdapi/v1/txt2img` body from a JSON `MediaRequest`.
 */
export function media_a1111_body(req_json: string): string;

/**
 * Build the A1111 `/sdapi/v1/img2img` body from a JSON `MediaRequest`.
 */
export function media_a1111_img2img_body(req_json: string): string;

export function media_comfyui_image_from_history(body: string): string;

/**
 * ComfyUI history entry: `[filename, subfolder, type]`.
 */
export function media_comfyui_output_from_history(body: string): string;

/**
 * Pick one option out of a ComfyUI `/object_info/<node>` response: the
 * wanted value when the install has it, otherwise the first one.
 */
export function media_comfyui_pick_option(body: string, node: string, input: string, wanted: string): string;

/**
 * Build the ComfyUI video workflow: an AnimateDiff motion module over the
 * checkpoint, sampled for `duration` frames and encoded to MP4 by
 * VideoHelperSuite. `motion_model` is the filename discovered from
 * `/object_info/ADE_AnimateDiffLoaderGen1`.
 */
export function media_comfyui_video_workflow(req_json: string, checkpoint: string, motion_model: string): string;

/**
 * Build a ComfyUI API-format workflow graph. `checkpoint` is the filename
 * discovered from `/object_info`; the core fills in every other node.
 */
export function media_comfyui_workflow(req_json: string, checkpoint: string): string;

export function media_default_base_url(provider: string): string;

/**
 * Default local-SD knobs, so hosts do not duplicate core constants.
 */
export function media_defaults(): string;

export function media_is_async_provider(provider: string): boolean;

/**
 * Render an image through the deterministic in-process preview engine.
 * Returns a PNG `data:` URL so no host-side image encoding is needed.
 */
export function media_native_png_data_url(req_json: string): string;

/**
 * Extract the first generated image from an A1111 JSON response.
 */
export function media_parse_a1111_image(body: string): string;

/**
 * Every image in an A1111 response, in batch order.
 */
export function media_parse_a1111_images(body: string): string;

/**
 * Extract a ready URL from a provider's JSON response.
 */
export function media_parse_media_url(body: string): string;

/**
 * Extract a polling task id from a provider's JSON response.
 */
export function media_parse_task_id(body: string): string;

/**
 * Fresh conversation id (nanosecond hex).
 */
export function new_conversation_id(): string;

/**
 * Normalize (parse + migrate) settings JSON. Absent fields fill from
 * defaults; the legacy single `api_key` moves into `provider_keys`.
 * Returns `{"Ok": settings}` or `{"Err": message}`.
 */
export function normalize_settings_json(input: string): string;

/**
 * Current unix epoch milliseconds (JS BigInt).
 */
export function now_ms(): bigint;

/**
 * Ollama native API root from a possibly `/v1`-suffixed base URL.
 */
export function ollama_root_url(base_url: string): string;

/**
 * Parse a prism-api `POST /api/chat` response body.
 * Returns `{"Ok": "..."}` or `{"Err": "..."}`.
 */
export function parse_api_response(body: string): string;

/**
 * Parse a character card (V2 file, direct V2, or V1). Returns
 * `{"Ok": card}` / `{"Err": msg}`.
 */
export function parse_character_card(json: string): string;

/**
 * Parse an OpenAI-compatible `GET /models` body.
 * Returns `{"Ok": ["id", ...]}` or `{"Err": "..."}`.
 */
export function parse_models_response(body: string): string;

/**
 * The provider table: id, label, base_url, default_model, needs_key,
 * env (env-var names that may carry the key).
 */
export function providers_json(): string;

/**
 * Scan a lore book against chat text.
 * Input: JSON `[chat_text, history: string[], CharacterBook]`.
 * Returns JSON `LoreScan`.
 */
export function scan_lore(chat_text: string, history_json: string, book_json: string): string;

/**
 * Search messages across conversations.
 *
 * Input: JSON `{"conversations": [<Conversation>...], "query": <SearchQuery>}`.
 * Returns JSON `{"Ok": [<SearchHit>...]}` / `{"Err": message}`.
 */
export function search_messages(req_json: string): string;

/**
 * Replace one message's content, keeping the rest of the transcript.
 */
export function session_edit_message(req_json: string): string;

/**
 * Fork a conversation at `at_index` into a new branch.
 *
 * Input: JSON `{"conversation": <Conversation>, "at_index": n,
 * "new_id": "..."}`. The new id and the timestamp are supplied by the
 * host so the result is deterministic and testable.
 *
 * Returns JSON `{"Ok": <forked Conversation>}` /
 * `{"Err": message}`.
 */
export function session_fork_branch(req_json: string): string;

/**
 * Overwrite one message and drop the stale tail after it.
 *
 * Input: JSON `{"conversation": <Conversation>, "at_index": n,
 * "content": "...", "now_ms": n?}`. The conversation is mutated and
 * returned in full.
 */
export function session_overwrite_at(req_json: string): string;

/**
 * Set a message's read flag. Returns the conversation.
 */
export function session_set_message_read(req_json: string): string;

/**
 * Add or remove a tag on one message. Returns the conversation.
 *
 * `remove: true` removes the tag instead of adding it.
 */
export function session_set_message_tag(req_json: string): string;

/**
 * Strip `<thinking>` blocks. Returns `[cleaned_content, reasoning_or_null]`.
 */
export function strip_thinking(content: string): string;

/**
 * Validate a lore entry's shapes (keys arrays, position string).
 * Returns `{"Ok": true}` / `{"Err": msg}`.
 */
export function validate_lore_entry(entry_json: string): string;

export type InitInput = RequestInfo | URL | Response | BufferSource | WebAssembly.Module;

export interface InitOutput {
    readonly memory: WebAssembly.Memory;
    readonly __wbg_agentregistry_free: (a: number, b: number) => void;
    readonly __wbg_jstool_free: (a: number, b: number) => void;
    readonly __wbg_ndjsondecoder_free: (a: number, b: number) => void;
    readonly __wbg_ssedecoder_free: (a: number, b: number) => void;
    readonly agent_run: (a: number, b: number, c: number, d: any, e: number, f: number, g: number) => [number, number];
    readonly agent_sandbox_policy_check: (a: number, b: number) => [number, number];
    readonly agent_subagent_clamp_tools: (a: number, b: number, c: number, d: number) => [number, number];
    readonly agent_subagent_resolve_model: (a: number, b: number, c: number, d: number, e: number, f: number) => [number, number];
    readonly agent_subagents_list: () => [number, number];
    readonly agent_tool_clamp: (a: number, b: number) => [number, number];
    readonly agent_tool_classify: (a: number, b: number) => [number, number];
    readonly agent_tool_repair: (a: number, b: number) => [number, number];
    readonly agentregistry_execute: (a: number, b: number, c: number, d: number, e: number, f: any) => [number, number];
    readonly agentregistry_new: () => number;
    readonly agentregistry_register: (a: number, b: number) => void;
    readonly agentregistry_set_permission: (a: number, b: number, c: number, d: number, e: number) => void;
    readonly apply_thinking: (a: number, b: number) => [number, number];
    readonly backup_export: (a: number, b: number) => [number, number];
    readonly backup_import: (a: number, b: number) => [number, number];
    readonly backup_parse: (a: number, b: number) => [number, number];
    readonly build_api_chat_body: (a: number, b: number) => [number, number];
    readonly build_ollama_body: (a: number, b: number) => [number, number];
    readonly build_prompt: (a: number, b: number) => [number, number];
    readonly build_stream_body: (a: number, b: number) => [number, number];
    readonly context_apply_budget: (a: number, b: number) => [number, number];
    readonly default_settings_json: () => [number, number];
    readonly derive_title: (a: number, b: number) => [number, number];
    readonly empty_lore_scan: () => [number, number];
    readonly estimate_tokens: (a: number, b: number) => number;
    readonly expand_macros: (a: number, b: number, c: number, d: number) => [number, number];
    readonly graph_merge: (a: number, b: number, c: number, d: number) => [number, number];
    readonly graph_node_defs: () => [number, number];
    readonly graph_problems: (a: number, b: number) => [number, number];
    readonly graph_starter: () => [number, number];
    readonly graph_to_request: (a: number, b: number) => [number, number];
    readonly jstool_new: (a: number, b: number, c: number, d: number, e: any) => number;
    readonly lore_position_labels: () => [number, number];
    readonly media_a1111_body: (a: number, b: number) => [number, number];
    readonly media_a1111_img2img_body: (a: number, b: number) => [number, number];
    readonly media_comfyui_image_from_history: (a: number, b: number) => [number, number];
    readonly media_comfyui_output_from_history: (a: number, b: number) => [number, number];
    readonly media_comfyui_pick_option: (a: number, b: number, c: number, d: number, e: number, f: number, g: number, h: number) => [number, number];
    readonly media_comfyui_video_workflow: (a: number, b: number, c: number, d: number, e: number, f: number) => [number, number];
    readonly media_comfyui_workflow: (a: number, b: number, c: number, d: number) => [number, number];
    readonly media_default_base_url: (a: number, b: number) => [number, number];
    readonly media_defaults: () => [number, number];
    readonly media_is_async_provider: (a: number, b: number) => number;
    readonly media_native_png_data_url: (a: number, b: number) => [number, number];
    readonly media_parse_a1111_image: (a: number, b: number) => [number, number];
    readonly media_parse_a1111_images: (a: number, b: number) => [number, number];
    readonly media_parse_media_url: (a: number, b: number) => [number, number];
    readonly media_parse_task_id: (a: number, b: number) => [number, number];
    readonly ndjsondecoder_feed: (a: number, b: number, c: number) => [number, number];
    readonly ndjsondecoder_finish: (a: number) => [number, number];
    readonly ndjsondecoder_is_done: (a: number) => number;
    readonly ndjsondecoder_new: () => number;
    readonly new_conversation_id: () => [number, number];
    readonly normalize_settings_json: (a: number, b: number) => [number, number];
    readonly now_ms: () => bigint;
    readonly ollama_root_url: (a: number, b: number) => [number, number];
    readonly parse_api_response: (a: number, b: number) => [number, number];
    readonly parse_character_card: (a: number, b: number) => [number, number];
    readonly parse_models_response: (a: number, b: number) => [number, number];
    readonly providers_json: () => [number, number];
    readonly scan_lore: (a: number, b: number, c: number, d: number, e: number, f: number) => [number, number];
    readonly search_messages: (a: number, b: number) => [number, number];
    readonly session_edit_message: (a: number, b: number) => [number, number];
    readonly session_fork_branch: (a: number, b: number) => [number, number];
    readonly session_overwrite_at: (a: number, b: number) => [number, number];
    readonly session_set_message_read: (a: number, b: number) => [number, number];
    readonly session_set_message_tag: (a: number, b: number) => [number, number];
    readonly ssedecoder_feed: (a: number, b: number, c: number) => [number, number];
    readonly ssedecoder_finish: (a: number) => [number, number];
    readonly ssedecoder_is_done: (a: number) => number;
    readonly ssedecoder_new: () => number;
    readonly strip_thinking: (a: number, b: number) => [number, number];
    readonly validate_lore_entry: (a: number, b: number) => [number, number];
    readonly __wbindgen_malloc: (a: number, b: number) => number;
    readonly __wbindgen_realloc: (a: number, b: number, c: number, d: number) => number;
    readonly __wbindgen_free: (a: number, b: number, c: number) => void;
    readonly __wbindgen_exn_store: (a: number) => void;
    readonly __externref_table_alloc: () => number;
    readonly __wbindgen_externrefs: WebAssembly.Table;
    readonly __externref_drop_slice: (a: number, b: number) => void;
    readonly __wbindgen_start: () => void;
}

export type SyncInitInput = BufferSource | WebAssembly.Module;

/**
 * Instantiates the given `module`, which can either be bytes or
 * a precompiled `WebAssembly.Module`.
 *
 * @param {{ module: SyncInitInput }} module - Passing `SyncInitInput` directly is deprecated.
 *
 * @returns {InitOutput}
 */
export function initSync(module: { module: SyncInitInput } | SyncInitInput): InitOutput;

/**
 * If `module_or_path` is {RequestInfo} or {URL}, makes a request and
 * for everything else, calls `WebAssembly.instantiate` directly.
 *
 * @param {{ module_or_path: InitInput | Promise<InitInput> }} module_or_path - Passing `InitInput` directly is deprecated.
 *
 * @returns {Promise<InitOutput>}
 */
export default function __wbg_init (module_or_path?: { module_or_path: InitInput | Promise<InitInput> } | InitInput | Promise<InitInput>): Promise<InitOutput>;
