import type {
  AgentRequest,
  AgentResult,
  AgentStep,
  AgentTool,
  AgentToolDef,
  AgentStrategy,
  AgentMemory,
  BuiltinToolName,
  Result,
  ServiceConfig,
} from '@prism/shared-types';
import type { LLMService } from '@prism/llm';
import {
  OpenAILLMService,
  ClaudeLLMService,
  GeminiLLMService,
  GroqLLMService,
  DeepSeekLLMService,
  GrokLLMService,
  OpenRouterLLMService,
  PoeLLMService,
  NvidiaNimLLMService,
  CerebrasLLMService,
  CloudflareWorkersLLMService,
  FireworksLLMService,
  ZaiLLMService,
  QwenLLMService,
  TransformersLLMService,
  MistralLLMService,
  CohereLLMService,
  TogetherLLMService,
  PerplexityLLMService,
} from '@prism/llm';
import { evaluateInSandbox } from './sandbox';
import { loadToolGate } from './toolgate';
import {
  noRunObserver,
  type BlockedOn,
  type RunObserver,
  type RunUpdate,
} from './runs';

export {
  noRunObserver,
  RunTracker,
  TrackerObserver,
  ListenerObserver,
  transitionAllowed,
} from './runs';
export type {
  BlockedOn,
  RunObserver,
  RunRecord,
  RunStatus,
  RunUpdate,
} from './runs';

export interface AgentService {
  readonly provider: string;
  run(request: AgentRequest): Promise<Result<AgentResult>>;
}

/**
 * The built-in tool surface — exactly what `BuiltinToolExecutor` can
 * run. A session that offers these advertises them, and the tool gate
 * clamps every other name the model may produce.
 */
export const BUILTIN_TOOLS: AgentTool[] = [
  {
    name: 'web_search',
    description: 'Search the web and return ranked results.',
    parameters: { query: 'string' },
  },
  {
    name: 'calculator',
    description: 'Evaluate a arithmetic expression.',
    parameters: { expression: 'string' },
  },
  {
    name: 'fetch_url',
    description: 'Fetch a URL and extract its text content.',
    parameters: { url: 'string' },
  },
  {
    name: 'code_eval',
    description: 'Evaluate a JavaScript expression in a sandbox.',
    parameters: { code: 'string' },
  },
  {
    name: 'read_file',
    description: 'Read a file from disk (denied in browser hosts).',
    parameters: { path: 'string' },
  },
  {
    name: 'transcribe_audio_file',
    description:
      'Transcribe an audio file from disk (batch/offline transcription; no microphone). Input: a file path, optional language.',
    parameters: { path: 'string', language: 'optional string' },
  },
];

/**
 * A transcription backend for {@link BuiltinToolExecutor}'s
 * `transcribe_audio_file` — a file path in, text out.
 *
 * This is deliberately narrow: it names a file, so a host that can read
 * files implements it and a host that cannot (a browser page) leaves it
 * unset. Reading an audio file is file access; nothing here asks for an
 * audio device, and a permission policy that gates microphones must not
 * gate this tool.
 */
export interface AudioFileTranscriber {
  transcribeFile(path: string, language?: string): Promise<string>;
}

export interface ToolExecutor {
  execute(toolName: string, input: string): Promise<string>;
}

export class BuiltinToolExecutor implements ToolExecutor {
  private webSearchService?: import('@prism/web-search').WebSearchService;
  private transcriber?: AudioFileTranscriber;

  /** Inject a real search backend (Brave, Tavily, DuckDuckGo…). Falls back to DuckDuckGo which needs no API key. */
  setWebSearchService(
    service: import('@prism/web-search').WebSearchService,
  ): void {
    this.webSearchService = service;
  }

  /** Inject the file-transcription backend `transcribe_audio_file` runs. */
  setAudioFileTranscriber(transcriber: AudioFileTranscriber): void {
    this.transcriber = transcriber;
  }

