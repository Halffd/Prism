import React, { useCallback, useEffect, useState } from 'react';
import type { AIConfig } from '@prism/shared-types';
import {
  defaultMediaSettings,
  defaultImageGenModels,
  fetchImageGenModels,
  generateImage,
  generateModel,
  generateVideo,
  inpaint,
  loadMediaSettings,
  addCustomMediaModel,
  loadCustomMediaModels,
  mergeMediaModels,
  removeCustomMediaModel,
  MEDIA_CAPABILITY_LABELS,
  providersForCapability,
  saveMediaSettings,
  type MediaCapability,
  type MediaCapabilityClient,
  type MediaResult,
  type MediaSettings,
} from '../chat/media-capabilities';

/**
 * The media panel: image generation, inpainting, video and 3D model
 * generation.
 *
 * The panel owns only the form state. The requests go through the
 * media-capabilities module, which knows the providers and the wire
 * shapes.
 */

export interface MediaPanelProps {
  /** The chat client, used for the capabilities that route through it. */
  client: MediaCapabilityClient | null;
  /** The chat config, so a provider key can serve a media capability. */
  aiConfig?: AIConfig;
}

const ASPECT_RATIOS = ['16:9', '9:16', '1:1'] as const;
const MODEL_FORMATS = ['glb', 'obj', 'stl', 'usdz', 'gltf'] as const;

