import type { VideoGenRequest, VideoGenResult, Result, ServiceConfig } from '@prism/shared-types';
import {
  buildComfyUiVideoWorkflow,
  comfyUiOutputFromHistory,
  comfyUiPickOption,
  loadCore,
  type MediaRequestInput,
  type WasmCore,
} from '@prism/ai-core';

export interface VideoGenService {
  readonly provider: string;
  generate(request: VideoGenRequest): Promise<Result<VideoGenResult>>;
}

export class RunwayVideoGenService implements VideoGenService {
  readonly provider = 'runway';
  private config: ServiceConfig;

  constructor(config: ServiceConfig) {
    this.config = config;
  }

  async generate(request: VideoGenRequest): Promise<Result<VideoGenResult>> {
    try {
      const body: Record<string, unknown> = {
        promptText: request.prompt,
        ratio: request.aspectRatio || '16:9',
        duration: request.duration || 5,
      };
      if (request.seed !== undefined) body.seed = request.seed;

      const taskResponse = await fetch(
        `${this.config.apiUrl || 'https://api.dev.runwayml.com/v1'}/image_to_video`,
        {
          method: 'POST',
          headers: {
            Authorization: `Bearer ${this.config.apiKey}`,
            'Content-Type': 'application/json',
            'X-Runway-Version': '2024-11-06',
          },
          body: JSON.stringify(body),
        },
      );

      if (!taskResponse.ok) {
        const data = (await taskResponse.json()) as Record<string, unknown>;
        return { ok: false, error: (data.error as string) || 'Runway video gen request failed' };
      }

      const taskData = (await taskResponse.json()) as Record<string, unknown>;
      const taskId = taskData.id as string;

      for (let attempt = 0; attempt < 120; attempt++) {
        await new Promise((r) => setTimeout(r, 5000));
        const pollResp = await fetch(
          `${this.config.apiUrl || 'https://api.dev.runwayml.com/v1'}/tasks/${taskId}`,
          { headers: { Authorization: `Bearer ${this.config.apiKey}`, 'X-Runway-Version': '2024-11-06' } },
        );
        if (!pollResp.ok) continue;
        const pollData = (await pollResp.json()) as Record<string, unknown>;
        const status = pollData.status as string;
        if (status === 'SUCCEEDED') {
          const output = pollData.output as Record<string, unknown>[] | undefined;
          const videoUrl = output?.[0]?.url as string | undefined;
          if (!videoUrl) return { ok: false, error: 'Runway returned success but no video URL' };
          const videoResp = await fetch(videoUrl);
          const video = await videoResp.blob();
          return { ok: true, value: { video, videoUrl, duration: request.duration || 5, format: request.outputFormat || 'mp4' } };
        }
        if (status === 'FAILED') {
          return { ok: false, error: 'Runway video generation task failed' };
        }
      }
      return { ok: false, error: 'Runway video generation timed out' };
    } catch (err) {
      return { ok: false, error: err instanceof Error ? err.message : 'Unknown video gen error' };
    }
  }
}

export class KlingVideoGenService implements VideoGenService {
  readonly provider = 'kling';
  private config: ServiceConfig;

  constructor(config: ServiceConfig) {
    this.config = config;
  }

  async generate(request: VideoGenRequest): Promise<Result<VideoGenResult>> {
    try {
      const body: Record<string, unknown> = {
        prompt: request.prompt,
        duration: request.duration || 5,
        aspect_ratio: request.aspectRatio || '16:9',
      };
      if (request.seed !== undefined) body.seed = request.seed;

      const taskResponse = await fetch(
        `${this.config.apiUrl || 'https://api.klingai.com/v1'}/videos/generations`,
        {
          method: 'POST',
          headers: {
            'Content-Type': 'application/json',
            Authorization: `Bearer ${this.config.apiKey}`,
          },
          body: JSON.stringify(body),
        },
      );

      if (!taskResponse.ok) {
        const data = (await taskResponse.json()) as Record<string, unknown>;
        return { ok: false, error: (data.message as string) || 'Kling video gen request failed' };
      }

      const taskData = (await taskResponse.json()) as Record<string, unknown>;
      const taskResp = taskData.data as Record<string, unknown> | undefined;
      const taskId = taskResp?.task_id as string | undefined;
      if (!taskId) return { ok: false, error: 'Kling returned no task ID' };

      for (let attempt = 0; attempt < 120; attempt++) {
        await new Promise((r) => setTimeout(r, 5000));
        const pollResp = await fetch(
          `${this.config.apiUrl || 'https://api.klingai.com/v1'}/videos/generations/${taskId}`,
          { headers: { Authorization: `Bearer ${this.config.apiKey}` } },
        );
        if (!pollResp.ok) continue;
        const pollData = (await pollResp.json()) as Record<string, unknown>;
        const pollRespData = pollData.data as Record<string, unknown> | undefined;
        const status = pollRespData?.task_status as string | undefined;
        if (status === 'succeed') {
          const videos = pollRespData?.task_result as Record<string, unknown>[] | undefined;
          const videoUrl = videos?.[0]?.url as string | undefined;
          if (!videoUrl) return { ok: false, error: 'Kling returned success but no video URL' };
          const videoResp = await fetch(videoUrl);
          const video = await videoResp.blob();
          return { ok: true, value: { video, videoUrl, duration: request.duration || 5, format: request.outputFormat || 'mp4' } };
        }
        if (status === 'failed') {
          return { ok: false, error: 'Kling video generation task failed' };
        }
      }
      return { ok: false, error: 'Kling video generation timed out' };
    } catch (err) {
      return { ok: false, error: err instanceof Error ? err.message : 'Unknown video gen error' };
    }
  }
}