  async execute(toolName: string, input: string): Promise<string> {
    switch (toolName as BuiltinToolName) {
      case 'web_search':
        return this.webSearch(input);
      case 'calculator':
        return this.calc(input);
      case 'fetch_url':
        return this.fetchUrl(input);
      case 'code_eval':
        return this.codeEval(input);
      case 'read_file':
        return this.readFile(input);
      case 'transcribe_audio_file':
        return this.transcribeAudioFile(input);
      default:
        return `Tool "${toolName}" is not a recognized built-in tool. Input: "${input}"`;
    }
  }

  /**
   * Transcribe an audio file: a path (and an optional language) in,
   * text out.
   *
   * The input is the plain string the gate repaired, or a JSON object
   * when the model was thorough. Without an injected backend the host
   * cannot read the file, which is the same posture `read_file` takes.
   */
  private async transcribeAudioFile(input: string): Promise<string> {
    const { path, language } = parseAudioInput(input);
    if (!path) {
      return '[transcribe_audio_file] Error: no file path given.';
    }
    if (!this.transcriber) {
      return `[transcribe_audio_file] Denied: this host cannot read files, so it cannot transcribe "${path}". Attach the audio to the conversation instead.`;
    }
    try {
      const text = await this.transcriber.transcribeFile(path, language);
      return text.trim() ? text : '[transcribe_audio_file] The transcript was empty.';
    } catch (err) {
      return `[transcribe_audio_file] Error: ${err instanceof Error ? err.message : String(err)}`;
    }
  }

  private async webSearch(query: string): Promise<string> {
    let service = this.webSearchService;
    if (!service) {
      const { DuckDuckGoSearchService } = await import('@prism/web-search');
      service = new DuckDuckGoSearchService({
        apiKey: '',
        provider: 'duckduckgo',
      });
    }
    const result = await service.search({ query, maxResults: 5 });
    if (!result.ok) return `[web_search] Error: ${result.error}`;
    if (result.value.results.length === 0)
      return `[web_search] No results for "${query}"`;
    return result.value.results
      .map((r, i) => `[${i + 1}] ${r.title} (${r.url})\n${r.snippet}`)
      .join('\n\n');
  }

  private async fetchUrl(url: string): Promise<string> {
    let parsed: URL;
    try {
      parsed = new URL(url.startsWith('http') ? url : `https://${url}`);
    } catch {
      return `[fetch_url] Error: invalid URL "${url}"`;
    }
    try {
      const response = await fetch(parsed.toString(), {
        headers: { 'User-Agent': 'Prism/1.0' },
      });
      if (!response.ok) return `[fetch_url] Error: HTTP ${response.status}`;
      const contentType = response.headers.get('content-type') ?? '';
      if (!contentType.includes('text/') && !contentType.includes('json')) {
        return `[fetch_url] Content-Type: ${contentType} — binary content not extracted`;
      }
      const text = await response.text();
      const extracted = contentType.includes('html')
        ? text
            .replace(/<script[\s\S]*?<\/script>/gi, '')
            .replace(/<style[\s\S]*?<\/style>/gi, '')
            .replace(/<[^>]+>/g, ' ')
            .replace(/\s+/g, ' ')
            .trim()
        : text.trim();
      return extracted.length > 4000
        ? `${extracted.slice(0, 4000)}…[truncated]`
        : extracted;
    } catch (err) {
      return `[fetch_url] Error: ${String(err)}`;
    }
  }

  private readFile(path: string): string {
    // Intentionally denied: the agent runs in a browser/service-worker sandbox
    // with no filesystem access, and granting raw file reads to a prompt-driven
    // tool would be a security hole. Route file content through context
    // attachment instead.
    return `[read_file] Denied: filesystem access is not available in this sandbox. Attach the file content to the conversation instead of reading "${path}".`;
  }