export const MediaPanel: React.FC<MediaPanelProps> = ({ client, aiConfig }) => {
  const [capability, setCapability] = useState<MediaCapability>('image-gen');
  const [settings, setSettings] = useState<MediaSettings>(defaultMediaSettings);
  /** The model ids offered for the selected capability. */
  const [models, setModels] = useState<string[]>(() =>
    defaultImageGenModels(),
  );
  /** True while the catalogue fetch is in flight. */
  const [fetchingModels, setFetchingModels] = useState(false);
  /** A model id the user typed but has not added yet. */
  const [customModel, setCustomModel] = useState('');
  /** The ids stored as user-added, for the selected capability. */
  const [customIds, setCustomIds] = useState<string[]>([]);
  const [prompt, setPrompt] = useState('');
  const [negativePrompt, setNegativePrompt] = useState('');
  const [imageUrl, setImageUrl] = useState('');
  const [maskUrl, setMaskUrl] = useState('');
  const [duration, setDuration] = useState('5');
  const [aspectRatio, setAspectRatio] = useState<(typeof ASPECT_RATIOS)[number]>(
    '16:9',
  );
  const [modelFormat, setModelFormat] = useState<
    (typeof MODEL_FORMATS)[number]
  >('glb');
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState('');
  const [result, setResult] = useState<MediaResult | null>(null);

  useEffect(() => {
    let cancelled = false;
    loadMediaSettings()
      .then((stored) => {
        if (!cancelled) {
          setSettings(stored);
        }
      })
      .catch(() => {
        // Storage failures leave the defaults in place.
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const current = settings[capability];
  const providers = providersForCapability(capability);

  /**
   * Fill the model list for the selected capability.
   *
   * The custom ids the user typed are loaded first so they are shown even
   * when the network is down, then the live catalogue is fetched and the
   * two merged — the request path uses `settings.model`, so this only
   * ever changes what the panel offers, never what a fetch sends.
   *
   * Only image generation has a public catalogue; the other capabilities
   * keep their custom list, so the fetch is scoped and a non-image
   * capability does not spend a request it cannot use.
   */
  useEffect(() => {
    let cancelled = false;
    void (async () => {
      const custom = await loadCustomMediaModels(capability).catch(() => []);
      if (cancelled) {
        return;
      }
      setCustomIds(custom);
      setModels(mergeMediaModels([], custom));
      setFetchingModels(true);
      try {
        const fetched =
          capability === 'image-gen' ? await fetchImageGenModels() : [];
        if (!cancelled) {
          setModels(mergeMediaModels(fetched, custom));
        }
      } catch {
        // The custom list (or the starter list) is already in place, so a
        // failed fetch leaves the panel usable.
      } finally {
        if (!cancelled) {
          setFetchingModels(false);
        }
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [capability]);

  /**
   * Keep the selected model reachable.
   *
   * A capability switch can leave a model id selected that the new
   * capability's list does not carry; without this the `<select>` would
   * show a blank option and a submit would send an empty model.
   */
  useEffect(() => {
    if (!current.model || models.includes(current.model)) {
      return;
    }
    setModels((previous) => [current.model, ...previous]);
  }, [capability, current.model, models]);

  const updateCurrent = useCallback(
    (patch: Partial<(typeof settings)[MediaCapability]>) => {
      setSettings((previous) => {
        const next = {
          ...previous,
          [capability]: { ...previous[capability], ...patch },
        };
        saveMediaSettings(next).catch(() => {
          // A failed save must not break the panel.
        });
        return next;
      });
    },
    [capability],
  );

  const needsImage = capability === 'inpaint' || capability === 'video-gen';
  const needsMask = capability === 'inpaint';

  /**
   * Add the typed id to the custom list and select it.
   *
   * The id is stored before it is offered, so a reload keeps it; the field
   * is cleared and the strip is set to the new id so the next request uses
   * what the user just typed rather than whatever was selected before.
   */
  const handleAddCustomModel = async () => {
    const id = customModel.trim();
    if (!id) {
      return;
    }
    await addCustomMediaModel(capability, id).catch(() => {
      // Storage failure leaves the panel usable; the id is still selected
      // for this session.
    });
    setModels((previous) =>
      previous.includes(id) ? previous : [id, ...previous],
    );
    setCustomIds((previous) =>
      previous.includes(id) ? previous : [id, ...previous],
    );
    updateCurrent({ model: id });
    setCustomModel('');
  };

  /** Forget a user-added id; the catalogue's own models are not removed. */
  const handleRemoveCustomModel = async (model: string) => {
    const custom = await loadCustomMediaModels(capability);
    if (!custom.includes(model)) {
      return;
    }
    await removeCustomMediaModel(capability, model).catch(() => {
      // Nothing to do if storage rejects it.
    });
    setModels((previous) => previous.filter((id) => id !== model));
    setCustomIds((previous) => previous.filter((id) => id !== model));
    if (current.model === model) {
      updateCurrent({ model: '' });
    }
  };

  const run = useCallback(async () => {
    if (busy) {
      return;
    }
    setBusy(true);
    setStatus('Working…');
    setResult(null);
    try {
      let produced: MediaResult;
      if (capability === 'image-gen') {
        produced = await generateImage(prompt, current, aiConfig);
      } else if (capability === 'inpaint') {
        if (!client) {
          throw new Error('The AI client is not ready yet.');
        }
        produced = await inpaint(
          client,
          current,
          {
            image: imageUrl,
            mask: maskUrl,
            prompt,
            negativePrompt,
          },
          aiConfig,
        );
      } else if (capability === 'video-gen') {
        if (!client) {
          throw new Error('The AI client is not ready yet.');
        }
        produced = await generateVideo(
          client,
          current,
          {
            prompt,
            image: imageUrl,
            duration: Number(duration) || undefined,
            aspectRatio,
          },
          aiConfig,
        );
      } else {
        if (!client) {
          throw new Error('The AI client is not ready yet.');
        }
        produced = await generateModel(
          client,
          current,
          {
            prompt,
            image: imageUrl,
            format: modelFormat,
          },
          aiConfig,
        );
      }
      setResult(produced);
      setStatus('Done.');
    } catch (error) {
      setStatus(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy(false);
    }
  }, [
    aiConfig,
    aspectRatio,
    busy,
    capability,
    client,
    current,
    duration,
    imageUrl,
    maskUrl,
    modelFormat,
    negativePrompt,
    prompt,
  ]);

  return (
    <div className="media-panel">
      <div className="media-panel-row">
        <select
          value={capability}
          onChange={(e) => {
            const next = e.target.value as MediaCapability;
            setCapability(next);
            setStatus('');
            setResult(null);
          }}
          aria-label="Media capability"
        >
          {(Object.keys(MEDIA_CAPABILITY_LABELS) as MediaCapability[]).map(
            (key) => (
              <option key={key} value={key}>
                {MEDIA_CAPABILITY_LABELS[key]}
              </option>
            ),
          )}
        </select>

        <select
          value={current.provider}
          onChange={(e) => updateCurrent({ provider: e.target.value })}
          aria-label="Media provider"
        >
          {providers.map((provider) => (
            <option key={provider} value={provider}>
              {provider}
            </option>
          ))}
        </select>

        <select
          value={current.model}
          onChange={(e) => updateCurrent({ model: e.target.value })}
          aria-label="Media model"
          disabled={busy || models.length === 0}
        >
          {models.length === 0 ? (
            <option value="">
              {fetchingModels ? 'Loading models…' : 'No models'}
            </option>
          ) : (
            models.map((model) => (
              <option key={model} value={model}>
                {model}
              </option>
            ))
          )}
        </select>

      {/*
        The backend's own address. A local install (ComfyUI) is often on
        another host or port than the default, and the chat provider's
        URL is not a media endpoint — so the capability owns this field.
        Blank means the provider's own default.
      */}
      {capability === 'video-gen' && (
        <input
          type="text"
          value={current.baseUrl ?? ''}
          onChange={(e) => updateCurrent({ baseUrl: e.target.value })}
          placeholder="Backend URL (optional, e.g. http://127.0.0.1:8188)"
          disabled={busy}
          aria-label="Video backend URL"
        />
      )}

        {/*
          Only a user-added id can be removed this way: a catalogue model
          the user dislikes would just be re-fetched on the next load, so a
          delete button for it would not stick. The list is re-read from
          storage so this is accurate after a capability switch.
        */}
        {customIds.includes(current.model) && (
          <button
            type="button"
            onClick={() => void handleRemoveCustomModel(current.model)}
            disabled={busy}
            aria-label={`Remove ${current.model}`}
            className="media-remove-model-btn"
          >
            Remove
          </button>
        )}
      </div>

      {/*
        A model the catalogue does not carry yet — a Hugging Face Space
        published today, or an id under a different pipeline tag. The
        button adds it to the stored list, so it survives a reload and
        shows up without re-typing.
      */}
      <div className="media-panel-row">
        <input
          type="text"
          value={customModel}
          onChange={(e) => setCustomModel(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') {
              e.preventDefault();
              void handleAddCustomModel();
            }
          }}
          placeholder="Add a model id (e.g. my-org/my-space)"
          disabled={busy}
          aria-label="Custom model id"
        />
        <button
          type="button"
          onClick={() => void handleAddCustomModel()}
          disabled={busy || !customModel.trim()}
          aria-label="Add custom model"
        >
          Add model
        </button>
      </div>

      <input
        type="text"
        value={prompt}
        onChange={(e) => setPrompt(e.target.value)}
        placeholder="Describe what to generate…"
        disabled={busy}
        aria-label="Media prompt"
      />

      {needsMask && (
        <input
          type="text"
          value={maskUrl}
          onChange={(e) => setMaskUrl(e.target.value)}
          placeholder="Mask image URL"
          disabled={busy}
          aria-label="Mask image URL"
        />
      )}

      {needsImage && (
        <input
          type="text"
          value={imageUrl}
          onChange={(e) => setImageUrl(e.target.value)}
          placeholder="Source image URL"
          disabled={busy}
          aria-label="Source image URL"
        />
      )}

      {capability === 'inpaint' && (
        <input
          type="text"
          value={negativePrompt}
          onChange={(e) => setNegativePrompt(e.target.value)}
          placeholder="Negative prompt (optional)"
          disabled={busy}
          aria-label="Negative prompt"
        />
      )}

      {capability === 'video-gen' && (
        <div className="media-panel-row">
          <input
            type="number"
            value={duration}
            onChange={(e) => setDuration(e.target.value)}
            placeholder="Seconds"
            disabled={busy}
            aria-label="Video duration"
          />
          <select
            value={aspectRatio}
            onChange={(e) =>
              setAspectRatio(e.target.value as (typeof ASPECT_RATIOS)[number])
            }
            aria-label="Aspect ratio"
          >
            {ASPECT_RATIOS.map((ratio) => (
              <option key={ratio} value={ratio}>
                {ratio}
              </option>
            ))}
          </select>
        </div>
      )}

      {capability === 'model-gen' && (
        <select
          value={modelFormat}
          onChange={(e) =>
            setModelFormat(e.target.value as (typeof MODEL_FORMATS)[number])
          }
          aria-label="Model format"
        >
          {MODEL_FORMATS.map((format) => (
            <option key={format} value={format}>
              {format}
            </option>
          ))}
        </select>
      )}

      <div className="media-panel-row">
        <input
          type="password"
          value={current.apiKey}
          onChange={(e) => updateCurrent({ apiKey: e.target.value })}
          placeholder="API key"
          disabled={busy}
          aria-label="Media API key"
        />
        <input
          type="text"
          value={current.model}
          onChange={(e) => updateCurrent({ model: e.target.value })}
          placeholder="Model (optional)"
          disabled={busy}
          aria-label="Media model"
        />
      </div>

      <button
        onClick={run}
        disabled={busy || !prompt.trim()}
        className="media-generate-btn"
      >
        {busy ? 'Generating…' : 'Generate'}
      </button>

      {status && (
        <p className="media-status" role="status">
          {status}
        </p>
      )}

      {result && (
        <div className="media-result">
          {result.kind === 'image' && (
            <img
              src={result.url}
              alt="Generated"
              style={{ maxWidth: '100%', borderRadius: '8px' }}
            />
          )}
          {result.kind === 'video' && <video src={result.url} controls />}
          {result.kind === 'model' && (
            <a href={result.url} download>
              Download 3D model
            </a>
          )}
        </div>
      )}
    </div>
  );
};
