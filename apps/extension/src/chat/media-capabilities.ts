import type {
  AIConfig,
  InpaintRequest,
  InpaintResult,
  ModelGenRequest,
  ModelGenResult,
  VideoGenRequest,
  VideoGenResult,
} from '@prism/shared-types';
import {
  DEFAULT_IMAGE_GENERATION_MODEL,
  IMAGE_MODEL_OPTIONS,
  ImageGenerationService,
  normalizeImageGenerationModel,
} from '@prism/image-gen';

/**
 * The image-generation model list.
 *
 * `huggingface.co` serves every text-to-image model it hosts through one
 * public listing endpoint, with no key and no auth, so the panel can show
 * the real catalogue instead of a hard-coded default. Model ids are the
 * `model` field of each entry — the same value `ImageGenerationService`
 * sends to `textToImage`, so what the user picks is what is called.
 *
 * The endpoint is paged and capped by `limit`; the first page is ordered by
 * downloads, which puts the popular models first. A fetch that fails (no
 * network, rate limited) leaves the caller to fall back to the cached list,
 * so the panel keeps working offline.
 */

/** The models a fresh install starts from, before the first fetch. */
const DEFAULT_IMAGE_MODELS: readonly string[] = IMAGE_MODEL_OPTIONS.map(
  (model) => model.id,
);

/** The HF models endpoint that lists text-to-image models. */
const HF_MODELS_ENDPOINT =
  'https://huggingface.co/api/models?pipeline_tag=text-to-image';

/** Fetch the text-to-image models Hugging Face currently serves. */
export async function fetchImageGenModels(limit = 100): Promise<string[]> {
  const response = await fetch(`${HF_MODELS_ENDPOINT}&limit=${limit}`, {
    headers: { Accept: 'application/json' },
  });
  if (!response.ok) {
    throw new Error(`huggingface models list failed: HTTP ${response.status}`);
  }
  const body = (await response.json()) as Array<{ id?: string }>;
  const listed = body
    .map((entry) => entry.id ?? '')
    .filter((id) => id.length > 0);
  // The public catalogue carries models the inference providers do not
  // serve; those are the ones that fail with "No Inference Provider
  // available". Only the offered catalogue is shown and sent.
  const offered = new Set(DEFAULT_IMAGE_MODELS);
  const models = listed.filter((id) => offered.has(id));
  if (models.length === 0) {
    throw new Error('huggingface returned no supported text-to-image models');
  }
  return models;
}

/** The models to offer when nothing is fetched or cached. */
export function defaultImageGenModels(): string[] {
  return [...DEFAULT_IMAGE_MODELS];
}

/**
 * Models the user typed in themselves, per capability.
 *
 * A Hugging Face Space the operator just published — or any id the
 * listing endpoint does not carry yet — has to be reachable without
 * waiting for the catalogue to catch up, so the panel keeps its own list
 * rather than only what the fetch returns.
 *
 * Stored under `mediaCustomModels` as a capability-to-ids map. Entries the
 * user removed are dropped from storage, not marked, so a stale id cannot
 * outlive its deletion.
 */
const CUSTOM_MEDIA_MODELS_KEY = 'mediaCustomModels';

/** Every capability, so the map can be iterated without a TDZ hazard. */
const ALL_CAPABILITIES: readonly MediaCapability[] = [
  'image-gen',
  'inpaint',
  'video-gen',
  'model-gen',
];

/**
 * Read the whole custom-model map, validated.
 *
 * Storage is untrusted input — a user can edit it, and an older build may
 * have written a different shape — so the value is checked once here and
 * every caller reads a typed result. A malformed entry is dropped rather
 * than thrown, because a bad id must not take the panel down.
 */
async function readCustomMediaModelMap(): Promise<
  Record<MediaCapability, string[]>
> {
  const stored = await chrome.storage.local.get(CUSTOM_MEDIA_MODELS_KEY);
  const raw: unknown = stored?.[CUSTOM_MEDIA_MODELS_KEY];
  const result = {} as Record<MediaCapability, string[]>;
  for (const capability of ALL_CAPABILITIES) {
    result[capability] = [];
  }
  if (!raw || typeof raw !== 'object') {
    return result;
  }
  const map = raw as Record<string, unknown>;
  for (const capability of ALL_CAPABILITIES) {
    const ids = map[capability];
    if (Array.isArray(ids)) {
      result[capability] = ids.filter(
        (id): id is string => typeof id === 'string',
      );
    }
  }
  return result;
}

