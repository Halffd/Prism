import type { AIConfig } from '@prism/shared-types';
import {
  addCustomMediaModel,
  buildInpaintRequest,
  buildModelRequest,
  buildVideoRequest,
  capabilityForProvider,
  defaultImageGenModels,
  defaultMediaSettings,
  fetchImageGenModels,
  generateModel,
  generateVideo,
  inpaint,
  loadCustomMediaModels,
  mediaApiKey,
  mergeMediaModels,
  removeCustomMediaModel,
  MEDIA_CAPABILITY_PROVIDERS,
  normalizeMediaSettings,
  providersForCapability,
  type MediaCapabilityClient,
  type MediaCapabilitySettings,
} from '../chat/media-capabilities';

/**
 * The media panel must reach the provider the user picked, with that
 * provider's key — not the chat provider's.
 *
 * These tests drive the module against a recording client, so they
 * observe the provider registration and the request that is made.
 */
describe('Media capabilities', () => {
  /** A client that records what it was asked to do. */
  function recordingClient(
    response: unknown = {
      success: true,
      data: { imageUrl: 'https://img.test/a.png' },
    },
  ) {
    const calls = {
      setCapabilityProvider: [] as Array<{
        capability: string;
        provider: string;
        config?: { apiKey?: string; model?: string };
      }>,
      inpaint: [] as unknown[],
      modelGen: [] as unknown[],
      videoGen: [] as unknown[],
    };
    const client: MediaCapabilityClient = {
      setCapabilityProvider(capability, provider, config) {
        calls.setCapabilityProvider.push({ capability, provider, config });
      },
      async inpaint(request) {
        calls.inpaint.push(request);
        return response as never;
      },
      async modelGen(request) {
        calls.modelGen.push(request);
        return response as never;
      },
      async videoGen(request) {
        calls.videoGen.push(request);
        return response as never;
      },
    };
    return { client, calls };
  }

  const stability: MediaCapabilitySettings = {
    provider: 'stability',
    apiKey: 'sk-stability',
    model: 'sd3',
  };

  it('knows which capability a provider serves', () => {
    expect(capabilityForProvider('stability')).toBe('inpaint');
    expect(capabilityForProvider('runway')).toBe('video-gen');
    expect(capabilityForProvider('comfyui')).toBe('video-gen');
    expect(capabilityForProvider('meshy')).toBe('model-gen');
    expect(capabilityForProvider('openai')).toBeUndefined();
  });

  it('offers a provider list per capability', () => {
    expect(providersForCapability('inpaint')).toContain('stability');
    expect(providersForCapability('video-gen')).toEqual(
      expect.arrayContaining(['runway', 'kling', 'luma', 'comfyui']),
    );
    expect(providersForCapability('model-gen')).toEqual(
      expect.arrayContaining(['meshy', 'tripo']),
    );
  });

  it('every capability has at least one provider', () => {
    for (const providers of Object.values(MEDIA_CAPABILITY_PROVIDERS)) {
      expect(providers.length).toBeGreaterThan(0);
    }
  });

  it('falls back to the defaults when nothing is stored', () => {
    const settings = normalizeMediaSettings(undefined);
    expect(settings['image-gen'].provider).toBe('huggingface');
    expect(settings.inpaint.provider).toBe('stability');
  });

  it('keeps a stored provider that the capability supports', () => {
    const settings = normalizeMediaSettings({
      inpaint: { provider: 'fireworks', apiKey: 'k', model: 'm' },
    });
    expect(settings.inpaint.provider).toBe('fireworks');
    expect(settings.inpaint.apiKey).toBe('k');
  });

  it('replaces a stored provider the capability does not support', () => {
    const settings = normalizeMediaSettings({
      inpaint: { provider: 'runway', apiKey: 'k', model: 'm' },
    });
    expect(settings.inpaint.provider).toBe(
      defaultMediaSettings().inpaint.provider,
    );
  });

  it('prefers a key stored for the media provider itself', () => {
    const aiConfig = {
      provider: 'openai',
      apiKey: 'chat-key',
      providerKeys: { openai: 'chat-key', stability: 'media-key' },
    } as AIConfig;
    expect(mediaApiKey(stability, aiConfig)).toBe('media-key');
  });

  it('falls back to the capability key when no provider key matches', () => {
    const aiConfig = {
      provider: 'openai',
      apiKey: 'chat-key',
      providerKeys: { openai: 'chat-key' },
    } as AIConfig;
    expect(mediaApiKey(stability, aiConfig)).toBe('sk-stability');
  });

  it('registers the chosen provider before an inpainting call', async () => {
    const { client, calls } = recordingClient({
      success: true,
      data: { imageUrl: 'https://img.test/out.png', image: new Blob() },
    });

    await inpaint(client, stability, {
      image: 'data:image/png;base64,AAA',
      mask: 'data:image/png;base64,BBB',
      prompt: '  make it blue  ',
    });

    expect(calls.setCapabilityProvider[0]).toEqual({
      capability: 'inpaint',
      provider: 'stability',
      config: { apiKey: 'sk-stability', model: 'sd3' },
    });
    expect(calls.inpaint[0]).toMatchObject({
      prompt: 'make it blue',
      image: 'data:image/png;base64,AAA',
      mask: 'data:image/png;base64,BBB',
    });
  });

  it('refuses to inpaint without a source image or mask', async () => {
    const { client, calls } = recordingClient();
    await expect(
      inpaint(client, stability, {
        image: '',
        mask: 'data:image/png;base64,BBB',
        prompt: 'x',
      }),
    ).rejects.toThrow(/source image and a mask/);
    expect(calls.inpaint).toHaveLength(0);
  });

  it('reports the provider error when an inpainting call fails', async () => {
    const { client } = recordingClient({ success: false, error: 'no credit' });
    await expect(
      inpaint(client, stability, {
        image: 'a',
        mask: 'b',
        prompt: 'x',
      }),
    ).rejects.toThrow('no credit');
  });

  it('registers the chosen provider before a video call', async () => {
    const { client, calls } = recordingClient({
      success: true,
      data: {
        videoUrl: 'https://video.test/out.mp4',
        video: new Blob(),
        duration: 5,
        format: 'mp4',
      },
    });

    await generateVideo(
      client,
      { ...stability, provider: 'runway' },
      {
        prompt: 'a wave',
        duration: 5,
        aspectRatio: '16:9',
      },
    );

    expect(calls.setCapabilityProvider[0].capability).toBe('video-gen');
    expect(calls.setCapabilityProvider[0].provider).toBe('runway');
    expect(calls.videoGen[0]).toMatchObject({
      prompt: 'a wave',
      duration: 5,
      aspectRatio: '16:9',
    });
  });

  it('routes video generation to a local backend without a key', async () => {
    const { client, calls } = recordingClient({
      success: true,
      data: {
        videoUrl: 'blob:local-clip',
        video: new Blob(),
        duration: 4,
        format: 'mp4',
      },
    });

    const produced = await generateVideo(
      client,
      { provider: 'comfyui', apiKey: '', model: 'mm_sd_v15_v2.ckpt' },
      { prompt: 'a wave', duration: 4, aspectRatio: '16:9' },
    );

    expect(calls.setCapabilityProvider[0].provider).toBe('comfyui');
    expect(calls.setCapabilityProvider[0].config).toMatchObject({
      apiKey: '',
      model: 'mm_sd_v15_v2.ckpt',
      // Empty means the provider's own local default, never the chat
      // config's address.
      apiUrl: '',
    });
    expect(produced).toEqual({
      kind: 'video',
      url: 'blob:local-clip',
      blob: expect.any(Blob),
    });
  });

  it('registers the chosen provider before a model call', async () => {
    const { client, calls } = recordingClient({
      success: true,
      data: {
        modelUrl: 'https://model.test/out.glb',
        model: new Blob(),
        format: 'glb',
      },
    });

    await generateModel(
      client,
      { ...stability, provider: 'meshy' },
      {
        prompt: 'a chair',
        format: 'glb',
      },
    );

    expect(calls.setCapabilityProvider[0].capability).toBe('model-gen');
    expect(calls.setCapabilityProvider[0].provider).toBe('meshy');
    expect(calls.modelGen[0]).toMatchObject({
      prompt: 'a chair',
      format: 'glb',
    });
  });

  it('leaves optional fields out of a video request when unset', () => {
    const request = buildVideoRequest({ prompt: 'a wave' });
    expect(request).toEqual({ prompt: 'a wave' });
    expect('duration' in request).toBe(false);
    expect('image' in request).toBe(false);
  });

  it('sends the local backend address the user typed', async () => {
    const { client, calls } = recordingClient({
      success: true,
      data: {
        videoUrl: 'blob:local-clip',
        video: new Blob(),
        duration: 4,
        format: 'mp4',
      },
    });

    await generateVideo(
      client,
      {
        provider: 'comfyui',
        apiKey: '',
        model: '',
        baseUrl: ' http://gpu-box:8188/ ',
      },
      { prompt: 'a wave', duration: 4 },
    );

    expect(calls.setCapabilityProvider[0].config).toMatchObject({
      apiUrl: 'http://gpu-box:8188/',
    });
  });

  it('keeps a stored base URL across a reload', () => {
    const settings = normalizeMediaSettings({
      'video-gen': {
        provider: 'comfyui',
        apiKey: '',
        model: '',
        baseUrl: 'http://127.0.0.1:8188',
      },
    });
    expect(settings['video-gen'].baseUrl).toBe('http://127.0.0.1:8188');
    expect(settings.inpaint.baseUrl).toBe('');
  });

  it('leaves optional fields out of a model request when unset', () => {
    const request = buildModelRequest({ prompt: 'a chair' });
    expect(request).toEqual({ prompt: 'a chair' });
    expect('format' in request).toBe(false);
  });

  it('keeps the negative prompt of an inpaint request when set', () => {
    const request = buildInpaintRequest({
      image: 'a',
      mask: 'b',
      prompt: 'x',
      negativePrompt: '  blurry  ',
    });
    expect(request.negativePrompt).toBe('blurry');
  });
});

