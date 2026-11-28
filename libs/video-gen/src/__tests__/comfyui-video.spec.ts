import type { VideoGenRequest } from '@prism/shared-types';
import { ComfyUIVideoGenService } from '../index';

/**
 * The local ComfyUI backend, driven against a recording fetch.
 *
 * The real wasm core builds the graph and reads the history, so these
 * tests observe the actual wire bytes the service sends and the actual
 * graph the core assembles — not a stubbed copy of either.
 */

/** A ComfyUI install's answer for one endpoint. */
interface Reply {
  body: unknown;
  status?: number;
}

/** What the fetch stub saw, in call order. */
interface Call {
  url: string;
  method: string;
  body?: string;
}

/** ComfyUI's object_info for the two nodes the video graph needs. */
const OBJECT_INFO: Record<string, unknown> = {
  '/object_info/CheckpointLoaderSimple': {
    CheckpointLoaderSimple: {
      input: { required: { ckpt_name: [['sd15.safetensors']] } },
    },
  },
  '/object_info/ADE_AnimateDiffLoaderGen1': {
    ADE_AnimateDiffLoaderGen1: {
      input: { required: { model_name: [['mm_sd_v15_v2.ckpt']] } },
    },
  },
};

/** A finished queue entry: VideoHelperSuite reports MP4s under `gifs`. */
const HISTORY = {
  abc123: {
    outputs: {
      '8': {
        gifs: [
          {
            filename: 'prism_00001.mp4',
            subfolder: '',
            type: 'output',
            format: 'video/h264-mp4',
          },
        ],
      },
    },
  },
};

/** Install the fetch stub and return the recorded calls. */
function stubFetch(replies: Record<string, Reply>): Call[] {
  const calls: Call[] = [];
  const global_ = globalThis as { fetch: unknown };
  global_.fetch = async (input: unknown, init?: RequestInit) => {
    const url = String(input);
    calls.push({
      url,
      method: init?.method ?? 'GET',
      body: typeof init?.body === 'string' ? init.body : undefined,
    });
    const reply = replies[url];
    if (!reply) {
      throw new Error(`unexpected fetch: ${url}`);
    }
    const status = reply.status ?? 200;
    return {
      ok: status >= 200 && status < 300,
      status,
      async text() {
        return typeof reply.body === 'string'
          ? reply.body
          : JSON.stringify(reply.body);
      },
      async blob() {
        return new Blob([typeof reply.body === 'string' ? reply.body : 'mp4'], {
          type: 'video/mp4',
        });
      },
    };
  };
  return calls;
}

/** The replies a working install gives, keyed by request URL. */
function workingInstall(): Record<string, Reply> {
  return {
    ...objectInfoReplies(),
    'http://127.0.0.1:8188/prompt': { body: { prompt_id: 'abc123' } },
    'http://127.0.0.1:8188/history/abc123': { body: HISTORY },
    'http://127.0.0.1:8188/view?filename=prism_00001.mp4&subfolder=&type=output':
      { body: 'clip-bytes' },
  };
}

/** The install's `/object_info/<node>` answers, keyed by request URL. */
function objectInfoReplies(): Record<string, Reply> {
  return Object.fromEntries(
    Object.entries(OBJECT_INFO).map(([path, body]) => [
      `http://127.0.0.1:8188${path}`,
      { body },
    ]),
  );
}

/** The workflow graph the service queued, parsed out of the POST body. */
function queuedWorkflow(
  calls: Call[],
): Record<string, { class_type: string; inputs: Record<string, unknown> }> {
  const submit = calls.find((call) => call.url.endsWith('/prompt'));
  if (!submit?.body) {
    throw new Error('no workflow was queued');
  }
  return (
    JSON.parse(submit.body) as {
      prompt: Record<
        string,
        { class_type: string; inputs: Record<string, unknown> }
      >;
    }
  ).prompt;
}

const videoRequest: VideoGenRequest = {
  prompt: 'a cat on a skateboard',
  duration: 4,
  aspectRatio: '16:9',
};

