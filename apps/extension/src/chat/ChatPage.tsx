import React, { useState, useEffect, useMemo, useRef } from 'react';
import { useSelector, useDispatch } from 'react-redux';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { Prism as SyntaxHighlighter } from 'react-syntax-highlighter';
import { atomDark } from 'react-syntax-highlighter/dist/esm/styles/prism';
import { MermaidRenderer, Icon } from '@prism/ui-components';
import { UnifiedAIClient } from '@prism/api-client';
import { selectAutoModel } from '@prism/ai-core';
import { ModelPicker } from '../components/ModelPicker';
import { ProviderSetup } from '../components/ProviderSetup';
import { customModelOptions } from './custom-model';
import { resolveModels, withSelectedModel } from '../popup/model-cache';
import {
  saveChatHistory,
  loadChatHistory,
  getChatSessions,
  getAllChatHistory,
  updateChatSessionMeta,
  deleteChatSession,
} from '@prism/shared-db';
import type {
  ApiResponse,
  Message,
  AIConfig,
  SessionContextItem,
  ThinkingEffort,
} from '@prism/shared-types';
import {
  setMessages,
  updateMessage,
  addMessage,
  setLoading,
  setCurrentSessionId,
  setSessions,
  setOpenTabs,
  setChatSelectedProvider as setSelectedProvider,
  updateAIConfig as updateAIConfigAction,
  setAIConfig,
  setAvailableModels,
  setFetchingModels,
  setGroupChatActive,
  setSpeakingCharacter,
  setAddressedCharacters,
  clearPendingCharacters,
  advanceGroupChatTurn,
  RootState,
} from '@prism/redux-store';
import { ChatInputBar } from '../components/ChatInputBar';
import { ChatMessageEnhanced } from '../components/ChatMessageEnhanced';
import { resolveRequestConfig } from './custom-model';
import { ChatTabBar } from './ChatTabBar';
import { MessageJumper } from './MessageJumper';
import { MessageActions } from './MessageActions';
import { ContextPanel } from './ContextPanel';
import { SearchPanel } from './SearchPanel';
import {
  addTag,
  contextItemsFromMessages,
  estimateTokens,
  formatTextStats,
  textStats,
  forkMessages,
  forkTitle,
  overwriteMessage as overwriteMessageContent,
  removeTag,
  withNewMessageIds,
  type ChatSessionView,
} from './chat-features';
import {
  closeTab,
  focusTab,
  initialTabState,
  loadTabState,
  openTab,
  restoreTabState,
  saveTabState,
  type ChatTabState,
} from './chat-tabs';

import { withFallback } from '../shared/async';
import {
  appendTranscripts,
  readImageFilesAsDataUrls,
  transcribeImageAttachments,
} from './image-attachments';
import { useAutoBackup } from './use-auto-backup';
import { assembleContext } from '@prism/context-manager';
import { CharacterSelector } from '../components/CharacterSelector';
import { PersonaSelector } from '../components/PersonaSelector';
import { PromptPresetManager } from '../components/PromptPresetManager';
import { WorldInfoManager } from '../components/WorldInfoManager';
import { WebSearchPanel } from '../components/WebSearchPanel';
import { ErrorModalHost } from '../components/ErrorModal';
import { CouncilPanel } from '../components/CouncilPanel';
import { MultiSendPanel } from '../components/MultiSendPanel';
import { DebatePanel } from '../components/DebatePanel';
import { AgentRunnerPanel } from '../components/AgentRunnerPanel';
import { AgentConsolePanel } from '../components/AgentConsolePanel';
import {
  getMode,
  traitsSummary,
  MODES,
  FEATURES,
  defaultSystemPrompt,
  newSession,
  mixMode,
  unmixMode,
  setFeature,
  sessionHasFeature,
  activeFeatures,
  permissionFor,
  cycleToolPermission,
  cyclePermission,
  sessionSummary,
  type ModeSession,
} from './modes';
import { BUILTIN_TOOLS } from '@prism/agent';
import { loadAgentConsole, type SandboxPosture } from './agentConsole';
import type {
  WebSearchResultItem,
  DeepSearchPhase,
  CouncilMember,
  CouncilResponse,
  MultiSendTarget,
  MultiSendResponse,
  DebateParticipant,
  DebateResult,
  AgentResult,
} from '@prism/shared-types';
import './ChatPage.scss';
import './ChatFeatures.scss';
import './ChatTabs.scss';
import '../components/WebSearchPanel.scss';

// Initialize with default settings - will be overridden by stored settings
const defaultAIConfig: AIConfig = {
  provider: 'openai',
  apiUrl: 'http://localhost:3000/api',
};

let client = new UnifiedAIClient({ aiConfig: defaultAIConfig });

