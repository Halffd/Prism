/**
 * The reasoning effort dial maps to a provider's token budget.
 *
 * An effort level is what the user chooses; a budget is derived. These
 * tests pin that mapping and, more importantly, the precedence: a stored
 * `budgetTokens` must not silently win over the level the user picked.
 */

import { resolveThinkingBudget } from '../index';

describe('thinking effort to token budget', () => {
  it('maps each level to a distinct budget', () => {
    expect(resolveThinkingBudget({ effort: 'low' })).toBe(1024);
    expect(resolveThinkingBudget({ effort: 'medium' })).toBe(4096);
    expect(resolveThinkingBudget({ effort: 'high' })).toBe(16384);
  });

  it('prefers the effort level over a stored budget', () => {
    // A stored budget is the old shape; the level is the newer,
    // user-facing choice, and it must win when both are present.
    expect(resolveThinkingBudget({ effort: 'high', budgetTokens: 1024 })).toBe(
      16384,
    );
  });

  it('falls back to the stored budget when no level is set', () => {
    expect(resolveThinkingBudget({ budgetTokens: 2048 })).toBe(2048);
  });

  it('has a default when neither is set', () => {
    expect(resolveThinkingBudget({})).toBe(4096);
  });

  it('ignores an unrecognised level rather than sending a NaN budget', () => {
    // A typo'd or future level must not produce a broken request body.
    expect(resolveThinkingBudget({ effort: 'extreme' })).toBe(4096);
  });
});