  private calc(input: string): string {
    try {
      const sanitized = input.replace(/[^0-9+\-*/().%\s^]/g, '');
      if (!sanitized.trim())
        return `[calculator] Error: no valid expression in "${input}"`;
      const fn = new Function(`"use strict"; return (${sanitized})`);
      const result = fn();
      return `[calculator] ${input} = ${result}`;
    } catch {
      return `[calculator] Error: could not evaluate "${input}"`;
    }
  }

  private async codeEval(input: string): Promise<string> {
    const result = await evaluateInSandbox(input);
    if (result.ok) {
      return `[code_eval] Result: ${JSON.stringify(result.value)}`;
    }
    return `[code_eval] Error: could not evaluate expression`;
  }
}

/** Split a tool input into the audio path and an optional language.
 *
 *  The gate hands the tool a plain string. A model that emitted
 *  `{"path":"...","language":"en"}` is honoured too, so a thorough
 *  argument is not silently truncated to a path that cannot parse.
 */
function parseAudioInput(input: string): { path: string; language?: string } {
  const trimmed = input.trim();
  if (trimmed.startsWith('{')) {
    try {
      const parsed = JSON.parse(trimmed) as Record<string, unknown>;
      const path = typeof parsed.path === 'string' ? parsed.path.trim() : '';
      const language =
        typeof parsed.language === 'string' ? parsed.language.trim() : undefined;
      return { path, language };
    } catch {
      // Fall through: the braces were part of the path.
    }
  }
  // "<path>" or "<path> <language>".
  const [path, language] = trimmed.split(/\s+/);
  return { path: path ?? '', language: language?.trim() || undefined };
}

export class CustomToolExecutor implements ToolExecutor {
  private handlers: Map<string, (input: string) => Promise<string>>;

  constructor(handlers: Record<string, (input: string) => Promise<string>>) {
    this.handlers = new Map(Object.entries(handlers));
  }

  async execute(toolName: string, input: string): Promise<string> {
    const handler = this.handlers.get(toolName);
    if (handler) return handler(input);
    return `Tool "${toolName}" not found. Input: "${input}"`;
  }
}

export class CompositeToolExecutor implements ToolExecutor {
  private executors: ToolExecutor[];

  constructor(...executors: ToolExecutor[]) {
    this.executors = executors;
  }

  async execute(toolName: string, input: string): Promise<string> {
    for (const executor of this.executors) {
      try {
        const result = await executor.execute(toolName, input);
        if (
          !result.includes('not a recognized') &&
          !result.includes('not found')
        ) {
          return result;
        }
      } catch {
        continue;
      }
    }
    return `[${toolName}] No executor handled this tool.`;
  }
}

/**
 * Wraps a ToolExecutor with an allow/deny/ask permission policy.
 *
 * Resolution order for a tool:
 *   1. per-tool entry in `permissions`
 *   2. `defaultPermission` (the global default)
 *   3. 'ask' when an ask handler exists, otherwise 'allow'
 *
 * - allow: delegate to the wrapped executor
 * - deny:  refuse with a denial message the agent can read
 * - ask:   call the ask handler; a true answer delegates, false denies
 */
export class PermissionAwareToolExecutor implements ToolExecutor {
  private inner: ToolExecutor;
  private permissions: Record<
    string,
    import('@prism/shared-types').ToolPermission
  >;
  private defaultPermission: import('@prism/shared-types').ToolPermission;
  private askHandler?: (toolName: string, input: string) => Promise<boolean>;
  /** Where a held gate is reported. Set by the loop that owns the run. */
  private runStatus?: { id: string; task: string; observer?: RunObserver };

  constructor(options: {
    inner: ToolExecutor;
    permissions?: Record<string, import('@prism/shared-types').ToolPermission>;
    defaultPermission?: import('@prism/shared-types').ToolPermission;
    onAsk?: (toolName: string, input: string) => Promise<boolean>;
  }) {
    this.inner = options.inner;
    this.permissions = options.permissions ?? {};
    this.defaultPermission = options.defaultPermission ?? 'ask';
    this.askHandler = options.onAsk;
  }

