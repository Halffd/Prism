import { navigatorLock, type LockFunc } from '@supabase/supabase-js';

/**
 * How long an extension page waits for another page's auth operation
 * before continuing without the cross-page lock.
 *
 * Supabase's default is ten seconds and then rejects with an `AbortError`.
 * That rejection is not always handled (the popup does not await auth during
 * render), and it also leaves `loading` stuck. Extension pages share an
 * origin, so a background/settings tab holding the lock while its token
 * refresh hangs must not break the popup.
 */
export const EXTENSION_LOCK_TIMEOUT_MS = 4_000;

/** True for both the `AbortError` and the explicit lock-timeout error. */
export function isLockTimeoutError(error: unknown): boolean {
  if (!error || typeof error !== 'object') return false;
  const candidate = error as { name?: unknown; isAcquireTimeout?: unknown };
  return (
    candidate.name === 'AbortError' || candidate.isAcquireTimeout === true
  );
}

/** Extension pages cannot rely on another page releasing the auth lock. */
export function isExtensionPage(protocol?: string): boolean {
  const scope = globalThis as { location?: { protocol?: string } };
  const value = protocol ?? scope.location?.protocol ?? '';
  return (
    value === 'chrome-extension:' ||
    value === 'moz-extension:' ||
    value === 'safari-web-extension:'
  );
}

/**
 * A browser-extension lock strategy.
 *
 * Healthy tabs still serialize through the Navigator LockManager. If the
 * lock cannot be acquired in time — typically because another extension page
 * is stuck refreshing a session — we proceed with the operation in this page
 * instead of rejecting with an uncaught `AbortError`.
 */
export const extensionLock: LockFunc = async (name, acquireTimeout, fn) => {
  // Non-positive timeouts are intentional: `0` means "do not wait" (used by
  // the auto-refresh tick and expected to fail fast), negative means "wait
  // forever".
  if (acquireTimeout <= 0) {
    return navigatorLock(name, acquireTimeout, fn);
  }

  try {
    return await navigatorLock(
      name,
      Math.min(acquireTimeout, EXTENSION_LOCK_TIMEOUT_MS),
      fn,
    );
  } catch (error) {
    if (!isLockTimeoutError(error)) {
      throw error;
    }
    console.warn(
      `[prism] Supabase auth lock "${name}" was busy; continuing without it.`,
    );
    return await fn();
  }
};
