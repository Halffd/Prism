import React, { useState, useEffect, useRef } from 'react';
import { useSelector, useDispatch } from 'react-redux';
import { useAuth } from '../auth-provider';
import { Icon } from '@prism/ui-components';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { Prism as SyntaxHighlighter } from 'react-syntax-highlighter';
import { atomDark } from 'react-syntax-highlighter/dist/esm/styles/prism';
import {
  saveChatHistory,
  loadChatHistory,
  getChatSessions,
  getChatSessionsDetailed,
  deleteChatSession,
  savePromptShortcut,
  getPromptShortcuts,
  deletePromptShortcut,
  getSnippets,
  updateChatSessionMeta,
  type DBChatSession,
} from '@prism/shared-db';
import type { ApiResponse, PromptShortcut, Snippet } from '@prism/shared-types';
import { matchSnippet } from '@prism/shared-types';
import { UnifiedAIClient, networkStatusService } from '@prism/api-client';
import {
  DEFAULT_IMAGE_GENERATION_MODEL,
  ImageGenerationService,
  normalizeImageGenerationModel,
} from '@prism/image-gen';
import { MAX_IMAGE_GENERATION_COUNT } from './ImageGenerationSection';
import type { Message, ContextData, AIConfig } from '@prism/shared-types';
import {
  addMessage,
  setMessages,
  setLoading,
  setCurrentSessionId,
  setSessions,
  setOpenTabs,
  setAIConfig,
  updateAIConfig,
  setContext,
  setPromptShortcuts,
  addPromptShortcut,
  updatePromptShortcut as updatePromptShortcutAction,
  deletePromptShortcut as deleteReduxPromptShortcut,
  setAvailableModels,
  setFetchingModels,
  RootState,
  AppDispatch,
} from '@prism/redux-store';
import './Popup.scss';
import { InputSection } from './InputSection';
import { HeaderSection } from './HeaderSection';
import { ImageGenerationSection } from './ImageGenerationSection';
import { MediaPanel } from '../components/MediaPanel';
import { SnippetManager } from '../components/SnippetManager';
import { IframeInjectionSection } from './IframeInjectionSection';
import { ErrorModalHost } from '../components/ErrorModal';
import { ChatTabBar } from '../chat/ChatTabBar';
import { PermissionBanner } from './PermissionBanner';
import '../chat/ChatTabs.scss';
import {
  closeTab,
  focusTab,
  initialTabState,
  loadTabState,
  openTab,
  restoreTabState,
  saveTabState,
  type ChatTabState,
} from '../chat/chat-tabs';
import { customModelOptions, resolveRequestConfig } from '../chat/custom-model';
import { SessionListPanel } from './SessionListPanel';
import { ProviderSetup } from '../components/ProviderSetup';
import {
  getProviderOptions,
  loadProviderOptions,
  type ProviderOption,
} from './provider-catalog';
import {
  modelsForProvider,
  resolveModels,
  withSelectedModel,
} from './model-cache';
import { useAutoBackup } from '../chat/use-auto-backup';
import { withFallback } from '../shared/async';

// Initialize with default settings - will be overridden by stored settings
const defaultAIConfig: AIConfig = {
  provider: 'prism-api',
  apiUrl: 'http://localhost:3000/api',
  providerKeys: {
    openai: '',
    gemini: '',
    qwen: '',
    'prism-api': '',
  },
};

let client = new UnifiedAIClient({ aiConfig: defaultAIConfig });

