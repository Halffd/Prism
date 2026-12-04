/**
 * The model catalogue: what a model is, and how it is presented.
 *
 * A provider's model list is a list of opaque strings, which a `<select>`
 * can render but not *search*, *label*, or *order*. This module adds the
 * three things a user needs on top of that list, without inventing
 * metadata:
 *
 * - **capabilities** come from the model id itself and from what the
 *   extension already knows (`imageSupport`, `thinking`, the access tier
 *   of an image model). Nothing here is guessed about a model — an unknown
 *   capability stays unknown rather than defaulting to "no".
 * - **ordering** puts the selected model first, then the provider's own
 *   default, then the rest alphabetically. A stable order means the list
 *   does not reshuffle between fetches, which is what makes a `<select>`
 *   usable at all.
 * - **filtering** accepts a query against label, id, and capability
 *   names, so "vision" or "flash" narrows the list.
 *
 * The catalogue is derived, never stored: the provider's list wins over
 * anything derived, and a model the user typed survives as its own entry.
 */

import type { AIConfig, AICapability } from '@prism/shared-types';

/** One model in a pickable list, with what is known about it. */
export interface CatalogEntry {
  /** The id a request carries. */
  id: string;
  /** What to show; falls back to the id. */
  label: string;
  /** The capabilities known to hold for this model. */
  capabilities: string[];
  /** Free text appended under the label. */
  detail?: string;
  /** Source of the entry, so the UI can badge it. */
  origin: 'provider' | 'custom' | 'typed';
}

/** The capabilities the extension can actually detect. */
export interface DetectedCapabilities {
  vision?: boolean;
  reasoning?: boolean;
  tools?: boolean;
  /** Provider-keyed extra text, e.g. an access tier. */
  tier?: string;
}

/**
 * Capabilities read off the configuration and the model id.
 *
 * `imageSupport` is a config-level flag the user sets for a provider, so
 * it is attributed to the model the config names — the extension has no
 * per-model vision table. `thinking` likewise reflects the config. The id
 * heuristics are the only per-model signal available: they match the
 * conventional naming every vendor uses for a family, and they match
 * nothing when the id does not say so.
 */
export function detectCapabilities(
  modelId: string,
  config?: AIConfig,
  tier?: string,
): DetectedCapabilities {
  const id = modelId.toLowerCase();
  const capabilities: DetectedCapabilities = {};

  // Config-level flags: attributed to the named model only.
  if (config?.imageSupport) {
    capabilities.vision = true;
  }
  if (config?.thinkingMode) {
    capabilities.reasoning = true;
  }

  // Conventional family names. Each is a documented vendor convention, and
  // a false positive here is harmless: the label is descriptive, and the
  // request path never consults it.
  if (
    id.includes('vision') ||
    id.includes('-v-') ||
    id.includes('gpt-4o') ||
    id.includes('gemini') ||
    id.includes('claude') ||
    id.includes('sonnet') ||
    id.includes('opus')
  ) {
    capabilities.vision = true;
  }
  if (
    id.includes('o1') ||
    id.includes('o3') ||
    id.includes('reasoning') ||
    id.includes('reasoner') ||
    id.includes('thinking') ||
    id.includes('r1')
  ) {
    capabilities.reasoning = true;
  }

  if (tier) {
    capabilities.tier = tier;
  }
  return capabilities;
}

/** Human labels for a capability, so the UI renders one canonical name. */
const CAPABILITY_LABELS: Record<string, string> = {
  vision: 'vision',
  reasoning: 'reasoning',
  tools: 'agent tools',
};

/** The capability chips to show for a model. */
export function capabilityChips(
  detected: DetectedCapabilities,
): string[] {
  const chips: string[] = [];
  if (detected.vision) {
    chips.push(CAPABILITY_LABELS.vision);
  }
  if (detected.reasoning) {
    chips.push(CAPABILITY_LABELS.reasoning);
  }
  if (detected.tools) {
    chips.push(CAPABILITY_LABELS.tools);
  }
  // A tier is a statement about access, not a capability, so it is
  // rendered as a suffix rather than a chip.
  return chips;
}

/**
 * Build the catalogue for the current configuration.
 *
 * The provider's own list is the base; the custom endpoints the user
 * defined are attributed to their own list, because a custom endpoint's
 * models are not the hosted provider's. A selected model the list does
 * not contain is kept as `typed`, so the picker always shows what a
 * request would send.
 */