/** Read the custom model ids for one capability. */
export async function loadCustomMediaModels(
  capability: MediaCapability,
): Promise<string[]> {
  const map = await readCustomMediaModelMap();
  return map[capability];
}

/**
 * Add a model id to a capability's custom list.
 *
 * An id already present is ignored, so re-adding cannot produce a
 * duplicate `<option>`.
 */
export async function addCustomMediaModel(
  capability: MediaCapability,
  model: string,
): Promise<void> {
  const id = model.trim();
  if (!id) {
    return;
  }
  const map = await readCustomMediaModelMap();
  if (map[capability].includes(id)) {
    return;
  }
  await chrome.storage.local.set({
    [CUSTOM_MEDIA_MODELS_KEY]: {
      ...map,
      [capability]: [...map[capability], id],
    },
  });
}

/** Remove a model id a user previously added. */
export async function removeCustomMediaModel(
  capability: MediaCapability,
  model: string,
): Promise<void> {
  const map = await readCustomMediaModelMap();
  await chrome.storage.local.set({
    [CUSTOM_MEDIA_MODELS_KEY]: {
      ...map,
      [capability]: map[capability].filter((id) => id !== model),
    },
  });
}

/**
 * Merge the custom ids into a fetched catalogue.
 *
 * Custom ids come first: a model the user added is one they intend to use,
 * and burying it under 100 fetched entries defeats the point.
 */
export function mergeMediaModels(
  fetched: readonly string[],
  custom: readonly string[],
): string[] {
  const merged = [...custom];
  for (const id of fetched) {
    if (!merged.includes(id)) {
      merged.push(id);
    }
  }
  return merged;
}

/**
 * Media capabilities in the extension.
 *
 * The extension talks to four different media backends:
 *
 * - image generation goes through `ImageGenerationService` (Hugging Face),
 *   which predates the capability factory and has no `UnifiedAIClient`
 *   method of its own;
 * - inpainting, video generation and 3D model generation go through
 *   `UnifiedAIClient`, which routes them to the capability service
 *   registered for the chosen provider.
 *
 * This module owns the provider lists, the persisted per-capability
 * settings, and the request shapes. It has no UI.
 */

/** A capability the user can pick in the media panel. */
export type MediaCapability =
  'image-gen' | 'inpaint' | 'video-gen' | 'model-gen';

/** The label shown for each capability. */
export const MEDIA_CAPABILITY_LABELS: Record<MediaCapability, string> = {
  'image-gen': 'Image',
  inpaint: 'Inpaint',
  'video-gen': 'Video',
  'model-gen': '3D model',
};

/**
 * The providers each capability supports.
 *
 * Image generation is Hugging Face only, so it is listed here rather than
 * read from the factory (which has no image-gen providers registered).
 */
export const MEDIA_CAPABILITY_PROVIDERS: Record<MediaCapability, string[]> = {
  'image-gen': ['huggingface'],
  inpaint: ['stability', 'huggingface', 'fireworks'],
  'video-gen': ['runway', 'kling', 'luma', 'comfyui', 'sidecar'],
  'model-gen': ['meshy', 'tripo'],
};

/** The capability that owns a provider, or undefined when unknown. */
export function capabilityForProvider(
  provider: string,
): MediaCapability | undefined {
  return (Object.keys(MEDIA_CAPABILITY_PROVIDERS) as MediaCapability[]).find(
    (capability) => MEDIA_CAPABILITY_PROVIDERS[capability].includes(provider),
  );
}

/** The providers of a capability. */
export function providersForCapability(capability: MediaCapability): string[] {
  return MEDIA_CAPABILITY_PROVIDERS[capability] ?? [];
}

