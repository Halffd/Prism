import React from 'react';
import { act, render, screen, waitFor } from '@testing-library/react';
import { AuthProvider, useAuth } from './auth-provider';
import { supabaseAuthService } from '@prism/supabase-client';

jest.mock('@prism/supabase-client', () => {
  const service = {
    getCurrentSession: jest.fn(),
    getCurrentUser: jest.fn(),
    mapUser: jest.fn((user: any) => ({
      id: user.id,
      email: user.email ?? null,
      displayName:
        user.user_metadata?.full_name ?? user.email?.split('@')[0] ?? null,
      avatarUrl: user.user_metadata?.avatar_url ?? null,
      emailVerified: Boolean(user.email_confirmed_at),
    })),
    onAuthStateChange: jest.fn(),
    signInWithEmail: jest.fn(),
    signUpWithEmail: jest.fn(),
    signInWithGoogle: jest.fn(),
    signOut: jest.fn(),
    updateProfile: jest.fn(),
  };
  return {
    supabaseAuthService: service,
    isAuthAbortError: (error: any) =>
      error?.name === 'AbortError' || error?.isAcquireTimeout === true,
  };
});

function Probe() {
  const { user, loading } = useAuth();
  return (
    <div>
      <span data-testid="loading">{String(loading)}</span>
      <span data-testid="email">{user?.email ?? 'none'}</span>
    </div>
  );
}

const service = supabaseAuthService as unknown as {
  getCurrentSession: jest.Mock;
  getCurrentUser: jest.Mock;
  mapUser: jest.Mock;
  onAuthStateChange: jest.Mock;
};

const session = {
  user: {
    id: 'user-1',
    email: 'user@example.com',
    user_metadata: { full_name: 'Test User' },
    email_confirmed_at: '2026-01-01T00:00:00Z',
  },
};

describe('AuthProvider', () => {
  const unsubscribe = jest.fn();

  beforeEach(() => {
    jest.clearAllMocks();
    service.getCurrentSession.mockResolvedValue(null);
    service.onAuthStateChange.mockReturnValue({
      data: { subscription: { unsubscribe } },
    });
  });

  it('stops loading and renders when the session read is aborted', async () => {
    const abort = Object.assign(new Error('signal is aborted without reason'), {
      name: 'AbortError',
    });
    service.getCurrentSession.mockRejectedValue(abort);
    const warn = jest.spyOn(console, 'warn').mockImplementation(() => undefined);

    render(
      <AuthProvider>
        <Probe />
      </AuthProvider>,
    );

    await waitFor(() =>
      expect(screen.getByTestId('loading').textContent).toBe('false'),
    );
    expect(screen.getByTestId('email').textContent).toBe('none');
    // Aborted reads are expected in extension pages and are not warnings.
    expect(warn).not.toHaveBeenCalled();
    warn.mockRestore();
  });

  it('loads the stored session without a second network round-trip', async () => {
    service.getCurrentSession.mockResolvedValue(session);

    render(
      <AuthProvider>
        <Probe />
      </AuthProvider>,
    );

    await waitFor(() =>
      expect(screen.getByTestId('email').textContent).toBe('user@example.com'),
    );
    expect(service.getCurrentUser).not.toHaveBeenCalled();
    expect(screen.getByTestId('loading').textContent).toBe('false');
  });

  it('tracks sign-in and sign-out events from Supabase', async () => {
    render(
      <AuthProvider>
        <Probe />
      </AuthProvider>,
    );

    await waitFor(() =>
      expect(screen.getByTestId('loading').textContent).toBe('false'),
    );

    const listener = service.onAuthStateChange.mock.calls[0][0];
    act(() => listener('SIGNED_IN', session));
    await waitFor(() =>
      expect(screen.getByTestId('email').textContent).toBe('user@example.com'),
    );

    act(() => listener('SIGNED_OUT', null));
    await waitFor(() =>
      expect(screen.getByTestId('email').textContent).toBe('none'),
    );
  });

  it('unsubscribes from auth changes on unmount', async () => {
    const { unmount } = render(
      <AuthProvider>
        <Probe />
      </AuthProvider>,
    );

    await waitFor(() =>
      expect(screen.getByTestId('loading').textContent).toBe('false'),
    );
    unmount();
    expect(unsubscribe).toHaveBeenCalledTimes(1);
  });
});