/**
 * The image-generation model list.
 *
 * The panel must show models the user can actually pick, and let them add
 * one the public catalogue does not carry yet. These tests mock
 * `chrome.storage` (the unit-under-test never touches a real profile) and
 * `fetch`, so they assert on the merging and the request rather than on
 * the network.
 */
describe('Media model lists', () => {
  /** Swaps `chrome.storage.local` for an in-memory stand-in. */
  function stubStorage() {
    const data: Record<string, unknown> = {};
    // A named holder rather than an inline cast: the assignment goes
    // through a declared shape once, instead of asserting a shape at each
    // member access.
    const host = globalThis as { chrome?: unknown };
    host.chrome = {
      storage: {
        local: {
          get: (key: string) => Promise.resolve({ [key]: data[key] }),
          set: (patch: Record<string, unknown>) => {
            Object.assign(data, patch);
            return Promise.resolve();
          },
        },
      },
    };
    return data;
  }

  beforeEach(() => {
    jest.restoreAllMocks();
  });

  it('merges custom ids ahead of the fetched catalogue', () => {
    const merged = mergeMediaModels(
      ['catalog/b', 'catalog/c'],
      ['mine/space', 'catalog/b'],
    );
    // Custom first (they are what the user intends to use), no duplicates.
    expect(merged).toEqual(['mine/space', 'catalog/b', 'catalog/c']);
  });

  it('adds a custom model once and reads it back', async () => {
    stubStorage();
    await addCustomMediaModel('image-gen', 'my-org/my-space');
    await addCustomMediaModel('image-gen', 'my-org/my-space');

    expect(await loadCustomMediaModels('image-gen')).toEqual([
      'my-org/my-space',
    ]);
  });

  it('ignores an empty custom model id', async () => {
    stubStorage();
    await addCustomMediaModel('image-gen', '   ');
    expect(await loadCustomMediaModels('image-gen')).toEqual([]);
  });

  it('removes a custom model and keeps the rest', async () => {
    stubStorage();
    await addCustomMediaModel('image-gen', 'a/one');
    await addCustomMediaModel('image-gen', 'a/two');
    await removeCustomMediaModel('image-gen', 'a/one');

    expect(await loadCustomMediaModels('image-gen')).toEqual(['a/two']);
  });

  it('keeps custom models per capability', async () => {
    stubStorage();
    await addCustomMediaModel('image-gen', 'img/one');
    await addCustomMediaModel('video-gen', 'vid/one');

    expect(await loadCustomMediaModels('image-gen')).toEqual(['img/one']);
    expect(await loadCustomMediaModels('video-gen')).toEqual(['vid/one']);
  });

  it('fetches the text-to-image models Hugging Face serves', async () => {
    stubStorage();
    // jsdom provides no fetch, so it is installed for the duration. The
    // module reads the global at call time, so the stub is observed.
    const recorded: string[] = [];
    // A named holder keeps the shape assertion in one place.
    const host = globalThis as { fetch?: unknown };
    host.fetch = (input: unknown) => {
      recorded.push(String(input));
      return Promise.resolve({
        ok: true,
        status: 200,
        json: async () => [
          { id: 'stabilityai/stable-diffusion-3.5-large-turbo' },
          { id: 'owner/unsupported-no-provider' },
          { id: 'stabilityai/stable-diffusion-xl-base-1.0' },
          { id: '' }, // entries without a usable id are dropped
        ],
      });
    };

    const models = await fetchImageGenModels(50);
    expect(models).toEqual([
      'stabilityai/stable-diffusion-3.5-large-turbo',
      'stabilityai/stable-diffusion-xl-base-1.0',
    ]);
    // The pipeline tag is what makes this a text-to-image list.
    expect(recorded[0]).toContain('pipeline_tag=text-to-image');
    // The limit is forwarded so the caller can page.
    expect(recorded[0]).toContain('limit=50');
  });

  it('fails loudly when the models endpoint errors', async () => {
    stubStorage();
    const host = globalThis as { fetch?: unknown };
    host.fetch = () =>
      Promise.resolve({ ok: false, status: 503, json: async () => ({}) });

    await expect(fetchImageGenModels()).rejects.toThrow(/HTTP 503/);
  });

  it('offers a starter list before anything is fetched', () => {
    const defaults = defaultImageGenModels();
    // The model the request path still defaults to must be offered.
    expect(defaults).toContain('stabilityai/stable-diffusion-3.5-large-turbo');
    expect(defaults.length).toBeGreaterThan(0);
  });
});