export function Popup() {
  const dispatch = useDispatch<AppDispatch>();
  const { messages, currentSessionId, sessions, openTabs, loading } =
    useSelector((state: RootState) => state.chat);
  const {
    config: reduxAIConfig,
    availableModels,
    fetchingModels,
  } = useSelector((state: RootState) => state.aiConfig);
  const lowSpecMode = reduxAIConfig.lowSpecMode === true;
  const { context: reduxContext } = useSelector(
    (state: RootState) => state.context,
  );
  const { shortcuts: promptShortcuts } = useSelector(
    (state: RootState) => state.prompts,
  );
  const { user, isAuthenticated, signInWithGoogle, signOut } = useAuth();

  const [input, setInput] = useState('');
  const [iframeUrl, setIframeUrl] = useState<string>('');
  const [isIframeInjected, setIsIframeInjected] = useState<boolean>(false);
  const [iframeError, setIframeError] = useState<string | null>(null);
  const [showMenu, setShowMenu] = useState(false);
  /** Shows the provider setup screen, opened from the model picker. */
  const [showProviderSetup, setShowProviderSetup] = useState(false);
  const [autoSyncEnabled, setAutoSyncEnabled] = useState(false);
  const [autoSyncIntervalId, setAutoSyncIntervalId] =
    useState<NodeJS.Timeout | null>(null);
  const [isOnline, setIsOnline] = useState(true); // Track network status
  // The provider catalogue is shared with the core; the synchronous list
  // paints immediately and the async one adds the core's labels.
  const [providerOptions, setProviderOptions] = useState<ProviderOption[]>(() =>
    getProviderOptions(),
  );
  // The stored sessions, including their tags/read/archive state.
  const [storedSessions, setStoredSessions] = useState<DBChatSession[]>([]);
  const [corruptSessions, setCorruptSessions] = useState<
    Array<{ id: string; reason: string }>
  >([]);
  const [theme, setTheme] = useState<
    'dark' | 'light' | 'high-contrast' | 'monokai' | 'material' | 'github'
  >('dark');

  // Load persisted theme from display settings
  useEffect(() => {
    const loadTheme = async () => {
      try {
        const { getSetting } = await import('@prism/shared-db');
        const settings = await getSetting<{
          theme?:
            | 'dark'
            | 'light'
            | 'high-contrast'
            | 'monokai'
            | 'material'
            | 'github';
        }>('displaySettings');
        if (settings?.theme) setTheme(settings.theme);
      } catch {
        /* keep default dark theme */
      }
    };
    loadTheme();
  }, []);

  // Monitor network status
  useEffect(() => {
    const handleNetworkStatus = (status: { online: boolean }) => {
      setIsOnline(status.online);
    };

    networkStatusService.addNetworkStatusListener(handleNetworkStatus);

    // Set initial status
    setIsOnline(networkStatusService.isCurrentlyOnline());

    return () => {
      networkStatusService.removeNetworkStatusListener(handleNetworkStatus);
    };
  }, []);

  // Auto-sync functionality
  useEffect(() => {
    if (autoSyncEnabled) {
      // Sync every 30 seconds but only when online
      const interval = setInterval(() => {
        if (networkStatusService.isCurrentlyOnline()) {
          syncFromAPI().catch(console.error);
        }
      }, 30000);

      setAutoSyncIntervalId(interval);

      return () => {
        clearInterval(interval);
      };
    }
    if (autoSyncIntervalId) {
      clearInterval(autoSyncIntervalId);
      setAutoSyncIntervalId(null);
    }
    return undefined;
  }, [autoSyncEnabled, messages]);

  const toggleAutoSync = () => {
    setAutoSyncEnabled(!autoSyncEnabled);
  };

  const [showPrompts, setShowPrompts] = useState(false);
  const [showSnippets, setShowSnippets] = useState(false);
  const [snippets, setSnippets] = useState<Snippet[]>([]);
  const [newPrompt, setNewPrompt] = useState({
    name: '',
    content: '',
    category: '',
    shortcutKey: '', // Adding shortcut key field
  });
  const [editingKeyboardShortcut, setEditingKeyboardShortcut] = useState<
    string | null
  >(null);
  const [currentKeyboardShortcut, setCurrentKeyboardShortcut] =
    useState<string>('');

  // Content sending options
  const [sendSelectedText, setSendSelectedText] = useState<boolean>(true);
  const [sendPageContents, setSendPageContents] = useState<boolean>(false);
  const [sendScreenshot, setSendScreenshot] = useState<boolean>(false);
  const [textSelectionMode, setTextSelectionMode] = useState<boolean>(false);
  const [pageContextMode, setPageContextMode] = useState<boolean>(false);
  const [pageScreenshotMode, setPageScreenshotMode] = useState<boolean>(false);
  const [clipboardMode, setClipboardMode] = useState<boolean>(false);
  const [pageInfoMode, setPageInfoMode] = useState<boolean>(false);

  // Image file upload state
  const [uploadedImages, setUploadedImages] = useState<string[]>([]);
  const [dragOver, setDragOver] = useState<boolean>(false);

  // Image generation state
  const [imageGenerationPrompt, setImageGenerationPrompt] =
    useState<string>('');
  const [generatedImages, setGeneratedImages] = useState<string[]>([]);
  const [isGeneratingImage, setIsGeneratingImage] = useState<boolean>(false);
  const [imageGenerationModel, setImageGenerationModel] = useState<string>(
    DEFAULT_IMAGE_GENERATION_MODEL,
  );
  const [imageGenerationCount, setImageGenerationCount] = useState<number>(1);
  const [imageGenerationApiKey, setImageGenerationApiKey] =
    useState<string>('');

  const [historyMissing, setHistoryMissing] = useState(false);

  // The media panel drives the capability services on the client, so it
  // needs the current instance rather than the module-level one.
  const [mediaClient, setMediaClient] = useState(client);

  const messagesEndRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    // Load AI configuration from chrome storage
    chrome.storage.local.get(['aiConfig'], (result) => {
      if (result.aiConfig) {
        try {
          let config = result.aiConfig as AIConfig;

          // Ensure providerKeys exists and has all providers
          if (!config.providerKeys) {
            config.providerKeys = {
              openai: config.apiKey || '',
              gemini: config.apiKey || '',
              qwen: config.apiKey || '',
              'prism-api': config.apiKey || config.apiUrl || '',
            };
          } else {
            // Ensure all provider keys exist
            config.providerKeys = {
              openai: config.providerKeys['openai'] || '',
              gemini: config.providerKeys['gemini'] || '',
              qwen: config.providerKeys['qwen'] || '',
              'prism-api':
                config.providerKeys['prism-api'] || config.apiUrl || '',
            };
          }

          dispatch(setAIConfig(config));
          // Update the current provider's API key in the config before creating the client
          const updatedConfig = { ...config };
          if (updatedConfig.providerKeys) {
            updatedConfig.apiKey =
              updatedConfig.providerKeys[updatedConfig.provider] || '';
            if (updatedConfig.provider === 'prism-api') {
              updatedConfig.apiUrl =
                updatedConfig.providerKeys['prism-api'] || updatedConfig.apiUrl;
            }
          }

          dispatch(setAIConfig(updatedConfig));
          client = new UnifiedAIClient({
            aiConfig: updatedConfig,
            prismApiUrl: updatedConfig.apiUrl,
          });
          setMediaClient(client);

          // Fetch available models for the current provider
          fetchAvailableModels(updatedConfig);
        } catch (error) {
          console.error('Failed to load AI config, using default:', error);
          dispatch(setAIConfig(defaultAIConfig));
          client = new UnifiedAIClient({ aiConfig: defaultAIConfig });
          setMediaClient(client);
        }
      } else {
        dispatch(setAIConfig(defaultAIConfig));
        client = new UnifiedAIClient({ aiConfig: defaultAIConfig });
      }
    });

    // Restore the open chat tabs and the conversation they show. The tab
    // state is stored across page loads, so the popup opens on the chats
    // the user was last working in rather than on an empty conversation.
    void restoreChatTabs();

    // Load chat sessions from local IndexedDB
    loadChatSessionsFromDB();

    // Load prompt shortcuts from local IndexedDB
    loadPromptShortcuts();

    // Load the snippets used for trigger expansion in the input
    loadSnippets();

    // Initialize image generation
    initializeImageGeneration();

    // Check for pending query (from context menu)
    checkPendingQuery();

    // Check for pending prompt content (from keyboard shortcut)
    checkPendingPromptContent();

    // Get current page context
    getCurrentContext();

    // Listen for messages from content script or background
    const handleMessage = (
      request: any,
      sender: any,
      sendResponse: (response: any) => void,
    ) => {
      if (request.type === 'INSERT_PROMPT_CONTENT') {
        setInput(request.content);
        return true; // Keep the message channel open for async response if needed
      }
      if (request.type === 'MODE_TOGGLED') {
        switch (request.mode) {
          case 'textSelection':
            setTextSelectionMode(request.value);
            break;
          case 'pageContext':
            setPageContextMode(request.value);
            break;
          case 'pageScreenshot':
            setPageScreenshotMode(request.value);
            break;
          case 'clipboard':
            setClipboardMode(request.value);
            break;
          case 'pageInfo':
            setPageInfoMode(request.value);
            break;
        }
        return true;
      }
      if (request.type === 'CLEAR_CHAT') {
        setMessages([]);
        return true;
      }
      if (request.type === 'RETRY_LAST_MESSAGE') {
        // Retry the last user message
        const lastUserMessage = [...messages]
          .reverse()
          .find((msg) => msg.role === 'user');
        if (lastUserMessage) {
          setInput(lastUserMessage.content);
        }
        return true;
      }
      if (request.action === 'FOCUS_INPUT') {
        // Focus the input field when requested
        setTimeout(() => {
          const inputElement = document.querySelector(
            'textarea',
          ) as HTMLTextAreaElement;
          if (inputElement) {
            inputElement.focus();
            inputElement.select();
          }
        }, 100);
        return true;
      }
      return true;
    };

    chrome.runtime.onMessage.addListener(handleMessage);

    // Listen for postMessage events from the parent frame (when in iframe mode)
    const handlePostMessage = (event: MessageEvent) => {
      if (event.source !== window.parent && event.source !== window) return;

      if (event.data && event.data.action === 'FOCUS_INPUT') {
        // Focus the input field when requested
        setTimeout(() => {
          const inputElement = document.querySelector(
            'textarea',
          ) as HTMLTextAreaElement;
          if (inputElement) {
            inputElement.focus();
            inputElement.select();
          }
        }, 100);
      }

      if (event.data && event.data.type === 'CLEAR_CHAT') {
        setMessages([]);
      }

      if (event.data && event.data.type === 'RETRY_LAST_MESSAGE') {
        // Retry the last user message
        const lastUserMessage = [...messages]
          .reverse()
          .find((msg) => msg.role === 'user');
        if (lastUserMessage) {
          setInput(lastUserMessage.content);
        }
      }
    };

    window.addEventListener('message', handlePostMessage);

    // Cleanup function to remove the listeners
    return () => {
      chrome.runtime.onMessage.removeListener(handleMessage);
      window.removeEventListener('message', handlePostMessage);
    };
  }, [dispatch]);

  // Auto-sync functionality moved to a separate effect
  useEffect(() => {
    if (autoSyncEnabled) {
      // Sync every 30 seconds but only when online
      const interval = setInterval(() => {
        if (networkStatusService.isCurrentlyOnline()) {
          syncFromAPI().catch(console.error);
        }
      }, 30000);

      setAutoSyncIntervalId(interval);

      return () => {
        clearInterval(interval);
      };
    }
    if (autoSyncIntervalId) {
      clearInterval(autoSyncIntervalId);
      setAutoSyncIntervalId(null);
    }
    return undefined;
  }, [autoSyncEnabled, messages]);

  const checkPendingPromptContent = async () => {
    const result = await chrome.storage.local.get('pendingPromptContent');
    if (result.pendingPromptContent) {
      setInput(result.pendingPromptContent);
      await chrome.storage.local.remove('pendingPromptContent');
    }
  };

  // Initialize font scaling and command prefix
  useEffect(() => {
    const initConfig = async () => {
      try {
        const result = await chrome.storage.local.get([
          'fontScale',
          'displaySettings',
        ]);
        let currentFontScale = 1.0;
        if (result.fontScale) {
          currentFontScale = Math.max(0.5, Math.min(8.0, result.fontScale)); // Clamp between 0.5 and 2.0
        }

        // Apply font scale to the document root (for the popup)
        document.documentElement.style.setProperty(
          '--font-scale',
          currentFontScale.toString(),
        );

        // Removed command prefix initialization as we're using individual prompt shortcuts instead of global prefix
      } catch (error) {
        console.warn('Could not load configuration, using defaults:', error);
      }
    };

    initConfig();
  }, []);

  // Update models when AI configuration changes
  useEffect(() => {
    fetchAvailableModels(reduxAIConfig);
  }, [reduxAIConfig.provider]); // Only re-fetch when provider changes

  // Enrich the provider list with the core's labels and default models.
  // The synchronous list is already in place, so a missing wasm package
  // or an offline start-up changes nothing.
  useEffect(() => {
    let cancelled = false;
    loadProviderOptions()
      .then((options) => {
        if (!cancelled) setProviderOptions(options);
      })
      .catch(() => {
        // The synchronous fallback is already in place.
      });
    return () => {
      cancelled = true;
    };
  }, []);

  useEffect(() => {
    scrollToBottom();
  }, [messages]);

  // Automatic local backup.
  //
  // A snapshot is written after the transcript changes and on a timer
  // while the popup is open. The hook is shared with the chat page and
  // the side panel so one surface does not own the backup behaviour.
  useAutoBackup(`${currentSessionId}:${messages.length}`);

  // Listen for tab updates to refresh context when switching between tabs
  useEffect(() => {
    const handleTabUpdate = (
      tabId: number,
      changeInfo: chrome.tabs.TabChangeInfo,
      tab: chrome.tabs.Tab,
    ) => {
      // Update context when the active tab changes
      if (changeInfo.status === 'complete' && tab.active) {
        getCurrentContext();
      }
    };

    chrome.tabs.onUpdated.addListener(handleTabUpdate);

    // Cleanup function to remove the listener
    return () => {
      chrome.tabs.onUpdated.removeListener(handleTabUpdate);
    };
  }, []);

  // Listen for AI configuration updates from the background script
  useEffect(() => {
    const handleConfigUpdate = (
      request: any,
      sender: any,
      sendResponse: (response: any) => void,
    ) => {
      if (request.type === 'UPDATE_AI_CONFIG' && request.data) {
        const config = request.data as AIConfig;

        // Ensure providerKeys exists and has all providers
        if (!config.providerKeys) {
          config.providerKeys = {
            openai: config.apiKey || '',
            gemini: config.apiKey || '',
            qwen: config.apiKey || '',
            'prism-api': config.apiKey || config.apiUrl || '',
          };
        } else {
          // Ensure all provider keys exist
          config.providerKeys = {
            openai: config.providerKeys['openai'] || '',
            gemini: config.providerKeys['gemini'] || '',
            qwen: config.providerKeys['qwen'] || '',
            'prism-api':
              config.providerKeys['prism-api'] || config.apiUrl || '',
          };
        }

        dispatch(setAIConfig(config));

        // Update the client with the new configuration
        const updatedConfig = { ...config };
        if (updatedConfig.providerKeys) {
          updatedConfig.apiKey =
            updatedConfig.providerKeys[updatedConfig.provider] || '';
          if (updatedConfig.provider === 'prism-api') {
            updatedConfig.apiUrl =
              updatedConfig.providerKeys['prism-api'] || updatedConfig.apiUrl;
          }
        }

        client = new UnifiedAIClient({
          aiConfig: updatedConfig,
          prismApiUrl: updatedConfig.apiUrl,
        });
      }
      return true; // Keep the message channel open for async response if needed
    };

    // Add the message listener
    chrome.runtime.onMessage.addListener(handleConfigUpdate);

    // Cleanup function to remove the listener
    return () => {
      chrome.runtime.onMessage.removeListener(handleConfigUpdate);
    };
  }, [dispatch]);

  /**
   * Restores the open tabs and loads the conversation of the focused tab.
   *
   * A tab whose session no longer exists is dropped, and a tab list that
   * cannot be restored falls back to a single fresh chat, so the popup
   * always opens on something usable.
   */
  const restoreChatTabs = async () => {
    try {
      const storedSessions = await getChatSessions();
      const state = await restoreTabState(
        storedSessions.map((session) => session.id),
      );

      // A chat that was never written to the database — a fresh tab from
      // the last session, for instance — is written now, so that it is a
      // real chat and not a reference to nothing.
      if (!storedSessions.some((session) => session.id === state.activeTabId)) {
        await saveChatHistory(state.activeTabId, []);
        loadChatSessionsFromDB();
      }

      dispatch(setOpenTabs(state.openTabs));
      dispatch(setCurrentSessionId(state.activeTabId));
      await loadChatHistoryFromDB(state.activeTabId);
    } catch (error) {
      console.error('Failed to restore chat tabs:', error);
      dispatch(setMessages([]));
    }
  };

  const loadChatHistoryFromDB = async (sessionId = currentSessionId) => {
    try {
      const history = await loadChatHistory(sessionId);
      dispatch(setMessages(history));
    } catch (error) {
      console.error('Failed to load chat history from database:', error);
      // Fallback to chrome storage if database fails
      const result = await chrome.storage.local.get('history');
      if (result.history) {
        dispatch(setMessages(result.history));
      } else {
        dispatch(setMessages([]));
        setHistoryMissing(true);
      }
    }
  };

  const loadChatSessionsFromDB = async () => {
    try {
      // The detailed read migrates old-shaped rows and reports the ones
      // that cannot be parsed instead of failing the whole list.
      const { sessions, corrupt } = await getChatSessionsDetailed();
      setStoredSessions(sessions);
      setCorruptSessions(corrupt);
      // Map DBChatSession to shared-types ChatSession (title optional in shared type)
      dispatch(
        setSessions(
          sessions.map((s) => ({
            id: s.id,
            userId: '', // User ID not tracked locally
            title: s.title,
            messages: [],
            createdAt: s.createdAt,
            updatedAt: s.updatedAt,
            tags: s.tags,
            read: s.read,
            archived: s.archived,
            forkedFrom: s.forkedFrom,
            forkedAtMessage: s.forkedAtMessage,
          })),
        ),
      );
    } catch (error) {
      console.error('Failed to load chat sessions:', error);
    }
  };

  /**
   * Updates the metadata of a session (tags, read state, archive state)
   * and refreshes the list.
   */
  const patchSessionMeta = async (
    sessionId: string,
    patch: {
      tags?: string[];
      read?: boolean;
      archived?: boolean;
    },
  ) => {
    try {
      await updateChatSessionMeta(sessionId, patch);
      await loadChatSessionsFromDB();
    } catch (error) {
      console.error('Failed to update session metadata:', error);
    }
  };

  const saveCurrentChatToDB = async (newMessages: Message[]) => {
    try {
      await saveChatHistory(currentSessionId, newMessages);
      // Refresh sessions list after saving
      loadChatSessionsFromDB();
    } catch (error) {
      console.error('Failed to save chat to database:', error);
    }
  };

  /**
   * Applies a change to the open tabs and stores the result.
   *
   * The stored state is the source of truth across page loads, so every
   * change goes through here rather than being written to storage from
   * several places.
   */
  const applyTabState = async (next: ChatTabState) => {
    dispatch(setOpenTabs(next.openTabs));
    dispatch(setCurrentSessionId(next.activeTabId));
    await saveTabState(next);
  };

  const switchToSession = async (sessionId: string) => {
    const state = await loadTabState();
    const base =
      state ?? initialTabState(currentSessionId || `session_${Date.now()}`);
    await applyTabState(focusTab(base, sessionId));
    try {
      const history = await loadChatHistory(sessionId);
      dispatch(setMessages(history));
    } catch (error) {
      console.error('Failed to load session:', error);
      dispatch(setMessages([]));
      setHistoryMissing(true);
    }
  };

  const createNewSession = async () => {
    const newSessionId = `session_${Date.now()}`;
    const state = await loadTabState();
    const base =
      state ?? initialTabState(currentSessionId || `session_${Date.now()}`);
    // The session is written straight away so that it exists as a chat
    // even while it is still empty. Without it the tab would be dropped
    // on the next load as a reference to a conversation that is not there.
    await saveChatHistory(newSessionId, []);
    await applyTabState(openTab(base, newSessionId));
    dispatch(setMessages([]));
    loadChatSessionsFromDB();
  };

  /** Closes a tab, leaving the conversation itself in storage. */
  const closeChatTab = async (sessionId: string) => {
    const state = await loadTabState();
    if (!state) {
      return;
    }
    const next = closeTab(state, sessionId);
    if (next === state) {
      return;
    }
    await applyTabState(next);
    if (next.activeTabId === sessionId) {
      await loadChatHistoryFromDB(next.activeTabId);
    }
  };

  const deleteSession = async (sessionId: string) => {
    if (window.confirm('Are you sure you want to delete this chat session?')) {
      try {
        await deleteChatSession(sessionId);
        loadChatSessionsFromDB();
        // A deleted conversation must not stay open as a tab.
        const state = await loadTabState();
        if (state && state.openTabs.includes(sessionId)) {
          const remaining = state.openTabs.filter((id) => id !== sessionId);
          await applyTabState(
            remaining.length === 0
              ? initialTabState(`session_${Date.now()}`)
              : {
                  openTabs: remaining,
                  activeTabId:
                    state.activeTabId === sessionId
                      ? remaining[Math.max(0, remaining.length - 1)]
                      : state.activeTabId,
                },
          );
        }
        // If we're deleting the current session, create a new one
        if (sessionId === currentSessionId) {
          await createNewSession();
        }
      } catch (error) {
        console.error('Failed to delete session:', error);
      }
    }
  };

  const loadPromptShortcuts = async () => {
    try {
      const prompts = await getPromptShortcuts();
      dispatch(setPromptShortcuts(prompts));

      // Also sync to chrome.storage.local for content script access
      if (
        typeof chrome !== 'undefined' &&
        chrome.storage &&
        chrome.storage.local
      ) {
        try {
          await chrome.storage.local.set({ promptShortcuts: prompts });
        } catch (error) {
          console.warn(
            'Could not sync prompt shortcuts to chrome.storage.local:',
            error,
          );
        }
      }
    } catch (error) {
      console.error('Failed to load prompt shortcuts:', error);
    }
  };

  /**
   * Loads the snippets and mirrors them into `chrome.storage.local`.
   *
   * The content script cannot read IndexedDB, so the mirror is what lets a
   * snippet expand in the host page as well as in the popup.
   */
  const loadSnippets = async () => {
    try {
      const loaded = await getSnippets();
      setSnippets(loaded);

      if (
        typeof chrome !== 'undefined' &&
        chrome.storage &&
        chrome.storage.local
      ) {
        try {
          await chrome.storage.local.set({ prismSnippets: loaded });
        } catch (error) {
          console.warn(
            'Could not sync snippets to chrome.storage.local:',
            error,
          );
        }
      }
    } catch (error) {
      console.error('Failed to load snippets:', error);
    }
  };

  const savePromptShortcutToDB = async (prompt: PromptShortcut) => {
    try {
      await savePromptShortcut(prompt);
      dispatch(addPromptShortcut(prompt)); // Add to Redux store
      loadPromptShortcuts(); // Refresh the list to sync with storage
    } catch (error) {
      console.error('Failed to save prompt shortcut:', error);
    }
  };

  const deletePromptShortcutFromDB = async (promptId: string) => {
    if (
      window.confirm('Are you sure you want to delete this prompt shortcut?')
    ) {
      try {
        await deletePromptShortcut(promptId);
        dispatch(deleteReduxPromptShortcut(promptId)); // Remove from Redux store
        loadPromptShortcuts(); // Refresh the list to sync with storage
      } catch (error) {
        console.error('Failed to delete prompt shortcut:', error);
      }
    }
  };

  const addNewPrompt = () => {
    if (newPrompt.name && newPrompt.content) {
      const prompt: PromptShortcut = {
        id: `prompt_${Date.now()}`,
        name: newPrompt.name,
        content: newPrompt.content,
        category: newPrompt.category || 'General',
        shortcutKey: newPrompt.shortcutKey || undefined,
        createdAt: Date.now(),
      };
      savePromptShortcutToDB(prompt);
      setNewPrompt({ name: '', content: '', category: '', shortcutKey: '' });
    }
  };

  const updatePromptShortcut = async (
    id: string,
    updates: Partial<PromptShortcut>,
  ) => {
    try {
      // Get the current prompt
      const currentPrompt = promptShortcuts.find((p) => p.id === id);
      if (!currentPrompt) return;

      const updatedPrompt = { ...currentPrompt, ...updates };
      await savePromptShortcut(updatedPrompt);
      dispatch(updatePromptShortcutAction(id, updates)); // Update in Redux store (action creator)
      loadPromptShortcuts(); // Refresh the list to sync with storage
    } catch (error) {
      console.error('Failed to update prompt shortcut:', error);
    }
  };

  const assignKeyboardShortcut = (promptId: string) => {
    setEditingKeyboardShortcut(promptId);
    setCurrentKeyboardShortcut('');
  };

  const saveKeyboardShortcut = () => {
    if (editingKeyboardShortcut && currentKeyboardShortcut) {
      updatePromptShortcut(editingKeyboardShortcut, {
        keyboardShortcut: currentKeyboardShortcut,
      });
      setEditingKeyboardShortcut(null);
      setCurrentKeyboardShortcut('');
    }
  };

  // Content sending functions
  const getSelectedText = async (): Promise<string> => {
    try {
      const [tab] = await chrome.tabs.query({
        active: true,
        currentWindow: true,
      });
      const tabId = tab.id;
      if (tabId !== undefined) {
        const result = await withFallback(
          () =>
            chrome.tabs.sendMessage(tabId, {
              type: 'GET_SELECTED_TEXT',
            }) as unknown as Promise<{ text?: string } | undefined>,
          1000,
          undefined,
        );
        return result?.text || '';
      }
      return '';
    } catch (error) {
      console.error('Error getting selected text:', error);
      return '';
    }
  };

  const getPageContents = async (): Promise<string> => {
    try {
      // Load extension settings to get token limits
      const result = await chrome.storage.local.get(['displaySettings']);
      const settings = result.displaySettings;
      const pageContentTokenLimit = settings?.pageContentTokenLimit || 20000;

      const [tab] = await chrome.tabs.query({
        active: true,
        currentWindow: true,
      });
      const tabId = tab.id;
      if (tabId !== undefined) {
        const result = await withFallback(
          () =>
            chrome.tabs.sendMessage(tabId, {
              type: 'GET_PAGE_CONTENTS_WITH_LIMIT',
              tokenLimit: pageContentTokenLimit,
            }) as unknown as Promise<{ content?: string } | undefined>,
          1000,
          undefined,
        );
        return result?.content || '';
      }
      return '';
    } catch (error) {
      console.error('Error getting page contents:', error);
      return '';
    }
  };

  const getScreenshot = async (): Promise<string> => {
    try {
      const [tab] = await chrome.tabs.query({
        active: true,
        currentWindow: true,
      });
      if (tab.id) {
        // Capture the visible part of the current tab
        const screenshot = await chrome.tabs.captureVisibleTab(undefined, {
          format: 'png',
        });
        return screenshot;
      }
      return '';
    } catch (error) {
      console.error('Error getting screenshot:', error);
      return '';
    }
  };

  // Image generation functions
  const initializeImageGeneration = () => {
    // Load image generation config from storage
    chrome.storage.local.get(
      ['imageGenApiKey', 'imageGenModel', 'imageGenCount'],
      (result) => {
        if (result.imageGenApiKey) {
          setImageGenerationApiKey(result.imageGenApiKey);
        }
        if (result.imageGenModel) {
          setImageGenerationModel(
            normalizeImageGenerationModel(result.imageGenModel),
          );
        }
        if (typeof result.imageGenCount === 'number') {
          setImageGenerationCount(
            Math.min(
              MAX_IMAGE_GENERATION_COUNT,
              Math.max(1, Math.floor(result.imageGenCount)),
            ),
          );
        }
      },
    );
  };

  const generateImage = async () => {
    if (!imageGenerationPrompt.trim() || !imageGenerationApiKey) {
      alert('Please enter a prompt and API key');
      return;
    }

    const requestedCount = Math.min(
      MAX_IMAGE_GENERATION_COUNT,
      Math.max(1, Math.floor(imageGenerationCount)),
    );

    setIsGeneratingImage(true);
    setGeneratedImages([]);

    try {
      const service = new ImageGenerationService({
        model: imageGenerationModel,
        apiKey: imageGenerationApiKey,
      });

      const settled = await Promise.allSettled(
        Array.from({ length: requestedCount }, () =>
          service.generateImage(imageGenerationPrompt),
        ),
      );

      const urls = settled
        .filter(
          (
            outcome,
          ): outcome is PromiseFulfilledResult<
            Awaited<ReturnType<typeof service.generateImage>>
          > => outcome.status === 'fulfilled',
        )
        .map((outcome) => outcome.value.imageUrl);

      if (urls.length === 0) {
        const failure =
          settled.find(
            (outcome): outcome is PromiseRejectedResult =>
              outcome.status === 'rejected',
          ) ?? null;
        throw failure?.reason instanceof Error
          ? failure.reason
          : new Error('No image was generated.');
      }

      setGeneratedImages(urls);

      // Add the generated images to the chat as one assistant message.
      const imageMessage: Message = {
        id: `img_${Date.now()}`,
        role: 'assistant',
        content:
          urls.length === 1
            ? `Generated image for: "${imageGenerationPrompt}"`
            : `Generated ${urls.length} images for: "${imageGenerationPrompt}"`,
        images: urls,
        timestamp: Date.now(),
        context: reduxContext ?? undefined,
      };

      // Add the image message to the chat and store the transcript.
      const newMessages = [...messages, imageMessage];
      dispatch(addMessage(imageMessage));
      await saveCurrentChatToDB(newMessages);

      // Save the image generation config
      await chrome.storage.local.set({
        imageGenApiKey: imageGenerationApiKey,
        imageGenModel: imageGenerationModel,
        imageGenCount: requestedCount,
      });
    } catch (error) {
      console.error('Error generating image:', error);
      alert('Error generating image: ' + (error as Error).message);
    } finally {
      setIsGeneratingImage(false);
    }
  };

  const saveImageGenerationConfig = async () => {
    await chrome.storage.local.set({
      imageGenApiKey: imageGenerationApiKey,
      imageGenModel: imageGenerationModel,
      imageGenCount: imageGenerationCount,
    });
  };
  void saveImageGenerationConfig;

  const usePrompt = (content: string) => {
    setInput(content);
    setShowPrompts(false);
  };

  // Handle keyboard shortcuts for commands and prompts
  useEffect(() => {
    const handleKeyDown = (e: KeyboardEvent) => {
      // If we're assigning a shortcut, capture the key combination
      if (editingKeyboardShortcut) {
        e.preventDefault();
        e.stopPropagation();

        let keys: string[] = [];
        if (e.ctrlKey) keys.push('Ctrl');
        if (e.metaKey) keys.push('Cmd'); // For Mac
        if (e.altKey) keys.push('Alt');
        if (e.shiftKey) keys.push('Shift');

        // Only add the key if it's not already in the array and it's a valid key
        if (e.key && !['Control', 'Meta', 'Alt', 'Shift'].includes(e.key)) {
          keys.push(e.key);
        }

        setCurrentKeyboardShortcut(keys.join('+'));
        return;
      }

      // Check for keyboard shortcuts for prompt shortcuts first.
      // Supports multiple bindings per prompt (keyboardShortcuts) as well as
      // the legacy single keyboardShortcut string.
      const activeShortcut = promptShortcuts.find((prompt) => {
        const candidates = [
          prompt.keyboardShortcut,
          ...(prompt.keyboardShortcuts ?? []),
        ].filter((s): s is string => !!s);

        return candidates.some((combo) => {
          const parts = combo
            .split('+')
            .map((p) => p.trim().toLowerCase())
            .filter(Boolean);
          const key = parts.pop() ?? '';
          const wantsCtrl = parts.includes('ctrl') || parts.includes('cmd');
          const wantsShift = parts.includes('shift');
          const wantsAlt = parts.includes('alt');

          const gotCtrl = e.ctrlKey || e.metaKey;
          const gotShift = e.shiftKey;
          const gotAlt = e.altKey;

          return (
            e.key.toLowerCase() === key &&
            gotCtrl === wantsCtrl &&
            gotShift === wantsShift &&
            gotAlt === wantsAlt
          );
        });
      });

      if (activeShortcut) {
        e.preventDefault();
        setInput(activeShortcut.content);
        return;
      }

      // Check for content sending option toggles
      if (e.ctrlKey && e.shiftKey) {
        if (e.key.toLowerCase() === 't') {
          e.preventDefault();
          setSendSelectedText((prev) => !prev);
        } else if (e.key.toLowerCase() === 'g') {
          // The browser reserves `Ctrl+Shift+P` for the extension's own
          // "open the popup" command, so the page-context toggle uses
          // `Ctrl+Shift+G` — the same combo the page-level hotkey uses.
          e.preventDefault();
          setSendPageContents((prev) => !prev);
        } else if (e.key.toLowerCase() === 's') {
          e.preventDefault();
          setSendScreenshot((prev) => !prev);
        }
      }

      // Check for slash commands (e.g., /fix) - updated to use individual prompt shortcuts
      if (e.key === 'Enter') {
        const trimmedInput = input.trim();

        // Look for a prompt with shortcutKey that matches the entire input
        const prompt = promptShortcuts.find(
          (p) => p.shortcutKey === trimmedInput,
        );

        if (prompt) {
          e.preventDefault(); // Prevent sending the message

          // Replace the command with the prompt content
          const newInput = prompt.content;
          setInput(newInput);

          // After updating the input, send the message
          setTimeout(() => {
            sendMessage();
          }, 0);
          return;
        }
      }

      // Expand a snippet when its trigger is typed in the input. The same
      // matcher the content script uses decides when a trigger fires, so a
      // snippet behaves identically in the popup and on the page.
      if (e.key.length === 1) {
        const typed = input + e.key;
        const snippetMatch = matchSnippet(typed, snippets);

        if (snippetMatch) {
          e.preventDefault();

          const triggerMode = snippetMatch.snippet.triggerMode ?? 'standalone';
          const replacement =
            snippetMatch.snippet.expansionMode === 'html' &&
            snippetMatch.snippet.html
              ? snippetMatch.snippet.html
              : snippetMatch.snippet.text;

          if (triggerMode === 'standalone') {
            setInput(replacement);
          } else {
            const index = typed.indexOf(snippetMatch.snippet.shortcut);
            setInput(
              typed.slice(0, index) +
                replacement +
                typed.slice(index + snippetMatch.snippet.shortcut.length),
            );
          }
          return;
        }
      }

      // Check for font size adjustment with + and - keys
      if (e.key === '+' || e.key === '=' || e.key === 'Add') {
        e.preventDefault();
        adjustFontSize(0.1);
      } else if (e.key === '-' || e.key === 'Subtract') {
        e.preventDefault();
        adjustFontSize(-0.1);
      }
    };

    // Function to adjust font size
    const adjustFontSize = async (delta: number) => {
      try {
        const result = await chrome.storage.local.get(['fontScale']);
        let currentFontScale = result.fontScale || 1.0;

        // Calculate new scale and clamp between 0.5 and 2.0
        currentFontScale = Math.max(
          0.5,
          Math.min(8.0, currentFontScale + delta),
        );

        // Apply font scale to the document root (for the popup)
        document.documentElement.style.setProperty(
          '--font-scale',
          currentFontScale.toString(),
        );

        // Save the new font scale to storage
        await chrome.storage.local.set({ fontScale: currentFontScale });

        // Also update the content script if possible
        try {
          // Send message to content script to update font scale on the page
          const [tab] = await chrome.tabs.query({
            active: true,
            currentWindow: true,
          });
          if (tab.id) {
            chrome.tabs.sendMessage(tab.id, {
              type: 'UPDATE_FONT_SCALE',
              scale: currentFontScale,
            });
          }
        } catch (contentError) {
          // If content script communication fails, just update the popup
          console.warn(
            'Could not update content script font scale:',
            contentError,
          );
        }
      } catch (error) {
        console.error('Error adjusting font size:', error);
      }
    };

    window.addEventListener('keydown', handleKeyDown);
    return () => window.removeEventListener('keydown', handleKeyDown);
  }, [input, promptShortcuts, snippets, editingKeyboardShortcut]);

  // Image upload handling
  const handleImageUpload = (e: Event) => {
    const files = (e.target as HTMLInputElement).files;
    if (files && files.length > 0) {
      const file = files[0];
      if (!file.type.startsWith('image/')) {
        alert('Please select an image file');
        return;
      }

      const reader = new FileReader();
      reader.onload = (event) => {
        const imageData = event.target?.result as string;
        setUploadedImages((prev) => [...prev, imageData]);
      };
      reader.readAsDataURL(file);
    }
  };

  const removeImage = (index: number) => {
    setUploadedImages((prev) => prev.filter((_, i) => i !== index));
  };

  const addImageToInput = () => {
    const input = document.createElement('input');
    input.type = 'file';
    input.accept = 'image/*';
    input.onchange = handleImageUpload;
    input.click();
  };

  const handlePasteImage = (e: React.ClipboardEvent) => {
    const items = e.clipboardData?.items;
    if (!items) return;

    for (const item of Array.from(items)) {
      if (item.type.startsWith('image/')) {
        e.preventDefault();
        const file = item.getAsFile();
        if (file) {
          const reader = new FileReader();
          reader.onload = (event) => {
            const imageData = event.target?.result as string;
            setUploadedImages((prev) => [...prev, imageData]);
          };
          reader.readAsDataURL(file);
        }
        return;
      }
    }
  };

  const handleDrop = (e: React.DragEvent) => {
    e.preventDefault();
    e.stopPropagation();
    setDragOver(false);

    const files = e.dataTransfer?.files;
    if (!files) return;

    for (const file of Array.from(files)) {
      if (file.type.startsWith('image/')) {
        const reader = new FileReader();
        reader.onload = (event) => {
          const imageData = event.target?.result as string;
          setUploadedImages((prev) => [...prev, imageData]);
        };
        reader.readAsDataURL(file);
      }
    }
  };

  const handleDragOver = (e: React.DragEvent) => {
    e.preventDefault();
    e.stopPropagation();
    setDragOver(true);
  };

  const handleDragLeave = (e: React.DragEvent) => {
    e.preventDefault();
    e.stopPropagation();
    setDragOver(false);
  };

  const handleVoiceTranscript = (text: string) => {
    setInput((prev) => prev + (prev ? ' ' : '') + text);
  };

  const [speaking, setSpeaking] = useState<string | null>(null);
  const audioRef = useRef<HTMLAudioElement | null>(null);

  const speakMessage = async (msg: Message) => {
    if (speaking === msg.id) {
      if (audioRef.current) {
        audioRef.current.pause();
        audioRef.current = null;
      }
      if ('speechSynthesis' in window) {
        window.speechSynthesis.cancel();
      }
      setSpeaking(null);
      return;
    }

    if (audioRef.current) {
      audioRef.current.pause();
      audioRef.current = null;
    }
    if ('speechSynthesis' in window) {
      window.speechSynthesis.cancel();
    }

    if (client && reduxAIConfig.providerKeys?.['openai']) {
      try {
        const result = await client.textToSpeech(msg.content, {
          voice: 'alloy',
          responseFormat: 'mp3',
        });
        if (result.success && result.data) {
          const url = URL.createObjectURL(result.data.audio);
          const audio = new Audio(url);
          audioRef.current = audio;
          setSpeaking(msg.id);
          audio.onended = () => {
            setSpeaking(null);
            URL.revokeObjectURL(url);
            audioRef.current = null;
          };
          audio.play();
          return;
        }
      } catch {}
    }

    if ('speechSynthesis' in window) {
      const utterance = new SpeechSynthesisUtterance(msg.content);
      utterance.onend = () => setSpeaking(null);
      utterance.onerror = () => setSpeaking(null);
      setSpeaking(msg.id);
      window.speechSynthesis.speak(utterance);
    }
  };

  const checkPendingQuery = async () => {
    const result = await chrome.storage.local.get('pendingQuery');
    if (result.pendingQuery) {
      setInput(result.pendingQuery);
      await chrome.storage.local.remove('pendingQuery');
    }
  };

  const getCurrentContext = async (): Promise<ContextData | null> => {
    try {
      const [tab] = await chrome.tabs.query({
        active: true,
        currentWindow: true,
      });

      const tabId = tab.id;
      if (tabId !== undefined) {
        const response = await withFallback(
          () =>
            chrome.runtime.sendMessage({
              type: 'GET_CONTEXT',
            }) as unknown as Promise<
              (ContextData & { error?: string }) | undefined
            >,
          1500,
          undefined,
        );

        if (response && !response.error) {
          dispatch(setContext(response));
          return response;
        }
      }
      return reduxContext; // Return current context if couldn't get fresh one
    } catch (error) {
      console.error('Error getting context:', error);
      return reduxContext; // Return current context on error
    }
  };

  const fetchAvailableModels = async (config: AIConfig) => {
    setFetchingModels(true);
    try {
      // A selected custom model is addressed at its own endpoint, so its
      // model list comes from there and not from the hosted provider that
      // happens to be selected in the provider list.
      const customOptions = customModelOptions(config);
      if (customOptions.length > 0) {
        setAvailableModels(customOptions);
        return;
      }

      // The network fetch may fail (no key, no network, provider down).
      // The resolver then falls back to the locally cached list for the
      // provider, so model selection keeps working offline.
      const { models } = await resolveModels(config, async (current) => {
        const tempClient = new UnifiedAIClient({
          aiConfig: current,
          prismApiUrl: current.apiUrl,
        });
        return tempClient.getAvailableModels();
      });
      setAvailableModels(withSelectedModel(models, config.model));
    } catch (error) {
      console.error('Error fetching available models:', error);
      const cached = await modelsForProvider(config);
      setAvailableModels(withSelectedModel(cached, config.model));
    } finally {
      setFetchingModels(false);
    }
  };

  const updateModel = (model: string) => {
    const updatedConfig = { ...reduxAIConfig, model };
    dispatch(updateAIConfig(updatedConfig));
    client.updateAIConfig(updatedConfig);

    // Save the updated config to chrome storage
    chrome.storage.local.set({ aiConfig: updatedConfig });
  };

  const injectIframe = async () => {
    if (!iframeUrl.trim()) {
      setIframeError('Please enter a URL');
      return;
    }

    try {
      // Validate URL
      let url;
      try {
        url = new URL(iframeUrl);
      } catch {
        // If not a full URL, try adding https://
        url = new URL(`https://${iframeUrl}`);
      }

      // Check if iframe already exists
      const existingIframe = document.getElementById('prism-injected-iframe');
      if (existingIframe) {
        existingIframe.remove();
      }

      // Create iframe container if it doesn't exist
      let iframeContainer = document.getElementById('prism-iframe-container');
      if (!iframeContainer) {
        iframeContainer = document.createElement('div');
        iframeContainer.id = 'prism-iframe-container';
        iframeContainer.style.cssText = `
          position: fixed;
          top: 50%;
          left: 50%;
          transform: translate(-50%, -50%);
          width: 80vw;
          height: 80vh;
          z-index: 999999;
          background: white;
          border: 2px solid #8b5cf6;
          border-radius: 8px;
          box-shadow: 0 10px 25px rgba(0, 0, 0, 0.3);
        `;

        // Add close button
        const closeBtn = document.createElement('button');
        closeBtn.textContent = '✕';
        closeBtn.style.cssText = `
          position: absolute;
          top: 10px;
          right: 10px;
          background: #ef4444;
          color: white;
          border: none;
          border-radius: 50%;
          width: 30px;
          height: 30px;
          cursor: pointer;
          z-index: 1000000;
        `;
        closeBtn.onclick = () => removeIframe();
        iframeContainer.appendChild(closeBtn);

        // Add iframe
        const iframe = document.createElement('iframe');
        iframe.id = 'prism-injected-iframe';
        iframe.src = url.toString();
        iframe.style.cssText = `
          width: 100%;
          height: 100%;
          border: none;
          border-radius: 8px;
        `;

        iframeContainer.appendChild(iframe);
        document.body.appendChild(iframeContainer);

        setIsIframeInjected(true);
        setIframeError(null);
      } else {
        // If container exists, just update the iframe src
        const iframe = document.getElementById(
          'prism-injected-iframe',
        ) as HTMLIFrameElement | null;
        if (iframe) {
          iframe.src = url.toString();
        }
        setIsIframeInjected(true);
        setIframeError(null);
      }
    } catch (error) {
      console.error('Error injecting iframe:', error);
      setIframeError('Invalid URL. Please check the URL and try again.');
    }
  };

  const removeIframe = () => {
    const iframeContainer = document.getElementById('prism-iframe-container');
    if (iframeContainer) {
      iframeContainer.remove();
    }
    setIsIframeInjected(false);
    setIframeError(null);
  };

  // Simple token estimation function (roughly 1 token = 4 characters or 1 word)
  const estimateTokenCount = (text: string): number => {
    if (!text || text.length === 0) return 0;

    // Simple estimation: split by whitespace
    const words = text
      .trim()
      .split(/\s+/)
      .filter((word) => word.length > 0);
    // Rough estimation: about 1 token per word, but longer words might be multiple tokens
    let tokenCount = 0;
    for (const word of words) {
      // For longer words, count as multiple tokens (common in tokenizers)
      if (word.length <= 4) {
        tokenCount += 1;
      } else {
        // Estimate: 1 token per 4-5 characters
        tokenCount += Math.ceil(word.length / 4);
      }
    }
    return Math.max(1, tokenCount);
  };

  const showChatResult = async (sessionId: string) => {
    // The in-page iframe is the primary surface: it keeps the popup
    // transcript visible and opens the same session with its tabs,
    // model controls and metrics. Restricted pages have no content
    // script, so fall back to a normal chat tab in that case.
    const [tab] = await chrome.tabs.query({
      active: true,
      currentWindow: true,
    });
    const tabId = tab?.id;
    if (tabId !== undefined) {
      const injected = await withFallback<{ success?: boolean } | undefined>(
        () =>
          chrome.tabs.sendMessage(tabId, {
            type: 'INJECT_IFRAME_CHAT',
            sessionId,
          }) as unknown as Promise<{ success?: boolean }>,
        800,
        undefined,
      );
      if (injected?.success) return;
    }

    const opened = chrome.runtime.sendMessage({
      type: 'OPEN_CHAT_SESSION',
      sessionId,
    }) as unknown as Promise<void> | void;
    void Promise.resolve(opened).catch(() => {
      // The popup transcript remains visible when neither surface can
      // be opened (for example from a restricted context).
    });
  };

  const sendMessage = async () => {
    if (!input.trim() && uploadedImages.length === 0) return;

    // Get fresh context before sending the message
    const freshContext = await getCurrentContext();

    // Load extension settings to get token limits
    const result = await chrome.storage.local.get(['displaySettings']);
    const settings = result.displaySettings;
    const totalMessageTokenLimit = settings?.totalMessageTokenLimit || 20000;

    // Construct the content based on selected options
    let fullInput = input;
    let additionalContext = '';

    let selectedText = '';
    let pageContents = '';

    // Check if any mode is active and include the appropriate content
    if (sendSelectedText || textSelectionMode) {
      selectedText = await getSelectedText();
      if (selectedText) {
        additionalContext += `\n--- Selected Text ---\n${selectedText}\n`;
      }
    }

    if (sendPageContents || pageContextMode) {
      pageContents = await getPageContents();
      if (pageContents) {
        additionalContext += `\n--- Page Contents ---\n${pageContents}\n`;
      }
    }

    let screenshotImages: string[] = [];
    if (sendScreenshot || pageScreenshotMode) {
      const screenshot = await getScreenshot();
      if (screenshot) {
        screenshotImages.push(screenshot);
      }
    }

    if (clipboardMode) {
      try {
        const clipboardText = await navigator.clipboard.readText();
        if (clipboardText) {
          additionalContext += `\n--- Clipboard Content ---\n${clipboardText}\n`;
        }
      } catch (error) {
        console.warn('Could not read clipboard content:', error);
      }
    }

    if (pageInfoMode) {
      additionalContext += `\n--- Page Info ---\nURL: ${window.location.href}\nTitle: ${document.title}\n`;
    }

    // Combine input and context
    if (additionalContext.trim()) {
      fullInput = `${input}\n${additionalContext}`;
    }

    // Calculate total tokens to ensure we're within the limit
    const totalTokens = estimateTokenCount(fullInput);

    if (totalTokens > totalMessageTokenLimit) {
      alert(
        `Message exceeds token limit. Current: ${totalTokens} tokens, Limit: ${totalMessageTokenLimit} tokens. Please reduce the message size.`,
      );
      return;
    }

    const userMessage: Message = {
      id: Date.now().toString(),
      role: 'user',
      content: fullInput,
      images:
        [...uploadedImages, ...screenshotImages].length > 0
          ? [...uploadedImages, ...screenshotImages]
          : undefined,
      timestamp: Date.now(),
      tokens: totalTokens,
      context: freshContext ?? undefined,
    };

    dispatch(addMessage(userMessage));
    setInput('');
    setUploadedImages([]); // Clear uploaded images after sending
    // Reset all mode states after sending
    setTextSelectionMode(false);
    setPageContextMode(false);
    setPageScreenshotMode(false);
    setClipboardMode(false);
    setPageInfoMode(false);
    // Save to database before attempting to send, ensuring offline persistence
    await saveCurrentChatToDB([...messages, userMessage]);

    try {
      // Load extension settings to get system prompt
      const settingsResult = await chrome.storage.local.get([
        'displaySettings',
      ]);
      const systemPrompt = settingsResult.displaySettings?.systemPrompt || '';

      // Prepare the conversation history with system prompt if available
      let conversationHistory = [...messages];

      // Add system prompt as the first message if it exists and not already present
      if (systemPrompt && messages.length === 0) {
        const systemMessage: Message = {
          id: 'system-prompt',
          role: 'system',
          content: systemPrompt,
          timestamp: Date.now(),
        };
        conversationHistory = [systemMessage, ...conversationHistory];
      } else if (systemPrompt && messages[0]?.role !== 'system') {
        // If system prompt exists but is not the first message, add it
        const systemMessage: Message = {
          id: 'system-prompt',
          role: 'system',
          content: systemPrompt,
          timestamp: Date.now(),
        };
        conversationHistory = [systemMessage, ...conversationHistory];
      }

      // Update the client with the current AI config (including model).
      // A selected custom model is resolved here so that the request is
      // addressed at the user's own endpoint instead of the hosted provider
      // that happens to be selected in the provider list.
      client.updateAIConfig(resolveRequestConfig(reduxAIConfig));

      // Try to send the message using the client (which handles online/offline)
      const response = await withFallback<ApiResponse<Message>>(
        () =>
          client.sendMessage(
            fullInput,
            freshContext ?? undefined,
            currentSessionId,
            undefined,
            conversationHistory,
          ),
        30000,
        { success: false, error: 'AI request timed out. Try again.' },
      );

      if (response && response.success && response.data) {
        dispatch(addMessage(response.data));

        // Save to local IndexedDB to ensure persistence
        await saveCurrentChatToDB([...messages, userMessage, response.data]);
        await showChatResult(currentSessionId);
      } else {
        // Handle error response
        console.error('Message failed:', response?.error || 'Unknown error');
        // Add an error message to the chat
        const errorMessage: Message = {
          id: `error_${Date.now()}`,
          role: 'assistant',
          content: `Error: ${response?.error || 'Failed to get response from AI'}`,
          timestamp: Date.now(),
          context: freshContext ?? undefined,
        };
        dispatch(addMessage(errorMessage));
        await saveCurrentChatToDB([...messages, userMessage, errorMessage]);
        await showChatResult(currentSessionId);
      }
    } catch (error) {
      console.error('Error sending message:', error);
      // Add an error message to the chat
      const errorMessage: Message = {
        id: `error_${Date.now()}`,
        role: 'assistant',
        content: `Error: ${(error as Error).message || 'Failed to send message to AI'}`,
        timestamp: Date.now(),
        context: freshContext ?? undefined,
      };
      dispatch(addMessage(errorMessage));
      await saveCurrentChatToDB([...messages, userMessage, errorMessage]);
      await showChatResult(currentSessionId);
    } finally {
      dispatch(setLoading(false));
    }
  };

  const clearHistory = async () => {
    dispatch(setMessages([]));
    await saveCurrentChatToDB([]);
  };

  const syncToAPI = async () => {
    try {
      // Get API configuration
      const result = await chrome.storage.local.get(['aiConfig']);
      const aiConfig = result.aiConfig;

      // Set up API client
      const apiClient = new UnifiedAIClient({
        aiConfig: aiConfig,
        prismApiUrl: aiConfig?.apiUrl || process.env.NEXT_PUBLIC_API_URL,
      });

      // Sync messages
      const syncMessagesResult = await apiClient.syncMessages(messages);
      if (!syncMessagesResult.success) {
        console.error('Failed to sync messages:', syncMessagesResult.error);
        alert(`Failed to sync messages: ${syncMessagesResult.error}`);
        return;
      }

      // Sync sessions (get all sessions from Redux state)
      // For now, we'll just sync the current session info and all messages
      const syncSessionsResult = await apiClient.syncSessions([
        {
          id: currentSessionId,
          userId: '', // This will be set by the server
          messages: messages,
          createdAt: Date.now(), // This will also be set by the server
          updatedAt: Date.now(),
        },
      ]);
      if (!syncSessionsResult.success) {
        console.error('Failed to sync sessions:', syncSessionsResult.error);
        alert(`Failed to sync sessions: ${syncSessionsResult.error}`);
        return;
      }

      // Sync prompts (get from Redux state or local state)
      // For now, we'll get them from chrome storage
      const promptShortcutsResult = await getPromptShortcuts();
      const syncPromptsResult = await apiClient.syncPrompts(
        promptShortcutsResult,
      );
      if (!syncPromptsResult.success) {
        console.error('Failed to sync prompts:', syncPromptsResult.error);
        alert(`Failed to sync prompts: ${syncPromptsResult.error}`);
        return;
      }

      alert('Successfully synced to API!');
    } catch (error) {
      console.error('Error syncing to API:', error);
      alert(`Error syncing to API: ${error}`);
    }
  };

  const syncFromAPI = async () => {
    try {
      // Get API configuration
      const result = await chrome.storage.local.get(['aiConfig']);
      const aiConfig = result.aiConfig;

      // Set up API client
      const apiClient = new UnifiedAIClient({
        aiConfig: aiConfig,
        prismApiUrl: aiConfig?.apiUrl || process.env.NEXT_PUBLIC_API_URL,
      });

      // Get synced data from API
      const syncedDataResult = await apiClient.getSyncedData();
      if (!syncedDataResult.success) {
        console.error('Failed to get synced data:', syncedDataResult.error);
        alert(`Failed to get synced data: ${syncedDataResult.error}`);
        return;
      }

      // Update messages
      if (syncedDataResult.data?.messages) {
        dispatch(setMessages(syncedDataResult.data.messages));
      }

      // Update sessions
      if (syncedDataResult.data?.sessions) {
        dispatch(setSessions(syncedDataResult.data.sessions));
      }

      // Update prompt shortcuts if available
      if (syncedDataResult.data?.prompts) {
        // Process and save prompts to local storage
        for (const prompt of syncedDataResult.data.prompts) {
          await savePromptShortcut(prompt);
        }
      }

      alert('Successfully synced from API!');
    } catch (error) {
      console.error('Error syncing from API:', error);
      alert(`Error syncing from API: ${error}`);
    }
  };

  const scrollToBottom = () => {
    messagesEndRef.current?.scrollIntoView({
      behavior: lowSpecMode ? 'auto' : 'smooth',
    });
  };

  const renderMenu = () => (
    <div className="menu-overlay">
      <div className="menu-panel">
        <div className="menu-header">
          <h2>Navigation Menu</h2>
          <button onClick={() => setShowMenu(false)} className="close-btn">
            ✕
          </button>
        </div>

        <div className="menu-content">
          <div className="menu-section">
            <h3>Chat Sessions</h3>
            <div className="session-list">
              <button
                className="session-item new-session-btn"
                onClick={() => {
                  createNewSession();
                  setShowMenu(false);
                }}
              >
                + New Chat
              </button>
            </div>
            <SessionListPanel
              sessions={storedSessions}
              currentSessionId={currentSessionId}
              corruptSessions={corruptSessions}
              onSelect={(sessionId) => {
                void switchToSession(sessionId);
                setShowMenu(false);
              }}
              onDelete={(sessionId) => void deleteSession(sessionId)}
              onToggleRead={(sessionId, read) =>
                void patchSessionMeta(sessionId, { read })
              }
              onToggleArchive={(sessionId, archived) =>
                void patchSessionMeta(sessionId, { archived })
              }
              onSetTags={(sessionId, tags) =>
                void patchSessionMeta(sessionId, { tags })
              }
              onRefresh={() => void loadChatSessionsFromDB()}
              onOpenPage={(sessionId) => {
                const opened = chrome.runtime.sendMessage({
                  type: 'OPEN_CHAT_SESSION',
                  sessionId,
                }) as unknown as Promise<void> | void;
                void Promise.resolve(opened).catch(() => {
                  // The session list remains the fallback when the
                  // background service worker cannot open a page.
                });
                setShowMenu(false);
              }}
            />
          </div>

          <div className="menu-section">
            <h3>Quick Actions</h3>
            <button className="menu-action-btn" onClick={clearHistory}>
              Clear Current Chat
            </button>
            <button
              className="menu-action-btn"
              onClick={() => {
                setShowPrompts(true);
                setShowMenu(false);
              }}
            >
              Prompt Shortcuts
            </button>
            <button
              className="menu-action-btn"
              onClick={() => {
                setShowSnippets(true);
                setShowMenu(false);
              }}
            >
              Snippets
            </button>
            <button
              className="menu-action-btn"
              onClick={() => {
                chrome.runtime.openOptionsPage();
                setShowMenu(false);
              }}
            >
              Settings
            </button>
          </div>
        </div>
      </div>
    </div>
  );

  const renderPromptShortcuts = () => (
    <div className="menu-overlay">
      <div className="menu-panel">
        <div className="menu-header">
          <h2>Prompt Shortcuts</h2>
          <button onClick={() => setShowPrompts(false)} className="close-btn">
            ✕
          </button>
        </div>

        <div className="menu-content">
          <div className="menu-section">
            <h3>Add New Prompt</h3>
            <div className="prompt-form">
              <input
                type="text"
                placeholder="Prompt name"
                value={newPrompt.name}
                onChange={(e) =>
                  setNewPrompt({ ...newPrompt, name: e.target.value })
                }
                className="prompt-input"
              />
              <input
                type="text"
                placeholder="Slash command (e.g. /fix)"
                value={newPrompt.shortcutKey}
                onChange={(e) =>
                  setNewPrompt({ ...newPrompt, shortcutKey: e.target.value })
                }
                className="prompt-input"
              />
              <textarea
                placeholder="Prompt content"
                value={newPrompt.content}
                onChange={(e) =>
                  setNewPrompt({ ...newPrompt, content: e.target.value })
                }
                className="prompt-textarea"
                rows={3}
              />
              <input
                type="text"
                placeholder="Category (optional)"
                value={newPrompt.category}
                onChange={(e) =>
                  setNewPrompt({ ...newPrompt, category: e.target.value })
                }
                className="prompt-input"
              />
              <button onClick={addNewPrompt} className="prompt-add-btn">
                Add Prompt
              </button>
            </div>
          </div>

          <div className="menu-section">
            <h3>Saved Prompts</h3>
            <div className="prompt-list">
              {promptShortcuts.map((prompt) => (
                <div key={prompt.id} className="prompt-item">
                  <div className="prompt-content">
                    <div className="prompt-name">{prompt.name}</div>
                    <div className="prompt-info">
                      {prompt.shortcutKey && (
                        <span className="shortcut-tag">
                          {prompt.shortcutKey}
                        </span>
                      )}
                      {prompt.keyboardShortcut && (
                        <span className="shortcut-tag">
                          {prompt.keyboardShortcut}
                        </span>
                      )}
                      {(prompt.keyboardShortcuts ?? []).map((combo) => (
                        <span key={combo} className="shortcut-tag">
                          {combo}
                        </span>
                      ))}
                    </div>
                    <div className="prompt-text">
                      {prompt.content.substring(0, 50)}
                      {prompt.content.length > 50 ? '...' : ''}
                    </div>
                  </div>
                  <div className="prompt-actions">
                    <button
                      onClick={() => usePrompt(prompt.content)}
                      className="prompt-use-btn"
                      title="Use this prompt"
                    >
                      <Icon name="check" title="Use this prompt" />
                    </button>
                    <button
                      onClick={() => assignKeyboardShortcut(prompt.id)}
                      className="prompt-keyboard-btn"
                      title="Assign keyboard shortcut"
                    >
                      <Icon name="keyboard" title="Assign keyboard shortcut" />
                    </button>
                    <button
                      onClick={() => deletePromptShortcutFromDB(prompt.id)}
                      className="prompt-delete-btn"
                      title="Delete this prompt"
                    >
                      <Icon name="delete" title="Delete this prompt" />
                    </button>
                  </div>
                </div>
              ))}
              {promptShortcuts.length === 0 && (
                <div className="no-prompts">No prompt shortcuts saved yet</div>
              )}
            </div>
          </div>
        </div>
      </div>

      {/* Keyboard Shortcut Assignment Modal */}
      {editingKeyboardShortcut && (
        <div
          className="menu-overlay"
          onClick={() => setEditingKeyboardShortcut(null)}
        >
          <div className="menu-panel" onClick={(e) => e.stopPropagation()}>
            <div className="menu-header">
              <h2>Assign Keyboard Shortcut</h2>
              <button
                onClick={() => setEditingKeyboardShortcut(null)}
                className="close-btn"
              >
                ✕
              </button>
            </div>

            <div className="menu-content">
              <div className="menu-section">
                <p>Press the key combination you want to assign:</p>
                <div className="keyboard-shortcut-display">
                  {currentKeyboardShortcut || 'Press keys...'}
                </div>
                <div className="keyboard-shortcut-help">
                  <p>Example: Ctrl+Shift+F, Alt+R, Cmd+Shift+G</p>
                </div>
                <div className="menu-actions">
                  <button
                    onClick={() => {
                      setCurrentKeyboardShortcut('');
                    }}
                    className="menu-action-btn"
                  >
                    Clear
                  </button>
                  <button
                    onClick={saveKeyboardShortcut}
                    className="menu-action-btn"
                    disabled={!currentKeyboardShortcut}
                  >
                    Save Shortcut
                  </button>
                </div>
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  );

  return (
    <div
      className={lowSpecMode ? 'popup-container low-spec' : 'popup-container'}
      data-theme={theme}
    >
      <HeaderSection
        context={reduxContext}
        aiConfig={reduxAIConfig}
        availableModels={availableModels}
        fetchingModels={fetchingModels}
        isOnline={isOnline}
        providerOptions={providerOptions}
        setShowMenu={setShowMenu}
        updateAIConfig={(config) => {
          dispatch(updateAIConfig(config));
          client.updateAIConfig(config);
        }}
        updateModel={updateModel}
        fetchAvailableModels={fetchAvailableModels}
        syncFromAPI={syncFromAPI}
        syncToAPI={syncToAPI}
        toggleAutoSync={toggleAutoSync}
        user={user}
        isAuthenticated={isAuthenticated}
        signInWithGoogle={signInWithGoogle}
        signOut={signOut}
        autoSyncEnabled={autoSyncEnabled}
        setShowProviderSetup={setShowProviderSetup}
      />

      {showProviderSetup && (
        <div className="provider-setup-panel">
          <ProviderSetup onDone={() => setShowProviderSetup(false)} />
        </div>
      )}

      <PermissionBanner />

      <ChatTabBar
        openTabs={openTabs}
        activeTabId={currentSessionId}
        sessions={sessions}
        onSelect={(sessionId) => void switchToSession(sessionId)}
        onClose={(sessionId) => void closeChatTab(sessionId)}
        onNewTab={() => void createNewSession()}
      />

      <div className="metrics-bar">
        <span className="metrics-item">
          {reduxAIConfig.provider}
          {reduxAIConfig.model ? ` · ${reduxAIConfig.model}` : ''}
        </span>
        {(() => {
          const tpsSamples = messages
            .map((m) => m.metrics?.tokensPerSecond)
            .filter((t): t is number => typeof t === 'number' && t > 0);
          if (tpsSamples.length === 0) return null;
          const avg = tpsSamples.reduce((a, b) => a + b, 0) / tpsSamples.length;
          return <span className="metrics-item">{avg.toFixed(1)} tok/s</span>;
        })()}
        {(() => {
          const last = [...messages]
            .reverse()
            .find((m) => m.role === 'assistant' && m.metrics);
          if (!last?.metrics) return null;
          return (
            <>
              {last.metrics.latencyMs ? (
                <span className="metrics-item">
                  {(last.metrics.latencyMs / 1000).toFixed(2)}s
                </span>
              ) : null}
              {last.metrics.totalTokens ? (
                <span className="metrics-item">
                  {last.metrics.totalTokens} tok
                </span>
              ) : null}
              {last.metrics.contextSize ? (
                <span className="metrics-item">
                  ctx {last.metrics.contextSize}
                </span>
              ) : null}
            </>
          );
        })()}
      </div>

      <div className="messages-container">
        {messages.length === 0 ? (
          <div className="empty-state">
            <p>👋 Ask me anything about this page!</p>
            {reduxContext?.selectedText && (
              <div className="selected-text">
                Selected: "{reduxContext.selectedText.slice(0, 100)}..."
              </div>
            )}
          </div>
        ) : (
          messages.map((msg) => (
            <div
              key={msg.id}
              className={`message ${msg.role === 'user' ? 'user' : 'assistant'}`}
            >
              <div className="message-content">
                {msg.images && msg.images.length > 0 && (
                  <div className="message-images">
                    {msg.images.map((img, idx) => (
                      <img
                        key={idx}
                        src={img}
                        alt={`Attached image ${idx + 1}`}
                        className="attached-image"
                      />
                    ))}
                  </div>
                )}
                <ReactMarkdown
                  remarkPlugins={[remarkGfm]}
                  components={{
                    code({
                      inline,
                      className,
                      children,
                      ...props
                    }: {
                      inline?: boolean;
                      className?: string;
                      children?: React.ReactNode;
                    } & React.HTMLAttributes<HTMLElement>) {
                      const match = /language-(\w+)/.exec(className || '');
                      return !inline && match ? (
                        <SyntaxHighlighter
                          style={atomDark}
                          language={match[1]}
                          PreTag="div"
                          {...props}
                        >
                          {String(children).replace(/\n$/, '')}
                        </SyntaxHighlighter>
                      ) : (
                        <code className={className} {...props}>
                          {children}
                        </code>
                      );
                    },
                  }}
                >
                  {msg.content}
                </ReactMarkdown>
                {msg.role === 'assistant' && (
                  <button
                    className="tts-btn"
                    onClick={() => speakMessage(msg)}
                    title={speaking === msg.id ? 'Stop reading' : 'Read aloud'}
                  >
                    <Icon
                      name={speaking === msg.id ? 'stop' : 'volume_up'}
                      title={
                        speaking === msg.id ? 'Stop reading' : 'Read aloud'
                      }
                    />
                  </button>
                )}
              </div>
              {msg.context && (
                <div className="message-context">
                  🔗 {msg.context.title || msg.context.url}
                </div>
              )}
            </div>
          ))
        )}

        <div ref={messagesEndRef} />
      </div>

      <ImageGenerationSection
        generatedImages={generatedImages}
        setGeneratedImages={setGeneratedImages}
        imageGenerationPrompt={imageGenerationPrompt}
        setImageGenerationPrompt={setImageGenerationPrompt}
        imageGenerationModel={imageGenerationModel}
        setImageGenerationModel={setImageGenerationModel}
        imageCount={imageGenerationCount}
        setImageCount={setImageGenerationCount}
        generateImage={generateImage}
        isGeneratingImage={isGeneratingImage}
        imageGenerationApiKey={imageGenerationApiKey}
      />

      <MediaPanel client={mediaClient} aiConfig={reduxAIConfig} />

      {/* Iframe Injection Section */}
      <IframeInjectionSection
        iframeUrl={iframeUrl}
        setIframeUrl={setIframeUrl}
        injectIframe={injectIframe}
        isIframeInjected={isIframeInjected}
        removeIframe={removeIframe}
        iframeError={iframeError}
      />

      <InputSection
        input={input}
        setInput={setInput}
        loading={loading}
        uploadedImages={uploadedImages}
        removeImage={removeImage}
        sendMessage={sendMessage}
        sendSelectedText={sendSelectedText}
        setSendSelectedText={setSendSelectedText}
        textSelectionMode={textSelectionMode}
        setTextSelectionMode={setTextSelectionMode}
        sendPageContents={sendPageContents}
        setSendPageContents={setSendPageContents}
        pageContextMode={pageContextMode}
        setPageContextMode={setPageContextMode}
        sendScreenshot={sendScreenshot}
        setSendScreenshot={setSendScreenshot}
        pageScreenshotMode={pageScreenshotMode}
        setPageScreenshotMode={setPageScreenshotMode}
        clipboardMode={clipboardMode}
        setClipboardMode={setClipboardMode}
        pageInfoMode={pageInfoMode}
        setPageInfoMode={setPageInfoMode}
        addImageToInput={addImageToInput}
        onPasteImage={handlePasteImage}
        onDrop={handleDrop}
        onDragOver={handleDragOver}
        onDragLeave={handleDragLeave}
        dragOver={dragOver}
        onVoiceTranscript={handleVoiceTranscript}
        voiceClient={client}
        useWhisper={true}
      />

      {showMenu && renderMenu()}
      {showPrompts && renderPromptShortcuts()}
      {showSnippets && (
        <div className="menu-overlay">
          <div className="menu-panel">
            <div className="menu-header">
              <h2>Snippets</h2>
              <button
                onClick={() => setShowSnippets(false)}
                className="close-btn"
              >
                ✕
              </button>
            </div>
            <div className="menu-content">
              <SnippetManager onClose={() => setShowSnippets(false)} />
            </div>
          </div>
        </div>
      )}
      {historyMissing && (
        <ErrorModalHost onClose={() => setHistoryMissing(false)} />
      )}
    </div>
  );
}