/** The persisted settings of one capability. */
export interface MediaCapabilitySettings {
  /** Which provider serves this capability. */
  provider: string;
  /** The provider's API key. */
  apiKey: string;
  /** The model id, when the provider selects one by name. */
  model: string;
  /**
   * The provider's base URL, when the user set one.
   *
   * A local backend — ComfyUI for video — often sits on another host or
   * port than its default, so the capability owns the address instead of
   * inheriting the chat provider's URL. Empty means "the provider's own
   * default", never the chat config's.
   */
  baseUrl?: string;
}

/** The persisted settings of every capability. */
export type MediaSettings = Record<MediaCapability, MediaCapabilitySettings>;

/** The storage key holding the media settings. */
export const MEDIA_SETTINGS_STORAGE_KEY = 'mediaCapabilities';

/** The settings a fresh install starts from. */
export function defaultMediaSettings(): MediaSettings {
  return {
    'image-gen': {
      provider: 'huggingface',
      apiKey: '',
      model: DEFAULT_IMAGE_GENERATION_MODEL,
    },
    inpaint: { provider: 'stability', apiKey: '', model: '', baseUrl: '' },
    'video-gen': { provider: 'runway', apiKey: '', model: '', baseUrl: '' },
    'model-gen': { provider: 'meshy', apiKey: '', model: '', baseUrl: '' },
  };
}

/**
 * Merge stored settings over the defaults.
 *
 * Unknown capabilities and providers fall back to the default, so a
 * stale or hand-edited storage entry cannot leave the panel pointing at
 * a provider that does not exist.
 */
export function normalizeMediaSettings(stored: unknown): MediaSettings {
  const defaults = defaultMediaSettings();
  if (!stored || typeof stored !== 'object') {
    return defaults;
  }
  const raw = stored as Partial<Record<MediaCapability, unknown>>;
  const result = { ...defaults };
  for (const capability of Object.keys(defaults) as MediaCapability[]) {
    const value = raw[capability];
    if (!value || typeof value !== 'object') {
      continue;
    }
    const entry = value as Partial<MediaCapabilitySettings>;
    const providers = providersForCapability(capability);
    const provider =
      typeof entry.provider === 'string' && providers.includes(entry.provider)
        ? entry.provider
        : defaults[capability].provider;
    result[capability] = {
      provider,
      apiKey:
        typeof entry.apiKey === 'string'
          ? entry.apiKey
          : defaults[capability].apiKey,
      model:
        typeof entry.model === 'string'
          ? entry.model
          : defaults[capability].model,
      baseUrl:
        typeof entry.baseUrl === 'string'
          ? entry.baseUrl
          : (defaults[capability].baseUrl ?? ''),
    };
  }
  return result;
}

/**
 * The API key for a media provider.
 *
 * A key stored for the media provider itself wins. Otherwise the
 * capability's own key is used, so one key in the settings screen works
 * for chat and media alike.
 */
export function mediaApiKey(
  settings: MediaCapabilitySettings,
  aiConfig?: AIConfig,
): string {
  const providerKeys = aiConfig?.providerKeys as
    Record<string, string | undefined> | undefined;
  const providerKey = providerKeys?.[settings.provider];
  if (providerKey?.trim()) {
    return providerKey.trim();
  }
  if (aiConfig?.provider === settings.provider && aiConfig.apiKey?.trim()) {
    return aiConfig.apiKey.trim();
  }
  return settings.apiKey.trim();
}

/** What a media request produced. */
export type MediaResult =
  | { kind: 'image'; url: string; blob?: Blob }
  | { kind: 'video'; url: string; blob?: Blob }
  | { kind: 'model'; url: string; blob?: Blob };

/** What the panel says when the video sidecar is not running. */
export const SIDECAR_NOT_RUNNING =
  'The video sidecar is not running. Start it with `prism sidecar`, or set its address in Settings.';

/**
 * Whether a failed capability call is a connection refusal.
 *
 * A local backend that is not listening surfaces as a fetch failure, which
 * a user reads as "the provider is broken" rather than "nothing is there".
 * The two are distinguished here so the panel can name the fix.
 */
function isConnectionRefused(response: {
  success: boolean;
  error?: string;
}): boolean {
  const error = (response.error ?? '').toLowerCase();
  return (
    error.includes('connection refused') ||
    error.includes('econnrefused') ||
    error.includes('failed to fetch') ||
    error.includes('networkerror') ||
    // A refusal reaches the extension as an empty body with a transport
    // error, not an HTTP status.
    error.includes('load failed')
  );
}