  /** Point this executor at the run it belongs to. The loop does this
   *  before the first step; an executor nobody points at stays silent. */
  setRunStatus(runStatus: { id: string; task: string; observer?: RunObserver }): void {
    this.runStatus = runStatus;
  }

  async execute(toolName: string, input: string): Promise<string> {
    const level = this.permissions[toolName] ?? this.defaultPermission;

    if (level === 'deny') {
      return `[${toolName}] Permission denied: this tool is blocked. Continue without it.`;
    }

    if (level === 'ask') {
      // A gate is a hold: report it before asking so a status list shows
      // the run as blocked for exactly as long as the surface takes to
      // answer, then report the resume.
      if (this.runStatus) {
        this.runStatus.observer?.observe(
          this.runStatus.id,
          blockedUpdate(this.runStatus.task, toolName, input),
        );
      }
      if (this.askHandler) {
        const granted = await this.askHandler(toolName, input);
        this.runStatus?.observer?.observe(
          this.runStatus.id,
          workingUpdate(this.runStatus.task),
        );
        if (!granted) {
          return `[${toolName}] Permission denied by user. Continue without it.`;
        }
      } else {
        this.runStatus?.observer?.observe(
          this.runStatus.id,
          workingUpdate(this.runStatus.task),
        );
        // No handler available (non-interactive runs): deny by default.
        return `[${toolName}] Permission required (no prompt available). Continue without it.`;
      }
    }

    return this.inner.execute(toolName, input);
  }
}

const DEFAULT_REACT_PROMPT = `You are an autonomous agent. Given a task, think step by step.

For each step, respond with EXACTLY this JSON format:
{"thought":"<your reasoning>","action":"<tool_name>","action_input":"<input for tool>"}

When you have the final answer, respond with:
{"thought":"<reasoning>","action":"Final Answer","action_input":"<your answer>"}

Available tools:
{tools}

Begin!`;

const PLAN_AND_EXECUTE_PROMPT = `You are a planning agent. Break the task into steps, then execute each one.

Phase 1 - PLAN: Respond with a JSON plan:
{"thought":"<analysis>","action":"Plan","action_input":"<numbered list of steps>"}

Phase 2 - EXECUTE: For each planned step, respond with:
{"thought":"<reasoning about step>","action":"<tool_name>","action_input":"<input>"}

When all steps are done, respond with:
{"thought":"<final reasoning>","action":"Final Answer","action_input":"<your answer>"}

Available tools:
{tools}

Begin!`;

const REFLEXION_PROMPT = `You are a reflexive agent. After each action, evaluate your result.

For each step, respond with EXACTLY this JSON format:
{"thought":"<your reasoning>","action":"<tool_name>","action_input":"<input for tool>"}

After receiving an observation, you may reflect:
{"thought":"<evaluation of result>","action":"Reflect","action_input":"<what you learned and what to do differently>"}

When confident in your final answer, respond with:
{"thought":"<reasoning>","action":"Final Answer","action_input":"<your answer>"}

Available tools:
{tools}

Begin!`;

function getSystemPrompt(strategy: AgentStrategy, custom?: string): string {
  if (custom) return custom;
  switch (strategy) {
    case 'plan-and-execute':
      return PLAN_AND_EXECUTE_PROMPT;
    case 'reflexion':
      return REFLEXION_PROMPT;
    default:
      return DEFAULT_REACT_PROMPT;
  }
}

/** Compose personality + ranked memories onto a system prompt. */
function composeAgentPersona(
  base: string,
  personality?: string,
  memories?: AgentMemory[],
): string {
  let prompt = base;
  if (personality) {
    prompt += `\n\n## Personality\n${personality}`;
  }
  if (memories && memories.length > 0) {
    const ranked = [...memories]
      .sort((a, b) => (b.importance ?? 0.5) - (a.importance ?? 0.5))
      .slice(0, 10);
    prompt += `\n\n## Core Memories\n${ranked
      .map((m) => `- [${m.kind}] ${m.content}`)
      .join('\n')}`;
  }
  return prompt;
}