export function ChatPage() {
  const dispatch = useDispatch();
  const {
    messages,
    loading,
    currentSessionId,
    sessions,
    openTabs,
    selectedProvider: reduxSelectedProvider,
  } = useSelector((state: RootState) => state.chat);
  const { config: reduxAIConfig } = useSelector(
    (state: RootState) => state.aiConfig,
  );

  /**
   * Fill the shared model list for a config.
   *
   * The popup already fetches into `state.aiConfig`, but the chat page
   * can be opened first (or in its own tab), and a selector with nothing
   * in it is the bug this replaces. The custom-model branch comes first
   * because a custom endpoint's models are not the hosted provider's.
   *
   * A failed fetch (no key, offline, provider down) leaves the previously
   * cached list in place rather than emptying the selector, so the user
   * can still pick a model offline.
   */
  const fetchModelsFor = async (config: AIConfig) => {
    const customOptions = customModelOptions(config);
    if (customOptions.length > 0) {
      dispatch(setAvailableModels(customOptions));
      return;
    }
    dispatch(setFetchingModels(true));
    try {
      const { models } = await resolveModels(config, async (current) => {
        const client = new UnifiedAIClient({
          aiConfig: current,
          prismApiUrl: current.apiUrl,
        });
        return client.getAvailableModels();
      });
      dispatch(setAvailableModels(withSelectedModel(models, config.model)));
    } catch {
      // resolveModels has already fallen back to the cache; if even that
      // failed, keep whatever the store holds instead of clearing it.
    } finally {
      dispatch(setFetchingModels(false));
    }
  };
  const lowSpecMode = reduxAIConfig.lowSpecMode === true;
  const { context: reduxContext } = useSelector(
    (state: RootState) => state.context,
  );
  const {
    characters,
    activeCharacterId,
    activeCharacterIds,
    groupChatMode,
    groupChatTurnOrder,
    groupChatCurrentTurnIndex,
  } = useSelector((state: RootState) => state.characters);
  const { personas, activePersonaId } = useSelector(
    (state: RootState) => state.personas,
  );
  const { presets, activePresetId } = useSelector(
    (state: RootState) => state.presets,
  );
  const { worldInfoList, activeWorldInfoId, entries } = useSelector(
    (state: RootState) => state.worldInfo,
  );
  const groupChatState = useSelector((state: RootState) => state.groupChat);

  const [input, setInput] = useState('');
  const [uploadedImages, setUploadedImages] = useState<string[]>([]);

  /**
   * The composer's own size, recomputed per keystroke.
   *
   * Measured here rather than on every send, because the number is only
   * useful while the text is being written — a count that appears after
   * posting is a report, not a warning.
   */
  const composerStats = useMemo(() => textStats(input), [input]);
  const [imageStatus, setImageStatus] = useState('');
  const [showMenu, setShowMenu] = useState(false);
  const [showCharacterSelector, setShowCharacterSelector] = useState(false);
  const [showPersonaSelector, setShowPersonaSelector] = useState(false);
  const [showPresetManager, setShowPresetManager] = useState(false);
  const [showWorldInfoManager, setShowWorldInfoManager] = useState(false);
  const [webSearchEnabled, setWebSearchEnabled] = useState(false);
  const [deepSearchEnabled, setDeepSearchEnabled] = useState(false);
  const [searchResults, setSearchResults] = useState<WebSearchResultItem[]>([]);
  const [deepSearchPhases, setDeepSearchPhases] = useState<DeepSearchPhase[]>(
    [],
  );
  const [deepSearchInProgress, setDeepSearchInProgress] = useState(false);
  const [councilEnabled, setCouncilEnabled] = useState(false);
  const [councilInProgress, setCouncilInProgress] = useState(false);
  const [councilResponse, setCouncilResponse] =
    useState<CouncilResponse | null>(null);
  const [multiSendEnabled, setMultiSendEnabled] = useState(false);
  const [multiSendInProgress, setMultiSendInProgress] = useState(false);
  const [multiSendResponse, setMultiSendResponse] =
    useState<MultiSendResponse | null>(null);
  const [debateEnabled, setDebateEnabled] = useState(false);
  const [debateInProgress, setDebateInProgress] = useState(false);
  const [debateResult, setDebateResult] = useState<DebateResult | null>(null);
  const [agentEnabled, setAgentEnabled] = useState(false);
  const [modeSession, setModeSession] = useState<ModeSession>(newSession());
  const [showCapEditor, setShowCapEditor] = useState(false);
  const [showPermEditor, setShowPermEditor] = useState(false);
  const mode = getMode(modeSession.primary);
  // The tool names the session may use: only when the session actually
  // has the Tools capability. A permission editor for a session with no
  // tools would be a lie.
  const availableTools = sessionHasFeature(modeSession, 'tools')
    ? BUILTIN_TOOLS.map((t) => t.name)
    : [];
  const [thinkingEnabled, setThinkingEnabled] = useState(false);
  /** Reasoning effort; only meaningful while thinking is enabled. */
  const [thinkingEffort, setThinkingEffort] =
    useState<ThinkingEffort>('medium');
  const reasoningStorageKey = 'reasoningEnabled';
  const { agents: customAgents, activeAgentId } = useSelector(
    (state: RootState) => state.agents,
  );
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
  const [agentInProgress, setAgentInProgress] = useState(false);
  const [agentResult, setAgentResult] = useState<AgentResult | null>(null);
  const [agentStep, setAgentStep] = useState<number>(0);
  const [agentPosture, setAgentPosture] = useState<SandboxPosture | null>(null);
  const [showSearchPanel, setShowSearchPanel] = useState(false);
  const selectedProvider = reduxSelectedProvider;

  const [historyMissing, setHistoryMissing] = useState(false);

  // Message navigation and session features.
  const [currentMessageIndex, setCurrentMessageIndex] = useState(0);
  const [showMessageSearch, setShowMessageSearch] = useState(false);
  const [showContextPanel, setShowContextPanel] = useState(false);
  /** Shows the provider setup screen, opened from the model picker. */
  const [showProviderSetup, setShowProviderSetup] = useState(false);
  const [contextItems, setContextItems] = useState<SessionContextItem[]>([]);
  const [contextTokenBudget, setContextTokenBudget] = useState(4000);
  const [searchableSessions, setSearchableSessions] = useState<
    ChatSessionView[]
  >([]);

  const messagesEndRef = useRef<HTMLDivElement>(null);
  const messagesContainerRef = useRef<HTMLDivElement>(null);
  const imageInputRef = useRef<HTMLInputElement>(null);

  // The agent console: the host's sandbox posture for the session. The
  // plan comes from the host that would run the commands (the Prism
  // API); the local core answers when there is no such host.
  useEffect(() => {
    if (!agentInProgress && !agentResult) {
      setAgentPosture(null);
      return;
    }
    let cancelled = false;
    const policy = { mode: 'auto' as const };
    Promise.all([loadAgentConsole(), client.sandboxPreflight(policy)])
      .then(([agentConsole, plan]) => {
        if (!cancelled) {
          setAgentPosture(agentConsole.sandboxPosture(policy, plan));
        }
      })
      .catch(() => {
        /* no posture to show */
      });
    return () => {
      cancelled = true;
    };
  }, [agentInProgress, agentResult]);

  useEffect(() => {
    // Load AI configuration from chrome storage
    chrome.storage.local.get(['aiConfig'], (result) => {
      if (result.aiConfig) {
        try {
          const config = result.aiConfig as AIConfig;
          dispatch(setAIConfig(config));
          dispatch(setSelectedProvider(config.provider));
          client = new UnifiedAIClient({
            aiConfig: config,
            prismApiUrl: config.apiUrl,
          });
          void fetchModelsFor(config);
        } catch (error) {
          console.error('Failed to load AI config, using default:', error);
          dispatch(setAIConfig(defaultAIConfig));
          dispatch(setSelectedProvider(defaultAIConfig.provider));
          client = new UnifiedAIClient({ aiConfig: defaultAIConfig });
          void fetchModelsFor(defaultAIConfig);
        }
      } else {
        dispatch(setAIConfig(defaultAIConfig));
        dispatch(setSelectedProvider(defaultAIConfig.provider));
        client = new UnifiedAIClient({ aiConfig: defaultAIConfig });
        void fetchModelsFor(defaultAIConfig);
      }
    });

    // Load chat sessions
    loadChatSessionsFromDB();

    // A prompt handed over by the popup, context menu or in-page button
    // lands in the composer instead of being silently dropped.
    const query = new URLSearchParams(window.location.search).get('q');
    if (query) {
      setInput(query);
    }

    // Restore the open chat tabs and the conversation they show. The tab
    // state is stored across page loads, so the chat page opens on the
    // chats the user was last working in.
    void restoreChatTabs();
  }, [dispatch]);

  // Switching provider must refill the model list: the models one
  // provider serves are not another's, and a stale list would offer models
  // the new provider would reject.
  useEffect(() => {
    if (!reduxSelectedProvider) return;
    void fetchModelsFor({ ...reduxAIConfig, provider: reduxSelectedProvider });
  }, [reduxSelectedProvider]);

  // Reasoning (thinking mode) survives reloads: it is a user preference, not
  // a per-render mode.
  useEffect(() => {
    chrome.storage.local.get([reasoningStorageKey], (result) => {
      setThinkingEnabled(result[reasoningStorageKey] === true);
    });
  }, [reasoningStorageKey]);

  useEffect(() => {
    void chrome.storage.local.set({
      [reasoningStorageKey]: thinkingEnabled,
    });
  }, [reasoningStorageKey, thinkingEnabled]);

  useAutoBackup(`${currentSessionId}:${messages.length}`);

  useEffect(() => {
    scrollToBottom();
  }, [messages]);

  /**
   * Restores the open tabs and loads the conversation of the focused tab.
   *
   * A tab whose session no longer exists is dropped, and a tab list that
   * cannot be restored falls back to a single fresh chat.
   */
  const restoreChatTabs = async () => {
    try {
      const storedSessions = await getChatSessions();
      const requestedSession = new URLSearchParams(window.location.search).get(
        'session',
      );
      let state = await restoreTabState(
        storedSessions.map((session) => session.id),
      );

      // The popup opens the chat page with `?session=<id>` after a send,
      // so the response and its transcript are visible in the tabbed view.
      if (requestedSession && !state.openTabs.includes(requestedSession)) {
        state = openTab(state, requestedSession);
        await saveTabState(state);
      } else if (requestedSession) {
        state = { ...state, activeTabId: requestedSession };
        await saveTabState(state);
      }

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
      dispatch(setMessages([]));
      setHistoryMissing(true);
    }
  };

  const loadChatSessionsFromDB = async () => {
    try {
      const sessions = await getChatSessions();
      dispatch(
        setSessions(
          sessions.map((s) => ({
            id: s.id,
            userId: '',
            title: s.title,
            messages: [],
            createdAt: s.createdAt,
            updatedAt: s.updatedAt,
            tags: s.tags,
            read: s.read,
            archived: s.archived,
            forkedFrom: s.forkedFrom,
            forkedAtMessage: s.forkedAtMessage,
            contextItems: s.contextItems,
          })),
        ),
      );
    } catch (error) {
      console.error('Failed to load chat sessions:', error);
      dispatch(setSessions([]));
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
   * Removes one attachment from a stored message.
   *
   * The text is left alone: a message the user sent with two images and
   * a prompt is still that prompt, and dropping an image should not drop
   * the words attached to it. An emptied `images` array is removed
   * entirely rather than stored as `[]`, so the message stops claiming
   * to have attachments.
   */
  const removeMessageImage = async (message: Message, index: number) => {
    const images = message.images ?? [];
    if (index < 0 || index >= images.length) {
      return;
    }
    const next = images.filter((_image, imageIndex) => imageIndex !== index);
    const updated: Message = {
      ...message,
      ...(next.length > 0 ? { images: next } : { images: undefined }),
    };
    // The barrel exports the chat-slice action as a two-arg creator;
    // the object form is aliased to `updateChatMessage`.
    dispatch(updateMessage(message.id, updated));
    const rewritten = messages.map((item) =>
      item.id === message.id ? updated : item,
    );
    await saveCurrentChatToDB(rewritten);
  };

  /**
   * Scrolls to a message and marks it read.
   *
   * The read flag is stored with the transcript, so the message stays
   * read after a reload.
   */
  const jumpToMessage = async (index: number) => {
    if (index < 0 || index >= messages.length) {
      return;
    }
    setCurrentMessageIndex(index);
    const container = messagesContainerRef.current;
    const element = container?.querySelector<HTMLElement>(
      `[data-message-index="${index}"]`,
    );
    element?.scrollIntoView({
      behavior: lowSpecMode ? 'auto' : 'smooth',
      block: 'center',
    });
    const target = messages[index];
    if (target && target.read === false) {
      const updated = messages.map((message, position) =>
        position === index ? { ...message, read: true } : message,
      );
      dispatch(setMessages(updated));
      await saveCurrentChatToDB(updated);
    }
  };

  /** Marks a message read or unread and stores the change. */
  const toggleMessageRead = async (message: Message) => {
    const index = messages.findIndex((entry) => entry.id === message.id);
    if (index === -1) {
      return;
    }
    const updated = messages.map((entry, position) =>
      position === index ? { ...entry, read: entry.read === false } : entry,
    );
    dispatch(setMessages(updated));
    await saveCurrentChatToDB(updated);
  };

  /** Adds a tag to a message, or removes it when it is already there. */
  const setMessageTag = async (message: Message, tag: string) => {
    const index = messages.findIndex((entry) => entry.id === message.id);
    if (index === -1) {
      return;
    }
    const current = messages[index];
    const hasTag = (current.tags ?? []).some(
      (entry) => entry.toLowerCase() === tag.toLowerCase(),
    );
    const next = hasTag ? removeTag(current, tag) : addTag(current, tag);
    const updated = messages.map((entry, position) =>
      position === index ? next : entry,
    );
    dispatch(setMessages(updated));
    await saveCurrentChatToDB(updated);
  };

  /**
   * Forks the conversation into a new session.
   *
   * The new session holds the messages up to and including the forked
   * one and records where it came from. The source is left untouched.
   */
  const forkConversation = async (index: number) => {
    if (index < 0 || index >= messages.length) {
      return;
    }
    const { messages: forkedMessages, atMessage } = forkMessages(
      messages,
      index,
    );
    const newSessionId = `session_fork_${Date.now()}`;
    // The transcript store is keyed by the message id, so the copies get
    // their own ids instead of overwriting the source messages.
    const forked = withNewMessageIds(forkedMessages, newSessionId);
    const sourceTitle =
      sessions.find((session) => session.id === currentSessionId)?.title ||
      'Chat';
    try {
      await saveChatHistory(newSessionId, forked);
      await updateChatSessionMeta(newSessionId, {
        title: forkTitle(sourceTitle),
        forkedFrom: currentSessionId,
        forkedAtMessage: atMessage,
        read: false,
        archived: false,
      });
      const state = await loadTabState();
      const base =
        state ?? initialTabState(currentSessionId || `session_${Date.now()}`);
      await applyTabState(openTab(base, newSessionId));
      dispatch(setMessages(forked));
      setCurrentMessageIndex(atMessage);
      loadChatSessionsFromDB();
    } catch (error) {
      console.error('Failed to fork conversation:', error);
    }
  };

  /**
   * Replaces the content of a message in place and stores the change.
   *
   * The messages after it are dropped: they answered the old text, so
   * they are stale after the replacement. This is the same operation as
   * the core's `overwrite_at`.
   */
  const overwriteMessage = async (
    message: Message,
    index: number,
    content: string,
  ) => {
    const updated = overwriteMessageContent(messages, index, content);
    dispatch(setMessages(updated));
    await saveCurrentChatToDB(updated);
  };

  /** Stores the context items of the current session. */
  const persistContextItems = async (items: SessionContextItem[]) => {
    setContextItems(items);
    try {
      await updateChatSessionMeta(currentSessionId, { contextItems: items });
    } catch (error) {
      console.error('Failed to save context items:', error);
    }
  };

  /**
   * Replaces a context entry's content.
   *
   * The tokens are re-estimated from the new content rather than carried
   * over, because the whole point of editing an entry is to change how
   * much context it costs. The priority, source and kind are untouched:
   * the entry is still the same material, just trimmed.
   */
  const editContextItem = async (
    id: string,
    content: string,
    title?: string,
  ) => {
    const next = contextItems.map((item) =>
      item.id === id
        ? { ...item, content, title: title ?? item.title, tokens: estimateTokens(content) }
        : item,
    );
    await persistContextItems(next);
  };

  /** Reads the context items of the current session. */
  const loadContextItems = async () => {
    try {
      const stored = sessions.find(
        (session) => session.id === currentSessionId,
      );
      const known = stored?.contextItems ?? [];
      // Context attached to a message that is not stored yet still shows
      // up in the panel; the stored state wins for the items it knows.
      setContextItems(contextItemsFromMessages(messages, known));
    } catch {
      setContextItems([]);
    }
  };

  /**
   * Loads every session with its messages so the search panel can search
   * across conversations.
   */
  const loadSearchableSessions = async () => {
    try {
      const [storedSessions, history] = await Promise.all([
        getChatSessions(),
        getAllChatHistory(),
      ]);
      const bySession = new Map<string, Message[]>();
      for (const entry of history) {
        const list = bySession.get(entry.sessionId) ?? [];
        list.push(entry.message);
        bySession.set(entry.sessionId, list);
      }
      const views: ChatSessionView[] = storedSessions.map((session) => ({
        id: session.id,
        title: session.title,
        updatedAt: session.updatedAt,
        archived: session.archived,
        tags: session.tags,
        read: session.read,
        forkedFrom: session.forkedFrom,
        forkedAtMessage: session.forkedAtMessage,
        messages: (bySession.get(session.id) ?? []).sort(
          (a, b) => a.timestamp - b.timestamp,
        ),
      }));
      setSearchableSessions(views);
    } catch (error) {
      console.error('Failed to load sessions for search:', error);
      setSearchableSessions([]);
    }
  };

  /**
   * Applies a change to the open tabs and stores the result.
   *
   * The popup and the chat page share the stored tab state, so both write
   * it through the same rules.
   */
  const applyTabState = async (next: ChatTabState) => {
    dispatch(setOpenTabs(next.openTabs));
    dispatch(setCurrentSessionId(next.activeTabId));
    await saveTabState(next);
  };

  const switchToSession = async (
    sessionId: string,
    focusMessageIndex?: number,
  ) => {
    const state = await loadTabState();
    const base =
      state ?? initialTabState(currentSessionId || `session_${Date.now()}`);
    await applyTabState(focusTab(base, sessionId));
    let loadedMessages: Message[] = [];
    try {
      const history = await loadChatHistory(sessionId);
      if (history && Array.isArray(history)) {
        loadedMessages = history;
        dispatch(setMessages(history));
      } else {
        dispatch(setMessages([]));
        setHistoryMissing(true);
      }
    } catch (error) {
      console.error('Failed to load session:', error);
      dispatch(setMessages([]));
      setHistoryMissing(true);
    }

    // A search hit can point at another conversation. Move the jumper and
    // scroll once that transcript is on screen so the page navigation
    // lands on the message rather than only opening the session.
    if (focusMessageIndex === undefined) {
      return;
    }
    const clampedIndex = Math.min(
      Math.max(focusMessageIndex, 0),
      Math.max(loadedMessages.length - 1, 0),
    );
    setCurrentMessageIndex(clampedIndex);
    requestAnimationFrame(() => {
      const element = messagesContainerRef.current?.querySelector<HTMLElement>(
        `[data-message-index="${clampedIndex}"]`,
      );
      element?.scrollIntoView({
        behavior: lowSpecMode ? 'auto' : 'smooth',
        block: 'center',
      });
    });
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

  const performWebSearch = async (query: string): Promise<string | null> => {
    try {
      const searchResponse = await client.webSearch({ query, maxResults: 5 });
      if (searchResponse.success && searchResponse.data) {
        setSearchResults(searchResponse.data.results);
        setShowSearchPanel(true);
        if (searchResponse.data.results.length === 0) return null;
        return searchResponse.data.results
          .map((r, i) => `[${i + 1}] ${r.title}: ${r.snippet}`)
          .join('\n');
      }
    } catch (e) {
      console.error('Web search failed:', e);
    }
    return null;
  };

  const performDeepSearch = async (query: string): Promise<string | null> => {
    setDeepSearchInProgress(true);
    setDeepSearchPhases([]);
    try {
      const response = await client.deepSearch({
        query,
        maxDepth: 3,
        maxSearches: 5,
        maxExtractions: 8,
        onPhaseUpdate: (phase) => {
          setDeepSearchPhases((prev) => [...prev, phase]);
        },
      });
      if (response.success && response.data) {
        setSearchResults(response.data.sources);
        setShowSearchPanel(true);
        return response.data.answer;
      }
    } catch (e) {
      console.error('Deep search failed:', e);
    } finally {
      setDeepSearchInProgress(false);
    }
    return null;
  };

  const performCouncil = async (
    query: string,
  ): Promise<CouncilResponse | null> => {
    setCouncilInProgress(true);
    try {
      const members: CouncilMember[] = [
        { provider: 'openai', model: 'gpt-4o', label: 'GPT-4o' },
        {
          provider: 'claude',
          model: 'claude-sonnet-4-20250514',
          label: 'Claude',
        },
        { provider: 'gemini', model: 'gemini-2.0-flash', label: 'Gemini' },
      ];
      const response = await client.council({
        prompt: query,
        members,
        votingStrategy: 'single-judge',
        judgeProvider: selectedProvider || 'openai',
        systemPrompt: reduxAIConfig.systemPrompt,
        onMemberUpdate: (member, status) => {
          console.log(
            `[Council] ${member.label || member.provider}: ${status}`,
          );
        },
      });
      if (response.success && response.data) {
        setCouncilResponse(response.data);
        return response.data;
      }
    } catch (e) {
      console.error('Council deliberation failed:', e);
    } finally {
      setCouncilInProgress(false);
    }
    return null;
  };

  const performMultiSend = async (
    query: string,
  ): Promise<MultiSendResponse | null> => {
    setMultiSendInProgress(true);
    try {
      const targets: MultiSendTarget[] = [
        { provider: 'openai', model: 'gpt-4o', label: 'GPT-4o' },
        {
          provider: 'claude',
          model: 'claude-sonnet-4-20250514',
          label: 'Claude',
        },
        { provider: 'gemini', model: 'gemini-2.0-flash', label: 'Gemini' },
      ];
      const response = await client.multiSend({
        prompt: query,
        targets,
        systemPrompt: reduxAIConfig.systemPrompt,
        onTargetUpdate: (target, status) => {
          console.log(
            `[MultiSend] ${target.label || target.provider}: ${status}`,
          );
        },
      });
      if (response.success && response.data) {
        setMultiSendResponse(response.data);
        return response.data;
      }
    } catch (e) {
      console.error('Multi-send failed:', e);
    } finally {
      setMultiSendInProgress(false);
    }
    return null;
  };

  const performDebate = async (topic: string): Promise<DebateResult | null> => {
    setDebateInProgress(true);
    try {
      const participants: DebateParticipant[] = [
        {
          provider: 'openai',
          model: 'gpt-4o',
          label: 'GPT-4o',
          stance: 'support',
        },
        {
          provider: 'claude',
          model: 'claude-sonnet-4-20250514',
          label: 'Claude',
          stance: 'oppose',
        },
      ];
      const response = await client.debate({
        topic,
        participants,
        mode: 'dual',
        maxTurns: 6,
        systemPrompt: reduxAIConfig.systemPrompt,
        onTurnUpdate: (turn, turnIndex, totalTurns) => {
          console.log(
            `[Debate] Turn ${turnIndex}/${totalTurns}: ${turn.participant.label || turn.participant.provider} - ${turn.error ? 'Error' : 'Done'}`,
          );
        },
      });
      if (response.success && response.data) {
        setDebateResult(response.data);
        return response.data;
      }
    } catch (e) {
      console.error('Debate failed:', e);
    } finally {
      setDebateInProgress(false);
    }
    return null;
  };

  const performAgent = async (task: string): Promise<AgentResult | null> => {
    setAgentInProgress(true);
    setAgentResult(null);
    setAgentStep(0);
    try {
      // Carry the active custom agent's personality + core memories
      const activeAgent = customAgents.find((a) => a.id === activeAgentId);
      const request: Parameters<typeof client.agent>[0] = {
        task,
        maxSteps: 10,
        personality: activeAgent?.personality,
        memories: activeAgent?.coreMemories,
        // Advertise the extension's tool surface: the tool gate clamps
        // every other name the model may produce.
        tools: BUILTIN_TOOLS,
      };
      const response = await client.agent(request);
      if (response.success && response.data) {
        setAgentResult(response.data);
        setAgentStep(response.data.steps.length);
        return response.data;
      }
    } catch (e) {
      console.error('Agent run failed:', e);
    } finally {
      setAgentInProgress(false);
    }
    return null;
  };

  // Image attachments: pick, drop, remove and transcribe. The OCR call is
  // optional; if the active provider has no OCR service the composer keeps
  // the images and reports that transcription is unavailable.
  const addImageToInput = () => {
    imageInputRef.current?.click();
  };

  const handleImageFiles = async (files: FileList | null) => {
    if (!files || files.length === 0) {
      return;
    }
    const urls = await readImageFilesAsDataUrls(Array.from(files));
    if (urls.length === 0) {
      setImageStatus('No image files were added.');
      return;
    }
    setUploadedImages((previous) => [...previous, ...urls]);
    setImageStatus('');
  };

  const removeUploadedImage = (index: number) => {
    setUploadedImages((previous) =>
      previous.filter((_, position) => position !== index),
    );
  };

  const transcribeUploadedImages = async () => {
    if (uploadedImages.length === 0) {
      return;
    }
    setImageStatus('Transcribing images…');
    const transcripts = await transcribeImageAttachments(
      client,
      uploadedImages,
    );
    const added = transcripts.filter(
      (transcript) => transcript.trim().length > 0,
    );
    if (added.length === 0) {
      setImageStatus('No image text found.');
      return;
    }
    setInput((previous) => appendTranscripts(previous, transcripts));
    setImageStatus(
      added.length === 1
        ? 'Added 1 image transcript.'
        : `Added ${added.length} image transcripts.`,
    );
  };

  const sendMessage = async () => {
    if (!input.trim() && uploadedImages.length === 0) return;

    const result = await chrome.storage.local.get(['displaySettings']);
    const settings = result.displaySettings;
    const totalMessageTokenLimit = settings?.totalMessageTokenLimit || 20000;

    const totalTokens = estimateTokenCount(input);

    if (totalTokens > totalMessageTokenLimit) {
      alert(
        `Message exceeds token limit. Current: ${totalTokens} tokens, Limit: ${totalMessageTokenLimit} tokens. Please reduce the message size.`,
      );
      return;
    }

    const activeCharacter =
      characters.find((c) => c.id === activeCharacterId) ?? undefined;
    const activePersona =
      personas.find((p) => p.id === activePersonaId) ?? undefined;
    const activePreset =
      presets.find((p) => p.id === activePresetId) ?? undefined;
    const activeWorldInfo =
      worldInfoList.find((w) => w.id === activeWorldInfoId) ?? undefined;
    void activeWorldInfo;
    const activeEntries = activeWorldInfoId
      ? (entries[activeWorldInfoId] ?? [])
      : [];

    // Determine if we're in group chat mode
    const isGroupChat = activeCharacterIds.length > 1 && groupChatMode !== null;

    // Resolve characters for group chat
    const groupCharacters = isGroupChat
      ? (activeCharacterIds
          .map((id) => characters.find((c) => c.id === id))
          .filter(Boolean) as typeof characters)
      : [];

    const assembled = assembleContext({
      // Creative mode lets the card engine assemble from character +
      // persona + preset (so pass through whatever the user configured,
      // which assembleContext ignores in favour of the card). The other
      // modes inject the mode preset; Chat stays empty so the user's own
      // prompt config is used untouched. The *primary* mode owns the
      // voice even when other modes are blended in.
      systemPrompt:
        mode.cardPrompt || modeSession.primary === 'chat'
          ? ''
          : defaultSystemPrompt(modeSession.primary),
      messages,
      character: isGroupChat ? undefined : activeCharacter,
      characters: isGroupChat ? groupCharacters : undefined,
      persona: activePersona,
      preset: activePreset,
      worldInfoEntries: activeEntries,
      userMessage: input,
      config: {
        maxTokens: 4096,
        worldInfoTokenBudget: 2048,
        worldInfoScanDepth: 50,
        worldInfoRecursive: true,
        groupChat: isGroupChat
          ? {
              includeAllCharacters: groupChatMode === 'round-robin',
              characterSeparator: '\n---\n',
              characterTokenBudget: 1024,
            }
          : undefined,
      },
    });

    const systemPrompt = assembled.systemPrompt;

    // Keep the attachments for this request even though the composer is
    // cleared immediately, so a pending send is not detached from them.
    const attachments = uploadedImages;

    const userMessage: Message = {
      id: Date.now().toString(),
      role: 'user',
      content: input,
      timestamp: Date.now(),
      tokens: totalTokens,
      context: reduxContext ?? undefined,
      ...(attachments.length > 0 ? { images: attachments } : {}),
    };

    dispatch(addMessage(userMessage));
    setInput('');
    setUploadedImages([]);
    dispatch(setLoading(true));

    try {
      const tempConfig = {
        ...reduxAIConfig,
        provider: selectedProvider,
        // Effort travels with the mode so a saved config keeps the level
        // the user chose, and the request builder maps it to a token
        // budget for providers that only accept one.
        thinkingMode: {
          enabled: thinkingEnabled,
          ...(thinkingEnabled ? { effort: thinkingEffort } : {}),
        },
      };
      // A selected custom model is resolved here so that the request is
      // addressed at the user's own endpoint.
      client.updateAIConfig(resolveRequestConfig(tempConfig));

      if (isGroupChat) {
        // Group chat send flow
        dispatch(setGroupChatActive(true));

        // Determine speaking character for round-robin
        const speakingCharacterId =
          groupChatMode === 'round-robin'
            ? groupChatTurnOrder[groupChatCurrentTurnIndex]
            : undefined;

        dispatch(setSpeakingCharacter(speakingCharacterId ?? null));

        // For selective mode, set addressed characters
        const addressedIds =
          groupChatMode === 'selective'
            ? groupChatState.addressedCharacterIds
            : undefined;

        const groupResponse = await client.sendGroupMessage(
          input,
          groupChatMode!,
          groupCharacters,
          assembled,
          currentSessionId,
          attachments.length > 0 ? attachments : undefined, // images
          {
            speakingCharacterId,
            addressedCharacterIds: addressedIds,
            maxResponsesPerTurn: groupCharacters.length,
          },
        );

        if (groupResponse.success && groupResponse.data) {
          const groupMessages = groupResponse.data.messages;
          for (const msg of groupMessages) {
            dispatch(addMessage(msg));
          }

          // Advance round-robin turn after successful response
          if (groupChatMode === 'round-robin') {
            dispatch(advanceGroupChatTurn());
          }

          await saveCurrentChatToDB([
            ...messages,
            userMessage,
            ...groupMessages,
          ]);
        }

        dispatch(clearPendingCharacters());
      } else if (councilEnabled) {
        // Council deliberation flow
        const councilResult = await performCouncil(input);
        if (councilResult) {
          const councilMessage: Message = {
            id: Date.now().toString(),
            role: 'assistant',
            content: `**Council Verdict** (${councilResult.verdict.strategy})\n\n**Winner: ${councilResult.verdict.winnerProvider}${councilResult.verdict.winnerModel ? `/${councilResult.verdict.winnerModel}` : ''}**\n\n${councilResult.verdict.winnerContent}\n\n---\n${councilResult.verdict.reasoning}`,
            timestamp: Date.now(),
          };
          dispatch(addMessage(councilMessage));
          await saveCurrentChatToDB([...messages, userMessage, councilMessage]);
        }
      } else if (multiSendEnabled) {
        // Multi-send flow
        const msResult = await performMultiSend(input);
        if (msResult) {
          const swipes = client.multiSendToSwipes(msResult);
          const msMessage: Message = {
            id: Date.now().toString(),
            role: 'assistant',
            content: swipes[0]?.content || msResult.responses[0]?.content || '',
            timestamp: Date.now(),
          };
          dispatch(addMessage(msMessage));
          await saveCurrentChatToDB([...messages, userMessage, msMessage]);
        }
      } else if (debateEnabled) {
        // AI debate flow
        const debateData = await performDebate(input);
        if (debateData) {
          const parts: string[] = [];
          for (const turn of debateData.turns) {
            if (!turn.error && turn.content) {
              parts.push(
                `**${turn.participant.label || turn.participant.provider}**: ${turn.content}`,
              );
            }
          }
          if (debateData.summary) {
            parts.push(`\n--- **Summary** ---\n${debateData.summary}`);
          }
          const debateMessage: Message = {
            id: Date.now().toString(),
            role: 'assistant',
            content: parts.join('\n\n'),
            timestamp: Date.now(),
          };
          dispatch(addMessage(debateMessage));
          await saveCurrentChatToDB([...messages, userMessage, debateMessage]);
        }
      } else if (agentEnabled) {
        // Custom agent flow. Gated on the session's Tools capability,
        // not the primary mode: a chat/code session cannot run the
        // loop, but a blend that grants tools can.
        if (!sessionHasFeature(modeSession, 'tools')) {
          dispatch(
            addMessage({
              id: Date.now().toString(),
              role: 'system',
              content: `${mode.label} mode has no tools — pick Agent to run the agent loop.`,
              timestamp: Date.now(),
            }),
          );
          return;
        }
        const agentData = await performAgent(input);
        if (agentData) {
          const stepsSummary =
            agentData.steps.length > 0
              ? `\n\n<details><summary>${agentData.steps.length} reasoning steps</summary>\n${agentData.steps.map((s, i) => `**Step ${i + 1}**: ${s.thought}\nAction: ${s.action}\n${s.action !== 'Final Answer' ? 'Observation: ' + s.observation : ''}`).join('\n\n')}\n</details>`
              : '';
          const agentMessage: Message = {
            id: Date.now().toString(),
            role: 'assistant',
            content: agentData.answer + stepsSummary,
            timestamp: Date.now(),
          };
          dispatch(addMessage(agentMessage));
          await saveCurrentChatToDB([...messages, userMessage, agentMessage]);
        }
      } else {
        // Web search or deep search injection
        let searchContext = '';
        if (deepSearchEnabled) {
          const deepResult = await performDeepSearch(input);
          if (deepResult) {
            searchContext = `\n\n[Research Findings]\n${deepResult}\n\nBased on the research above, respond to the user's query:`;
          }
        } else if (webSearchEnabled) {
          const searchResult = await performWebSearch(input);
          if (searchResult) {
            searchContext = `\n\n[Web Search Results]\n${searchResult}\n\nUsing the search results above, respond to the user's query:`;
          }
        }

        const enhancedInput = searchContext ? input + searchContext : input;

        // Single character send flow (original behavior)
        const response = await withFallback<ApiResponse<Message>>(
          () =>
            client.sendMessage(
              enhancedInput,
              {
                ...(reduxContext ?? { type: 'page' as const }),
                systemPrompt,
              },
              currentSessionId,
              attachments.length > 0 ? attachments : undefined,
            ),
          30000,
          { success: false, error: 'AI request timed out. Try again.' },
        );

        if (response.success && response.data) {
          dispatch(addMessage(response.data));

          await saveCurrentChatToDB([...messages, userMessage, response.data]);

          if (reduxAIConfig.provider !== selectedProvider) {
            client.updateAIConfig(reduxAIConfig);
          }
        } else {
          const errorMessage: Message = {
            id: `error_${Date.now()}`,
            role: 'assistant',
            content: `Error: ${response?.error || 'Failed to get response from AI'}`,
            timestamp: Date.now(),
          };
          dispatch(addMessage(errorMessage));
          await saveCurrentChatToDB([...messages, userMessage, errorMessage]);
        }
      }
    } catch (error) {
      console.error('Error sending message:', error);
      const errorMessage: Message = {
        id: `error_${Date.now()}`,
        role: 'assistant',
        content: `Error: ${(error as Error).message || 'Failed to get response from AI'}`,
        timestamp: Date.now(),
      };
      dispatch(addMessage(errorMessage));
      await saveCurrentChatToDB([...messages, userMessage, errorMessage]);
    } finally {
      dispatch(setLoading(false));
    }
  };

  const clearHistory = async () => {
    dispatch(setMessages([]));
    await saveCurrentChatToDB([]);
  };

  const scrollToBottom = () => {
    messagesEndRef.current?.scrollIntoView({
      behavior: lowSpecMode ? 'auto' : 'smooth',
    });
  };

  const copyMessageToClipboard = async (content: string) => {
    try {
      await navigator.clipboard.writeText(content);
      // Optionally show a toast notification or visual feedback
      console.log('Message copied to clipboard');
    } catch (err) {
      console.error('Failed to copy message:', err);
    }
  };

  const copyCodeToClipboard = async (code: string) => {
    try {
      await navigator.clipboard.writeText(code);
      // Optionally show a toast notification or visual feedback
      console.log('Code copied to clipboard');
    } catch (err) {
      console.error('Failed to copy code:', err);
    }
  };

  const resendMessage = async (message: Message) => {
    if (message.role === 'user') {
      // Resend the user's message by putting it in the input field
      setInput(message.content);
    } else if (message.role === 'assistant') {
      // Find the corresponding user message and resend it
      const userMessageIndex = messages.findIndex(
        (msg, idx) => idx < messages.indexOf(message) && msg.role === 'user',
      );
      if (userMessageIndex !== -1) {
        setInput(messages[userMessageIndex].content);
      }
    }
  };

  const getRelativeTime = (timestamp: number): string => {
    const now = Date.now();
    const diffInSeconds = Math.floor((now - timestamp) / 1000);

    if (diffInSeconds < 60) {
      return 'just now';
    } else if (diffInSeconds < 3600) {
      const minutes = Math.floor(diffInSeconds / 60);
      return `${minutes}m ago`;
    } else if (diffInSeconds < 86400) {
      const hours = Math.floor(diffInSeconds / 3600);
      return `${hours}h ago`;
    } else {
      const days = Math.floor(diffInSeconds / 86400);
      return `${days}d ago`;
    }
  };

  const getTimeSinceLastMessage = (currentIndex: number): string | null => {
    if (currentIndex === 0) return null; // First message has no previous message

    const currentTimestamp = messages[currentIndex].timestamp;
    const previousTimestamp = messages[currentIndex - 1].timestamp;

    const diffInSeconds = Math.floor(
      (currentTimestamp - previousTimestamp) / 1000,
    );

    if (diffInSeconds < 60) {
      return `sent ${diffInSeconds}s after previous message`;
    } else if (diffInSeconds < 3600) {
      const minutes = Math.floor(diffInSeconds / 60);
      return `sent ${minutes}m after previous message`;
    } else if (diffInSeconds < 86400) {
      const hours = Math.floor(diffInSeconds / 3600);
      return `sent ${hours}h after previous message`;
    } else {
      const days = Math.floor(diffInSeconds / 86400);
      return `sent ${days}d after previous message`;
    }
  };

  // Render menu for switching sessions
  const renderMenu = () => (
    <div className="menu-overlay">
      <div className="menu-panel">
        <div className="menu-header">
          <h2>Chat Sessions</h2>
          <button onClick={() => setShowMenu(false)} className="close-btn">
            ✕
          </button>
        </div>

        <div className="menu-content">
          <div className="menu-section">
            <div className="session-actions">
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

            <div className="session-list">
              {sessions.map((session) => (
                <div key={session.id} className="session-item">
                  <button
                    onClick={() => {
                      switchToSession(session.id);
                      setShowMenu(false);
                    }}
                    className={session.id === currentSessionId ? 'active' : ''}
                  >
                    <div className="session-title">
                      {session.title || 'Untitled Chat'}
                    </div>
                    <div className="session-date">
                      {new Date(session.updatedAt).toLocaleDateString()}
                    </div>
                  </button>
                  <button
                    onClick={() => deleteSession(session.id)}
                    className="delete-session-btn"
                  >
                    🗑️
                  </button>
                </div>
              ))}

              {sessions.length === 0 && (
                <div className="no-sessions">No chat sessions yet</div>
              )}
            </div>
          </div>
        </div>
      </div>
    </div>
  );

  return (
    <div
      className={
        lowSpecMode ? 'chat-page-container low-spec' : 'chat-page-container'
      }
      data-theme={theme}
    >
      <ChatTabBar
        openTabs={openTabs}
        activeTabId={currentSessionId}
        sessions={sessions}
        onSelect={(sessionId) => void switchToSession(sessionId)}
        onClose={(sessionId) => void closeChatTab(sessionId)}
        onNewTab={() => void createNewSession()}
      />

      <div className="chat-header">
        <h1>💎 Prism Chat</h1>
        <div className="header-actions">
          <button
            onClick={() => {
              // Automatic model selection: pick a model from the provider's
              // cache (or the built-in known list) based on the current input.
              const auto = selectAutoModel(
                {
                  provider: selectedProvider,
                  inputTokens: estimateTokenCount(input),
                  hasImages: false,
                  capability: webSearchEnabled
                    ? 'web-search'
                    : deepSearchEnabled
                      ? 'deepsearch'
                      : councilEnabled
                        ? 'council'
                        : agentEnabled
                          ? 'agent'
                          : 'chat',
                },
                reduxAIConfig.modelCache,
              );
              if (auto) {
                dispatch(
                  updateAIConfigAction({
                    ...reduxAIConfig,
                    provider: selectedProvider,
                    model: auto,
                  }),
                );
              }
            }}
            className="provider-selector"
            title="Auto-select model for the current task"
          >
            <Icon name="bolt" title="Auto model" /> Auto
          </button>
          <select
            value={selectedProvider}
            onChange={(e) =>
              dispatch(
                setSelectedProvider(e.target.value as AIConfig['provider']),
              )
            }
            className="provider-selector"
            aria-label="Select AI provider"
          >
            <option value="openai">OpenAI</option>
            <option value="gemini">Gemini</option>
            <option value="claude">Claude</option>
            <option value="qwen">Qwen</option>
            <option value="prism-api">Prism API</option>
            <option value="koboldcpp">KoboldCPP</option>
            <option value="llamacpp">Llama.cpp</option>
            <option value="ollama">Ollama</option>
            <option value="sglang">SGLang</option>
            <option value="transformers">Transformers</option>
            <option value="deepseek">DeepSeek</option>
            <option value="grok">Grok</option>
            <option value="openrouter">OpenRouter</option>
            <option value="poe">Poe</option>
          </select>

          <ModelPicker
            disabled={loading}
            onSetupProvider={() => setShowProviderSetup((open) => !open)}
          />

          <button
            onClick={() => {
              setShowMessageSearch((open) => !open);
              if (!showMessageSearch) {
                void loadSearchableSessions();
              }
            }}
            className="search-messages-btn"
            title="Search messages"
            aria-label="Search messages"
          >
            ⌕
          </button>
          <button
            onClick={() => {
              setShowContextPanel((open) => !open);
              if (!showContextPanel) {
                void loadContextItems();
              }
            }}
            className="context-panel-btn"
            title="Session context"
            aria-label="Session context"
          >
            🗎
          </button>
          <button onClick={() => setShowMenu(true)} className="menu-btn">
            <Icon name="menu" title="Menu" />
          </button>
          <button onClick={clearHistory} className="clear-btn">
            <Icon name="delete" title="Clear chat" />
          </button>
        </div>
      </div>

      <div className="metrics-bar" data-testid="metrics-bar">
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
        {(() => {
          const sessionTokens = messages.reduce(
            (sum, m) => sum + (m.tokens ?? Math.ceil(m.content.length / 4)),
            0,
          );
          if (sessionTokens === 0) return null;
          return (
            <span className="metrics-item">session {sessionTokens} tok</span>
          );
        })()}
      </div>

      <div className="messages-container" ref={messagesContainerRef}>
        <MessageJumper
          messages={messages}
          currentIndex={currentMessageIndex}
          onJump={(index) => void jumpToMessage(index)}
          scrollRef={messagesContainerRef}
        />
        {messages.length === 0 ? (
          <div className="empty-state">
            <p>👋 Start a new conversation!</p>
            <p>Choose a provider and send your first message.</p>
          </div>
        ) : (
          messages.map((msg, index) => {
            const currentMsgDate = new Date(msg.timestamp);
            const previousMsgDate =
              index > 0 ? new Date(messages[index - 1].timestamp) : null;
            const showDateSeparator =
              !previousMsgDate ||
              currentMsgDate.toDateString() !== previousMsgDate.toDateString();

            const timeString = currentMsgDate.toLocaleTimeString([], {
              hour: '2-digit',
              minute: '2-digit',
              hour12: false,
            });

            return (
              <React.Fragment key={msg.id}>
                {showDateSeparator && (
                  <div className="date-separator">
                    {currentMsgDate.toLocaleDateString([], {
                      weekday: 'long',
                      year: 'numeric',
                      month: 'long',
                      day: 'numeric',
                    })}
                  </div>
                )}
                <div
                  className={`message ${msg.role === 'user' ? 'user' : 'assistant'}${
                    msg.read === false ? ' unread' : ''
                  }`}
                  data-message-index={index}
                >
                  <div className="message-header">
                    <div className="timestamp-container">
                      <span className="message-timestamp">{timeString}</span>
                      <span className="relative-time">
                        {getRelativeTime(msg.timestamp)}
                      </span>
                    </div>
                    {msg.role === 'user' ? (
                      <button
                        className="copy-message-btn"
                        onClick={() => copyMessageToClipboard(msg.content)}
                        title="Copy message"
                      >
                        📋
                      </button>
                    ) : (
                      <>
                        <button
                          className="copy-message-btn"
                          onClick={() => copyMessageToClipboard(msg.content)}
                          title="Copy message"
                        >
                          📋
                        </button>
                        <button
                          className="resend-message-btn"
                          onClick={() => resendMessage(msg)}
                          title="Resend message"
                        >
                          ↪️
                        </button>
                      </>
                    )}
                  </div>
                  {index > 0 && (
                    <div className="time-since-previous">
                      {getTimeSinceLastMessage(index)}
                    </div>
                  )}
                  <div className="message-content">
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
                          if (!inline && match && match[1] === 'mermaid') {
                            return (
                              <MermaidRenderer
                                chart={String(children).replace(/\n$/, '')}
                              />
                            );
                          }
                          return !inline && match ? (
                            <div className="code-block-wrapper">
                              <div className="code-header">
                                <span>{match[1]}</span>
                                <button
                                  className="copy-code-btn"
                                  onClick={() =>
                                    copyCodeToClipboard(String(children))
                                  }
                                  title="Copy code"
                                >
                                  📋
                                </button>
                              </div>
                              <SyntaxHighlighter
                                style={atomDark}
                                language={match[1]}
                                PreTag="div"
                                {...props}
                              >
                                {String(children).replace(/\n$/, '')}
                              </SyntaxHighlighter>
                            </div>
                          ) : (
                            <code className={className} {...props}>
                              {children}
                            </code>
                          );
                        },
                        table({ children, ...props }) {
                          const handleExport = () => {
                            const tableElement =
                              props as unknown as HTMLTableElement;
                            if (!tableElement) return;
                            const rows = Array.from(
                              tableElement.querySelectorAll('tr'),
                            );
                            const csv = rows
                              .map((row) =>
                                Array.from(row.querySelectorAll('td, th'))
                                  .map(
                                    (cell) =>
                                      `"${cell.textContent?.replace(/"/g, '""')}"`,
                                  )
                                  .join(','),
                              )
                              .join('\n');

                            const blob = new Blob([csv], { type: 'text/csv' });
                            const url = URL.createObjectURL(blob);
                            const a = document.createElement('a');
                            a.href = url;
                            a.download = `table-${Date.now()}.csv`;
                            document.body.appendChild(a);
                            a.click();
                            document.body.removeChild(a);
                            URL.revokeObjectURL(url);
                          };

                          return (
                            <div className="table-container">
                              <div className="table-actions">
                                <button
                                  onClick={handleExport}
                                  title="Export CSV"
                                >
                                  📥 Export CSV
                                </button>
                              </div>
                              <table {...props}>{children}</table>
                            </div>
                          );
                        },
                      }}
                    >
                      {msg.content}
                    </ReactMarkdown>
                  </div>
                  {msg.images && msg.images.length > 0 && (
                    <div className="message-images">
                      {msg.images.map((image, imageIndex) => (
                        <div
                          className="message-image"
                          key={`${msg.id}-image-${imageIndex}`}
                        >
                          <img
                            src={image}
                            alt={`Attachment ${imageIndex + 1}`}
                          />
                          {/*
                            Only a user's own attachment can be changed: an
                            assistant message's images are the result of a
                            generation, and removing one would misrepresent
                            what was returned.
                          */}
                          {msg.role === 'user' && (
                            <button
                              type="button"
                              className="message-image-remove"
                              title="Remove this image from the message"
                              aria-label={`Remove attachment ${imageIndex + 1}`}
                              onClick={() =>
                                void removeMessageImage(msg, imageIndex)
                              }
                            >
                              ✕
                            </button>
                          )}
                        </div>
                      ))}
                    </div>
                  )}
                  <ChatMessageEnhanced
                    message={msg}
                    characterId={msg.characterId}
                    onRegenerate={() => resendMessage(msg)}
                    onContinue={() => {
                      const lastAssistant = [...messages]
                        .reverse()
                        .find((m) => m.role === 'assistant');
                      if (lastAssistant) resendMessage(lastAssistant);
                    }}
                  />
                  {msg.context && (
                    <div className="message-context">
                      🔗 {msg.context.title || msg.context.url}
                    </div>
                  )}
                  <MessageActions
                    message={msg}
                    index={index}
                    onToggleRead={(message) => void toggleMessageRead(message)}
                    onSetTag={(message, tag) =>
                      void setMessageTag(message, tag)
                    }
                    onFork={(_message, messageIndex) =>
                      void forkConversation(messageIndex)
                    }
                    onOverwrite={(message, messageIndex, content) =>
                      void overwriteMessage(message, messageIndex, content)
                    }
                  />
                </div>
              </React.Fragment>
            );
          })
        )}

        <div ref={messagesEndRef} />
      </div>

      {showProviderSetup && (
        <div className="provider-setup-panel">
          <ProviderSetup onDone={() => setShowProviderSetup(false)} />
        </div>
      )}

      {showContextPanel ? (
        <ContextPanel
          items={contextItems}
          budget={contextTokenBudget}
          onBudgetChange={setContextTokenBudget}
          onToggle={(id) => {
            void persistContextItems(
              contextItems.map((item) =>
                item.id === id ? { ...item, enabled: !item.enabled } : item,
              ),
            );
          }}
          onRemove={(id) => {
            void persistContextItems(
              contextItems.filter((item) => item.id !== id),
            );
          }}
          onEdit={(id, content, title) =>
            void editContextItem(id, content, title)
          }
        />
      ) : null}

      {showMessageSearch ? (
        <SearchPanel
          currentSessionId={currentSessionId}
          sessions={searchableSessions}
          onClose={() => setShowMessageSearch(false)}
          onSelect={(sessionId, messageIndex) => {
            setShowMessageSearch(false);
            if (sessionId === currentSessionId) {
              void jumpToMessage(messageIndex);
            } else {
              void switchToSession(sessionId, messageIndex);
            }
          }}
        />
      ) : null}

      {councilResponse && (
        <CouncilPanel
          response={councilResponse}
          inProgress={councilInProgress}
          onClose={() => setCouncilResponse(null)}
        />
      )}

      {multiSendResponse && (
        <MultiSendPanel
          response={multiSendResponse}
          inProgress={multiSendInProgress}
          onClose={() => setMultiSendResponse(null)}
        />
      )}

      {debateResult && (
        <DebatePanel
          result={debateResult}
          inProgress={debateInProgress}
          onClose={() => setDebateResult(null)}
        />
      )}

      {(agentResult || agentInProgress) && (
        <>
          <AgentRunnerPanel
            result={agentResult}
            inProgress={agentInProgress}
            currentStep={agentStep}
            maxSteps={undefined}
            onClose={() => {
              setAgentResult(null);
              setAgentStep(0);
            }}
          />
          <AgentConsolePanel
            steps={agentResult?.steps ?? []}
            posture={agentPosture}
            sessionModel={reduxAIConfig?.model}
          />
        </>
      )}

      {showSearchPanel &&
        (searchResults.length > 0 || deepSearchInProgress) && (
          <WebSearchPanel
            results={searchResults}
            deepSearchPhases={deepSearchPhases}
            deepSearchInProgress={deepSearchInProgress}
            onClose={() => setShowSearchPanel(false)}
          />
        )}

      <div className="input-container">
        <div className="mode-bar" role="group" aria-label="Interaction mode">
          {MODES.map((m) => {
            const isPrimary = modeSession.primary === m.id;
            const isMixed = modeSession.mixed.includes(m.id);
            return (
              <span key={m.id} className="mode-tile">
                <button
                  onClick={() =>
                    setModeSession({
                      ...modeSession,
                      primary: m.id,
                      mixed: modeSession.mixed.filter((x) => x !== m.id),
                    })
                  }
                  className={`mode-toggle-btn ${isPrimary ? 'active' : ''} ${isMixed ? 'mixed' : ''}`}
                  title={`${m.blurb} — ${traitsSummary(m)}`}
                >
                  {m.label}
                </button>
                {isPrimary ? (
                  <span
                    className="mode-blend-mark primary"
                    title="Primary mode — owns the prompt voice"
                  >
                    ●
                  </span>
                ) : (
                  <button
                    className="mode-blend-mark"
                    onClick={() =>
                      setModeSession(
                        isMixed
                          ? unmixMode(modeSession, m.id)
                          : mixMode(modeSession, m.id),
                      )
                    }
                    title={
                      isMixed
                        ? `Remove ${m.label} from the blend`
                        : `Blend ${m.label} into this session`
                    }
                  >
                    {isMixed ? '+' : '○'}
                  </button>
                )}
              </span>
            );
          })}
        </div>
        <div className="mode-summary" role="status">
          {sessionSummary(modeSession)} ·{' '}
          {activeFeatures(modeSession).join(' · ') || 'no capabilities'}
          <button
            className="mode-link-btn"
            onClick={() => setShowCapEditor(!showCapEditor)}
          >
            {showCapEditor ? 'hide capabilities' : 'capabilities'}
          </button>
          <button
            className="mode-link-btn"
            onClick={() => setShowPermEditor(!showPermEditor)}
          >
            {showPermEditor ? 'hide permissions' : 'permissions'}
          </button>
        </div>
        {showCapEditor && (
          <div className="mode-editor" role="group" aria-label="Capabilities">
            {FEATURES.map((f) => {
              const on = sessionHasFeature(modeSession, f.id);
              return (
                <label key={f.id} className="cap-row" title={f.description}>
                  <input
                    type="checkbox"
                    checked={on}
                    onChange={(e) =>
                      setModeSession(
                        setFeature(modeSession, f.id, e.target.checked),
                      )
                    }
                  />
                  <span>{f.label}</span>
                </label>
              );
            })}
          </div>
        )}
        {showPermEditor && (
          <div className="mode-editor" role="group" aria-label="Permissions">
            <div className="cap-row">
              <span>default</span>
              <button
                className="mode-link-btn"
                onClick={() =>
                  setModeSession({
                    ...modeSession,
                    defaultPermission: cyclePermission(
                      modeSession.defaultPermission,
                    ),
                  })
                }
              >
                {modeSession.defaultPermission}
              </button>
            </div>
            {availableTools.length === 0 && (
              <div className="cap-row">no tools in this session</div>
            )}
            {availableTools.map((tool) => (
              <div key={tool} className="cap-row">
                <span>{tool}</span>
                <button
                  className="mode-link-btn"
                  onClick={() =>
                    setModeSession(
                      cycleToolPermission(modeSession, tool, availableTools),
                    )
                  }
                >
                  {permissionFor(modeSession, tool)}
                </button>
              </div>
            ))}
          </div>
        )}
        <ChatInputBar
          onOpenCharacterSelector={() => setShowCharacterSelector(true)}
          onOpenPersonaSelector={() => setShowPersonaSelector(true)}
          onOpenPresetManager={() => setShowPresetManager(true)}
          onOpenWorldInfoManager={() => setShowWorldInfoManager(true)}
          onMentionCharacter={(characterId: string) => {
            // Toggle character in addressed list for selective mode
            const current = groupChatState.addressedCharacterIds;
            if (current.includes(characterId)) {
              dispatch(
                setAddressedCharacters(
                  current.filter((id) => id !== characterId),
                ),
              );
            } else {
              dispatch(setAddressedCharacters([...current, characterId]));
            }
          }}
        />
        <div className="chat-attachments">
          <input
            ref={imageInputRef}
            type="file"
            accept="image/*"
            multiple
            hidden
            aria-label="Attach images to the message"
            onChange={(event) => {
              void handleImageFiles(event.target.files);
              event.target.value = '';
            }}
          />
          <button
            type="button"
            onClick={addImageToInput}
            className="attachment-btn"
            title="Attach images to the message"
          >
            🖼️ Attach images
          </button>
          <button
            type="button"
            onClick={() => void transcribeUploadedImages()}
            className="attachment-btn"
            disabled={uploadedImages.length === 0}
            title="Transcribe the attached images"
          >
            🧾 Transcribe images
          </button>
          {uploadedImages.map((image, index) => (
            <div
              key={`attachment-${index}-${image.slice(-16)}`}
              className="attached-image"
            >
              <img src={image} alt={`Attached ${index + 1}`} />
              <button
                type="button"
                onClick={() => removeUploadedImage(index)}
                aria-label={`Remove attached image ${index + 1}`}
                title="Remove image"
              >
                ✕
              </button>
            </div>
          ))}
          {imageStatus && (
            <span className="attachment-status">{imageStatus}</span>
          )}
        </div>
        <textarea
          value={input}
          onChange={(e) => setInput(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter' && !e.shiftKey) {
              e.preventDefault();
              sendMessage();
            }
          }}
          placeholder="Type your message here..."
          disabled={loading}
          rows={3}
        />
        {/*
          The composer's own size. Characters, words and an estimated
          token count, so a long prompt is visible before it is sent
          rather than discovered when the provider rejects it.
        */}
        <div className="input-stats" data-testid="composer-stats">
          {formatTextStats(composerStats)}
          {uploadedImages.length > 0 && (
            <span className="input-stats-attachments">
              {` · ${uploadedImages.length} image${uploadedImages.length === 1 ? '' : 's'}`}
            </span>
          )}
        </div>
        <div className="input-footer">
          <button
            onClick={() => {
              setWebSearchEnabled(!webSearchEnabled);
              if (!webSearchEnabled) {
                setDeepSearchEnabled(false);
                setCouncilEnabled(false);
                setMultiSendEnabled(false);
                setDebateEnabled(false);
                setAgentEnabled(false);
              }
            }}
            className={`mode-toggle-btn ${webSearchEnabled ? 'active' : ''}`}
            title="Web Search"
          >
            <Icon name="search" title="Web Search" />
          </button>
          <button
            onClick={() => {
              setDeepSearchEnabled(!deepSearchEnabled);
              if (!deepSearchEnabled) {
                setWebSearchEnabled(false);
                setCouncilEnabled(false);
                setMultiSendEnabled(false);
                setDebateEnabled(false);
                setAgentEnabled(false);
              }
            }}
            className={`mode-toggle-btn ${deepSearchEnabled ? 'active' : ''}`}
            title="Deep Research"
          >
            <Icon name="science" title="Deep Research" />
          </button>
          <button
            onClick={() => {
              setCouncilEnabled(!councilEnabled);
              if (!councilEnabled) {
                setWebSearchEnabled(false);
                setDeepSearchEnabled(false);
                setMultiSendEnabled(false);
                setDebateEnabled(false);
              }
            }}
            className={`mode-toggle-btn ${councilEnabled ? 'active' : ''}`}
            title="AI Council (multi-model voting)"
          >
            <Icon name="balance" title="AI Council" />
          </button>
          <button
            onClick={() => setThinkingEnabled(!thinkingEnabled)}
            className={`mode-toggle-btn ${thinkingEnabled ? 'active' : ''}`}
            aria-pressed={thinkingEnabled}
            aria-label="Toggle reasoning mode"
            title="Thinking mode (step-by-step reasoning; provider-native where supported)"
          >
            <Icon name="psychology" title="Thinking mode" />
          </button>
          {/*
            Effort only means something once thinking is on, so it appears
            beside the toggle rather than always sitting in the toolbar.
            The request builder maps it to a provider's token budget, so
            a provider that thinks natively spends more or less; one that
            does not ignores it.
          */}
          {thinkingEnabled && (
            <select
              className="mode-toggle-select"
              value={thinkingEffort}
              onChange={(event) =>
                setThinkingEffort(event.target.value as ThinkingEffort)
              }
              aria-label="Reasoning effort"
              title="How much reasoning to spend"
            >
              <option value="low">Low</option>
              <option value="medium">Medium</option>
              <option value="high">High</option>
            </select>
          )}
          <button
            onClick={sendMessage}
            disabled={loading || !input.trim()}
            className="send-btn"
          >
            {agentInProgress
              ? 'Agent…'
              : debateInProgress
                ? 'Debate…'
                : multiSendInProgress
                  ? 'Multi…'
                  : councilInProgress
                    ? 'Council…'
                    : loading
                      ? '…'
                      : 'Send'}
          </button>
        </div>
      </div>

      {showMenu && renderMenu()}

      {showCharacterSelector && (
        <div
          className="st-editor-overlay"
          onClick={() => setShowCharacterSelector(false)}
        >
          <div onClick={(e) => e.stopPropagation()}>
            <CharacterSelector />
          </div>
        </div>
      )}

      {showPersonaSelector && (
        <div
          className="st-editor-overlay"
          onClick={() => setShowPersonaSelector(false)}
        >
          <div onClick={(e) => e.stopPropagation()}>
            <PersonaSelector />
          </div>
        </div>
      )}

      {showPresetManager && (
        <div
          className="st-editor-overlay"
          onClick={() => setShowPresetManager(false)}
        >
          <div onClick={(e) => e.stopPropagation()}>
            <PromptPresetManager />
          </div>
        </div>
      )}

      {showWorldInfoManager && (
        <div
          className="st-editor-overlay"
          onClick={() => setShowWorldInfoManager(false)}
        >
          <div onClick={(e) => e.stopPropagation()}>
            <WorldInfoManager />
          </div>
        </div>
      )}

      {historyMissing && (
        <ErrorModalHost onClose={() => setHistoryMissing(false)} />
      )}
    </div>
  );
}
