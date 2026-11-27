import {
  EXTENSION_LOCK_TIMEOUT_MS,
  extensionLock,
  isExtensionPage,
  isLockTimeoutError,
} from '@prism/supabase-client';

describe('extension auth lock', () => {
  const request = jest.fn();
  const originalLocks = Object.getOwnPropertyDescriptor(
    globalThis.navigator,
    'locks',
  );

  beforeAll(() => {
    Object.defineProperty(globalThis.navigator, 'locks', {
      configurable: true,
      value: { request },
    });
  });

  afterAll(() => {
    if (originalLocks) {
      Object.defineProperty(globalThis.navigator, 'locks', originalLocks);
    } else {
      delete (globalThis.navigator as { locks?: unknown }).locks;
    }
  });

  beforeEach(() => {
    request.mockReset();
    jest.spyOn(console, 'warn').mockImplementation(() => undefined);
  });

  afterEach(() => {
    jest.restoreAllMocks();
  });

  it('recognises extension pages', () => {
    expect(isExtensionPage('chrome-extension:')).toBe(true);
    expect(isExtensionPage('moz-extension:')).toBe(true);
    expect(isExtensionPage('safari-web-extension:')).toBe(true);
    expect(isExtensionPage('https:')).toBe(false);
    expect(isExtensionPage('')).toBe(false);
  });

  it('recognises abort and lock-timeout errors', () => {
    expect(isLockTimeoutError({ name: 'AbortError' })).toBe(true);
    expect(isLockTimeoutError({ isAcquireTimeout: true })).toBe(true);
    expect(isLockTimeoutError(new Error('other'))).toBe(false);
    expect(isLockTimeoutError(null)).toBe(false);
  });

  it('runs the operation when another page holds the lock', async () => {
    request.mockRejectedValue(
      Object.assign(new Error('signal is aborted without reason'), {
        name: 'AbortError',
      }),
    );
    const fn = jest.fn().mockResolvedValue('done');

    await expect(extensionLock('lock:test', 10_000, fn)).resolves.toBe('done');
    expect(fn).toHaveBeenCalledTimes(1);
    expect(request).toHaveBeenCalledTimes(1);
    // The wait is bounded below Supabase's ten-second default.
    expect(EXTENSION_LOCK_TIMEOUT_MS).toBeLessThan(10_000);
    expect(request.mock.calls[0][1].signal).toBeInstanceOf(AbortSignal);
  });

  it('propagates unrelated lock errors', async () => {
    request.mockRejectedValue(new Error('lock manager unavailable'));
    const fn = jest.fn();

    await expect(extensionLock('lock:test', 10_000, fn)).rejects.toThrow(
      'lock manager unavailable',
    );
    expect(fn).not.toHaveBeenCalled();
  });

  it('keeps the fail-fast semantics of a zero timeout', async () => {
    request.mockRejectedValue(
      Object.assign(new Error('busy'), { isAcquireTimeout: true }),
    );
    const fn = jest.fn();

    await expect(extensionLock('lock:test', 0, fn)).rejects.toMatchObject({
      isAcquireTimeout: true,
    });
    expect(fn).not.toHaveBeenCalled();
    expect(request.mock.calls[0][1]).toEqual({
      mode: 'exclusive',
      ifAvailable: true,
    });
  });
});
