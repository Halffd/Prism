/**
 * The model picker shared by every surface that lets the user choose a
 * model: the popup, the standalone chat tab, and the sidebar.
 *
 * The list lives in Redux (`state.aiConfig.availableModels`), so the
 * picker and the request path read the same thing — the popup's fetch
 * fills the store, and this component renders it wherever it is mounted.
 * A surface that renders the picker therefore needs no fetch logic of its
 * own.
 *
 * The list is a `<select>` rather than a combobox: model ids are opaque
 * strings from the provider, and a free-text field would let a typo
 * silently change which model is billed. Custom models the user defined
 * themselves are included by `customModelOptions`, so they appear here
 * without special handling.
 */

import React from 'react';
import { useDispatch, useSelector } from 'react-redux';
import type { RootState, AppDispatch } from '@prism/redux-store';
import { updateAIConfig } from '@prism/redux-store';
import { customModelOptions } from '../chat/custom-model';

export interface ModelSelectorProps {
  /** Extra class for the host surface. */
  className?: string;
  /** Disable the control while a generation is in flight. */
  disabled?: boolean;
}

export const ModelSelector: React.FC<ModelSelectorProps> = ({
  className = '',
  disabled = false,
}) => {
  const dispatch = useDispatch<AppDispatch>();
  const { config, availableModels, fetchingModels } = useSelector(
    (state: RootState) => state.aiConfig,
  );

  // Custom endpoints are addressed at their own base URL, so their model
  // list is the endpoint's own list rather than the hosted provider's.
  const customOptions = customModelOptions(config);

  const models =
    customOptions.length > 0 ? customOptions : availableModels;

  // A model can be configured but absent from the list — the provider
  // dropped it, or the fetch has not resolved yet. Showing it keeps the
  // control honest: the user sees what a request would actually use.
  const options =
    config.model && !models.includes(config.model)
      ? [config.model, ...models]
      : models;

  return (
    <select
      className={`model-selector ${className}`.trim()}
      value={config.model ?? ''}
      disabled={disabled || fetchingModels || options.length === 0}
      onChange={(event) => {
        const model = event.target.value;
        // The config is persisted by the same slice the request path
        // reads, so a chat page and the popup cannot disagree.
        dispatch(updateAIConfig({ model }));
      }}
      title={fetchingModels ? 'Loading models…' : 'Model'}
      aria-label="Model"
    >
      {options.length === 0 && (
        <option value="">
          {fetchingModels ? 'Loading models…' : 'No models'}
        </option>
      )}
      {options.map((model) => (
        <option key={model} value={model}>
          {model}
        </option>
      ))}
    </select>
  );
};