function toolDefsToDescriptions(tools: AgentToolDef[]): string {
  const enabled = tools.filter((t) => t.enabled);
  if (enabled.length === 0)
    return '- Final Answer: Provide the final answer to the task';
  return enabled.map((t) => `- ${t.name}: ${t.description}`).join('\n');
}

export interface AgentRunConfig {
  systemPrompt?: string;
  strategy?: AgentStrategy;
  temperature?: number;
  maxTokens?: number;
  tools?: AgentToolDef[];
  toolExecutor?: ToolExecutor;
  /** Per-tool permission overrides applied for every run of this service. */
  permissions?: Record<string, import('@prism/shared-types').ToolPermission>;
  /** Global default when a tool has no explicit entry. Default 'ask'. */
  defaultPermission?: import('@prism/shared-types').ToolPermission;
  /** Ask handler for 'ask'-level tools in non-interactive services. */
  onToolPermissionAsk?: (toolName: string, input: string) => Promise<boolean>;
  /** Where run status goes. Without one the loop reports to nobody. */
  runObserver?: RunObserver;
}

export class ReActAgentService implements AgentService {
  readonly provider = 'react';
  private llm: LLMService;
  private maxSteps: number;
  private config: AgentRunConfig;

  constructor(llm: LLMService, maxSteps = 10, config: AgentRunConfig = {}) {
    this.llm = llm;
    this.maxSteps = maxSteps;
    this.config = config;
  }

