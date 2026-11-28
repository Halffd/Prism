import { useState, useEffect, useRef } from 'react';
import { CORE_PROVIDER_IDS } from '../generated/core-providers';
import {
  AIConfig,
  ExtensionSettings,
  PopupDisplayMode,
  PromptShortcut,
  AIMode,
  AICapability,
  HardwareProfile,
  HotkeyBinding,
} from '@prism/shared-types';
import { UnifiedAIClient } from '@prism/api-client';
import {
  DEFAULT_IMAGE_GENERATION_MODEL,
  IMAGE_MODEL_OPTIONS,
  imageModelOptionLabel,
  imageModelsForAccess,
  normalizeImageGenerationModel,
  type ImageModelAccess,
} from '@prism/image-gen';
import { logger, type LogLevel } from '@prism/logging';
import { ModelRecentsEditor } from './ModelRecentsEditor';
import { BackupSettingsPanel } from './BackupSettings';
import { CustomModelManager } from '../chat/CustomModelManager';
import { customModelOptions } from '../chat/custom-model';
import { exportData, importData, clearData, downloadEnvelope, parseImport } from '../chat/sync';
import {
  defaultMediaSettings,
  loadMediaSettings,
  MEDIA_CAPABILITY_LABELS,
  providersForCapability,
  saveMediaSettings,
  type MediaCapability,
  type MediaSettings,
} from '../chat/media-capabilities';
import {
  getSetting,
  saveSetting,
  getSiteFilters,
  addSiteFilter,
  removeSiteFilter,
  getImageGenConfig,
  saveImageGenConfig,
  getHotkeys,
  saveHotkey,
  getChatSessionsDetailed,
} from '@prism/shared-db';
import {
  applyBackupEnvelope,
  buildBackupEnvelope,
  parseBackupEnvelope,
} from '../popup/session-data';
import './Settings.scss';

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

interface SettingsProps {
  onClose?: () => void;
}

const IMAGE_ACCESS_LABEL: Record<ImageModelAccess, string> = {
  free: 'Free models',
  'pro-only': 'Pro-only models',
};

/** Providers whose model list the core can refresh: each exposes an
 *  OpenAI-compatible `/models` endpoint. The extension-only providers
 *  (Claude's native API, Poe, Transformers, Cloudflare Workers, Z.AI)
 *  have no such endpoint, so auto-refresh is skipped for them. Ids come
 *  from the core's own table, so adding a provider to the core does not
 *  need an edit here. */
const REFRESHABLE_PROVIDER_IDS: ReadonlySet<string> = new Set(
  CORE_PROVIDER_IDS.filter((id) => id !== 'prism-api'),
);

