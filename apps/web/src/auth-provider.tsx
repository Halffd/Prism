'use client';

import { createContext, useContext, useEffect, useState, ReactNode } from 'react';
import {
  isAuthAbortError,
  supabaseAuthService,
  type AuthUser,
  type AuthResult
} from '@prism/supabase-client';
import { useRouter } from 'next/navigation';

// Define the authentication context type
interface AuthContextType {
  user: AuthUser | null;
  isAuthenticated: boolean;
  loading: boolean;
  signInWithEmail: (email: string, password: string) => Promise<AuthResult>;
  signUpWithEmail: (email: string, password: string) => Promise<AuthResult>;
  signInWithGoogle: () => Promise<AuthResult>;
  signOut: () => Promise<void>;
  updateProfile: (displayName?: string, photoURL?: string) => Promise<void>;
}

// Create the authentication context
const AuthContext = createContext<AuthContextType | undefined>(undefined);

// AuthProvider component
export function AuthProvider({ children }: { children: ReactNode }) {
  const [user, setUser] = useState<AuthUser | null>(null);
  const [loading, setLoading] = useState(true);
  const router = useRouter();

  useEffect(() => {
    let cancelled = false;

    // Subscribe before initialization so an `INITIAL_SESSION` event can
    // populate the user even if the lock-protected read below is delayed.
    const { data } = supabaseAuthService.onAuthStateChange((event, session) => {
      if (cancelled) return;
      if (
        (event === 'SIGNED_IN' ||
          event === 'INITIAL_SESSION' ||
          event === 'TOKEN_REFRESHED' ||
          event === 'USER_UPDATED') &&
        session?.user
      ) {
        setUser(supabaseAuthService.mapUser(session.user));
      } else if (event === 'SIGNED_OUT') {
        setUser(null);
      }
    });
    const subscription = data?.subscription;

    // Initialize with current user if available. A slow or aborted auth
    // read must not leave the page stuck in `loading` or surface an
    // unhandled promise rejection.
    const initializeUser = async () => {
      try {
        const session = await supabaseAuthService.getCurrentSession();
        if (!cancelled && session?.user) {
          setUser(supabaseAuthService.mapUser(session.user));
        }
      } catch (error) {
        if (!isAuthAbortError(error)) {
          console.warn('Failed to initialize authentication:', error);
        }
      } finally {
        if (!cancelled) {
          setLoading(false);
        }
      }
    };

    initializeUser();

    // Clean up subscription
    return () => {
      cancelled = true;
      subscription?.unsubscribe();
    };
  }, []);

  const signInWithEmail = async (email: string, password: string): Promise<AuthResult> => {
    const result = await supabaseAuthService.signInWithEmail(email, password);
    if (result.success && result.user) {
      setUser(result.user);
    }
    return result;
  };

  const signUpWithEmail = async (email: string, password: string): Promise<AuthResult> => {
    const result = await supabaseAuthService.signUpWithEmail(email, password);
    if (result.success && result.user) {
      setUser(result.user);
    }
    return result;
  };

  const signInWithGoogle = async (): Promise<AuthResult> => {
    const result = await supabaseAuthService.signInWithGoogle(window.location.origin + '/auth/callback');
    // For Google sign-in, we redirect, so the user object will come from the onAuthStateChange
    return result;
  };

  const signOut = async (): Promise<void> => {
    await supabaseAuthService.signOut();
    setUser(null);
    // Redirect to home or login page after sign out
    router.push('/');
  };

  const updateProfile = async (displayName?: string, avatarUrl?: string): Promise<void> => {
    await supabaseAuthService.updateProfile({ displayName, avatarUrl });
    // The user state will be updated via the onAuthStateChange listener
  };

  const value: AuthContextType = {
    user,
    isAuthenticated: !!user,
    loading,
    signInWithEmail,
    signUpWithEmail,
    signInWithGoogle,
    signOut,
    updateProfile
  };

  return (
    <AuthContext.Provider value={value}>
      {children}
    </AuthContext.Provider>
  );
}

// Custom hook to use the auth context
export function useAuth() {
  const context = useContext(AuthContext);
  if (context === undefined) {
    throw new Error('useAuth must be used within an AuthProvider');
  }
  return context;
}