  async run(request: AgentRequest): Promise<Result<AgentResult>> {
    // Declared outside the try: the catch reports Done too, and a
    // catch block cannot see what the try declared.
    const observer = this.config.runObserver ?? noRunObserver;
    const runId = request.runId ?? `run-${Math.random().toString(36).slice(2, 8)}`;
    try {
      const strategy = this.config.strategy ?? 'react';
      const systemPrompt = composeAgentPersona(
        getSystemPrompt(strategy, this.config.systemPrompt),
        request.personality,
        request.memories,
      );
      const tools =
        this.config.tools ??
        request.tools?.map((t) => ({ ...t, enabled: true })) ??
        [];
      const toolDescriptions =
        tools.length > 0
          ? toolDefsToDescriptions(tools)
          : '- Final Answer: Provide the final answer to the task';
      const baseExecutor =
        this.config.toolExecutor ?? new BuiltinToolExecutor();
      // Wrap with the permission policy: request overrides beat service-level
      // config; default falls back through ask-handler availability.
      const permissions = {
        ...(this.config.permissions ?? {}),
        ...(request.toolPermissions ?? {}),
      };
      const runStatus = {
        id: runId,
        task: request.task,
        observer,
      };
      const permissionExecutor = new PermissionAwareToolExecutor({
        inner: baseExecutor,
        permissions,
        defaultPermission: this.config.defaultPermission,
        onAsk: request.onToolPermissionAsk ?? this.config.onToolPermissionAsk,
      });
      permissionExecutor.setRunStatus(runStatus);
      // Always wrapped. An unconfigured run once fell through to the
      // bare executor, which quietly turned `defaultPermission ?? 'ask'`
      // into "no prompt at all"; the gate is only worth having if every
      // call passes through it.
      const executor: ToolExecutor = permissionExecutor;
      const steps: AgentStep[] = [];
      const history: string[] = [];
      const maxSteps = request.maxSteps || this.maxSteps;
      const temperature = this.config.temperature ?? 0;
      const maxTokens = this.config.maxTokens ?? 1024;
      // The tool gate: the core's clamp/repair/classify, applied before
      // a call reaches the executor. A session that advertises no tools
      // has no advertised surface to clamp against — the executor's own
      // answer still rejects an unknown name.
      const gate = await loadToolGate();
      const advertised = tools.filter((t) => t.enabled).map((t) => t.name);

      let currentInput = request.task;
      let totalTokens = 0;

      for (let step = 0; step < maxSteps; step++) {
        observer.observe(runId, workingUpdate(request.task, step + 1));
        let prompt: string;
        if (history.length > 0) {
          prompt = `${systemPrompt.replace(
            '{tools}',
            toolDescriptions,
          )}\n\nTask: ${request.task}\n\n${history.join(
            '\n',
          )}\nObservation: ${currentInput}\nThought:`;
        } else {
          prompt = `${systemPrompt.replace(
            '{tools}',
            toolDescriptions,
          )}\n\nTask: ${request.task}`;
        }

        const llmResult = await this.llm.complete({
          messages: [
            {
              id: `sys-${step}`,
              role: 'system',
              content: systemPrompt.replace('{tools}', toolDescriptions),
              timestamp: Date.now(),
            },
            {
              id: `user-${step}`,
              role: 'user',
              content: prompt,
              timestamp: Date.now(),
            },
          ],
          temperature,
          maxTokens,
        });

        if (!llmResult.ok) return { ok: false, error: llmResult.error };
        totalTokens += llmResult.value.tokensUsed || 0;

        const raw = llmResult.value.content.trim();
        let parsed: Record<string, unknown>;
        try {
          const jsonMatch = raw.match(/\{[\s\S]*\}/);
          if (!jsonMatch) throw new Error('No JSON found');
          parsed = JSON.parse(jsonMatch[0]) as Record<string, unknown>;
        } catch {
          return {
            ok: true,
            value: {
              answer: raw,
              steps,
              tokensUsed: totalTokens,
              model: llmResult.value.model,
              agentId: request.agentId,
            },
          };
        }

        const thought = (parsed.thought as string) || '';
        const action = (parsed.action as string) || 'Final Answer';
        const actionInput = (parsed.action_input as string) || '';

        if (action === 'Final Answer') {
          steps.push({ thought, action, observation: actionInput });
          observer.observe(runId, {
            status: 'done',
            task: request.task,
            detail: actionInput,
          });
          return {
            ok: true,
            value: {
              answer: actionInput,
              steps,
              tokensUsed: totalTokens,
              model: llmResult.value.model,
              agentId: request.agentId,
            },
          };
        }

        if (action === 'Reflect' || action === 'Plan') {
          steps.push({ thought, action, observation: actionInput });
          history.push(
            `Thought: ${thought}\nAction: ${action}(${actionInput})`,
          );
          currentInput = actionInput;
          continue;
        }

        // Clamp first: a tool that is not advertised never reaches a
        // handler. Then repair the argument, run it, and classify the
        // observation — the core's `gated_execute` order.
        const clamped =
          gate && advertised.length > 0 ? gate.clamp(advertised, action) : null;
        let observation: string;
        if (clamped) {
          observation = clamped;
        } else {
          const repaired = gate
            ? gate.repair(actionInput)
            : { input: actionInput, notes: [] as string[] };
          observation = await executor.execute(action, repaired.input);
          const classified = gate ? gate.classify(observation) : null;
          if (classified?.detail) {
            observation = `${observation}\n(${classified.detail}; repair notes: ${
              repaired.notes.length ? repaired.notes.join(', ') : 'none'
            })`;
          }
        }
        steps.push({ thought, action, observation });
        history.push(
          `Thought: ${thought}\nAction: ${action}(${actionInput})\nObservation: ${observation}`,
        );
        currentInput = observation;
      }

      const error = 'Agent exceeded maximum steps without reaching a final answer';
      observer.observe(runId, {
        status: 'done',
        task: request.task,
        detail: error,
      });
      return { ok: false, error };
    } catch (err) {
      const error = err instanceof Error ? err.message : 'Unknown agent error';
      observer.observe(runId, {
        status: 'done',
        task: request.task,
        detail: error,
      });
      return { ok: false, error };
    }
  }
}