export class LumaVideoGenService implements VideoGenService {
  readonly provider = 'luma';
  private config: ServiceConfig;

  constructor(config: ServiceConfig) {
    this.config = config;
  }

  async generate(request: VideoGenRequest): Promise<Result<VideoGenResult>> {
    try {
      const body: Record<string, unknown> = {
        prompt: request.prompt,
        aspect_ratio: request.aspectRatio || '16:9',
      };
      const taskResponse = await fetch(
        `${this.config.apiUrl || 'https://api.lumalabs.ai/dream-machine/v1'}/generations`,
        {
          method: 'POST',
          headers: {
            'Content-Type': 'application/json',
            Authorization: `Bearer ${this.config.apiKey}`,
          },
          body: JSON.stringify(body),
        },
      );

      if (!taskResponse.ok) {
        const data = (await taskResponse.json()) as Record<string, unknown>;
        return { ok: false, error: (data.detail as string) || 'Luma video gen request failed' };
      }

      const taskData = (await taskResponse.json()) as Record<string, unknown>;
      const taskId = taskData.id as string;

      for (let attempt = 0; attempt < 120; attempt++) {
        await new Promise((r) => setTimeout(r, 5000));
        const pollResp = await fetch(
          `${this.config.apiUrl || 'https://api.lumalabs.ai/dream-machine/v1'}/generations/${taskId}`,
          { headers: { Authorization: `Bearer ${this.config.apiKey}` } },
        );
        if (!pollResp.ok) continue;
        const pollData = (await pollResp.json()) as Record<string, unknown>;
        const state = pollData.state as string;
        if (state === 'completed') {
          const assets = pollData.assets as Record<string, unknown> | undefined;
          const videoUrl = assets?.video as string | undefined;
          if (!videoUrl) return { ok: false, error: 'Luma returned success but no video URL' };
          const videoResp = await fetch(videoUrl);
          const video = await videoResp.blob();
          return { ok: true, value: { video, videoUrl, duration: request.duration || 5, format: request.outputFormat || 'mp4' } };
        }
        if (state === 'failed') {
          return { ok: false, error: 'Luma video generation task failed' };
        }
      }
      return { ok: false, error: 'Luma video generation timed out' };
    } catch (err) {
      return { ok: false, error: err instanceof Error ? err.message : 'Unknown video gen error' };
    }
  }
}


// ---------------------------------------------------------------------------
// Local backend (ComfyUI)
// ---------------------------------------------------------------------------

/**
 * Video generation against a local ComfyUI install.
 *
 * The install runs on the user's machine, takes no API key and answers
 * asynchronously: a workflow is queued at `/prompt`, ComfyUI returns a
 * `prompt_id`, and `/history/{id}` carries the render once it is done.
 *
 * Every wire rule lives in the core: the graph is built by
 * `buildComfyUiVideoWorkflow` (an AnimateDiff motion module over the
 * resolved checkpoint, VideoHelperSuite encoding the frames), the
 * checkpoint and motion-module names are resolved with
 * `comfyUiPickOption`, and the finished history entry is read with
 * `comfyUiOutputFromHistory`. This class only opens the sockets and
 * polls — the same host-side job `apps/web` does for images.
 *
 * `config.model` names the motion module, the convention the Rust media
 * host uses too: for video a `model` is the motion module, not the
 * checkpoint.
 */
export class ComfyUIVideoGenService implements VideoGenService {
  readonly provider = 'comfyui';
  private config: ServiceConfig;

  constructor(config: ServiceConfig) {
    this.config = config;
  }

  /** ComfyUI's default address, used when the host names no base URL. */
  private get baseUrl(): string {
    return this.config.apiUrl?.trim().replace(/\/+$/, '') || DEFAULT_COMFYUI_URL;
  }

