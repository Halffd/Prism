import type { STTRequest, STTResult, Result, ServiceConfig } from '@prism/shared-types';

export interface STTService {
  readonly provider: string;
  transcribe(request: STTRequest): Promise<Result<STTResult>>;
}

export class OpenAISTTService implements STTService {
  readonly provider = 'openai';
  private config: ServiceConfig;

  constructor(config: ServiceConfig) {
    this.config = config;
  }

  async transcribe(request: STTRequest): Promise<Result<STTResult>> {
    try {
      const formData = new FormData();
      formData.append('file', request.audio, `recording.${request.mimeType?.split('/')[1] || 'webm'}`);
      formData.append('model', this.config.model || 'whisper-1');
      formData.append('response_format', 'verbose_json');
      if (request.language) formData.append('language', request.language);

      const response = await fetch(`${this.config.apiUrl || 'https://api.openai.com/v1'}/audio/transcriptions`, {
        method: 'POST',
        headers: { 'Authorization': `Bearer ${this.config.apiKey}` },
        body: formData,
      });

      const data = (await response.json()) as Record<string, unknown>;
      if (!response.ok) {
        const err = data.error as Record<string, unknown> | undefined;
        return { ok: false, error: (err?.message as string) || 'OpenAI STT request failed' };
      }

      return {
        ok: true,
        value: {
          text: data.text as string,
          language: data.language as string | undefined,
          duration: data.duration as number | undefined,
          segments: (data.segments as Array<Record<string, unknown>> | undefined)?.map((s) => ({
            text: s.text as string,
            start: s.start as number,
            end: s.end as number,
            confidence: Math.exp(s.avg_logprob as number),
          })),
        },
      };
    } catch (err) {
      return { ok: false, error: err instanceof Error ? err.message : 'Unknown STT error' };
    }
  }
}

export class GeminiSTTService implements STTService {
  readonly provider = 'gemini';
  private config: ServiceConfig;

  constructor(config: ServiceConfig) {
    this.config = config;
  }

  async transcribe(request: STTRequest): Promise<Result<STTResult>> {
    try {
      const base64 = await this.blobToBase64(request.audio);
      const mimeType = request.mimeType || 'audio/webm';

      const response = await fetch(
        `https://generativelanguage.googleapis.com/v1beta/models/${this.config.model || 'gemini-2.5-flash'}:generateContent?key=${this.config.apiKey}`,
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            contents: [{
              role: 'user',
              parts: [
                { text: 'Transcribe this audio. Return only the transcribed text.' },
                { inlineData: { mimeType, data: base64 } },
              ],
            }],
          }),
        },
      );

      const data = (await response.json()) as Record<string, unknown>;
      if (!response.ok) {
        const err = data.error as Record<string, unknown> | undefined;
        return { ok: false, error: (err?.message as string) || 'Gemini STT request failed' };
      }

      const candidates = data.candidates as Array<Record<string, unknown>> | undefined;
      const content = candidates?.[0]?.content as Record<string, unknown> | undefined;
      const parts = content?.parts as Array<Record<string, unknown>> | undefined;
      const text = (parts?.[0]?.text as string) || '';
      return { ok: true, value: { text, language: request.language } };
    } catch (err) {
      return { ok: false, error: err instanceof Error ? err.message : 'Unknown STT error' };
    }
  }

  private blobToBase64(blob: Blob): Promise<string> {
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onloadend = () => {
        const result = reader.result as string;
        resolve(result.split(',')[1]);
      };
      reader.onerror = reject;
      reader.readAsDataURL(blob);
    });
  }
}

export class GroqSTTService implements STTService {
  readonly provider = 'groq';
  private config: ServiceConfig;
  constructor(config: ServiceConfig) { this.config = config; }
  async transcribe(request: STTRequest): Promise<Result<STTResult>> {
    return openaiCompatibleSTT(this.config, request, 'https://api.groq.com/openai/v1', 'whisper-large-v3');
  }
}

export class DeepSeekSTTService implements STTService {
  readonly provider = 'deepseek';
  private config: ServiceConfig;
  constructor(config: ServiceConfig) { this.config = config; }
  async transcribe(request: STTRequest): Promise<Result<STTResult>> {
    return openaiCompatibleSTT(this.config, request, 'https://api.deepseek.com', 'deepseek-chat');
  }
}

export class FireworksSTTService implements STTService {
  readonly provider = 'fireworks';
  private config: ServiceConfig;
  constructor(config: ServiceConfig) { this.config = config; }
  async transcribe(request: STTRequest): Promise<Result<STTResult>> {
    return openaiCompatibleSTT(this.config, request, 'https://api.fireworks.ai/inference/v1', 'whisper-v3');
  }
}

