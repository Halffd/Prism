/**
 * The model picker: a searchable combobox over the catalogue.
 *
 * A `<select>` cannot be searched, and model ids are long enough that
 * scrolling one is not a selection strategy. This control wraps the
 * catalogue in a text input with a filtered list, so typing "flash" or
 * "vision" narrows it, and it shows what each model is rather than only
 * its id.
 *
 * The list comes from `model-catalog`, which owns the filtering, the
 * ordering and the capability detection; this component owns only the
 * interaction — opening, typing, selecting, and adding a model the
 * provider has not listed.
 *
 * Accessibility: the input keeps `aria-expanded` and `role="combobox"`
 * semantics, the list is a real listbox with `role="option"`, and Escape
 * and outside clicks close it. Arrow keys move a highlighted row, so a
 * user who prefers the keyboard never has to reach for a pointer.
 */

import React, {
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
} from 'react';
import { useDispatch, useSelector } from 'react-redux';
import type { RootState, AppDispatch } from '@prism/redux-store';
import { updateAIConfig } from '@prism/redux-store';
import {
  buildCatalog,
  capabilityFilterOptions,
  selectCatalogEntries,
  type CatalogEntry,
} from './model-catalog';

export interface ModelPickerProps {
  /** Extra class for the host surface. */
  className?: string;
  /** Disable the control while a generation is in flight. */
  disabled?: boolean;
  /** Called after the selection changes, so the host can refetch. */
  onModelChange?: (model: string) => void;
  /** Opens the provider setup screen. */
  onSetupProvider?: () => void;
}

