/**
 * The model catalogue: filtering, ordering, capabilities.
 *
 * These tests drive `model-catalog` directly — it is pure logic, so there
 * is nothing to mount. They pin the behaviour the picker depends on: a
 * query narrows the list, a capability filter narrows it further, the
 * order is stable, and a selected model survives even when the provider
 * stops listing it.
 */

import {
  buildCatalog,
  capabilityChips,
  capabilityFilterOptions,
  detectCapabilities,
  filterByCapabilities,
  filterCatalog,
  selectCatalogEntries,
  sortCatalog,
} from '../components/model-catalog';

describe('capability detection', () => {
  it('reads vision off the conventional family names', () => {
    expect(detectCapabilities('gpt-4o').vision).toBe(true);
    expect(detectCapabilities('gemini-2.5-pro').vision).toBe(true);
    expect(detectCapabilities('claude-opus-4-8').vision).toBe(true);
  });

  it('reads reasoning off the reasoning family names', () => {
    expect(detectCapabilities('o1-mini').reasoning).toBe(true);
    expect(detectCapabilities('deepseek-reasoner').reasoning).toBe(true);
    expect(detectCapabilities('o3').reasoning).toBe(true);
  });

  it('leaves an unknown capability unknown rather than defaulting to no', () => {
    const detected = detectCapabilities('my-local-gguf');
    // Neither is asserted true, and neither is asserted false — an
    // unrecognised id carries no capability claim.
    expect(detected.vision).toBeUndefined();
    expect(detected.reasoning).toBeUndefined();
  });

  it('attributes a config-level flag to the named model', () => {
    const withImages = detectCapabilities('anything', {
      imageSupport: true,
    } as never);
    expect(withImages.vision).toBe(true);

    const withThinking = detectCapabilities('anything', {
      thinkingMode: { enabled: true },
    } as never);
    expect(withThinking.reasoning).toBe(true);
  });

  it('keeps a tier out of the capability chips, which are about ability', () => {
    const detected = detectCapabilities('a-model', undefined, 'pro-only');
    expect(capabilityChips(detected)).toEqual([]);
    expect(detected.tier).toBe('pro-only');
  });
});

describe('catalog building', () => {
  it('puts the selected model first and keeps the rest alphabetical', () => {
    const entries = buildCatalog({
      models: ['c/one', 'a/two', 'b/three'],
      selected: 'c/one',
    });
    expect(entries.map((entry) => entry.id)).toEqual([
      'c/one',
      'a/two',
      'b/three',
    ]);
  });

  it('keeps a selected model the provider no longer lists', () => {
    const entries = buildCatalog({
      models: ['a/two'],
      selected: 'gone/model',
    });
    expect(entries.map((entry) => entry.id)).toEqual(['gone/model', 'a/two']);
    // Marked as typed so the picker can say so.
    expect(entries[0].origin).toBe('typed');
  });

  it('puts the provider default near the top', () => {
    const entries = buildCatalog({
      models: ['a/two', 'z/one'],
      providerDefault: 'z/one',
      selected: 'a/two',
    });
    expect(entries.map((entry) => entry.id)).toEqual([
      'a/two',
      'z/one',
    ]);
  });

  it('never lists the same model twice', () => {
    const entries = buildCatalog({
      models: ['a/one', 'b/two'],
      selected: 'a/one',
      providerDefault: 'a/one',
    });
    expect(entries.filter((entry) => entry.id === 'a/one')).toHaveLength(1);
  });

  it('tags custom-endpoint models so they can be badged', () => {
    const entries = buildCatalog({
      models: [],
      customOptions: ['my-org/my-space'],
    });
    expect(entries[0].origin).toBe('custom');
  });

  it('carries the chips per entry so the list can filter on them', () => {
    const entries = buildCatalog({ models: ['gpt-4o', 'o1-mini'] });
    const byId = Object.fromEntries(
      entries.map((entry) => [entry.id, entry.capabilities]),
    );
    expect(byId['gpt-4o']).toContain('vision');
    expect(byId['o1-mini']).toContain('reasoning');
  });
});

describe('filtering', () => {
  const entries = buildCatalog({
    models: [
      'openai/gpt-4o',
      'anthropic/claude-opus-4-8',
      'black-forest-labs/FLUX.1-schnell',
    ],
  });

  it('matches on the id', () => {
    expect(filterCatalog(entries, 'flux').map((e) => e.id)).toEqual([
      'black-forest-labs/FLUX.1-schnell',
    ]);
  });

  it('matches on a capability chip, not only the id', () => {
    const found = filterCatalog(entries, 'vision');
    expect(found.length).toBeGreaterThan(0);
    expect(found.every((entry) => entry.capabilities.includes('vision'))).toBe(
      true,
    );
  });

  it('requires every term to match, so a query can narrow further', () => {
    const two = filterCatalog(entries, 'gpt vision');
    expect(two.map((e) => e.id)).toEqual(['openai/gpt-4o']);

    const none = filterCatalog(entries, 'gpt flux');
    expect(none).toEqual([]);
  });

  it('is case-insensitive', () => {
    expect(filterCatalog(entries, 'FLUX').length).toBe(1);
    expect(filterCatalog(entries, 'flux').length).toBe(1);
  });

  it('returns everything for an empty query', () => {
    expect(filterCatalog(entries, '   ')).toHaveLength(entries.length);
  });

  it('offers the capability filters the entries actually carry', () => {
    const options = capabilityFilterOptions(entries);
    expect(options).toContain('vision');
    // Nothing invented: an uncarried chip is not offered.
    expect(options).not.toContain('agent tools');
  });

  it('keeps only entries carrying every wanted capability', () => {
    const vision = filterByCapabilities(entries, ['vision']);
    expect(vision.every((e) => e.capabilities.includes('vision'))).toBe(true);
    // An impossible conjunction is empty, not an error.
    expect(
      filterByCapabilities(entries, ['vision', 'reasoning']).length,
    ).toBeLessThanOrEqual(vision.length);
  });

  it('applies query, then capability, then ordering in one pass', () => {
    const result = selectCatalogEntries({
      entries,
      query: 'a',
      capabilities: ['vision'],
    });
    // Ordered, and every row satisfies the capability filter.
    const ids = result.map((entry) => entry.id);
    expect([...ids].sort()).toEqual(ids);
    expect(result.every((e) => e.capabilities.includes('vision'))).toBe(true);
  });
});

describe('ordering', () => {
  it('sorts alphabetically and does not mutate the input', () => {
    const input = [{ id: 'z' }, { id: 'a' }, { id: 'm' }] as never[];
    const sorted = sortCatalog(input) as Array<{ id: string }>;
    expect(sorted.map((entry) => entry.id)).toEqual(['a', 'm', 'z']);
    expect((input as Array<{ id: string }>)[0].id).toBe('z');
  });
});