async function openaiCompatibleSTT(
  config: ServiceConfig,
  request: STTRequest,
  defaultApiUrl: string,
  defaultModel: string,
): Promise<Result<STTResult>> {
  try {
    const formData = new FormData();
    formData.append('file', request.audio, `recording.${request.mimeType?.split('/')[1] || 'webm'}`);
    formData.append('model', config.model || defaultModel);
    formData.append('response_format', 'verbose_json');
    if (request.language) formData.append('language', request.language);

    const response = await fetch(`${config.apiUrl || defaultApiUrl}/audio/transcriptions`, {
      method: 'POST',
      headers: { 'Authorization': `Bearer ${config.apiKey}` },
      body: formData,
    });

    const data = (await response.json()) as Record<string, unknown>;
    if (!response.ok) {
      const err = data.error as Record<string, unknown> | undefined;
      return { ok: false, error: (err?.message as string) || 'STT request failed' };
    }

    return {
      ok: true,
      value: {
        text: data.text as string,
        language: data.language as string | undefined,
        duration: data.duration as number | undefined,
        segments: (data.segments as Array<Record<string, unknown>> | undefined)?.map((s) => ({
          text: s.text as string,
          start: s.start as number,
          end: s.end as number,
          confidence: Math.exp(s.avg_logprob as number),
        })),
      },
    };
  } catch (err) {
    return { ok: false, error: err instanceof Error ? err.message : 'Unknown STT error' };
  }
}


// ---------------------------------------------------------------------------
// Local backend: Whisper on the command line
// ---------------------------------------------------------------------------

/**
 * Speech-to-text with a local Whisper CLI — offline, no API key and no
 * microphone.
 *
 * This is the batch/file path: an agent hands the tool a file path, the
 * CLI reads that file, the transcript comes back. Nothing here captures
 * audio, so it needs no audio-input permission; the only access it takes
 * is the file read, the same access `read_file` already has.
 *
 * Two dialects ship because both are common on a Linux box: whisper.cpp's
 * `whisper-cli` (`-m model -f file -l lang -oj -of prefix`) and OpenAI's
 * `whisper` (`file --model m --language l --output_format json --output_dir
 * dir`). Both write a JSON file that is parsed into the shared
 * `STTResult`, so callers see one shape either way.
 *
 * The host hooks default to Node's `child_process`/`fs` and resolve to
 * nothing where no subprocess can exist (a browser page): the service
 * then refuses with that reason rather than pretending to run.
 */

/** The CLI dialect: which flags to build, and which JSON it writes. */
export type WhisperDialect = 'whisper.cpp' | 'openai-whisper';

/**
 * What a host must supply: run the CLI, stage files for it, read them
 * back. A Node host gets this from `nodeWhisperHost`; a test or an
 * unusual host injects its own.
 */
export interface LocalWhisperHost {
  /** Run the command and collect what it wrote to stdout/stderr. */
  run(command: string, args: string[]): Promise<{ stdout: string; stderr: string }>;
  /** Write bytes to a file the CLI can read and return its path. Empty
   *  bytes reserve a path for the CLI's own output. */
  writeTemp(bytes: Uint8Array, hint: string): Promise<string>;
  /** Read a file back as text. */
  readText(path: string): Promise<string>;
}

/** Options for {@link LocalWhisperSTTService}. */
export interface LocalWhisperOptions {
  /** Executable to run. Default: `whisper-cli`. */
  command?: string;
  /** Flags/JSON dialect. Default: `whisper.cpp`. */
  dialect?: WhisperDialect;
  /** Model: a ggml weights file, or a name openai-whisper fetches. */
  model?: string;
  /** Overrides the host hooks; defaults to Node when available. Pass
   *  `null` to state that this host has no way to run a subprocess. */
  host?: LocalWhisperHost | null;
}

/** Default model per dialect: a weights file, or a name the CLI fetches. */
const DEFAULT_MODEL: Record<WhisperDialect, string> = {
  'whisper.cpp': 'ggml-base.bin',
  'openai-whisper': 'base',
};

/** Default executable per dialect. */
const DEFAULT_COMMAND: Record<WhisperDialect, string> = {
  'whisper.cpp': 'whisper-cli',
  'openai-whisper': 'whisper',
};

/** The Node host hooks, or `null` where no subprocess can exist. */
export function nodeWhisperHost(): LocalWhisperHost | null {
  const versions = (globalThis.process as { versions?: { node?: string } } | undefined)?.versions;
  if (!versions?.node) {
    return null;
  }
  return {
    async run(command, args) {
      const { spawn } = await import('node:child_process');
      return new Promise((resolve, reject) => {
        const child = spawn(command, args, { stdio: ['ignore', 'pipe', 'pipe'] });
        let stdout = '';
        let stderr = '';
        child.stdout?.on('data', (chunk: Buffer) => { stdout += String(chunk); });
        child.stderr?.on('data', (chunk: Buffer) => { stderr += String(chunk); });
        child.on('error', reject);
        child.on('close', () => resolve({ stdout, stderr }));
      });
    },
    async writeTemp(bytes, hint) {
      const [{ writeFile }, { tmpdir }, { join }] = await Promise.all([
        import('node:fs/promises'),
        import('node:os'),
        import('node:path'),
      ]);
      const unique = `prism-stt-${process.pid}-${Date.now()}-${hint}`;
      const path = join(tmpdir(), unique);
      await writeFile(path, bytes);
      return path;
    },
    async readText(path) {
      const { readFile } = await import('node:fs/promises');
      return readFile(path, 'utf8');
    },
  };
}

