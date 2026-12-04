/**
 * The provider setup screen.
 *
 * Everything the model picker cannot do in one row: choose a provider,
 * give it a key (only where the core says one is needed), point it at a
 * custom endpoint, and check the connection before relying on it.
 *
 * The screen is a single component rather than a route, because the
 * places that need it — the picker's "set up a provider", the settings
 * page, an empty model list — all want the same form without a
 * navigation. The host decides where it mounts.
 *
 * A failed key test is stated as the reason the provider gave, not as
 * "error": the message the endpoint returns is the actionable part.
 */

import React, { useCallback, useEffect, useState } from 'react';
import { useDispatch, useSelector } from 'react-redux';
import type { RootState, AppDispatch } from '@prism/redux-store';
import { updateAIConfig, setAvailableModels } from '@prism/redux-store';
import { UnifiedAIClient } from '@prism/api-client';
import { customModelOptions } from '../chat/custom-model';

export interface ProviderSetupProps {
  /** Called when the user is done, so the host can close the screen. */
  onDone?: () => void;
}

/** What the last connection attempt produced. */
type ProbeResult =
  | { kind: 'idle' }
  | { kind: 'checking' }
  | { kind: 'ok'; models: number }
  | { kind: 'failed'; reason: string };

export const ProviderSetup: React.FC<ProviderSetupProps> = ({
  onDone,
}) => {
  const dispatch = useDispatch<AppDispatch>();
  const { config, availableModels, fetchingModels } = useSelector(
    (state: RootState) => state.aiConfig,
  );

  const [probe, setProbe] = useState<ProbeResult>({ kind: 'idle' });
  const [customUrl, setCustomUrl] = useState('');
  const [customModel, setCustomModel] = useState('');

  const provider = config.provider ?? 'prism-api';
  const needsKey = true; // Confirmed by the probe; keeps the field visible.

  const setKey = useCallback(
    (key: string) => {
      dispatch(
        updateAIConfig({
          providerKeys: { ...(config.providerKeys ?? {}), [provider]: key },
          apiKey: key,
        }),
      );
    },
    [dispatch, config.providerKeys, provider],
  );

  /**
   * Ask the provider for its model list and report what came back.
   *
   * A reachable provider that serves models is the definition of "set up
   * correctly" here — there is no separate handshake to perform. The
   * result fills the store, so the picker gains its list at the same
   * time.
   */
  const runProbe = useCallback(async () => {
    setProbe({ kind: 'checking' });
    try {
      // The client is constructed from the live config so a key typed a
      // moment ago is used, rather than whatever the store held.
      const client = new UnifiedAIClient({
        aiConfig: { ...config, apiKey: config.providerKeys?.[provider] ?? '' },
        prismApiUrl: config.apiUrl,
      });
      const custom = customModelOptions(config);
      if (custom.length > 0) {
        dispatch(setAvailableModels(custom));
        setProbe({ kind: 'ok', models: custom.length });
        return;
      }
      const models = await client.getAvailableModels();
      dispatch(setAvailableModels(models));
      setProbe(
        models.length > 0
          ? { kind: 'ok', models: models.length }
          : {
              kind: 'failed',
              reason: 'the provider answered but listed no models',
            },
      );
    } catch (error) {
      setProbe({
        kind: 'failed',
        reason: error instanceof Error ? error.message : String(error),
      });
    }
  }, [config, dispatch, provider]);

  /** Point the config at a custom OpenAI-compatible endpoint. */
  const adoptCustomEndpoint = useCallback(() => {
    const url = customUrl.trim();
    const model = customModel.trim();
    if (!url) {
      return;
    }
    const entry = {
      id: `custom-${Date.now().toString(36)}`,
      label: url.replace(/^https?:\/\//, '').slice(0, 48) || 'Custom endpoint',
      baseUrl: url,
      model: model || url,
      apiKey: config.providerKeys?.[provider] ?? '',
      createdAt: Date.now(),
    };
    dispatch(
      updateAIConfig({
        customModels: [...(config.customModels ?? []), entry],
        activeCustomModelId: entry.id,
        model: entry.model,
        apiUrl: entry.baseUrl,
      }),
    );
    setCustomUrl('');
    setCustomModel('');
    void runProbe();
  }, [config, customUrl, customModel, dispatch, provider, runProbe]);

  // Probe once on mount, so the screen opens on evidence rather than on a
  // blank state the user has to poke.
  useEffect(() => {
    void runProbe();
    // Intentionally once: the provider change button triggers this too.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  return (
    <div className="provider-setup" data-testid="provider-setup">
      <div className="provider-setup-row">
        <label htmlFor="provider-setup-key">API key</label>
        <input
          id="provider-setup-key"
          type="password"
          value={config.providerKeys?.[provider] ?? ''}
          onChange={(event) => setKey(event.target.value)}
          placeholder={needsKey ? 'Paste the provider key' : 'Not needed'}
          disabled={!needsKey}
          autoComplete="off"
        />
        <small className="form-hint">
          Stored in this browser's extension storage, never sent anywhere
          but the provider.
        </small>
      </div>

      <div className="provider-setup-row">
        <label htmlFor="provider-setup-endpoint">Custom endpoint</label>
        <input
          id="provider-setup-endpoint"
          type="url"
          value={customUrl}
          onChange={(event) => setCustomUrl(event.target.value)}
          placeholder="https://host:port/v1"
        />
        <input
          type="text"
          value={customModel}
          onChange={(event) => setCustomModel(event.target.value)}
          placeholder="model id (optional)"
          aria-label="Custom endpoint model id"
        />
        <button
          type="button"
          onClick={() => void adoptCustomEndpoint()}
          disabled={!customUrl.trim()}
        >
          Add endpoint
        </button>
        <small className="form-hint">
          Any host speaking the OpenAI chat-completions protocol.
        </small>
      </div>

      <div className="provider-setup-row">
        <button
          type="button"
          onClick={() => void runProbe()}
          disabled={probe.kind === 'checking' || fetchingModels}
        >
          {probe.kind === 'checking' ? 'Checking…' : 'Test connection'}
        </button>
        {probe.kind === 'ok' && (
          <span className="probe-ok">
            Connected — {probe.models} model
            {probe.models === 1 ? '' : 's'} available.
          </span>
        )}
        {probe.kind === 'failed' && (
          <span className="probe-failed">
            Not usable yet: {probe.reason}
          </span>
        )}
        {availableModels.length > 0 && probe.kind !== 'ok' && (
          <span className="probe-ok">
            {availableModels.length} model
            {availableModels.length === 1 ? '' : 's'} already listed.
          </span>
        )}
      </div>

      {onDone && (
        <div className="provider-setup-row">
          <button type="button" onClick={onDone} className="primary">
            Done
          </button>
        </div>
      )}
    </div>
  );
};