/** The error thrown when a media request fails. */
export class MediaCapabilityError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'MediaCapabilityError';
  }
}

/** Generate an image from a prompt. */
export async function generateImage(
  prompt: string,
  settings: MediaCapabilitySettings,
  aiConfig?: AIConfig,
): Promise<MediaResult> {
  const trimmed = prompt.trim();
  if (!trimmed) {
    throw new MediaCapabilityError('Enter a prompt first.');
  }
  const apiKey = mediaApiKey(settings, aiConfig);
  if (!apiKey) {
    throw new MediaCapabilityError(
      'An API key is required for image generation.',
    );
  }
  // The chosen model is the one sent. `settings.model` is required by the
  // settings shape and the panel's loader fills it from the catalogue, so
  // an empty value here means a caller built settings by hand rather than
  // the user not picking — the default is that safety net, not a
  // substitute for the list the panel shows.
  const service = new ImageGenerationService({
    model: normalizeImageGenerationModel(settings.model),
    apiKey,
  });
  const result = await service.generateImage(trimmed);
  return { kind: 'image', url: result.imageUrl, blob: result.imageBlob };
}

/** The request for an inpainting call. */
export function buildInpaintRequest(params: {
  image: string;
  mask: string;
  prompt: string;
  negativePrompt?: string;
  seed?: number;
}): InpaintRequest {
  const request: InpaintRequest = {
    image: params.image,
    mask: params.mask,
    prompt: params.prompt.trim(),
  };
  if (params.negativePrompt?.trim()) {
    request.negativePrompt = params.negativePrompt.trim();
  }
  if (params.seed !== undefined && Number.isFinite(params.seed)) {
    request.seed = params.seed;
  }
  return request;
}

/** The request for a video generation call. */
export function buildVideoRequest(params: {
  prompt: string;
  image?: string;
  duration?: number;
  aspectRatio?: '16:9' | '9:16' | '1:1';
  model?: string;
  seed?: number;
}): VideoGenRequest {
  const request: VideoGenRequest = { prompt: params.prompt.trim() };
  if (params.image?.trim()) {
    request.image = params.image.trim();
  }
  if (params.duration !== undefined && params.duration > 0) {
    request.duration = params.duration;
  }
  if (params.aspectRatio) {
    request.aspectRatio = params.aspectRatio;
  }
  if (params.model?.trim()) {
    request.model = params.model.trim();
  }
  if (params.seed !== undefined && Number.isFinite(params.seed)) {
    request.seed = params.seed;
  }
  return request;
}

/** The request for a 3D model generation call. */
export function buildModelRequest(params: {
  prompt: string;
  image?: string;
  format?: 'glb' | 'obj' | 'stl' | 'usdz' | 'gltf';
  seed?: number;
}): ModelGenRequest {
  const request: ModelGenRequest = { prompt: params.prompt.trim() };
  if (params.image?.trim()) {
    request.image = params.image.trim();
  }
  if (params.format) {
    request.format = params.format;
  }
  if (params.seed !== undefined && Number.isFinite(params.seed)) {
    request.seed = params.seed;
  }
  return request;
}

/** The client surface the capability calls need. */
export interface MediaCapabilityClient {
  setCapabilityProvider(
    capability: string,
    provider: string,
    config?: { apiKey?: string; model?: string; apiUrl?: string },
  ): void;
  inpaint(request: InpaintRequest): Promise<MediaApiResponse<InpaintResult>>;
  modelGen(request: ModelGenRequest): Promise<MediaApiResponse<ModelGenResult>>;
  videoGen(request: VideoGenRequest): Promise<MediaApiResponse<VideoGenResult>>;
}

/** The response shape the capability calls return. */
export interface MediaApiResponse<T> {
  success: boolean;
  data?: T;
  error?: string;
}

/**
 * Run an inpainting request against the client.
 *
 * The provider is registered on the client first, so the call reaches
 * the service the user picked rather than the chat provider.
 */