export class CustomAgentService implements AgentService {
  readonly provider: string;
  private llm: LLMService;
  private agentDef: AgentRunConfig;
  private maxSteps: number;

  constructor(
    provider: string,
    llm: LLMService,
    agentDef: AgentRunConfig,
    maxSteps = 10,
  ) {
    this.provider = provider;
    this.llm = llm;
    this.agentDef = agentDef;
    this.maxSteps = maxSteps;
  }

  async run(request: AgentRequest): Promise<Result<AgentResult>> {
    const agent = new ReActAgentService(this.llm, this.maxSteps, this.agentDef);
    return agent.run(request);
  }
}

function createAgentClass(
  providerName: string,
  LLMClass: new (config: ServiceConfig) => LLMService,
) {
  return class implements AgentService {
    readonly provider = providerName;
    readonly config: ServiceConfig;
    readonly maxSteps: number;
    readonly agentConfig?: AgentRunConfig;
    constructor(
      config: ServiceConfig,
      maxSteps = 10,
      agentConfig?: AgentRunConfig,
    ) {
      this.config = config;
      this.maxSteps = maxSteps;
      this.agentConfig = agentConfig;
    }
    async run(request: AgentRequest): Promise<Result<AgentResult>> {
      const llm = new LLMClass(this.config);
      const agent = new ReActAgentService(llm, this.maxSteps, this.agentConfig);
      return agent.run(request);
    }
  };
}

export const OpenAIAgentService = createAgentClass('openai', OpenAILLMService);
export const ClaudeAgentService = createAgentClass('claude', ClaudeLLMService);
export const GeminiAgentService = createAgentClass('gemini', GeminiLLMService);
export const GroqAgentService = createAgentClass('groq', GroqLLMService);
export const DeepSeekAgentService = createAgentClass(
  'deepseek',
  DeepSeekLLMService,
);
export const GrokAgentService = createAgentClass('grok', GrokLLMService);
export const OpenRouterAgentService = createAgentClass(
  'openrouter',
  OpenRouterLLMService,
);
export const PoeAgentService = createAgentClass('poe', PoeLLMService);
export const NvidiaNimAgentService = createAgentClass(
  'nvidia-nim',
  NvidiaNimLLMService,
);
export const CerebrasAgentService = createAgentClass(
  'cerebras',
  CerebrasLLMService,
);
export const CloudflareWorkersAgentService = createAgentClass(
  'cloudflare-workers',
  CloudflareWorkersLLMService,
);
export const FireworksAgentService = createAgentClass(
  'fireworks',
  FireworksLLMService,
);
export const ZaiAgentService = createAgentClass('zai', ZaiLLMService);
export const QwenAgentService = createAgentClass('qwen', QwenLLMService);
export const TransformersAgentService = createAgentClass(
  'transformers',
  TransformersLLMService,
);
export const MistralAgentService = createAgentClass(
  'mistral',
  MistralLLMService,
);
export const CohereAgentService = createAgentClass('cohere', CohereLLMService);
export const TogetherAgentService = createAgentClass(
  'together',
  TogetherLLMService,
);
export const PerplexityAgentService = createAgentClass(
  'perplexity',
  PerplexityLLMService,
);

/** A working update: the run is busy, nothing is waiting on a person. */
function workingUpdate(task: string, step?: number): RunUpdate {
  return { status: 'working', task, ...(step === undefined ? {} : { step }) };
}

/** A blocked update: one gate is holding one tool call. */
function blockedUpdate(task: string, tool: string, input: string): RunUpdate {
  return {
    status: 'blocked',
    task,
    blockedOn: { tool, input } satisfies BlockedOn,
  };
}