export const ModelPicker: React.FC<ModelPickerProps> = ({
  className = '',
  disabled = false,
  onModelChange,
  onSetupProvider,
}) => {
  const dispatch = useDispatch<AppDispatch>();
  const { config, availableModels, fetchingModels } = useSelector(
    (state: RootState) => state.aiConfig,
  );

  const [query, setQuery] = useState('');
  const [open, setOpen] = useState(false);
  const [activeIndex, setActiveIndex] = useState(0);
  const [capabilities, setCapabilities] = useState<string[]>([]);

  const rootRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const listId = useId();

  /**
   * The catalogue, derived from the store.
   *
   * `providerDefault` is the core's own first choice for the provider, so
   * it can sit near the top of the list without hard-coding ids here.
   */
  const entries = useMemo(
    () =>
      buildCatalog({
        models: availableModels,
        selected: config.model,
        config,
      }),
    [availableModels, config.model, config],
  );

  const visible = useMemo(
    () =>
      selectCatalogEntries({
        entries,
        query,
        capabilities,
      }),
    [entries, query, capabilities],
  );

  const capabilityOptions = useMemo(
    () => capabilityFilterOptions(entries),
    [entries],
  );

  // Keep the highlighted row in range when the list shrinks.
  useEffect(() => {
    if (activeIndex >= visible.length) {
      setActiveIndex(Math.max(0, visible.length - 1));
    }
  }, [visible.length, activeIndex]);

  // Close on an outside click and on Escape, which is the only way out of
  // an open combobox for a pointer user.
  useEffect(() => {
    if (!open) {
      return undefined;
    }
    const onPointerDown = (event: MouseEvent) => {
      if (!rootRef.current?.contains(event.target as Node)) {
        setOpen(false);
      }
    };
    document.addEventListener('mousedown', onPointerDown);
    return () => document.removeEventListener('mousedown', onPointerDown);
  }, [open]);

  const choose = useCallback(
    (entry: CatalogEntry) => {
      dispatch(updateAIConfig({ model: entry.id }));
      onModelChange?.(entry.id);
      setOpen(false);
      setQuery('');
    },
    [dispatch, onModelChange],
  );

  const onKeyDown = (event: React.KeyboardEvent<HTMLInputElement>) => {
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      if (!open) {
        setOpen(true);
        return;
      }
      const delta = event.key === 'ArrowDown' ? 1 : -1;
      setActiveIndex((index) => {
        const next = index + delta;
        if (next < 0) {
          return visible.length - 1;
        }
        if (next >= visible.length) {
          return 0;
        }
        return next;
      });
      return;
    }
    if (event.key === 'Enter') {
      // A single visible entry is the obvious intent; otherwise the query
      // itself is adopted as the model id, which is how a model the
      // provider does not list gets used.
      event.preventDefault();
      const target = visible[activeIndex];
      if (target) {
        choose(target);
      } else if (query.trim()) {
        dispatch(updateAIConfig({ model: query.trim() }));
        onModelChange?.(query.trim());
        setOpen(false);
        setQuery('');
      }
      return;
    }
    if (event.key === 'Escape') {
      event.preventDefault();
      setOpen(false);
    }
  };

  const selected = entries.find((entry) => entry.id === config.model);
  const busy = fetchingModels;

  return (
    <div
      className={`model-picker ${className}`.trim()}
      ref={rootRef}
      data-testid="model-picker"
    >
      <input
        ref={inputRef}
        type="text"
        role="combobox"
        aria-expanded={open}
        aria-controls={listId}
        aria-autocomplete="list"
        aria-label="Model"
        className="model-picker-input"
        placeholder={
          busy
            ? 'Loading models…'
            : selected
              ? selected.id
              : 'Search models…'
        }
        value={query}
        disabled={disabled || busy}
        onChange={(event) => {
          setQuery(event.target.value);
          setActiveIndex(0);
          setOpen(true);
        }}
        onFocus={() => setOpen(true)}
        onKeyDown={onKeyDown}
      />

      {open && !busy && (
        <div className="model-picker-popover">
          {capabilityOptions.length > 0 && (
            <div className="model-picker-filters">
              {capabilityOptions.map((chip) => {
                const on = capabilities.includes(chip);
                return (
                  <button
                    key={chip}
                    type="button"
                    className={`model-chip ${on ? 'on' : ''}`}
                    aria-pressed={on}
                    onClick={() =>
                      setCapabilities((current) =>
                        on
                          ? current.filter((item) => item !== chip)
                          : [...current, chip],
                      )
                    }
                  >
                    {chip}
                  </button>
                );
              })}
            </div>
          )}

          <ul className="model-picker-list" id={listId} role="listbox">
            {visible.map((entry, index) => (
              <li
                key={entry.id}
                role="option"
                aria-selected={entry.id === config.model}
                className={`model-option ${
                  index === activeIndex ? 'active' : ''
                } ${entry.id === config.model ? 'selected' : ''}`}
                onMouseEnter={() => setActiveIndex(index)}
                onMouseDown={(event) => {
                  // mousedown fires before the input's blur, so the click
                  // is not lost to the popover closing first.
                  event.preventDefault();
                  choose(entry);
                }}
              >
                <span className="model-option-id">{entry.id}</span>
                {entry.capabilities.length > 0 && (
                  <span className="model-option-chips">
                    {entry.capabilities.map((chip) => (
                      <span key={chip} className="model-chip small">
                        {chip}
                      </span>
                    ))}
                  </span>
                )}
                {entry.origin === 'custom' && (
                  <span className="model-option-origin">custom</span>
                )}
                {entry.origin === 'typed' && (
                  <span className="model-option-origin">typed</span>
                )}
              </li>
            ))}

            {visible.length === 0 && (
              <li className="model-empty">
                {entries.length === 0
                  ? 'No models yet — set up a provider.'
                  : `No model matches “${query}”.`}
              </li>
            )}
          </ul>

          {/* The escape hatch for a provider the catalogue has not caught
              up with, and the route into provider setup. */}
          <div className="model-picker-footer">
            {query.trim() && visible.length === 0 && (
              <button
                type="button"
                className="model-add-btn"
                onClick={() => {
                  dispatch(updateAIConfig({ model: query.trim() }));
                  onModelChange?.(query.trim());
                  setOpen(false);
                  setQuery('');
                }}
              >
                Use “{query.trim()}”
              </button>
            )}
            {onSetupProvider && (
              <button
                type="button"
                className="model-setup-btn"
                onClick={() => {
                  setOpen(false);
                  onSetupProvider();
                }}
              >
                Set up a provider…
              </button>
            )}
          </div>
        </div>
      )}
    </div>
  );
};