export async function inpaint(
  client: MediaCapabilityClient,
  settings: MediaCapabilitySettings,
  params: {
    image: string;
    mask: string;
    prompt: string;
    negativePrompt?: string;
    seed?: number;
  },
  aiConfig?: AIConfig,
): Promise<MediaResult> {
  if (!params.image.trim() || !params.mask.trim()) {
    throw new MediaCapabilityError(
      'Inpainting needs a source image and a mask.',
    );
  }
  client.setCapabilityProvider('inpaint', settings.provider, {
    apiKey: mediaApiKey(settings, aiConfig),
    model: settings.model || undefined,
  });
  const response = await client.inpaint(buildInpaintRequest(params));
  if (!response.success || !response.data) {
    throw new MediaCapabilityError(response.error || 'Inpainting failed.');
  }
  const url = response.data.imageUrl;
  if (!url) {
    throw new MediaCapabilityError('provider returned no media URL');
  }
  return { kind: 'image', url, blob: response.data.image };
}

/**
 * Run a video generation request against the client.
 */
export async function generateVideo(
  client: MediaCapabilityClient,
  settings: MediaCapabilitySettings,
  params: {
    prompt: string;
    image?: string;
    duration?: number;
    aspectRatio?: '16:9' | '9:16' | '1:1';
    seed?: number;
  },
  aiConfig?: AIConfig,
): Promise<MediaResult> {
  if (!params.prompt.trim() && !params.image?.trim()) {
    throw new MediaCapabilityError('Enter a prompt first.');
  }
  client.setCapabilityProvider('video-gen', settings.provider, {
    apiKey: mediaApiKey(settings, aiConfig),
    model: settings.model || undefined,
    // The capability's own address, never the chat provider's: a local
    // backend listens on the user's machine, and a chat URL pointed at
    // it would silence the render. Empty keeps the provider's default.
    apiUrl: settings.baseUrl?.trim() || '',
  });
  const response = await client.videoGen(buildVideoRequest(params));
  if (!response.success || !response.data) {
    // The sidecar is a subprocess Prism owns, so a transport failure means
    // it is not running — a different failure from a provider being down,
    // and one the user can fix. A bare fetch error would name neither.
    if (settings.provider === 'sidecar' && isConnectionRefused(response)) {
      throw new MediaCapabilityError(SIDECAR_NOT_RUNNING);
    }
    throw new MediaCapabilityError(
      response.error || 'Video generation failed.',
    );
  }
  const url = response.data.videoUrl;
  if (!url) {
    throw new MediaCapabilityError('provider returned no media URL');
  }
  return { kind: 'video', url, blob: response.data.video };
}

/**
 * Run a 3D model generation request against the client.
 */
export async function generateModel(
  client: MediaCapabilityClient,
  settings: MediaCapabilitySettings,
  params: {
    prompt: string;
    image?: string;
    format?: 'glb' | 'obj' | 'stl' | 'usdz' | 'gltf';
    seed?: number;
  },
  aiConfig?: AIConfig,
): Promise<MediaResult> {
  if (!params.prompt.trim() && !params.image?.trim()) {
    throw new MediaCapabilityError('Enter a prompt first.');
  }
  client.setCapabilityProvider('model-gen', settings.provider, {
    apiKey: mediaApiKey(settings, aiConfig),
    model: settings.model || undefined,
  });
  const response = await client.modelGen(buildModelRequest(params));
  if (!response.success || !response.data) {
    throw new MediaCapabilityError(
      response.error || 'Model generation failed.',
    );
  }
  const url = response.data.modelUrl;
  if (!url) {
    throw new MediaCapabilityError('provider returned no media URL');
  }
  return { kind: 'model', url, blob: response.data.model };
}

/** Load the media settings from extension storage. */
export async function loadMediaSettings(): Promise<MediaSettings> {
  const stored = await chrome.storage.local.get(MEDIA_SETTINGS_STORAGE_KEY);
  return normalizeMediaSettings(stored[MEDIA_SETTINGS_STORAGE_KEY]);
}

/** Save the media settings to extension storage. */
export async function saveMediaSettings(
  settings: MediaSettings,
): Promise<void> {
  await chrome.storage.local.set({
    [MEDIA_SETTINGS_STORAGE_KEY]: settings,
  });
}