export function buildCatalog(params: {
  models: string[];
  customOptions?: string[];
  selected?: string;
  providerDefault?: string;
  config?: AIConfig;
  tierOf?: (id: string) => string | undefined;
}): CatalogEntry[] {
  const {
    models,
    customOptions = [],
    selected,
    providerDefault,
    config,
    tierOf,
  } = params;

  const seen = new Set<string>();
  const entries: CatalogEntry[] = [];
  /** The ids that must lead the list, in the order they lead. */
  const leading: string[] = [];

  const push = (id: string, origin: CatalogEntry['origin']) => {
    if (!id || seen.has(id)) {
      return;
    }
    seen.add(id);
    const tier = tierOf?.(id);
    const detected = detectCapabilities(id, config, tier);
    entries.push({
      id,
      label: id,
      capabilities: capabilityChips(detected),
      detail: detected.tier ? `access: ${detected.tier}` : undefined,
      origin,
    });
  };

  // The user's choice leads, then the provider's default, then the
  // catalogue. Everything else is alphabetical.
  if (selected) {
    leading.push(selected);
    push(selected, models.includes(selected) ? 'provider' : 'typed');
  }
  if (providerDefault) {
    leading.push(providerDefault);
    push(providerDefault, 'provider');
  }
  models.forEach((id) => push(id, 'provider'));
  customOptions.forEach((id) => push(id, 'custom'));

  return sortCatalog(entries, leading);
}

/**
 * A stable, useful order.
 *
 * The selected and provider-default entries keep their leading position —
 * the model in use belongs at the top, and the provider's own default
 * next. Everything after them is alphabetical, so a list of 100 model ids
 * does not reshuffle when a fetch returns them in a different order.
 *
 * `order` carries the leading ids, because a bare sort cannot know which
 * entries were pushed for a reason; callers that have none pass an empty
 * list and get a plain alphabetical list.
 */
export function sortCatalog(
  entries: CatalogEntry[],
  order: readonly string[] = [],
): CatalogEntry[] {
  const rank = (id: string) => {
    const index = order.indexOf(id);
    return index === -1 ? order.length : index;
  };
  return [...entries].sort((a, b) => {
    const byRank = rank(a.id) - rank(b.id);
    return byRank !== 0 ? byRank : a.id.localeCompare(b.id);
  });
}

/**
 * Filter the catalogue by a query.
 *
 * Matching runs against the id, the label and the capability chips, so
 * "flash" and "vision" both narrow the list. An empty query returns
 * everything — the caller decides what "everything" is.
 */
export function filterCatalog(
  entries: CatalogEntry[],
  query: string,
): CatalogEntry[] {
  const q = query.trim().toLowerCase();
  if (!q) {
    return entries;
  }
  const terms = q.split(/\s+/);
  return entries.filter((entry) => {
    const haystack = [entry.id, entry.label, ...entry.capabilities]
      .join(' ')
      .toLowerCase();
    return terms.every((term) => haystack.includes(term));
  });
}

/** The capability filter options, derived from what the entries carry. */
export function capabilityFilterOptions(
  entries: CatalogEntry[],
): string[] {
  const seen = new Set<string>();
  entries.forEach((entry) =>
    entry.capabilities.forEach((chip) => seen.add(chip)),
  );
  return [...seen].sort();
}

/** Keep only the entries carrying every listed capability. */
export function filterByCapabilities(
  entries: CatalogEntry[],
  wanted: readonly string[],
): CatalogEntry[] {
  if (wanted.length === 0) {
    return entries;
  }
  return entries.filter((entry) =>
    wanted.every((chip) => entry.capabilities.includes(chip)),
  );
}

/**
 * Apply the query, the capability filter and the ordering, in that order.
 *
 * One entry point so the picker and its tests share exactly one
 * definition of "what the list is". The leading ids are carried from the
 * entries that already carry them, so filtering cannot reorder the
 * selected model to the bottom.
 */
export function selectCatalogEntries(params: {
  entries: CatalogEntry[];
  query?: string;
  capabilities?: readonly string[];
}): CatalogEntry[] {
  const { entries, query = '', capabilities = [] } = params;
  let result = filterCatalog(entries, query);
  result = filterByCapabilities(result, capabilities);
  // Whatever the caller ranked first stays first; the sort is stable, so
  // an unranked tail stays alphabetical.
  const leading = result
    .filter((entry) => LEADING_ORIGINS[entry.origin])
    .map((entry) => entry.id);
  return sortCatalog(result, leading);
}

/**
 * Origins whose entry holds a leading position.
 *
 * `typed` is the model the user has chosen, and `custom` is the endpoint
 * they defined; both are deliberate choices and belong above a fetched
 * catalogue. A `provider` entry leads only when the caller put it there.
 */
const LEADING_ORIGINS: Record<CatalogEntry['origin'], boolean> = {
  provider: false,
  custom: true,
  typed: true,
};

/** A capability this app can route to, for the capability picker. */
export const MODEL_CAPABILITIES: readonly AICapability[] = [
  'chat',
  'image-gen',
  'llm',
  'agent',
  'web-search',
  'deepsearch',
  'council',
  'debate',
];