  async generate(request: VideoGenRequest): Promise<Result<VideoGenResult>> {
    const base = this.baseUrl;
    try {
      if (hasImage(request)) {
        return { ok: false, error: 'the local ComfyUI graph is text-to-video; remove the source image to generate locally' };
      }
      const core: WasmCore = await loadCore();

      // A ComfyUI install lists its checkpoints and motion modules; the
      // one the user typed wins when present, otherwise the first.
      const checkpoint = await pickOption(core, base, 'CheckpointLoaderSimple', 'ckpt_name', '');
      const motion = await pickOption(core, base, 'ADE_AnimateDiffLoaderGen1', 'model_name', this.config.model || request.model || '');

      const workflow = buildComfyUiVideoWorkflow(core, toMediaRequest(base, request), checkpoint, motion);
      const submitted = await postJson(`${base}/prompt`, { prompt: workflow });
      const taskId = parseTaskId(submitted);
      const media = await pollForOutput(core, base, taskId);
      return {
        ok: true,
        value: { video: media.blob, videoUrl: media.url, duration: request.duration || 4, format: 'mp4' },
      };
    } catch (err) {
      const reason = err instanceof Error ? err.message : String(err);
      // A browser host reaches ComfyUI across origins, so a refused
      // connection and a CORS refusal both arrive here; the hint tells the
      // two apart without making the user read a network stack trace.
      return { ok: false, error: `${reason} (is ComfyUI reachable at ${base} with browser requests allowed?)` };
    }
  }
}

/** ComfyUI listens on 8188 out of the box. */
const DEFAULT_COMFYUI_URL = 'http://127.0.0.1:8188';

/** Seconds between history polls while a local render runs. */
const POLL_INTERVAL_MS = 5000;

/** Poll attempts before giving up: 20 minutes of local rendering. */
const POLL_ATTEMPTS = 240;

/** Whether the request carries a source image at all. */
function hasImage(request: VideoGenRequest): boolean {
  if (typeof request.image === 'string') {
    return request.image.trim().length > 0;
  }
  return request.image !== undefined;
}

/** The canonical media request the core builds the graph from. */
function toMediaRequest(base: string, request: VideoGenRequest): MediaRequestInput {
  return {
    provider: 'comfyui',
    base_url: base,
    prompt: request.prompt,
    aspect_ratio: request.aspectRatio ?? null,
    duration: request.duration ?? null,
    seed: request.seed ?? null,
  };
}

/** GET a ComfyUI endpoint; failures carry the status in the message. */
async function getText(url: string): Promise<string> {
  const response = await fetch(url, { headers: { Accept: 'application/json' } });
  if (!response.ok) {
    throw new Error(`comfyui GET ${url} failed: HTTP ${response.status}`);
  }
  return response.text();
}

/** POST JSON to a ComfyUI endpoint. */
async function postJson(url: string, body: unknown): Promise<string> {
  const response = await fetch(url, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  });
  const text = await response.text();
  if (!response.ok) {
    throw new Error(`comfyui POST ${url} failed: HTTP ${response.status}: ${truncate(text)}`);
  }
  return text;
}

/** The queued prompt's id, as ComfyUI reports it. */
function parseTaskId(body: string): string {
  const parsed = JSON.parse(body) as { prompt_id?: string };
  const id = parsed.prompt_id?.trim();
  if (!id) {
    throw new Error(`no prompt_id in ComfyUI response: ${truncate(body)}`);
  }
  return id;
}

/** One resolved output of a finished render. */
interface ComfyOutput {
  url: string;
  blob: Blob;
}

/** Read a resolved option out of a `/object_info/<node>` response. */
async function pickOption(core: WasmCore, base: string, node: string, input: string, wanted: string): Promise<string> {
  const text = await getText(`${base}/object_info/${node}`);
  return comfyUiPickOption(core, text, node, input, wanted);
}

/**
 * Poll `/history/{id}` until the render reports outputs, then fetch the
 * media ComfyUI wrote.
 *
 * The history key only exists once the queue has produced something, so
 * an entry with `outputs` is the completion signal; a missing entry is
 * simply "still working".
 */
async function pollForOutput(core: WasmCore, base: string, taskId: string): Promise<ComfyOutput> {
  const historyUrl = `${base}/history/${encodeURIComponent(taskId)}`;
  for (let attempt = 0; attempt < POLL_ATTEMPTS; attempt++) {
    if (attempt > 0) {
      await new Promise((resolve) => setTimeout(resolve, POLL_INTERVAL_MS));
    }
    const history = await getText(historyUrl);
    let ready = false;
    try {
      const parsed = JSON.parse(history) as Record<string, { outputs?: unknown }>;
      ready = !!parsed[taskId]?.outputs;
    } catch {
      ready = false;
    }
    if (!ready) {
      continue;
    }
    const [filename, subfolder, kind] = comfyUiOutputFromHistory(core, history);
    const params = new URLSearchParams({ filename, subfolder, type: kind });
    const url = `${base}/view?${params.toString()}`;
    const response = await fetch(url);
    if (!response.ok) {
      throw new Error(`comfyui fetch ${url} failed: HTTP ${response.status}`);
    }
    return { url, blob: await response.blob() };
  }
  throw new Error(`comfyui did not finish task ${taskId} in time`);
}

/** Shorten a response body for an error message. */
function truncate(text: string): string {
  return text.length > 200 ? `${text.slice(0, 200)}…` : text;
}