export function Settings({ onClose }: SettingsProps) {
  const [aiConfig, setAiConfig] = useState<AIConfig>(defaultAIConfig);
  const [imageGenerationApiKey, setImageGenerationApiKey] =
    useState<string>('');
  const [imageGenerationModel, setImageGenerationModel] = useState<string>(
    DEFAULT_IMAGE_GENERATION_MODEL,
  );
  const [syncStatus, setSyncStatus] = useState<string>('');
  const syncFileRef = useRef<HTMLInputElement>(null);
  const sessionBackupFileRef = useRef<HTMLInputElement>(null);
  const [mediaSettings, setMediaSettings] =
    useState<MediaSettings>(defaultMediaSettings);
  const [excludedSites, setExcludedSites] = useState<string[]>([]);
  const [whitelistedSites, setWhitelistedSites] = useState<string[]>([]);
  const [promptShortcuts, setPromptShortcuts] = useState<PromptShortcut[]>([]);
  const [newPrompt, setNewPrompt] = useState({
    name: '',
    content: '',
    category: '',
    shortcutKey: '',
  });
  const [loading, setLoading] = useState<boolean>(true);
  const [fetchingModels, setFetchingModels] = useState<boolean>(false);
  const [availableModels, setAvailableModels] = useState<string[]>([]);
  const [displayMode, setDisplayMode] = useState<PopupDisplayMode>('popup');
  const [sidebarPosition, setSidebarPosition] = useState<'left' | 'right'>(
    'right',
  );
  const [sidebarWidth, setSidebarWidth] = useState<number>(350);
  const [pageContentTokenLimit, setPageContentTokenLimit] =
    useState<number>(20000);
  const [totalMessageTokenLimit, setTotalMessageTokenLimit] =
    useState<number>(20000);
  // Removed commandPrefix state as we're using individual prompt shortcuts instead of global prefix
  const [buttonPositionTop, setButtonPositionTop] = useState<number>(20);
  const [buttonPositionRight, setButtonPositionRight] = useState<number>(20);
  const [textSelectionKey, setTextSelectionKey] = useState<string>('1');
  const [pageContextKey, setPageContextKey] = useState<string>('2');
  const [pageScreenshotKey, setPageScreenshotKey] = useState<string>('3');
  const [clipboardKey, setClipboardKey] = useState<string>('4');
  const [pageInfoKey, setPageInfoKey] = useState<string>('5');
  const [iframeToggleKey, setIframeToggleKey] = useState<string>('`');
  const [hotkeyBindings, setHotkeyBindings] = useState<HotkeyBinding[]>([]);
  const [systemPrompt, setSystemPrompt] = useState<string>('');
  const [buttonSensitivityAreaPercentage, setButtonSensitivityAreaPercentage] =
    useState<number>(10);
  const [saveTimeout, setSaveTimeout] = useState<NodeJS.Timeout | null>(null);
  const [apiClient, setApiClient] = useState<UnifiedAIClient | null>(null);

  // Refresh the log viewer snapshot every 2s while Settings is open
  useEffect(() => {
    const interval = setInterval(() => {
      setLogEntries(logger.entries());
    }, 2000);
    return () => clearInterval(interval);
  }, []);
  const [adapterMode, setAdapterMode] = useState<AIMode>(
    aiConfig.mode || 'api',
  );
  const [capabilityModes, setCapabilityModes] = useState<
    Partial<Record<AICapability, AIMode>>
  >(aiConfig.capabilityModes || {});
  const [prismApiUrl, setPrismApiUrl] = useState<string>(
    aiConfig.providerKeys?.['prism-api'] || 'http://localhost:3000/api',
  );
  const [prismApiKey, setPrismApiKey] = useState<string>('');
  const [hardware, setHardware] = useState<HardwareProfile>({
    preferredCompute: 'auto',
  });
  const [lowSpecMode, setLowSpecMode] = useState<boolean>(false);
  const [theme, setTheme] = useState<
    'dark' | 'light' | 'high-contrast' | 'monokai' | 'material' | 'github'
  >('dark');
  const [logConfig, setLogConfig] = useState<{
    defaultLevel: LogLevel;
    console: boolean;
  }>({ defaultLevel: 'info', console: true });
  const [logEntries, setLogEntries] = useState<
    import('@prism/logging').LogEntry[]
  >([]);

  useEffect(() => {
    // Load the media capability keys and provider choices.
    loadMediaSettings()
      .then(setMediaSettings)
      .catch(() => {
        // Storage failures leave the defaults in place.
      });
  }, []);

  useEffect(() => {
    // Load the page-level hotkey bindings.
    getHotkeys()
      .then(setHotkeyBindings)
      .catch(() => {
        // Storage failures leave the defaults in place.
      });
  }, []);

  /**
   * Saves a hotkey binding and mirrors the updated list into
   * `chrome.storage.local`, where the content script reads it.
   */
  const persistHotkey = async (binding: HotkeyBinding) => {
    try {
      await saveHotkey(binding);
      const updated = await getHotkeys();
      setHotkeyBindings(updated);
      await chrome.storage.local.set({ prismHotkeys: updated });
    } catch (error) {
      console.error('Failed to save hotkey:', error);
    }
  };

  const updateHotkeyCombination = (
    id: string,
    combination: string,
  ) => {
    setHotkeyBindings((previous) =>
      previous.map((binding) =>
        binding.id === id ? { ...binding, combination } : binding,
      ),
    );
  };

  const updateHotkeyEnabled = (id: string, enabled: boolean) => {
    setHotkeyBindings((previous) => {
      const binding = previous.find((candidate) => candidate.id === id);
      if (!binding) {
        return previous;
      }
      void persistHotkey({ ...binding, enabled });
      return previous.map((candidate) =>
        candidate.id === id ? { ...candidate, enabled } : candidate,
      );
    });
  };

  useEffect(() => {
    // Initialize API client with current settings
    const initializeApiClient = async () => {
      // Try to get AI config from local database first, fallback to chrome.storage
      let aiConfig = await getSetting<AIConfig>('aiConfig');

      if (!aiConfig) {
        // Fallback to chrome.storage if not found in local DB
        const result = await chrome.storage.local.get(['aiConfig']);
        aiConfig = result.aiConfig;
      }

      const client = new UnifiedAIClient({
        aiConfig: aiConfig,
        prismApiUrl:
          aiConfig?.providerKeys?.['prism-api'] || 'http://localhost:3000/api',
      });
      setApiClient(client);
      loadSettings(client);
    };

    initializeApiClient();
  }, []);

  // Auto-save settings when any setting changes
  useEffect(() => {
    // Clear previous timeout
    if (saveTimeout) {
      clearTimeout(saveTimeout);
    }

    // Set new timeout to save settings after 1 second of inactivity
    const timeout = setTimeout(() => {
      updateSettingsAuto();
    }, 1000);

    setSaveTimeout(timeout);

    // Cleanup function
    return () => {
      if (timeout) {
        clearTimeout(timeout);
      }
    };
  }, [
    aiConfig,
    imageGenerationApiKey,
    imageGenerationModel,
    excludedSites,
    whitelistedSites,
    displayMode,
    sidebarPosition,
    sidebarWidth,
    adapterMode,
    capabilityModes,
    prismApiUrl,
    prismApiKey,
  ]);

  const loadSettings = async (client: UnifiedAIClient) => {
    try {
      // Load AI configuration from local database first, fallback to chrome.storage
      let aiConfig = await getSetting<AIConfig>('aiConfig');

      if (!aiConfig) {
        // Fallback to chrome.storage if not found in local DB
        const result = await chrome.storage.local.get(['aiConfig']);
        aiConfig = result.aiConfig;
      }

      if (aiConfig) {
        let config = aiConfig as AIConfig;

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

        setAiConfig(config);
        if (config.hardware) {
          setHardware({
            ...config.hardware,
            preferredCompute: config.hardware.preferredCompute ?? 'auto',
          });
        }
        if (config.lowSpecMode !== undefined) {
          setLowSpecMode(config.lowSpecMode);
        }
      } else {
        setAiConfig(defaultAIConfig);
      }

      // Load persisted theme
      const savedDisplaySettings =
        await getSetting<ExtensionSettings>('displaySettings');
      if (savedDisplaySettings?.theme) {
        setTheme(savedDisplaySettings.theme);
      }

      // Load persisted logging config
      const savedLogConfig = await getSetting<{
        defaultLevel: LogLevel;
        console: boolean;
      }>('logConfig');
      if (
        savedLogConfig?.defaultLevel ||
        savedLogConfig?.console !== undefined
      ) {
        const next = {
          defaultLevel: savedLogConfig.defaultLevel ?? 'info',
          console: savedLogConfig.console ?? true,
        };
        setLogConfig(next);
        logger.configure(next);
      }

      // Load image generation config from local database
      const imageGenConfig = await getImageGenConfig();
      if (imageGenConfig) {
        setImageGenerationApiKey(imageGenConfig.apiKey);
        setImageGenerationModel(
          normalizeImageGenerationModel(imageGenConfig.model),
        );
      } else {
        // Fallback to chrome.storage
        const result = await chrome.storage.local.get([
          'imageGenApiKey',
          'imageGenModel',
        ]);
        if (result.imageGenApiKey) {
          setImageGenerationApiKey(result.imageGenApiKey);
        }
        if (result.imageGenModel) {
          setImageGenerationModel(
            normalizeImageGenerationModel(result.imageGenModel),
          );
        }
      }

      // Load site filters from local database
      const excludedFilters = await getSiteFilters('exclude');
      setExcludedSites(excludedFilters.map((f) => f.urlPattern));

      const whitelistedFilters = await getSiteFilters('whitelist');
      setWhitelistedSites(whitelistedFilters.map((f) => f.urlPattern));

      // Load display preferences from local database
      const displaySettings =
        await getSetting<ExtensionSettings>('displaySettings');
      if (displaySettings) {
        setDisplayMode(displaySettings.popupDisplayMode || 'popup');
        setSidebarPosition(displaySettings.sidebarPosition || 'right');
        setSidebarWidth(displaySettings.sidebarWidth || 350);
        setPageContentTokenLimit(
          displaySettings.pageContentTokenLimit || 20000,
        );
        setTotalMessageTokenLimit(
          displaySettings.totalMessageTokenLimit || 20000,
        );
        // Removed commandPrefix loading as we're using individual prompt shortcuts instead of global prefix
        setButtonPositionTop(displaySettings.buttonPosition?.top || 20);
        setButtonPositionRight(displaySettings.buttonPosition?.right || 20);
        setTextSelectionKey(displaySettings.textSelectionKey || '1');
        setPageContextKey(displaySettings.pageContextKey || '2');
        setPageScreenshotKey(displaySettings.pageScreenshotKey || '3');
        setClipboardKey(displaySettings.clipboardKey || '4');
        setPageInfoKey(displaySettings.pageInfoKey || '5');
        setIframeToggleKey(displaySettings.iframeToggleKey || '`');
        setSystemPrompt(displaySettings.systemPrompt || '');
        setButtonSensitivityAreaPercentage(
          displaySettings.buttonSensitivityAreaPercentage || 10,
        );
        setAdapterMode(displaySettings.adapterMode || aiConfig?.mode || 'api');
        setCapabilityModes(
          displaySettings.capabilityModes || aiConfig?.capabilityModes || {},
        );
        setPrismApiUrl(
          displaySettings.prismApiUrl || 'http://localhost:3000/api',
        );
        setPrismApiKey(displaySettings.prismApiKey || '');
      } else {
        // Fallback to chrome.storage
        const result = await chrome.storage.local.get(['displaySettings']);
        if (result.displaySettings) {
          const settings = result.displaySettings as ExtensionSettings;
          setDisplayMode(settings.popupDisplayMode || 'popup');
          setSidebarPosition(settings.sidebarPosition || 'right');
          setSidebarWidth(settings.sidebarWidth || 350);
          setPageContentTokenLimit(settings.pageContentTokenLimit || 20000);
          setTotalMessageTokenLimit(settings.totalMessageTokenLimit || 20000);
          // Removed commandPrefix loading as we're using individual prompt shortcuts instead of global prefix
          setButtonPositionTop(settings.buttonPosition?.top || 20);
          setButtonPositionRight(settings.buttonPosition?.right || 20);
          setTextSelectionKey(settings.textSelectionKey || '1');
          setPageContextKey(settings.pageContextKey || '2');
          setPageScreenshotKey(settings.pageScreenshotKey || '3');
          setClipboardKey(settings.clipboardKey || '4');
          setPageInfoKey(settings.pageInfoKey || '5');
          setIframeToggleKey(settings.iframeToggleKey || '`');
          setSystemPrompt(settings.systemPrompt || '');
          setButtonSensitivityAreaPercentage(
            settings.buttonSensitivityAreaPercentage || 10,
          );
          setAdapterMode(settings.adapterMode || 'api');
          setCapabilityModes(settings.capabilityModes || {});
          setPrismApiUrl(settings.prismApiUrl || 'http://localhost:3000/api');
          setPrismApiKey(settings.prismApiKey || '');
        } else {
          // Set defaults
          setDisplayMode('popup');
          setSidebarPosition('right');
          setSidebarWidth(350);
          setPageContentTokenLimit(20000);
          setTotalMessageTokenLimit(20000);
          // Removed commandPrefix initialization as we're using individual prompt shortcuts instead of global prefix
          setButtonPositionTop(20);
          setButtonPositionRight(20);
          setTextSelectionKey('1');
          setPageContextKey('2');
          setPageScreenshotKey('3');
          setClipboardKey('4');
          setPageInfoKey('5');
          setIframeToggleKey('`');
          setSystemPrompt('');
          setButtonSensitivityAreaPercentage(10);
        }
      }

      // Load prompt shortcuts from API
      if (client) {
        try {
          const response = await client.getSyncedData();
          if (response.success && response.data?.prompts) {
            setPromptShortcuts(response.data.prompts);

            // Also sync to chrome.storage.local for content script access
            if (
              typeof chrome !== 'undefined' &&
              chrome.storage &&
              chrome.storage.local
            ) {
              try {
                await chrome.storage.local.set({
                  promptShortcuts: response.data.prompts,
                });
              } catch (error) {
                console.warn(
                  'Could not sync prompt shortcuts to chrome.storage.local:',
                  error,
                );
              }
            }
          } else {
            // Fallback to empty array if API call fails
            setPromptShortcuts([]);
          }
        } catch (error) {
          console.debug('Backend unavailable, using local storage only');
          // Fallback to empty array if API call fails
          setPromptShortcuts([]);
        }
      } else {
        // Fallback to empty array if no client
        setPromptShortcuts([]);
      }
    } catch (error) {
      console.error('Failed to load settings:', error);
      setAiConfig(defaultAIConfig);
      setPromptShortcuts([]);
    } finally {
      setLoading(false);
    }
  };

  const fetchAvailableModels = async () => {
    setFetchingModels(true);
    try {
      // A selected custom model is addressed at its own endpoint, so its
      // model list comes from there and not from the hosted provider that
      // happens to be selected in the provider list.
      const customOptions = customModelOptions(aiConfig);
      if (customOptions.length > 0) {
        setAvailableModels(customOptions);
        return;
      }

      // Create a temporary client with the current AI config
      // Update the current provider's API key in the config temporarily to use the new providerKeys structure
      const tempConfig = { ...aiConfig };

      if (tempConfig.providerKeys) {
        // Temporarily set apiKey to the current provider's key
        tempConfig.apiKey = tempConfig.providerKeys[tempConfig.provider] || '';

        // For prism-api, use the apiUrl field
        if (
          tempConfig.provider === 'prism-api' &&
          tempConfig.providerKeys['prism-api']
        ) {
          tempConfig.apiUrl = tempConfig.providerKeys['prism-api'];
        }
      }

      const client = new UnifiedAIClient({ aiConfig: tempConfig });
      const models = await client.getAvailableModels();
      setAvailableModels(models);

      // Cache fetched models per provider so they persist across provider switches
      setAiConfig((prev) => ({
        ...prev,
        modelCache: {
          ...(prev.modelCache ?? {}),
          [prev.provider]: Array.from(
            new Set([...(prev.modelCache?.[prev.provider] ?? []), ...models]),
          ),
        },
      }));
    } catch (error) {
      console.error('Error fetching available models:', error);
      alert(
        'Failed to fetch available models. Please check your API key and connection.',
      );
    } finally {
      setFetchingModels(false);
    }
  };

  // Auto-refresh the model list when the provider (or its key) changes,
  // so switching providers never presents a stale list. Matches the
  // desktop surfaces, where selecting a provider re-reads the model
  // list rather than relying only on the manual Fetch Available Models
  // button. The key is a dependency because a provider whose key is
  // entered last cannot be fetched until the key is known.
  //
  // Silently skipped: an in-flight fetch (the button owns the status),
  // a provider with no refreshable endpoint, and a missing key (the
  // button surfaces that error; an automatic fetch would fire it on
  // every keypress).
  useEffect(() => {
    if (fetchingModels) return undefined;
    if (!REFRESHABLE_PROVIDER_IDS.has(aiConfig.provider)) return undefined;
    if ((aiConfig.providerKeys?.[aiConfig.provider] ?? '').trim() === '') {
      return undefined;
    }
    let cancelled = false;
    const timer: ReturnType<typeof setTimeout> = setTimeout(() => {
      if (!cancelled) void fetchAvailableModels();
    }, 400);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [aiConfig.provider, aiConfig.providerKeys?.[aiConfig.provider]]);

  const updateSettings = async () => {
    try {
      // Update the current provider's API key in the providerKeys object
      const updatedConfig = {
        ...aiConfig,
        mode: adapterMode,
        capabilityModes,
        hardware,
        lowSpecMode,
      };

      if (updatedConfig.providerKeys) {
        // Set the apiKey field to the current provider's key for backward compatibility
        updatedConfig.apiKey =
          updatedConfig.providerKeys[updatedConfig.provider] || '';

        // For prism-api, also use the apiUrl field
        if (
          updatedConfig.provider === 'prism-api' &&
          updatedConfig.providerKeys['prism-api']
        ) {
          updatedConfig.apiUrl = updatedConfig.providerKeys['prism-api'];
        }
      }

      // Save AI configuration to local database
      await saveSetting('aiConfig', updatedConfig);

      // Also save to chrome.storage for compatibility
      await chrome.storage.local.set({
        aiConfig: updatedConfig,
      });

      await chrome.runtime.sendMessage({
        type: 'UPDATE_AI_CONFIG',
        data: updatedConfig,
      });

      // Save image generation settings to local database
      await saveImageGenConfig(imageGenerationApiKey, imageGenerationModel);

      // Also save to chrome.storage for compatibility
      await chrome.storage.local.set({
        imageGenApiKey: imageGenerationApiKey,
        imageGenModel: imageGenerationModel,
      });

      // Save the media capability keys and provider choices.
      await saveMediaSettings(mediaSettings);

      // Save excluded and whitelisted sites to local database
      // First, remove all existing filters
      const allFilters = await getSiteFilters();
      for (const filter of allFilters) {
        await removeSiteFilter(filter.id!);
      }

      // Then add the current filters
      for (const site of excludedSites) {
        await addSiteFilter(site, 'exclude');
      }
      for (const site of whitelistedSites) {
        await addSiteFilter(site, 'whitelist');
      }

      // Also save to chrome.storage for compatibility
      await chrome.storage.local.set({
        excludedSites: excludedSites,
        whitelistedSites: whitelistedSites,
      });

      // Save display preferences to local database
      const displaySettingsObj: ExtensionSettings = {
        popupDisplayMode: displayMode,
        sidebarPosition: sidebarPosition as 'left' | 'right',
        sidebarWidth: sidebarWidth,
        enablePopupIframe: displayMode === 'iframe',
        enableSidebar: displayMode === 'sidebar',
        defaultProvider: updatedConfig.provider,
        pageContentTokenLimit: pageContentTokenLimit,
        totalMessageTokenLimit: totalMessageTokenLimit,
        textSelectionKey: textSelectionKey,
        pageContextKey: pageContextKey,
        pageScreenshotKey: pageScreenshotKey,
        clipboardKey: clipboardKey,
        pageInfoKey: pageInfoKey,
        iframeToggleKey: iframeToggleKey,
        systemPrompt: systemPrompt,
        buttonPosition: {
          top: buttonPositionTop,
          right: buttonPositionRight,
        },
        buttonSensitivityAreaPercentage: buttonSensitivityAreaPercentage,
        adapterMode: adapterMode,
        capabilityModes: capabilityModes,
        prismApiUrl: prismApiUrl,
        prismApiKey: prismApiKey,
        theme: theme,
      };

      await saveSetting('displaySettings', displaySettingsObj);

      // Also save to chrome.storage for compatibility
      await chrome.storage.local.set({
        displaySettings: displaySettingsObj,
      });

      // Send a message to update the display mode across the extension
      await chrome.runtime.sendMessage({
        type: 'UPDATE_DISPLAY_MODE',
        data: {
          popupDisplayMode: displayMode,
          sidebarPosition: sidebarPosition,
          sidebarWidth: sidebarWidth,
          pageContentTokenLimit: pageContentTokenLimit,
          totalMessageTokenLimit: totalMessageTokenLimit,
        },
      });

      // Sync prompt shortcuts to the API if available
      if (apiClient) {
        try {
          const response = await apiClient.syncPrompts(promptShortcuts);
          if (!response.success) {
            console.error('Failed to sync prompt shortcuts:', response.error);
          }
        } catch (error) {
          console.debug('Backend unavailable, using local storage only');
        }
      }

      if (onClose) onClose();
    } catch (error) {
      console.error('Failed to update settings:', error);
    }
  };

  const updateMediaSetting = (
    capability: MediaCapability,
    patch: Partial<MediaSettings[MediaCapability]>,
  ) => {
    setMediaSettings((previous) => {
      const next = {
        ...previous,
        [capability]: { ...previous[capability], ...patch },
      };
      saveMediaSettings(next).catch(() => undefined);
      return next;
    });
  };

  const updateSettingsAuto = async () => {
    try {
      // Update the current provider's API key in the providerKeys object
      const updatedConfig = {
        ...aiConfig,
        mode: adapterMode,
        capabilityModes,
        hardware,
        lowSpecMode,
      };

      if (updatedConfig.providerKeys) {
        // Set the apiKey field to the current provider's key for backward compatibility
        updatedConfig.apiKey =
          updatedConfig.providerKeys[updatedConfig.provider] || '';

        // For prism-api, also use the apiUrl field
        if (
          updatedConfig.provider === 'prism-api' &&
          updatedConfig.providerKeys['prism-api']
        ) {
          updatedConfig.apiUrl = updatedConfig.providerKeys['prism-api'];
        }
      }

      // Save AI configuration to local database
      await saveSetting('aiConfig', updatedConfig);

      // Also save to chrome.storage for compatibility
      await chrome.storage.local.set({
        aiConfig: updatedConfig,
      });

      await chrome.runtime.sendMessage({
        type: 'UPDATE_AI_CONFIG',
        data: updatedConfig,
      });

      // Save image generation settings to local database
      await saveImageGenConfig(imageGenerationApiKey, imageGenerationModel);

      // Also save to chrome.storage for compatibility
      await chrome.storage.local.set({
        imageGenApiKey: imageGenerationApiKey,
        imageGenModel: imageGenerationModel,
      });

      // Save the media capability keys and provider choices.
      await saveMediaSettings(mediaSettings);

      // Save excluded and whitelisted sites to local database
      // First, remove all existing filters
      const allFilters = await getSiteFilters();
      for (const filter of allFilters) {
        await removeSiteFilter(filter.id!);
      }

      // Then add the current filters
      for (const site of excludedSites) {
        await addSiteFilter(site, 'exclude');
      }
      for (const site of whitelistedSites) {
        await addSiteFilter(site, 'whitelist');
      }

      // Also save to chrome.storage for compatibility
      await chrome.storage.local.set({
        excludedSites: excludedSites,
        whitelistedSites: whitelistedSites,
      });

      // Save display preferences to local database
      const displaySettingsObj: ExtensionSettings = {
        popupDisplayMode: displayMode,
        sidebarPosition: sidebarPosition as 'left' | 'right',
        sidebarWidth: sidebarWidth,
        enablePopupIframe: displayMode === 'iframe',
        enableSidebar: displayMode === 'sidebar',
        defaultProvider: updatedConfig.provider,
        pageContentTokenLimit: pageContentTokenLimit,
        totalMessageTokenLimit: totalMessageTokenLimit,
        textSelectionKey: textSelectionKey,
        pageContextKey: pageContextKey,
        pageScreenshotKey: pageScreenshotKey,
        clipboardKey: clipboardKey,
        pageInfoKey: pageInfoKey,
        iframeToggleKey: iframeToggleKey,
        systemPrompt: systemPrompt,
        buttonPosition: {
          top: buttonPositionTop,
          right: buttonPositionRight,
        },
        buttonSensitivityAreaPercentage: buttonSensitivityAreaPercentage,
        adapterMode: adapterMode,
        capabilityModes: capabilityModes,
        prismApiUrl: prismApiUrl,
        prismApiKey: prismApiKey,
        theme: theme,
      };

      await saveSetting('displaySettings', displaySettingsObj);

      // Also save to chrome.storage for compatibility
      await chrome.storage.local.set({
        displaySettings: displaySettingsObj,
      });

      // Send a message to update the display mode across the extension
      await chrome.runtime.sendMessage({
        type: 'UPDATE_DISPLAY_MODE',
        data: {
          popupDisplayMode: displayMode,
          sidebarPosition: sidebarPosition,
          sidebarWidth: sidebarWidth,
          pageContentTokenLimit: pageContentTokenLimit,
          totalMessageTokenLimit: totalMessageTokenLimit,
        },
      });

      // Sync prompt shortcuts to the API if available
      if (apiClient) {
        try {
          const response = await apiClient.syncPrompts(promptShortcuts);
          if (!response.success) {
            console.error('Failed to sync prompt shortcuts:', response.error);
          }
        } catch (error) {
          console.debug('Backend unavailable, using local storage only');
        }
      }
    } catch (error) {
      console.error('Failed to auto-save settings:', error);
    }
  };

  const addExcludedSite = async () => {
    const site = prompt(
      'Enter site URL to exclude (e.g., example.com or www.example.com):',
    );
    if (site && !excludedSites.includes(site)) {
      // Add to local state
      const newExcludedSites = [...excludedSites, site];
      setExcludedSites(newExcludedSites);

      // Add to local database
      await addSiteFilter(site, 'exclude');

      // Update chrome.storage for compatibility
      await chrome.storage.local.set({ excludedSites: newExcludedSites });
    }
  };

  const removeExcludedSite = async (index: number) => {
    const newSites = [...excludedSites];
    const removedSite = newSites.splice(index, 1)[0];
    setExcludedSites(newSites);

    // Remove from local database
    const allFilters = await getSiteFilters('exclude');
    const filterToRemove = allFilters.find((f) => f.urlPattern === removedSite);
    if (filterToRemove) {
      await removeSiteFilter(filterToRemove.id!);
    }

    // Update chrome.storage for compatibility
    await chrome.storage.local.set({ excludedSites: newSites });
  };

  const addWhitelistedSite = async () => {
    const site = prompt(
      'Enter site URL to whitelist (e.g., example.com or www.example.com):',
    );
    if (site && !whitelistedSites.includes(site)) {
      // Add to local state
      const newWhitelistedSites = [...whitelistedSites, site];
      setWhitelistedSites(newWhitelistedSites);

      // Add to local database
      await addSiteFilter(site, 'whitelist');

      // Update chrome.storage for compatibility
      await chrome.storage.local.set({ whitelistedSites: newWhitelistedSites });
    }
  };

  const removeWhitelistedSite = async (index: number) => {
    const newSites = [...whitelistedSites];
    const removedSite = newSites.splice(index, 1)[0];
    setWhitelistedSites(newSites);

    // Remove from local database
    const allFilters = await getSiteFilters('whitelist');
    const filterToRemove = allFilters.find((f) => f.urlPattern === removedSite);
    if (filterToRemove) {
      await removeSiteFilter(filterToRemove.id!);
    }

    // Update chrome.storage for compatibility
    await chrome.storage.local.set({ whitelistedSites: newSites });
  };

  const addNewPrompt = async () => {
    if (newPrompt.name && newPrompt.content && apiClient) {
      const prompt: PromptShortcut = {
        id: `prompt_${Date.now()}`,
        name: newPrompt.name,
        content: newPrompt.content,
        category: newPrompt.category || 'General',
        shortcutKey: newPrompt.shortcutKey || undefined,
        createdAt: Date.now(),
      };
      await savePromptShortcutToAPI(prompt);
      setNewPrompt({ name: '', content: '', category: '', shortcutKey: '' });
    }
  };

  const savePromptShortcutToAPI = async (prompt: PromptShortcut) => {
    if (!apiClient) {
      console.error('API client not initialized');
      return;
    }

    try {
      // Add the new prompt to the current list
      const updatedPrompts = [...promptShortcuts, prompt];

      // Sync all prompts to the API
      const response = await apiClient.syncPrompts(updatedPrompts);
      if (response.success) {
        // Refresh the list from the API response to ensure consistency
        const syncResponse = await apiClient.getSyncedData();
        if (syncResponse.success && syncResponse.data?.prompts) {
          setPromptShortcuts(syncResponse.data.prompts);

          // Also sync to chrome.storage.local for content script access
          if (
            typeof chrome !== 'undefined' &&
            chrome.storage &&
            chrome.storage.local
          ) {
            try {
              await chrome.storage.local.set({
                promptShortcuts: syncResponse.data.prompts,
              });
            } catch (error) {
              console.warn(
                'Could not sync prompt shortcuts to chrome.storage.local:',
                error,
              );
            }
          }
        }
      } else {
        console.error('Failed to sync prompt shortcut:', response.error);
      }
    } catch (error) {
      console.debug('Backend unavailable, using local storage only');
    }
  };

  const deletePromptShortcutFromAPI = async (promptId: string) => {
    if (!apiClient) {
      console.error('API client not initialized');
      return;
    }

    if (
      window.confirm('Are you sure you want to delete this prompt shortcut?')
    ) {
      try {
        // Remove the prompt from the current list
        const updatedPrompts = promptShortcuts.filter(
          (prompt) => prompt.id !== promptId,
        );

        // Sync all prompts to the API
        const response = await apiClient.syncPrompts(updatedPrompts);
        if (response.success) {
          // Refresh the list from the API response to ensure consistency
          const syncResponse = await apiClient.getSyncedData();
          if (syncResponse.success && syncResponse.data?.prompts) {
            setPromptShortcuts(syncResponse.data.prompts);

            // Also sync to chrome.storage.local for content script access
            if (
              typeof chrome !== 'undefined' &&
              chrome.storage &&
              chrome.storage.local
            ) {
              try {
                await chrome.storage.local.set({
                  promptShortcuts: syncResponse.data.prompts,
                });
              } catch (error) {
                console.warn(
                  'Could not sync prompt shortcuts to chrome.storage.local:',
                  error,
                );
              }
            }
          }
        } else {
          console.error(
            'Failed to sync prompt shortcuts after deletion:',
            response.error,
          );
        }
      } catch (error) {
        console.debug('Backend unavailable, using local storage only');
      }
    }
  };

  if (loading) {
    return (
      <div className="settings-container">
        <div className="loading">Loading settings...</div>
      </div>
    );
  }

  return (
    <div className="settings-container">
      <div className="settings-header">
        <h2>Extension Settings</h2>
        {onClose && (
          <button onClick={onClose} className="close-btn">
            ✕
          </button>
        )}
      </div>

      <div className="settings-content">
        <div className="settings-section">
          <h3>AI Provider Selection</h3>
          <div className="form-group">
            <label>Active AI Provider</label>
            <select
              value={aiConfig.provider}
              onChange={(e) =>
                setAiConfig({ ...aiConfig, provider: e.target.value as any })
              }
              className="form-control"
            >
              <option value="prism-api">Prism API</option>
              <option value="openai">OpenAI (ChatGPT)</option>
              <option value="gemini">Google Gemini</option>
              <option value="qwen">Alibaba Qwen</option>
              <option value="koboldcpp">KoboldCPP</option>
              <option value="llamacpp">Llama.cpp</option>
              <option value="ollama">Ollama</option>
              <option value="sglang">SGLang</option>
              <option value="transformers">Transformers</option>
              <option value="claude">Claude</option>
              <option value="deepseek">DeepSeek</option>
              <option value="grok">Grok</option>
              <option value="openrouter">OpenRouter</option>
              <option value="poe">Poe</option>
              <option value="mistral">Mistral</option>
              <option value="cohere">Cohere</option>
              <option value="together">Together AI</option>
              <option value="perplexity">Perplexity</option>
              <option value="fireworks">Fireworks AI</option>
              <option value="cloudflare-workers">Cloudflare Workers</option>
              <option value="elevenlabs">ElevenLabs</option>
              <option value="stability">Stability AI</option>
              <option value="huggingface">Hugging Face</option>
              <option value="meshy">Meshy</option>
              <option value="tripo">Tripo</option>
              <option value="runway">Runway</option>
              <option value="kling">Kling</option>
              <option value="luma">Luma</option>
            </select>
          </div>
        </div>

        <div className="settings-section">
          <h3>Adapter Mode</h3>
          <div className="form-group">
            <label>Global AI Routing Mode</label>
            <select
              value={adapterMode}
              onChange={(e) => setAdapterMode(e.target.value as AIMode)}
              className="form-control"
            >
              <option value="api">Direct API</option>
              <option value="server">Prism Server</option>
              <option value="local">Local Inference</option>
            </select>
            <small className="form-hint">
              {adapterMode === 'api' &&
                'Calls provider APIs directly using your API keys'}
              {adapterMode === 'server' &&
                'Routes all AI requests through your Prism backend server'}
              {adapterMode === 'local' &&
                'Connects to a local inference server (Ollama, llama.cpp, etc.)'}
            </small>
          </div>

          {adapterMode === 'server' && (
            <>
              <div className="form-group">
                <label>Prism Server URL</label>
                <input
                  type="text"
                  value={prismApiUrl}
                  onChange={(e) => setPrismApiUrl(e.target.value)}
                  placeholder="http://localhost:3000/api"
                  className="form-control"
                />
                <small className="form-hint">
                  URL of your Prism backend API endpoint
                </small>
              </div>
              <div className="form-group">
                <label>Prism Server API Key</label>
                <input
                  type="password"
                  value={prismApiKey}
                  onChange={(e) => setPrismApiKey(e.target.value)}
                  placeholder="Enter your Prism server API key"
                  className="form-control"
                />
                <small className="form-hint">
                  API key for authenticating with your Prism server
                </small>
              </div>
            </>
          )}

          {adapterMode === 'local' && (
            <div className="form-group">
              <label>Local Inference URL</label>
              <input
                type="text"
                value={aiConfig.localApiUrl || ''}
                onChange={(e) =>
                  setAiConfig({ ...aiConfig, localApiUrl: e.target.value })
                }
                placeholder="http://localhost:11434"
                className="form-control"
              />
              <small className="form-hint">
                URL of your local inference server (Ollama, llama.cpp,
                KoboldCPP, SGLang)
              </small>
            </div>
          )}

          <div className="form-group">
            <label>Per-Capability Mode Overrides</label>
            <small
              className="form-hint"
              style={{ display: 'block', marginBottom: '8px' }}
            >
              Override the global mode for specific AI capabilities
            </small>
            {(
              [
                'llm',
                'ocr',
                'stt',
                'tts',
                'inpaint',
                'model-gen',
                'audio-gen',
                'video-gen',
                'agent',
              ] as AICapability[]
            ).map((cap) => (
              <div
                key={cap}
                style={{
                  display: 'flex',
                  alignItems: 'center',
                  gap: '8px',
                  marginBottom: '6px',
                }}
              >
                <span
                  style={{
                    minWidth: '90px',
                    fontSize: '0.8rem',
                    textTransform: 'uppercase',
                    letterSpacing: '0.05em',
                  }}
                >
                  {cap}
                </span>
                <select
                  value={capabilityModes[cap] || adapterMode}
                  onChange={(e) =>
                    setCapabilityModes({
                      ...capabilityModes,
                      [cap]: e.target.value as AIMode,
                    })
                  }
                  className="form-control"
                  style={{ flex: 1 }}
                >
                  <option value="api">Direct API</option>
                  <option value="server">Prism Server</option>
                  {cap === 'llm' && (
                    <option value="local">Local Inference</option>
                  )}
                </select>
              </div>
            ))}
          </div>
        </div>

        <div className="settings-section">
          <h3>Provider API Keys</h3>
          <div className="form-group">
            <label>OpenAI API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.openai || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    openai: e.target.value,
                  },
                })
              }
              placeholder="Enter your OpenAI API key"
              className="form-control"
            />
            <small className="form-hint">
              Required for OpenAI models (GPT-3.5, GPT-4, etc.)
            </small>
          </div>

          <div className="form-group">
            <label>Google Gemini API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.gemini || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    gemini: e.target.value,
                  },
                })
              }
              placeholder="Enter your Google Gemini API key"
              className="form-control"
            />
            <small className="form-hint">
              Required for Google's Gemini models
            </small>
          </div>

          <div className="form-group">
            <label>Alibaba Qwen API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.qwen || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    qwen: e.target.value,
                  },
                })
              }
              placeholder="Enter your Alibaba Qwen API key"
              className="form-control"
            />
            <small className="form-hint">
              Required for Alibaba's Qwen models
            </small>
          </div>

          <div className="form-group">
            <label>KoboldCPP API URL</label>
            <input
              type="text"
              value={
                aiConfig.providerKeys?.koboldcpp || aiConfig.localApiUrl || ''
              }
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  localApiUrl: e.target.value,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    koboldcpp: e.target.value,
                  },
                })
              }
              placeholder="Enter your KoboldCPP API URL (e.g., http://localhost:5001)"
              className="form-control"
            />
            <small className="form-hint">
              Enter the URL for your KoboldCPP server
            </small>
          </div>

          <div className="form-group">
            <label>Llama.cpp API URL</label>
            <input
              type="text"
              value={
                aiConfig.providerKeys?.llamacpp || aiConfig.localApiUrl || ''
              }
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  localApiUrl: e.target.value,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    llamacpp: e.target.value,
                  },
                })
              }
              placeholder="Enter your Llama.cpp API URL (e.g., http://localhost:8080)"
              className="form-control"
            />
            <small className="form-hint">
              Enter the URL for your Llama.cpp server
            </small>
          </div>

          <div className="form-group">
            <label>Ollama API URL</label>
            <input
              type="text"
              value={
                aiConfig.providerKeys?.ollama || aiConfig.localApiUrl || ''
              }
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  localApiUrl: e.target.value,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    ollama: e.target.value,
                  },
                })
              }
              placeholder="Enter your Ollama API URL (e.g., http://localhost:11434)"
              className="form-control"
            />
            <small className="form-hint">
              Enter the URL for your Ollama server
            </small>
          </div>

          <div className="form-group">
            <label>SGLang API URL</label>
            <input
              type="text"
              value={
                aiConfig.providerKeys?.sglang || aiConfig.localApiUrl || ''
              }
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  localApiUrl: e.target.value,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    sglang: e.target.value,
                  },
                })
              }
              placeholder="Enter your SGLang API URL (e.g., http://localhost:30000)"
              className="form-control"
            />
            <small className="form-hint">
              Enter the URL for your SGLang server
            </small>
          </div>

          <div className="form-group">
            <label>Transformers API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.transformers || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    transformers: e.target.value,
                  },
                })
              }
              placeholder="Enter your Transformers API key (Hugging Face token)"
              className="form-control"
            />
            <small className="form-hint">
              API key for Hugging Face Transformers API
            </small>
          </div>

          <div className="form-group">
            <label>Claude API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.claude || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    claude: e.target.value,
                  },
                })
              }
              placeholder="Enter your Anthropic Claude API key"
              className="form-control"
            />
            <small className="form-hint">
              API key for Anthropic Claude API
            </small>
          </div>

          <div className="form-group">
            <label>DeepSeek API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.deepseek || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    deepseek: e.target.value,
                  },
                })
              }
              placeholder="Enter your DeepSeek API key"
              className="form-control"
            />
            <small className="form-hint">API key for DeepSeek API</small>
          </div>

          <div className="form-group">
            <label>Grok API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.grok || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    grok: e.target.value,
                  },
                })
              }
              placeholder="Enter your Grok API key"
              className="form-control"
            />
            <small className="form-hint">API key for Grok API</small>
          </div>

          <div className="form-group">
            <label>OpenRouter API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.openrouter || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    openrouter: e.target.value,
                  },
                })
              }
              placeholder="Enter your OpenRouter API key"
              className="form-control"
            />
            <small className="form-hint">API key for OpenRouter API</small>
          </div>

          <div className="form-group">
            <label>Poe API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.poe || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    poe: e.target.value,
                  },
                })
              }
              placeholder="Enter your Poe API key"
              className="form-control"
            />
            <small className="form-hint">
              API key for Poe API (if available)
            </small>
          </div>

          <div className="form-group">
            <label>Mistral API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.mistral || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    mistral: e.target.value,
                  },
                })
              }
              placeholder="Enter your Mistral API key"
              className="form-control"
            />
            <small className="form-hint">API key for Mistral AI</small>
          </div>

          <div className="form-group">
            <label>Cohere API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.cohere || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    cohere: e.target.value,
                  },
                })
              }
              placeholder="Enter your Cohere API key"
              className="form-control"
            />
            <small className="form-hint">API key for Cohere</small>
          </div>

          <div className="form-group">
            <label>Together AI API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.together || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    together: e.target.value,
                  },
                })
              }
              placeholder="Enter your Together AI API key"
              className="form-control"
            />
            <small className="form-hint">API key for Together AI</small>
          </div>

          <div className="form-group">
            <label>Perplexity API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.perplexity || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    perplexity: e.target.value,
                  },
                })
              }
              placeholder="Enter your Perplexity API key"
              className="form-control"
            />
            <small className="form-hint">API key for Perplexity</small>
          </div>

          <div className="form-group">
            <label>Fireworks AI API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.fireworks || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    fireworks: e.target.value,
                  },
                })
              }
              placeholder="Enter your Fireworks AI API key"
              className="form-control"
            />
            <small className="form-hint">API key for Fireworks AI</small>
          </div>

          <div className="form-group">
            <label>Cloudflare Workers API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.['cloudflare-workers'] || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    'cloudflare-workers': e.target.value,
                  },
                })
              }
              placeholder="Enter your Cloudflare Workers API key"
              className="form-control"
            />
            <small className="form-hint">
              API key for Cloudflare Workers AI
            </small>
          </div>

          <div className="form-group">
            <label>ElevenLabs API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.elevenlabs || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    elevenlabs: e.target.value,
                  },
                })
              }
              placeholder="Enter your ElevenLabs API key"
              className="form-control"
            />
            <small className="form-hint">
              API key for ElevenLabs (TTS/audio-gen)
            </small>
          </div>

          <div className="form-group">
            <label>Stability AI API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.stability || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    stability: e.target.value,
                  },
                })
              }
              placeholder="Enter your Stability AI API key"
              className="form-control"
            />
            <small className="form-hint">
              API key for Stability AI (inpaint/image-gen)
            </small>
          </div>

          <div className="form-group">
            <label>Hugging Face API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.huggingface || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    huggingface: e.target.value,
                  },
                })
              }
              placeholder="Enter your Hugging Face API key"
              className="form-control"
            />
            <small className="form-hint">
              API key for Hugging Face (inpaint/audio-gen)
            </small>
          </div>

          <div className="form-group">
            <label>Meshy API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.meshy || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    meshy: e.target.value,
                  },
                })
              }
              placeholder="Enter your Meshy API key"
              className="form-control"
            />
            <small className="form-hint">
              API key for Meshy (3D model generation)
            </small>
          </div>

          <div className="form-group">
            <label>Tripo API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.tripo || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    tripo: e.target.value,
                  },
                })
              }
              placeholder="Enter your Tripo API key"
              className="form-control"
            />
            <small className="form-hint">
              API key for Tripo (3D model generation)
            </small>
          </div>

          <div className="form-group">
            <label>Runway API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.runway || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    runway: e.target.value,
                  },
                })
              }
              placeholder="Enter your Runway API key"
              className="form-control"
            />
            <small className="form-hint">
              API key for Runway (video generation)
            </small>
          </div>

          <div className="form-group">
            <label>Kling API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.kling || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    kling: e.target.value,
                  },
                })
              }
              placeholder="Enter your Kling API key"
              className="form-control"
            />
            <small className="form-hint">
              API key for Kling (video generation)
            </small>
          </div>

          <div className="form-group">
            <label>Luma API Key</label>
            <input
              type="password"
              value={aiConfig.providerKeys?.luma || ''}
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    luma: e.target.value,
                  },
                })
              }
              placeholder="Enter your Luma API key"
              className="form-control"
            />
            <small className="form-hint">
              API key for Luma (video generation)
            </small>
          </div>

          <div className="form-group">
            <label>Prism API URL</label>
            <input
              type="text"
              value={
                aiConfig.providerKeys?.['prism-api'] || aiConfig.apiUrl || ''
              }
              onChange={(e) =>
                setAiConfig({
                  ...aiConfig,
                  apiUrl: e.target.value,
                  providerKeys: {
                    ...aiConfig.providerKeys,
                    'prism-api': e.target.value,
                  },
                })
              }
              placeholder="Enter your Prism API URL"
              className="form-control"
            />
            <small className="form-hint">
              Enter the URL for your Prism API endpoint
            </small>
          </div>
        </div>

        <div className="settings-section">
          <h3>Model Configuration</h3>
          <div className="form-group">
            <label>Model</label>
            <input
              type="text"
              value={aiConfig.model || ''}
              onChange={(e) =>
                setAiConfig({ ...aiConfig, model: e.target.value })
              }
              placeholder="e.g., gpt-5, claude-sonnet-4-6, llama3.3"
              className="form-control"
            />
            <small className="form-hint">
              Free-form model name — not validated against a hardcoded list. Use{' '}
              <strong>Fetch Available Models</strong> to see what your provider
              exposes, or enter any valid model ID.
            </small>
          </div>

          <div className="form-group">
            <button
              type="button"
              className="fetch-models-btn"
              onClick={fetchAvailableModels}
              disabled={fetchingModels}
            >
              {fetchingModels ? 'Fetching...' : 'Fetch Available Models'}
            </button>
            {availableModels.length > 0 && (
              <div className="available-models">
                <label>Available Models:</label>
                <div className="model-list">
                  {availableModels.map((model, index) => (
                    <button
                      key={index}
                      type="button"
                      className="model-btn"
                      onClick={() => setAiConfig({ ...aiConfig, model })}
                    >
                      {model}
                    </button>
                  ))}
                </div>
              </div>
            )}
          </div>

          {/* Per-provider model list (user-editable cache of what "Fetch Available Models" returned) */}
          <div className="form-group">
            <label>Recent Models (per provider)</label>
            <ModelRecentsEditor aiConfig={aiConfig} setAiConfig={setAiConfig} />
            <small className="form-hint">
              Manage the cached model list for each provider — useful for adding
              aliases or removing stale entries.
            </small>
          </div>

          <CustomModelManager
            aiConfig={aiConfig}
            onChange={(config) => setAiConfig(config)}
          />
        </div>

        <div className="settings-section">
          <h3>Display Options</h3>
          <div className="form-group">
            <label>Theme</label>
            <select
              value={theme}
              onChange={(e) => setTheme(e.target.value as typeof theme)}
              className="form-control"
            >
              <option value="dark">Dark</option>
              <option value="light">White (Light)</option>
              <option value="high-contrast">High Contrast</option>
              <option value="monokai">Monokai</option>
              <option value="material">Material</option>
              <option value="github">GitHub</option>
            </select>
            <small className="form-hint">
              Applies to the extension popup, chat page, and floating window.
            </small>
          </div>
          <div className="form-group">
            <label>Popup Display Mode</label>
            <select
              value={displayMode}
              onChange={(e) => setDisplayMode(e.target.value as any)}
              className="form-control"
            >
              <option value="popup">Extension Popup</option>
              <option value="floating">Floating Window</option>
              <option value="sidebar">Sidebar</option>
              <option value="iframe">Popup as Iframe</option>
            </select>
            <small className="form-hint">
              Choose how the Prism interface appears on web pages
            </small>
          </div>

          {displayMode === 'sidebar' && (
            <>
              <div className="form-group">
                <label>Sidebar Position</label>
                <select
                  value={sidebarPosition}
                  onChange={(e) => setSidebarPosition(e.target.value as any)}
                  className="form-control"
                >
                  <option value="left">Left</option>
                  <option value="right">Right</option>
                </select>
              </div>

              <div className="form-group">
                <label>Sidebar Width (px)</label>
                <input
                  type="number"
                  value={sidebarWidth}
                  onChange={(e) => setSidebarWidth(Number(e.target.value))}
                  min="200"
                  max="600"
                  className="form-control"
                />
              </div>
            </>
          )}
        </div>

        <div className="settings-section">
          <h3>Command Settings</h3>
        </div>

        <div className="settings-section">
          <h3>Mode Toggle Keys</h3>
          <div className="form-group">
            <label>Text Selection (Shift + Key)</label>
            <input
              type="text"
              value={textSelectionKey}
              onChange={(e) => setTextSelectionKey(e.target.value)}
              className="form-control"
              placeholder="e.g., 1"
              maxLength={1}
            />
            <small className="form-hint">
              Key to toggle text selection mode (default: 1)
            </small>
          </div>
          <div className="form-group">
            <label>Page Context (Shift + Key)</label>
            <input
              type="text"
              value={pageContextKey}
              onChange={(e) => setPageContextKey(e.target.value)}
              className="form-control"
              placeholder="e.g., 2"
              maxLength={1}
            />
            <small className="form-hint">
              Key to toggle page context mode (default: 2)
            </small>
          </div>
          <div className="form-group">
            <label>Page Screenshot (Shift + Key)</label>
            <input
              type="text"
              value={pageScreenshotKey}
              onChange={(e) => setPageScreenshotKey(e.target.value)}
              className="form-control"
              placeholder="e.g., 3"
              maxLength={1}
            />
            <small className="form-hint">
              Key to toggle page screenshot mode (default: 3)
            </small>
          </div>
          <div className="form-group">
            <label>Clipboard (Shift + Key)</label>
            <input
              type="text"
              value={clipboardKey}
              onChange={(e) => setClipboardKey(e.target.value)}
              className="form-control"
              placeholder="e.g., 4"
              maxLength={1}
            />
            <small className="form-hint">
              Key to toggle clipboard mode (default: 4)
            </small>
          </div>
          <div className="form-group">
            <label>Page Info (Shift + Key)</label>
            <input
              type="text"
              value={pageInfoKey}
              onChange={(e) => setPageInfoKey(e.target.value)}
              className="form-control"
              placeholder="e.g., 5"
              maxLength={1}
            />
            <small className="form-hint">
              Key to toggle page info mode (default: 5)
            </small>
          </div>
        </div>

        <div className="settings-section">
          <h3>Iframe Toggle Key</h3>
          <div className="form-group">
            <label>Iframe Toggle (Ctrl + Key)</label>
            <input
              type="text"
              value={iframeToggleKey}
              onChange={(e) => setIframeToggleKey(e.target.value)}
              className="form-control"
              placeholder="e.g., ` (backtick)"
              maxLength={1}
            />
            <small className="form-hint">
              Key to toggle iframe show/hide (default: backtick `)
            </small>
          </div>
        </div>

        <div className="settings-section">
          <h3>Page Hotkeys</h3>
          <p className="form-hint">
            These combinations work anywhere on the page, not just inside the
            Prism popup. Use <code>Ctrl</code> for <code>Cmd</code> on macOS.
          </p>
          {hotkeyBindings.map((binding) => (
            <div className="form-group" key={binding.id}>
              <label>{binding.name}</label>
              <div className="hotkey-binding-row">
                <input
                  type="text"
                  value={binding.combination}
                  onChange={(e) =>
                    updateHotkeyCombination(binding.id, e.target.value)
                  }
                  onBlur={() => {
                    const updated = hotkeyBindings.find(
                      (candidate) => candidate.id === binding.id,
                    );
                    if (updated) {
                      void persistHotkey(updated);
                    }
                  }}
                  className="form-control"
                  placeholder="e.g., Ctrl+Shift+M"
                />
                <label className="hotkey-enabled-toggle">
                  <input
                    type="checkbox"
                    checked={binding.enabled}
                    onChange={(e) =>
                      updateHotkeyEnabled(binding.id, e.target.checked)
                    }
                  />
                  Enabled
                </label>
              </div>
            </div>
          ))}
        </div>

        <div className="settings-section">
          <h3>System Prompt</h3>
          <div className="form-group">
            <label>System Prompt</label>
            <textarea
              value={systemPrompt}
              onChange={(e) => setSystemPrompt(e.target.value)}
              className="form-control"
              placeholder="Enter a system prompt that will be applied to all conversations (e.g., 'You are a helpful assistant')"
              rows={4}
            />
            <small className="form-hint">
              This prompt will be applied to all conversations as a system
              message. Leave blank to disable.
            </small>
          </div>
        </div>

        <div className="settings-section">
          <h3>Token Limits</h3>
          <div className="form-group">
            <label>Page Content Token Limit</label>
            <input
              type="number"
              value={pageContentTokenLimit}
              onChange={(e) => setPageContentTokenLimit(Number(e.target.value))}
              min="1000"
              max="100000"
              className="form-control"
            />
            <small className="form-hint">
              Maximum tokens to extract from page content (default: 20000)
            </small>
          </div>

          <div className="form-group">
            <label>Total Message Token Limit</label>
            <input
              type="number"
              value={totalMessageTokenLimit}
              onChange={(e) =>
                setTotalMessageTokenLimit(Number(e.target.value))
              }
              min="1000"
              max="100000"
              className="form-control"
            />
            <small className="form-hint">
              Maximum total tokens for message + context (default: 20000)
            </small>
          </div>
        </div>

        <div className="settings-section">
          <h3>Hardware & Performance</h3>
          <div className="form-group">
            <label>Preferred Compute</label>
            <select
              value={hardware.preferredCompute}
              onChange={(e) =>
                setHardware({
                  ...hardware,
                  preferredCompute: e.target
                    .value as typeof hardware.preferredCompute,
                })
              }
              className="form-control"
            >
              <option value="auto">Auto-detect</option>
              <option value="cpu-only">CPU only</option>
              <option value="gpu-auto">GPU + CPU (auto layers)</option>
              <option value="gpu-nvidia">GPU — NVIDIA (CUDA)</option>
              <option value="gpu-amd">GPU — AMD (ROCm/Vulkan)</option>
              <option value="gpu-intel">GPU — Intel (Vulkan/SYCL)</option>
            </select>
            <small className="form-hint">
              Applies to local inference servers (Ollama, llama.cpp, KoboldCPP).
              CPU only forces num_gpu=0; GPU+CPU auto-offloads.
            </small>
          </div>

          <div className="form-group">
            <label>GPU Layers Override (optional)</label>
            <input
              type="number"
              min={0}
              value={hardware.gpuLayersOverride ?? ''}
              onChange={(e) =>
                setHardware({
                  ...hardware,
                  gpuLayersOverride:
                    e.target.value === ''
                      ? undefined
                      : parseInt(e.target.value, 10),
                })
              }
              placeholder="e.g. 33"
              className="form-control"
            />
            <small className="form-hint">
              Number of layers to offload to GPU (llama.cpp n-gpu-layers /
              Ollama num_gpu). Leave empty for auto.
            </small>
          </div>

          <div className="form-group">
            <label>Context Size (tokens, optional)</label>
            <input
              type="number"
              min={512}
              step={512}
              value={hardware.contextTokens ?? ''}
              onChange={(e) =>
                setHardware({
                  ...hardware,
                  contextTokens:
                    e.target.value === ''
                      ? undefined
                      : parseInt(e.target.value, 10),
                })
              }
              placeholder="e.g. 8192"
              className="form-control"
            />
            <small className="form-hint">
              num_ctx for Ollama-compatible servers. Lower values reduce RAM use
              on low-spec machines.
            </small>
          </div>

          <div className="form-group">
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={lowSpecMode}
                onChange={(e) => setLowSpecMode(e.target.checked)}
              />
              Low-spec hardware optimizations
            </label>
            <small className="form-hint">
              Reduces font rendering effects, disables smooth animations, caps
              token budgets and message history to conserve RAM.
            </small>
          </div>
        </div>

        <div className="settings-section">
          <h3>Image Generation</h3>
          <div className="form-group">
            <label>Hugging Face API Key</label>
            <input
              type="password"
              value={imageGenerationApiKey}
              onChange={(e) => setImageGenerationApiKey(e.target.value)}
              placeholder="Enter your Hugging Face API key"
              className="form-control"
            />
          </div>

          <div className="form-group">
            <label>Image Generation Model</label>
            <select
              value={
                IMAGE_MODEL_OPTIONS.find(
                  (model) => model.id === imageGenerationModel,
                )?.id ?? IMAGE_MODEL_OPTIONS[0].id
              }
              onChange={(e) => setImageGenerationModel(e.target.value)}
              className="form-control"
              aria-label="Select image model"
            >
              {(['free', 'pro-only'] as const).map((access) => (
                <optgroup key={access} label={IMAGE_ACCESS_LABEL[access]}>
                  {imageModelsForAccess(access).map((model) => (
                    <option key={model.id} value={model.id}>
                      {imageModelOptionLabel(model)}
                    </option>
                  ))}
                </optgroup>
              ))}
            </select>
            <small className="form-hint">
              Free models use a standard provider token. Pro-only models need
              access from the image provider.
            </small>
          </div>
        </div>

        <div className="settings-section">
          <h3>Media Capabilities</h3>
          <small className="form-hint">
            Keys for inpainting, video generation and 3D model generation. The
            media panel picks the provider for each capability; a key stored
            for the chat provider is used as a fallback. A local backend —
            ComfyUI for video — needs no key.
          </small>
          {(
            ['inpaint', 'video-gen', 'model-gen'] as const
          ).map((capability) => (
            <div className="form-group" key={capability}>
              <label>
                {MEDIA_CAPABILITY_LABELS[capability]} API key
              </label>
              <input
                type="password"
                value={mediaSettings[capability].apiKey}
                onChange={(e) =>
                  updateMediaSetting(capability, { apiKey: e.target.value })
                }
                placeholder={`Enter your ${MEDIA_CAPABILITY_LABELS[capability]} API key`}
                className="form-control"
              />
              <label>Provider</label>
              <select
                value={mediaSettings[capability].provider}
                onChange={(e) =>
                  updateMediaSetting(capability, { provider: e.target.value })
                }
                className="form-control"
              >
                {providersForCapability(capability).map((provider) => (
                  <option key={provider} value={provider}>
                    {provider}
                  </option>
                ))}
              </select>
            </div>
          ))}
        </div>

        <div className="settings-section">
          <h3>Data Sync</h3>
          <small className="form-hint">
            Exchange conversations and prompts with the Prism desktop /
            mobile client (slint). Export writes a JSON envelope; import
            applies one; clear removes local conversations and prompts
            (settings are kept).
          </small>
          <div className="form-group" style={{ display: 'flex', gap: 8 }}>
            <button
              className="btn btn-secondary"
              onClick={async () => {
                const env = await exportData(() => (aiConfig ?? {}) as unknown as Record<string, unknown>);
                downloadEnvelope(env, 'prism-data.json');
                setSyncStatus('exported prism-data.json');
              }}
            >
              Export
            </button>
            <button
              className="btn btn-secondary"
              onClick={() => syncFileRef.current?.click()}
            >
              Import
            </button>
            <input
              ref={syncFileRef}
              type="file"
              accept="application/json,.json"
              style={{ display: 'none' }}
              onChange={async (e) => {
                const file = e.target.files?.[0];
                if (!file) return;
                const text = await file.text();
                const env = parseImport(text);
                if (!env) {
                  setSyncStatus('not a Prism data envelope');
                  return;
                }
                const n = await importData(env);
                setSyncStatus(`imported ${n.conversations} conversations, ${n.prompts} prompts`);
                e.target.value = '';
              }}
            />
            <button
              className="btn btn-danger"
              onClick={async () => {
                const n = await clearData();
                setSyncStatus(`cleared ${n.sessions} conversations, ${n.prompts} prompts`);
              }}
            >
              Clear local
            </button>
          </div>
          {syncStatus && <small className="form-hint">{syncStatus}</small>}
        </div>

        <div className="settings-section">
          <h3>Session Backup File</h3>
          <small className="form-hint">
            A session backup is a portable JSON file that carries the
            conversations with their tags, read state and archive state.
            Files that are not Prism backups, or that were written by a
            newer Prism, are refused with a reason.
          </small>
          <div className="form-group" style={{ display: 'flex', gap: 8 }}>
            <button
              className="btn btn-secondary"
              onClick={async () => {
                try {
                  const { sessions } = await getChatSessionsDetailed();
                  const envelope = await buildBackupEnvelope(sessions);
                  const blob = new Blob([JSON.stringify(envelope, null, 2)], {
                    type: 'application/json',
                  });
                  const url = URL.createObjectURL(blob);
                  const anchor = document.createElement('a');
                  anchor.href = url;
                  anchor.download = 'prism-sessions.json';
                  document.body.appendChild(anchor);
                  anchor.click();
                  anchor.remove();
                  URL.revokeObjectURL(url);
                  setSyncStatus(
                    `exported ${envelope.conversations.length} sessions`,
                  );
                } catch (error) {
                  setSyncStatus(`export failed: ${(error as Error).message}`);
                }
              }}
            >
              Export sessions
            </button>
            <button
              className="btn btn-secondary"
              onClick={() => sessionBackupFileRef.current?.click()}
            >
              Import sessions
            </button>
            <input
              ref={sessionBackupFileRef}
              type="file"
              accept="application/json,.json"
              style={{ display: 'none' }}
              onChange={async (e) => {
                const file = e.target.files?.[0];
                e.target.value = '';
                if (!file) return;
                try {
                  const text = await file.text();
                  const parsed = parseBackupEnvelope(text);
                  if (!parsed.ok) {
                    setSyncStatus(parsed.failure.reason);
                    return;
                  }
                  const count = await applyBackupEnvelope(parsed.envelope);
                  setSyncStatus(
                    `imported ${count} sessions${
                      parsed.migrated ? ' (migrated from an older format)' : ''
                    }`,
                  );
                } catch (error) {
                  setSyncStatus(`import failed: ${(error as Error).message}`);
                }
              }}
            />
          </div>
        </div>

        <BackupSettingsPanel />

        <div className="settings-section">
          <h3>Logging & Monitoring</h3>
          <div className="form-group">
            <label>Default Log Level</label>
            <select
              value={logConfig.defaultLevel}
              onChange={(e) => {
                const level = e.target.value as LogLevel;
                const next = { ...logConfig, defaultLevel: level };
                setLogConfig(next);
                logger.configure({ defaultLevel: level });
                saveSetting('logConfig', next).catch(() => undefined);
              }}
              className="form-control"
            >
              <option value="debug">Debug</option>
              <option value="info">Info</option>
              <option value="warn">Warn</option>
              <option value="error">Error</option>
            </select>
            <small className="form-hint">
              Minimum severity recorded across channels (chat, search, agent,
              sync, system). Buffered in memory and exportable.
            </small>
          </div>

          <div className="form-group">
            <label>Console Output</label>
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={logConfig.console}
                onChange={(e) => {
                  const next = { ...logConfig, console: e.target.checked };
                  setLogConfig(next);
                  logger.configure({ console: e.target.checked });
                  saveSetting('logConfig', next).catch(() => undefined);
                }}
              />
              Mirror log entries to the devtools console
            </label>
          </div>

          <div className="form-group">
            <label>Recent Entries ({logEntries.length})</label>
            <div className="log-viewer">
              {logEntries
                .slice(-20)
                .reverse()
                .map((entry, i) => (
                  <div
                    key={i}
                    className={`log-entry log-entry--${entry.level}`}
                  >
                    <span className="log-entry-level">{entry.level}</span>
                    <span className="log-entry-channel">{entry.channel}</span>
                    <span className="log-entry-message">{entry.message}</span>
                  </div>
                ))}
              {logEntries.length === 0 && (
                <div className="log-entry">No entries yet this session.</div>
              )}
            </div>
            <button
              type="button"
              className="fetch-models-btn"
              onClick={() => {
                const blob = new Blob([logger.exportJsonl()], {
                  type: 'application/x-ndjson',
                });
                const url = URL.createObjectURL(blob);
                const a = document.createElement('a');
                a.href = url;
                a.download = `prism-logs-${Date.now()}.jsonl`;
                a.click();
                URL.revokeObjectURL(url);
              }}
            >
              Export logs (JSONL)
            </button>
            <button
              type="button"
              className="fetch-models-btn"
              onClick={() => {
                logger.clear();
                setLogEntries([]);
              }}
            >
              Clear
            </button>
          </div>
        </div>

        <div className="settings-section">
          <h3>Site Permissions</h3>
          <div className="form-group">
            <label>Excluded Sites</label>
            <div className="site-list">
              {excludedSites.map((site, index) => (
                <div key={index} className="site-item">
                  <span>{site}</span>
                  <button
                    className="remove-site-btn"
                    onClick={() => removeExcludedSite(index)}
                  >
                    ✕
                  </button>
                </div>
              ))}
              {excludedSites.length === 0 && (
                <p className="no-sites">No excluded sites</p>
              )}
            </div>
            <button
              type="button"
              className="add-site-btn"
              onClick={addExcludedSite}
            >
              Add Excluded Site
            </button>
          </div>

          <div className="form-group">
            <label>Whitelisted Sites</label>
            <div className="site-list">
              {whitelistedSites.map((site, index) => (
                <div key={index} className="site-item">
                  <span>{site}</span>
                  <button
                    className="remove-site-btn"
                    onClick={() => removeWhitelistedSite(index)}
                  >
                    ✕
                  </button>
                </div>
              ))}
              {whitelistedSites.length === 0 && (
                <p className="no-sites">No whitelisted sites</p>
              )}
            </div>
            <button
              type="button"
              className="add-site-btn"
              onClick={addWhitelistedSite}
            >
              Add Whitelisted Site
            </button>
          </div>
        </div>

        <div className="settings-section">
          <h3>Floating Button Settings</h3>
          <div className="form-group">
            <label>Button Top Position (px)</label>
            <input
              type="number"
              value={buttonPositionTop}
              onChange={(e) => setButtonPositionTop(Number(e.target.value))}
              min="0"
              max="100"
              className="form-control"
            />
            <small className="form-hint">
              Distance from the top of the screen in pixels
            </small>
          </div>

          <div className="form-group">
            <label>Button Right Position (px)</label>
            <input
              type="number"
              value={buttonPositionRight}
              onChange={(e) => setButtonPositionRight(Number(e.target.value))}
              min="0"
              max="100"
              className="form-control"
            />
            <small className="form-hint">
              Distance from the right of the screen in pixels
            </small>
          </div>

          <div className="form-group">
            <label>Sensitivity Area Percentage</label>
            <input
              type="number"
              value={buttonSensitivityAreaPercentage}
              onChange={(e) =>
                setButtonSensitivityAreaPercentage(Number(e.target.value))
              }
              min="1"
              max="50"
              className="form-control"
            />
            <small className="form-hint">
              Percentage of screen width/height that triggers button visibility
              when mouse enters (default: 10%)
            </small>
          </div>
        </div>

        <div className="settings-section">
          <h3>Prompt Shortcuts</h3>
          <div className="form-group">
            <div className="prompt-form">
              <input
                type="text"
                placeholder="Prompt name"
                value={newPrompt.name}
                onChange={(e) =>
                  setNewPrompt({ ...newPrompt, name: e.target.value })
                }
                className="prompt-input form-control"
              />
              <input
                type="text"
                placeholder="Slash command (e.g. /fix)"
                value={newPrompt.shortcutKey}
                onChange={(e) =>
                  setNewPrompt({ ...newPrompt, shortcutKey: e.target.value })
                }
                className="prompt-input form-control"
              />
              <textarea
                placeholder="Prompt content"
                value={newPrompt.content}
                onChange={(e) =>
                  setNewPrompt({ ...newPrompt, content: e.target.value })
                }
                className="prompt-textarea form-control"
                rows={3}
              />
              <input
                type="text"
                placeholder="Category (optional)"
                value={newPrompt.category}
                onChange={(e) =>
                  setNewPrompt({ ...newPrompt, category: e.target.value })
                }
                className="prompt-input form-control"
              />
              <button onClick={addNewPrompt} className="prompt-add-btn">
                Add Prompt
              </button>
            </div>
          </div>

          <div className="form-group">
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
                    </div>
                    <div className="prompt-text">
                      {prompt.content.substring(0, 50)}
                      {prompt.content.length > 50 ? '...' : ''}
                    </div>
                  </div>
                  <div className="prompt-actions">
                    <button
                      onClick={() => deletePromptShortcutFromAPI(prompt.id)}
                      className="prompt-delete-btn"
                      title="Delete this prompt"
                    >
                      🗑️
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

      <div className="settings-actions">
        <button onClick={updateSettings} className="save-btn">
          Save Settings
        </button>
        <button onClick={onClose} className="cancel-btn">
          Cancel
        </button>
      </div>
    </div>
  );
}

export default Settings;