/** Local Whisper CLI transcription: a file path in, a transcript out. */
export class LocalWhisperSTTService implements STTService {
  readonly provider = 'whisper-cli';
  private config: ServiceConfig;
  private options: LocalWhisperOptions;

  constructor(config: ServiceConfig, options: LocalWhisperOptions = {}) {
    this.config = config;
    this.options = options;
  }

  async transcribe(request: STTRequest): Promise<Result<STTResult>> {
    const host = this.options.host === undefined ? nodeWhisperHost() : this.options.host;
    if (!host) {
      return { ok: false, error: 'local transcription needs a host that can run a subprocess; this one cannot. Send the audio bytes to a hosted model instead.' };
    }
    const dialect = this.options.dialect ?? 'whisper.cpp';
    const command = this.options.command ?? DEFAULT_COMMAND[dialect];
    const model = this.options.model ?? this.config.model ?? DEFAULT_MODEL[dialect];

    try {
      // A file path is the agent's shape; a Blob is the browser's. Both
      // become a path the CLI can open.
      let audioPath = request.filePath?.trim();
      if (!audioPath) {
        if (!request.audio || request.audio.size === 0) {
          return { ok: false, error: 'no audio to transcribe: give a file path or the audio bytes' };
        }
        const extension = request.mimeType?.split('/')[1] || 'webm';
        audioPath = await host.writeTemp(new Uint8Array(await request.audio.arrayBuffer()), `input.${extension}`);
      }

      // Reserve a unique path for the CLI's transcript; both dialects
      // append to it themselves.
      const prefix = await host.writeTemp(new Uint8Array(), 'out');
      const { args, jsonPath } = this.plan(dialect, model, audioPath, prefix, request.language);
      await host.run(command, args);
      return await this.readResult(host.readText.bind(host), dialect, jsonPath, request.language);
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      // A missing executable surfaces as ENOENT from the spawn.
      if (/ENOENT/.test(message)) {
        return { ok: false, error: `whisper CLI "${command}" is not installed or not on PATH` };
      }
      return { ok: false, error: message };
    }
  }

  /** argv for the dialect, plus the JSON file it writes. */
  private plan(
    dialect: WhisperDialect,
    model: string,
    audioPath: string,
    prefix: string,
    language?: string,
  ): { args: string[]; jsonPath: string } {
    if (dialect === 'openai-whisper') {
      const args = [audioPath, '--model', model, '--output_format', 'json', '--output_dir', prefix];
      if (language) args.push('--language', language);
      // openai-whisper names the file after the input's basename.
      const stem = audioPath.split('/').pop()?.replace(/\.[^.]+$/, '') ?? 'audio';
      return { args, jsonPath: `${prefix}/${stem}.json` };
    }
    const args = ['-m', model, '-f', audioPath, '-oj', '-of', prefix];
    if (language) args.push('-l', language);
    return { args, jsonPath: `${prefix}.json` };
  }

  /** Read the CLI's JSON file into the shared result shape. */
  private async readResult(
    readText: (path: string) => Promise<string>,
    dialect: WhisperDialect,
    jsonPath: string,
    language?: string,
  ): Promise<Result<STTResult>> {
    let raw: string;
    try {
      raw = await readText(jsonPath);
    } catch {
      return { ok: false, error: `whisper wrote no transcript at ${jsonPath}; check the model file and the audio format` };
    }
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    if (dialect === 'openai-whisper') {
      const rows = Array.isArray(parsed.segments) ? (parsed.segments as Array<Record<string, unknown>>) : [];
      const segments = rows.map((s) => ({
        text: String(s.text ?? ''),
        start: Number(s.start ?? 0),
        end: Number(s.end ?? 0),
        confidence: typeof s.avg_logprob === 'number' ? Math.exp(s.avg_logprob) : 0,
      }));
      return {
        ok: true,
        value: {
          text: String(parsed.text ?? ''),
          language: (parsed.language as string) ?? language,
          duration: segments.length ? segments[segments.length - 1].end : undefined,
          segments,
        },
      };
    }
    // whisper.cpp reports per-segment millisecond offsets.
    const rows = Array.isArray(parsed.transcription) ? (parsed.transcription as Array<Record<string, unknown>>) : [];
    const segments = rows.map((row) => {
      const offsets = (row.offsets ?? {}) as Record<string, unknown>;
      return {
        text: String(row.text ?? '').trim(),
        start: Number(offsets.from ?? 0) / 1000,
        end: Number(offsets.to ?? 0) / 1000,
        confidence: 0,
      };
    });
    return {
      ok: true,
      value: {
        text: segments.map((s) => s.text).join(' ').trim(),
        language,
        duration: segments.length ? segments[segments.length - 1].end : undefined,
        segments,
      },
    };
  }
}