describe('the sidecar video backend', () => {
  /** A client whose videoGen call answers the way it is told. */
  function videoClient(response: { success: boolean; error?: string }) {
    const calls: Array<Record<string, unknown>> = [];
    return {
      calls,
      client: {
        setCapabilityProvider(_capability: string, provider: string, cfg: unknown) {
          calls.push({ provider, cfg });
        },
        videoGen: async () => response,
      },
    };
  }

  it('names the sidecar as a video provider', () => {
    // Without this the panel never offers it, whatever the core supports.
    expect(providersForCapability('video-gen')).toContain('sidecar');
  });

  it('says the sidecar is not running when the connection is refused', async () => {
    const { client } = videoClient({ success: false, error: 'Failed to fetch' });
    await expect(
      generateVideo(
        client as never,
        { provider: 'sidecar', apiKey: '', model: '' },
        { prompt: 'a fox running' },
      ),
    ).rejects.toThrow(/sidecar is not running/i);
  });

  it('says the sidecar is not running on an ECONNREFUSED body', async () => {
    // A Rust-side refusal reaches the extension as the raw error string.
    const { client } = videoClient({ success: false, error: 'ECONNREFUSED 127.0.0.1:8190' });
    await expect(
      generateVideo(
        client as never,
        { provider: 'sidecar', apiKey: '', model: '' },
        { prompt: 'a fox running' },
      ),
    ).rejects.toThrow(/sidecar is not running/i);
  });

  it('does not blame the sidecar when another provider is refused', async () => {
    // The message is specific to a subprocess Prism owns; a remote provider
    // being down is the user's problem, phrased as such.
    const { client } = videoClient({ success: false, error: 'Failed to fetch' });
    await expect(
      generateVideo(
        client as never,
        { provider: 'runway', apiKey: '', model: '' },
        { prompt: 'a fox running' },
      ),
    ).rejects.toThrow(/Failed to fetch/);
    // The same refusal on a remote provider is the provider being down,
    // and the message must not claim Prism's own subprocess is missing.
    await expect(
      generateVideo(
        client as never,
        { provider: 'runway', apiKey: '', model: '' },
        { prompt: 'a fox running' },
      ),
    ).rejects.not.toThrow(/sidecar is not running/i);
  });

  it('passes the sidecar its own address, never the chat provider url', async () => {
    const { client, calls } = videoClient({
      success: true,
      data: { videoUrl: 'blob:video' },
    });
    await generateVideo(
      client as never,
      { provider: 'sidecar', apiKey: '', model: '', baseUrl: 'http://127.0.0.1:8190/' },
      { prompt: 'a fox running' },
    );
    expect(calls[0]).toEqual({
      provider: 'sidecar',
      cfg: expect.objectContaining({ apiUrl: 'http://127.0.0.1:8190/' }),
    });
  });
});