describe('ComfyUIVideoGenService', () => {
  const originalFetch = (globalThis as { fetch: unknown }).fetch;

  afterEach(() => {
    (globalThis as { fetch: unknown }).fetch = originalFetch;
  });

  it('queues an AnimateDiff graph and returns the encoded clip', async () => {
    const calls = stubFetch(workingInstall());
    const service = new ComfyUIVideoGenService({
      provider: 'comfyui',
      apiKey: '',
    });

    const result = await service.generate(videoRequest);

    expect(result.ok).toBe(true);
    if (!result.ok) {
      return;
    }
    expect(result.value.videoUrl).toContain('/view?filename=prism_00001.mp4');
    expect(result.value.format).toBe('mp4');
    expect(result.value.duration).toBe(4);
    expect(result.value.video.size).toBeGreaterThan(0);

    const workflow = queuedWorkflow(calls);
    // VideoHelperSuite writes the H.264 MP4 the panel plays.
    expect(workflow['8'].class_type).toBe('VHS_VideoCombine');
    expect(workflow['8'].inputs.format).toBe('video/h264-mp4');
    expect(workflow['8'].inputs.frame_rate).toBe(8);
    // The motion module is loaded over the resolved checkpoint.
    expect(workflow['4'].class_type).toBe('ADE_AnimateDiffLoaderGen1');
    expect(workflow['4'].inputs.model_name).toBe('mm_sd_v15_v2.ckpt');
    expect(workflow['1'].inputs.ckpt_name).toBe('sd15.safetensors');
    // The requested duration drives the frame batch.
    expect(workflow['5'].inputs.batch_size).toBe(32);
  });

  it('needs no api key and defaults to the local address', async () => {
    const calls = stubFetch(workingInstall());
    const service = new ComfyUIVideoGenService({
      provider: 'comfyui',
      apiKey: '',
    });

    await service.generate(videoRequest);

    expect(calls[0].url).toBe(
      'http://127.0.0.1:8188/object_info/CheckpointLoaderSimple',
    );
  });

  it('uses the address the host configured', async () => {
    // Re-key the replies onto the configured host, trailing slash and all.
    const replies = workingInstall();
    for (const key of Object.keys(replies)) {
      replies[key.replace('127.0.0.1:8188', 'gpu-box:8188')] = replies[key];
      delete replies[key];
    }
    const calls = stubFetch(replies);
    const service = new ComfyUIVideoGenService({
      provider: 'comfyui',
      apiKey: '',
      apiUrl: 'http://gpu-box:8188/',
    });

    const result = await service.generate(videoRequest);

    expect(result.ok).toBe(true);
    expect(calls[0].url).toBe(
      'http://gpu-box:8188/object_info/CheckpointLoaderSimple',
    );
    expect(
      calls.some((call) => call.url === 'http://gpu-box:8188/prompt'),
    ).toBe(true);
  });

  it('names the motion module the user picked', async () => {
    const calls = stubFetch({
      ...workingInstall(),
      'http://127.0.0.1:8188/object_info/ADE_AnimateDiffLoaderGen1': {
        body: {
          ADE_AnimateDiffLoaderGen1: {
            input: {
              required: {
                model_name: [['mm_sd_v15_v2.ckpt', 'mm_sd_v14.ckpt']],
              },
            },
          },
        },
      },
    });
    const service = new ComfyUIVideoGenService({
      provider: 'comfyui',
      apiKey: '',
      model: 'mm_sd_v14.ckpt',
    });

    await service.generate(videoRequest);

    expect(queuedWorkflow(calls)['4'].inputs.model_name).toBe('mm_sd_v14.ckpt');
  });

  it('refuses a source image: the local graph is text-to-video', async () => {
    const calls = stubFetch(workingInstall());
    const service = new ComfyUIVideoGenService({
      provider: 'comfyui',
      apiKey: '',
    });

    const result = await service.generate({
      ...videoRequest,
      image: 'https://example.com/frame.png',
    });

    expect(result.ok).toBe(false);
    if (!result.ok) {
      expect(result.error).toContain('text-to-video');
    }
    expect(calls).toHaveLength(0);
  });

  it('reports an install without the AnimateDiff node pack', async () => {
    stubFetch({
      ...objectInfoReplies(),
      'http://127.0.0.1:8188/object_info/ADE_AnimateDiffLoaderGen1': {
        body: { ADE_AnimateDiffLoaderGen1: { input: { required: {} } } },
      },
    });
    const service = new ComfyUIVideoGenService({
      provider: 'comfyui',
      apiKey: '',
    });

    const result = await service.generate(videoRequest);

    expect(result.ok).toBe(false);
    if (!result.ok) {
      expect(result.error).toContain('ADE_AnimateDiffLoaderGen1');
    }
  });

  it('reports a queue the install refused', async () => {
    stubFetch({
      ...objectInfoReplies(),
      'http://127.0.0.1:8188/prompt': {
        body: { error: 'checkpoint not found' },
        status: 400,
      },
    });
    const service = new ComfyUIVideoGenService({
      provider: 'comfyui',
      apiKey: '',
    });

    const result = await service.generate(videoRequest);

    expect(result.ok).toBe(false);
    if (!result.ok) {
      expect(result.error).toContain('HTTP 400');
      expect(result.error).toContain('checkpoint not found');
    }
  });
});
