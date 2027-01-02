import { useConnectionSettings } from "@/hooks/useConnectionSettings";
import {
  AlertTriangle,
  ChevronLeft,
  ChevronRight,
  CircleGauge,
  KeyRound,
  Plus,
  RefreshCw,
  Settings2,
  TerminalSquare,
  Users,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { AccountsSurface, accountMenuItems } from "./components/AccountsSurface";
import { AgentsSurface } from "./components/AgentsSurface";
import { ContextMenu, useContextMenu } from "./components/ContextMenu";
import { DurableLogs } from "./components/DurableLogs";
import {
  type NotchLocalPoint,
  type NotchScrollDelta,
  NotchSurface,
} from "./components/NotchSurface";
import { OverviewDashboard } from "./components/OverviewDashboard";
import { ProviderGlyph, providerLabel } from "./components/ProviderGlyph";
import { ProviderModelsPanel, withModelDisabled } from "./components/ProviderModelsPanel";
import { SettingsSurface } from "./components/SettingsSurface";
import { ToastStack, useToasts } from "./components/Toasts";
import { TotpVaultSurface } from "./components/TotpVaultSurface";
import { TrayPanel } from "./components/TrayPanel";
import { defaultWarmupPolicy } from "./components/WarmupControls";
import { AppShell, ModalLayer } from "./components/layout";
import { Button } from "./components/ui";
import { useGatewayPolling } from "./hooks/useGatewayPolling";
import { useOverviewAnalytics } from "./hooks/useOverviewAnalytics";
import { useTotpVault } from "./hooks/useTotpVault";
import {
  type NormalizedAccount,
  countLapsedDeadlines,
  extractDevinSlug,
  mergeAccountsAndCredentials,
  orderClaudeSubscriptionsForDisplay,
} from "./lib/accounts";
import { actionFailed } from "./lib/action-failure";
import { createGatewayClients, discoverProviderModels, fetchClineModelLists } from "./lib/api";
import type { GatewayClients, HistoryStatsQuery, ProviderAuthStatus } from "./lib/api";
import { wantsNativeMenu } from "./lib/context-menu";
import { jsonEqual } from "./lib/json-equal";
import {
  type CliAgentId,
  type CliAgentStatus,
  type CliConfigPreview,
  type CodexInstance,
  type CodexLaunchRequest,
  type GatewayFailure,
  type NativeSettingsState,
  type NotchPosition,
  SecretStoreError,
  type UpdateStatus,
  checkForUpdate,
  configureCliAgent,
  downloadCloudflared,
  getGatewayFailure,
  getGatewayLifecycle,
  getNativeSettings,
  getTunnelStatus,
  installUpdate,
  launchCodexInstance,
  listCliAgents,
  listCodexInstances,
  migrateLegacyDesktopSecret,
  openExternalUrl,
  previewCliAgent,
  readDesktopSecret,
  readLocalGatewayConfig,
  requestNativeNotificationPermission,
  restartManagedGateway,
  restoreCliAgent,
  saveGatewayConnection,
  setLoginStart,
  setNotchPosition,
  startManagedGateway,
  startTunnel,
  stopCodexInstance,
  stopManagedGateway,
  stopTunnel,
  writeDesktopSecret,
  writeLocalGatewayConfig,
  writeWidgetSnapshot,
} from "./lib/native";
import {
  ACCOUNT_KIND_STEP,
  CUSTOM_API_PROVIDER_TILE,
  LOCAL_IMPORT_METHODS,
  ONBOARDING_PROVIDERS,
  type OnboardingScope,
  type OnboardingStep,
  PROVIDER_STEP,
  formStepFor,
} from "./lib/onboarding";
import type { OverviewDimension, OverviewMetric } from "./lib/overview-analytics";
import { blocks, pendingKey } from "./lib/pending";
import { PollLiveContext, usePollValue } from "./lib/poll-live";
import { GENERIC_PROVIDER_OPTIONS, normalizeToQuotioProviderId } from "./lib/provider-catalog";
import { RELAY_PLAN_GROUPS, buildRelayCredential, isRelayTarget } from "./lib/relay-plans";
import type { ExcludedModels, RegistryModelEntry } from "./lib/schemas";
import type {
  WarmupAccountPolicy,
  WarmupProviderPolicy,
  WarmupSettings,
  WarmupStatusResponse,
} from "./lib/schemas";
import type { ScopedApiKey } from "./lib/schemas";
import {
  type DevinAccountStatus,
  type HistoryHealth,
  type HistoryStatsResponse,
  type ModelPrice,
  RawCredentialDocumentSchema,
  type SchedulerSettings,
  type SchedulerStatus,
  devinCredentialFileName,
  normalizeDevinManualCredential,
} from "./lib/schemas";
import {
  clineQuotaSlug,
  getClineQuotaDisplay,
  getGatewayBaseUrl,
  getLegacyRelayKey,
  getOverviewDimension,
  getOverviewMetric,
  getProviderOrder,
  getQuotaShowRemaining,
  getTelemetryRange,
  getTheme,
  isRemoteOnlyShell,
  orderProviders,
  setClineQuotaDisplay as persistClineQuotaDisplay,
  setTheme as persistTheme,
  removeLegacyRelayKey,
  resolveGatewayEndpoint,
  setGatewayBaseUrl,
  setOverviewDimension,
  setOverviewMetric,
  setQuotaShowRemaining,
  setProviderOrder as setStoredProviderOrder,
  setTelemetryRange,
  validateGatewayBaseUrl,
} from "./lib/storage";
import { type TelemetryRange, rangeHistoryMinutes } from "./lib/telemetry";
import { buildWidgetSnapshot } from "./lib/widget-snapshot";

type Surface = "overview" | "accounts" | "logs" | "settings" | "notch" | "tray";
const getInitialSurface = (): Surface => {
  if (typeof window !== "undefined") {
    const param = new URLSearchParams(window.location.search).get("surface");
    if (param === "notch") return "notch";
    if (param === "tray") return "tray";
    // Agents is a Settings-owned section (SettingsSurface.agentsSlot), not a
    // top-level page: land the deep link on the page that renders it instead
    // of an "Agents" title with no page body.
    if (param === "agents") return "settings";
    if (param === "accounts" || param === "logs" || param === "settings" || param === "overview") {
      return param;
    }
  }
  return "overview";
};

type AuthorizationSession = {
  readonly provider: string;
  readonly state: string;
  readonly status: ProviderAuthStatus["status"];
  readonly error?: string;
};

export default function App() {
  const [surface, setSurface] = useState<Surface>(getInitialSurface);
  const isCompactSurface = surface === "notch" || surface === "tray";
  const [notchExpanded, setNotchExpanded] = useState(false);
  const { menu, openMenu, closeMenu } = useContextMenu();

  useEffect(() => {
    const onContextMenu = (event: MouseEvent) => {
      if (wantsNativeMenu(event.target)) {
        return;
      }
      event.preventDefault();
    };
    document.addEventListener("contextmenu", onContextMenu);
    return () => {
      document.removeEventListener("contextmenu", onContextMenu);
    };
  }, []);

  const [theme, setTheme] = useState(getTheme);
  const [baseUrl, setBaseUrlState] = useState(getGatewayBaseUrl);
  // The Gateway URL input edits `baseUrl` per keystroke; secret work must key
  // off the value the operator actually committed with Save & reconnect.
  const [committedBaseUrl, setCommittedBaseUrl] = useState(getGatewayBaseUrl);
  const endpoint = resolveGatewayEndpoint(committedBaseUrl);
  const [relayKey, setRelayKeyState] = useState(() => getLegacyRelayKey() ?? "");
  const [secretResolved, setSecretResolved] = useState(
    () => Boolean(getLegacyRelayKey()) || !Reflect.get(window, "__TAURI_INTERNALS__"),
  );
  const [secretStoreError, setSecretStoreError] = useState<SecretStoreError | null>(null);
  const [secretRetry, setSecretRetry] = useState(0);
  const [showRemaining, setShowRemainingState] = useState(() => getQuotaShowRemaining());

  const setShowRemaining = useCallback((value: boolean) => {
    setQuotaShowRemaining(value);
    setShowRemainingState(value);
    const api = (
      window as {
        __TAURI__?: { event?: { emit: (event: string, payload: unknown) => void } };
      }
    ).__TAURI__;
    api?.event?.emit("mahoquot-quota-mode", value);
  }, []);

  // Cline daily-quota display preference: which bare model slugs render a
  // "(Daily limit)" row. The gateway tracks every model it serves; this list
  // only decides what the surfaces show (App owns persistence per AGENTS).
  const [clineQuotaDisplay, setClineQuotaDisplayState] =
    useState<readonly string[]>(getClineQuotaDisplay);
  const [clineQuotaRemoteSlugs, setClineQuotaRemoteSlugs] = useState<readonly string[]>([]);
  const clineQuotaListLoaded = useRef(false);
  const updateClineQuotaDisplay = useCallback((slugs: readonly string[]) => {
    persistClineQuotaDisplay(slugs);
    setClineQuotaDisplayState(slugs);
  }, []);

  // Candidates for the Settings picker: Cline's live free list, fetched once
  // when Settings opens (that endpoint is public and auth-free).
  useEffect(() => {
    if (surface !== "settings" || clineQuotaListLoaded.current) return;
    clineQuotaListLoaded.current = true;
    fetchClineModelLists()
      .then((lists) => setClineQuotaRemoteSlugs(lists.free.map(clineQuotaSlug)))
      .catch(() => {
        // Leave candidates to observed buckets; retry on the next settings open.
        clineQuotaListLoaded.current = false;
      });
  }, [surface]);
  const [provider, setProvider] = useState(
    () => window.sessionStorage.getItem("mahoquot.provider") ?? "all",
  );
  const [providerOrder, setProviderOrder] = useState<readonly string[]>(getProviderOrder);
  const { toasts, pushToast, dismissToast } = useToasts();
  const setNotice = useCallback((message: string) => pushToast(message), [pushToast]);
  const [pending, setPending] = useState("");
  // Account keys are per card, so two mutations can be in flight at once; a
  // finishing call must only release the key it set, never another card's.
  const releasePending = useCallback(
    (key: string) => setPending((current) => (current === key ? "" : current)),
    [],
  );
  const [onboardingOpen, setOnboardingOpen] = useState(false);
  const [providerSearch, setProviderSearch] = useState("");
  const [confirmRemove, setConfirmRemove] = useState("");
  const [step, setStepState] = useState<OnboardingStep>(ACCOUNT_KIND_STEP);
  const stepRef = useRef(step);
  const discoveryRequest = useRef(0);
  const discoveryCache = useRef<{ form: OnboardingStep; models: readonly string[] } | null>(null);
  const setStep = useCallback((next: OnboardingStep) => {
    discoveryRequest.current += 1;
    discoveryCache.current = null;
    setDiscoveredModels([]);
    stepRef.current = next;
    setDiscoveringModels(false);
    setStepState(next);
  }, []);
  const [discoveringModels, setDiscoveringModels] = useState(false);
  // Rendered list for the current Discover run. Kept beside the form instead of
  // inside it so a discovery never changes the form's identity: B06 pins that
  // reusing the same form must reuse the same cached discovery.
  const [discoveredModels, setDiscoveredModels] = useState<readonly string[]>([]);
  const [onboardingScope, setOnboardingScope] = useState<OnboardingScope>("api");
  const [dragging, setDragging] = useState("");
  const [gatewayUrlError, setGatewayUrlError] = useState<string | null>(null);
  const [configYaml, setConfigYaml] = useState("");
  const [configOpen, setConfigOpen] = useState(false);
  // Which writer owns the open editor: the gateway's management API, or the
  // file directly when the gateway is down and takes that API with it.
  const [configSource, setConfigSource] = useState<"gateway" | "local">("gateway");
  const [configPath, setConfigPath] = useState("");
  const [gatewayFailure, setGatewayFailure] = useState<GatewayFailure | null>(null);
  const [modelsProvider, setModelsProvider] = useState<string | null>(null);
  const [registryModels, setRegistryModels] = useState<readonly RegistryModelEntry[]>([]);
  const [excludedModels, setExcludedModels] = useState<ExcludedModels>({});
  const [modelsLoading, setModelsLoading] = useState(false);
  const [modelsError, setModelsError] = useState<string | null>(null);
  const [pendingModel, setPendingModel] = useState<string | null>(null);
  const [scopedKeys, setScopedKeys] = useState<readonly ScopedApiKey[]>([]);
  const [authorization, setAuthorization] = useState<AuthorizationSession | null>(null);
  const [authCode, setAuthCode] = useState("");
  const authGeneration = useRef(0);
  const authorizationRef = useRef(authorization);
  authorizationRef.current = authorization;
  const onboardingOpenRef = useRef(onboardingOpen);
  onboardingOpenRef.current = onboardingOpen;
  useEffect(() => {
    if (onboardingOpen) return;
    authGeneration.current += 1;
    discoveryRequest.current += 1;
    discoveryCache.current = null;
    setDiscoveredModels([]);
    setAuthorization(null);
    setAuthCode("");
    setPending((current) => (current.startsWith("auth") ? "" : current));
    setDiscoveringModels(false);
  }, [onboardingOpen]);
  useEffect(() => {
    if (!onboardingOpen && !configOpen) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      if (onboardingOpen) setOnboardingOpen(false);
      if (configOpen) setConfigOpen(false);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [onboardingOpen, configOpen]);
  const [cliAgents, setCliAgents] = useState<CliAgentStatus[]>([]);
  const [busyAgent, setBusyAgent] = useState<CliAgentId | null>(null);
  const [agentPreview, setAgentPreview] = useState<CliConfigPreview | null>(null);
  const [codexInstances, setCodexInstances] = useState<CodexInstance[]>([]);
  const [codexBusy, setCodexBusy] = useState(false);
  const [historyStats, setHistoryStats] = useState<HistoryStatsResponse | null>(null);
  const [liveLogTick, setLiveLogTick] = useState(0);
  // Set when the live log stream reports CLOSED (EventSource gave up). Kept
  // internal: a dropped stream is not an actionable failure, so no banner.
  const liveLogsClosed = useRef(false);
  const [historyHealth, setHistoryHealth] = useState<HistoryHealth | null>(null);
  const [historyError, setHistoryError] = useState("");
  const [schedulerSettings, setSchedulerSettings] = useState<SchedulerSettings | null>(null);
  const [schedulerStatus, setSchedulerStatus] = useState<SchedulerStatus | null>(null);
  const [schedulerError, setSchedulerError] = useState("");
  const [schedulerPending, setSchedulerPending] = useState(false);
  const [modelPrices, setModelPrices] = useState<readonly ModelPrice[]>([]);
  const [tunnelStatus, setTunnelStatus] = useState({
    enabled: false,
    running: false,
    public_url: null as string | null,
    has_binary: false,
  });
  const [tunnelBusy, setTunnelBusy] = useState(false);
  const [nativeSettings, setNativeSettings] = useState<NativeSettingsState | null>(null);
  const [nativeSettingsBusy, setNativeSettingsBusy] = useState(false);
  const [updateStatus, setUpdateStatus] = useState<UpdateStatus | null>(null);
  const [updateBusy, setUpdateBusy] = useState(false);
  const totp = useTotpVault(
    endpoint,
    surface !== "notch" && surface !== "tray",
    surface === "settings",
  );

  const reloadCliAgents = useCallback(async () => {
    const agents = await listCliAgents();
    setCliAgents(Array.isArray(agents) ? agents : []);
    return agents;
  }, []);

  useEffect(() => {
    if (surface !== "settings") return;
    void Promise.all([reloadCliAgents(), listCodexInstances().then(setCodexInstances)]).catch(
      (error: unknown) => setNotice(actionFailed(error)),
    );
  }, [reloadCliAgents, setNotice, surface]);

  const launchCodex = useCallback(
    async (request: CodexLaunchRequest) => {
      setCodexBusy(true);
      try {
        await launchCodexInstance(request);
        setCodexInstances(await listCodexInstances());
        setNotice(`Codex instance ${request.instance_id} launched.`);
      } catch (error) {
        setNotice(actionFailed(error));
      } finally {
        setCodexBusy(false);
      }
    },
    [setNotice],
  );

  const stopCodex = useCallback(
    async (instanceId: string) => {
      setCodexBusy(true);
      try {
        setCodexInstances(await stopCodexInstance(instanceId));
        setNotice(`Codex instance ${instanceId} stopped.`);
      } catch (error) {
        setNotice(actionFailed(error));
      } finally {
        setCodexBusy(false);
      }
    },
    [setNotice],
  );

  const restoreAgent = useCallback(
    async (agentId: CliAgentId) => {
      setBusyAgent(agentId);
      try {
        const result = await restoreCliAgent(agentId);
        setNotice(
          result.outcome === "conflict"
            ? "Restore conflict — newer file preserved."
            : `${result.state.display_name} restored.`,
        );
        await reloadCliAgents();
      } catch (error) {
        setNotice(actionFailed(error));
      } finally {
        // Only clear the busy slot this call still owns; a later operation
        // may have taken it already.
        setBusyAgent((current) => (current === agentId ? null : current));
      }
    },
    [reloadCliAgents, setNotice],
  );

  const [warmupSettings, setWarmupSettings] = useState<WarmupSettings | null>(null);
  const [warmupProviderDrafts, setWarmupProviderDrafts] = useState<
    Record<string, WarmupProviderPolicy>
  >({});
  const [warmupAccountDrafts, setWarmupAccountDrafts] = useState<
    Record<string, WarmupAccountPolicy>
  >({});
  const [warmupStatus, setWarmupStatus] = useState<WarmupStatusResponse | null>(null);
  const [warmupError, setWarmupError] = useState("");
  const [warmupPending, setWarmupPending] = useState(false);
  const warmupReturnFocus = useRef<HTMLElement | null>(null);
  const [warmupPopup, setWarmupPopup] = useState<{
    type: "provider" | "account";
    id: string;
  } | null>(null);
  /** Codex accounts explicitly opted into post-limit credit spend (absent = off). */
  const [creditFlags, setCreditFlags] = useState<Record<string, boolean>>({});
  const [creditsReady, setCreditsReady] = useState(false);

  const mounted = useRef(false);
  const latestClients = useRef<GatewayClients | null>(null);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const clients = useMemo(() => {
    const next = createGatewayClients(endpoint, relayKey);

    let statusRequest: ReturnType<typeof next.management.warmupStatus> | null = null;
    const wrapped: GatewayClients = {
      ...next,
      management: {
        ...next.management,

        warmupStatus: () => {
          if (!statusRequest) {
            statusRequest = next.management.warmupStatus().finally(() => {
              statusRequest = null;
            });
          }
          return statusRequest;
        },
      },
    };
    return wrapped;
  }, [endpoint, relayKey]);
  const warmupClient = useRef(clients);
  warmupClient.current = clients;
  // Polls compare against the rendered values and skip the setter when nothing
  // changed: after any other commit React re-renders even for an equal state.
  const polled = useRef({ warmupStatus, warmupError, gatewayFailure });
  polled.current = { warmupStatus, warmupError, gatewayFailure };
  // Identity of the gateway the console currently talks to; async loads check
  // it before committing so an old gateway's late answer is dropped.
  latestClients.current = clients;
  // `clients` is this component's own memo, not an outer-scope value: switching
  // the committed gateway must drop the previous gateway's warmup drafts and
  // popup, which the gateway-switch tests pin.
  // biome-ignore lint/correctness/useExhaustiveDependencies: the dep is a memo and is load-bearing
  useEffect(() => {
    setPending("");
    setAuthorization(null);
    setAuthCode("");
    setModelsProvider(null);
    setWarmupSettings(null);
    setWarmupStatus(null);
    setWarmupProviderDrafts({});
    setWarmupAccountDrafts({});
    setWarmupPopup(null);
    setWarmupError("");
    setWarmupPending(false);
    setPending((current) => (current.startsWith("warm:") ? "" : current));
    setCreditFlags({});
    setCreditsReady(false);
    setPending((current) => (current.startsWith("credits:") ? "" : current));
    setSchedulerSettings(null);
    setSchedulerStatus(null);
    setSchedulerError("");
    setSchedulerPending(false);
    setPendingModel(null);
    setDevinStatusBySlug({});
    setModelPrices([]);
    setScopedKeys([]);
  }, [clients]);

  const creditsClient = useRef(clients);
  creditsClient.current = clients;

  const loadCreditFlags = useCallback(async () => {
    if (creditsClient.current !== clients) return;
    try {
      const result = await clients.management.codexCreditsOptIn();
      if (creditsClient.current !== clients) return;
      setCreditFlags(Object.fromEntries(result.ids.map((id) => [id, true])));
      setCreditsReady(true);
    } catch {
      // A gateway without the policy endpoint (or a locked management key)
      // renders no controls rather than claiming a default it never read.
      if (creditsClient.current === clients) setCreditsReady(false);
    }
  }, [clients]);

  useEffect(() => {
    if (surface !== "accounts") return;
    void loadCreditFlags();
  }, [surface, loadCreditFlags]);

  const reloadWarmup = useCallback(async () => {
    const [settings, status] = await Promise.all([
      clients.management.warmupSettings(),
      clients.management.warmupStatus(),
    ]);
    if (warmupClient.current !== clients) return;
    setWarmupSettings(settings);
    setWarmupStatus(status);
    setWarmupError("");
  }, [clients]);

  const loadWarmup = useCallback(async () => {
    if (warmupClient.current !== clients) return;
    setWarmupPending(true);
    try {
      await reloadWarmup();
    } catch (error) {
      if (warmupClient.current !== clients) return;
      setWarmupStatus(null);
      setWarmupSettings(null);
      setWarmupError(error instanceof Error ? error.message : "Request failed");
    } finally {
      if (warmupClient.current === clients) setWarmupPending(false);
    }
  }, [reloadWarmup, clients]);

  useEffect(() => {
    if (surface !== "accounts") return;
    void loadWarmup();
  }, [surface, loadWarmup]);

  useEffect(() => {
    if (surface !== "accounts") return;
    let active = true;
    let inFlight = false;
    const poll = () => {
      if (!active || inFlight) return;
      inFlight = true;
      void clients.management
        .warmupStatus()
        .then((status) => {
          if (active && warmupClient.current === clients) {
            if (!jsonEqual(polled.current.warmupStatus, status)) setWarmupStatus(status);
            if (polled.current.warmupError) setWarmupError("");
          }
        })
        .catch((error: unknown) => {
          if (active && warmupClient.current === clients) {
            setWarmupStatus(null);
            setWarmupError(error instanceof Error ? error.message : "Status unavailable");
          }
        })
        .finally(() => {
          inFlight = false;
        });
    };
    let timer = document.hidden ? undefined : window.setInterval(poll, 15000);
    const onVisibility = () => {
      window.clearInterval(timer);
      timer = undefined;
      if (document.hidden) return;
      poll();
      timer = window.setInterval(poll, 15000);
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      active = false;
      document.removeEventListener("visibilitychange", onVisibility);
      window.clearInterval(timer);
    };
  }, [clients, surface]);

  const saveWarmup = async (target: "provider" | "account", id: string) => {
    if (!warmupSettings) return;
    setWarmupPending(true);
    setWarmupError("");
    try {
      if (target === "provider") {
        const saved = await clients.management.saveWarmupProvider(
          id,
          warmupProviderDrafts[id] ?? warmupSettings.providers[id] ?? defaultWarmupPolicy,
        );
        if (warmupClient.current !== clients) return;
        setWarmupSettings((current) =>
          current ? { ...current, providers: { ...current.providers, [id]: saved } } : current,
        );
        setWarmupProviderDrafts(({ [id]: _, ...rest }) => rest);
      } else {
        const saved = await clients.management.saveWarmupAccount(
          id,
          warmupAccountDrafts[id] ?? warmupSettings.accounts[id] ?? { type: "inherit" },
        );
        if (warmupClient.current !== clients) return;
        setWarmupSettings((current) =>
          current ? { ...current, accounts: { ...current.accounts, [id]: saved } } : current,
        );
        setWarmupAccountDrafts(({ [id]: _, ...rest }) => rest);
      }
      await reloadWarmup();
      if (warmupClient.current !== clients) return;
      setNotice("Warmup policy saved.");
    } catch (error) {
      if (warmupClient.current !== clients) return;
      setWarmupError(error instanceof Error ? error.message : "Save failed");
      setNotice(actionFailed(error));
    } finally {
      if (warmupClient.current === clients) setWarmupPending(false);
    }
  };

  const reloadScopedKeys = useCallback(async () => {
    try {
      const keys = await clients.management.scopedKeys();
      if (latestClients.current === clients) setScopedKeys(keys);
    } catch {
      // Ignored when offline or non-responsive
    }
  }, [clients]);

  useEffect(() => {
    if (!secretResolved || surface !== "settings") return;
    if (typeof document === "undefined" || !document.hidden) {
      void reloadScopedKeys();
    }
    const onVisibility = () => {
      if (!document.hidden) void reloadScopedKeys();
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => document.removeEventListener("visibilitychange", onVisibility);
  }, [reloadScopedKeys, secretResolved, surface]);

  const historyRequest = useRef(0);
  const queryHistory = useCallback(
    async (query: HistoryStatsQuery = {}) => {
      const request = ++historyRequest.current;
      const current = () => request === historyRequest.current && latestClients.current === clients;
      setHistoryError("");
      try {
        const [nextStats, nextHealth] = await Promise.all([
          clients.management.historyStats(query),
          clients.management.historyHealth(),
        ]);
        if (!current()) return;
        setHistoryStats(nextStats);
        setHistoryHealth(nextHealth);
      } catch (error) {
        if (!current()) return;
        setHistoryStats(null);
        setHistoryHealth(null);
        const message = error instanceof Error ? error.message : "Request history unavailable";
        setHistoryError(
          message.includes("request history worker is unavailable")
            ? "request history worker is unavailable"
            : message,
        );
      }
    },
    [clients],
  );

  useEffect(() => {
    if (!secretResolved || surface !== "settings") return;
    void queryHistory();
  }, [queryHistory, secretResolved, surface]);

  const missedLogTickWhileHiddenRef = useRef(false);

  // The gateway streams every new log line; the Logs surface consumes the tick
  // instead of polling. Only subscribe while that surface is mounted.
  useEffect(() => {
    if (surface !== "logs") return;
    liveLogsClosed.current = false;
    missedLogTickWhileHiddenRef.current = false;
    let tickTimer: number | undefined;
    const onVisibility = () => {
      if (document.hidden || !missedLogTickWhileHiddenRef.current) return;
      missedLogTickWhileHiddenRef.current = false;
      window.clearTimeout(tickTimer);
      tickTimer = undefined;
      setLiveLogTick((tick) => tick + 1);
    };
    document.addEventListener("visibilitychange", onVisibility);
    const unsubscribe = clients.management.subscribeLogs(
      (record) => {
        if (record.kind !== "request") return;
        if (document.hidden) {
          missedLogTickWhileHiddenRef.current = true;
          return;
        }
        if (tickTimer !== undefined) return;
        tickTimer = window.setTimeout(() => {
          tickTimer = undefined;
          if (document.hidden) {
            missedLogTickWhileHiddenRef.current = true;
            return;
          }
          missedLogTickWhileHiddenRef.current = false;
          setLiveLogTick((tick) => tick + 1);
        }, 500);
      },
      // A dropped stream is an operational state, not an actionable failure:
      // record it without a banner (EventSource reconnects unless CLOSED).
      (closed) => {
        liveLogsClosed.current = closed;
      },
    );
    return () => {
      missedLogTickWhileHiddenRef.current = false;
      window.clearTimeout(tickTimer);
      document.removeEventListener("visibilitychange", onVisibility);
      unsubscribe();
    };
  }, [clients, surface]);

  const clearHistory = useCallback(
    async (query: HistoryStatsQuery) => clients.management.clearHistory(query),
    [clients],
  );

  useEffect(() => {
    if (surface !== "settings") return;
    let active = true;
    setSchedulerError("");
    void Promise.all([clients.management.schedulerSettings(), clients.management.schedulerStatus()])
      .then(([settings, status]) => {
        if (!active) return;
        setSchedulerSettings(settings);
        setSchedulerStatus(status);
      })
      .catch((error: unknown) => {
        if (!active) return;
        setSchedulerError(error instanceof Error ? error.message : "scheduler unavailable");
      });
    return () => {
      active = false;
    };
  }, [clients, surface]);

  useEffect(() => {
    if (surface !== "settings") return;
    let active = true;
    void clients.management
      .modelPrices()
      .then((prices) => {
        if (active) setModelPrices(prices);
      })
      .catch((error: unknown) => {
        if (active) setNotice(actionFailed(error));
      });
    return () => {
      active = false;
    };
  }, [clients, setNotice, surface]);

  const saveSchedulerSettings = async (patch: Partial<SchedulerSettings>) => {
    setSchedulerPending(true);
    try {
      const status = await clients.management.saveSchedulerSettings(patch);
      if (!mounted.current || latestClients.current !== clients) return;
      setSchedulerSettings((current) => (current ? { ...current, ...patch } : current));
      setSchedulerStatus(status);
      setNotice("Scheduler settings saved.");
    } catch (error) {
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients) {
        setSchedulerPending(false);
      }
    }
  };

  const saveSchedulerOrder = async (order: readonly string[]) => {
    setSchedulerPending(true);
    try {
      const saved = await clients.management.saveSchedulerOrder(order);
      if (!mounted.current || latestClients.current !== clients) return;
      setSchedulerStatus((current) => (current ? { ...current, order: [...saved] } : current));
      setNotice("Scheduler order saved.");
    } catch (error) {
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients) {
        setSchedulerPending(false);
      }
    }
  };

  const saveModelPrice = async (price: ModelPrice) => {
    if (
      price["input-per-million"] < 0 ||
      price["output-per-million"] < 0 ||
      price["cached-input-per-million"] < 0
    ) {
      setNotice("Action failed: model prices must be non-negative.");
      return;
    }
    try {
      const saved = await clients.management.saveModelPrice(price);
      if (!mounted.current || latestClients.current !== clients) return;
      setModelPrices((current) =>
        current.map((item) => (item.model === saved.model ? saved : item)),
      );
      setNotice("Model price saved.");
    } catch (error) {
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(actionFailed(error));
    }
  };

  // Declared above the poll because the first stats round backfills exactly the
  // span this range needs instead of the gateway's whole retention window.
  const [overviewRange, setOverviewRangeState] = useState<TelemetryRange>(getTelemetryRange);

  const {
    stats,
    credentials,
    logs,
    logsError,
    loadState,
    live,
    refreshing,
    gatewayLifecycle,
    setGatewayLifecycle,
    schemaMismatch,
    credentialsError,
    inventoryState,
    modelRegistryStatus,
    modelRegistryError,
    gatewayModels,
    refresh,
    refreshUsage,
    refreshNow,
    setCredentials,
    setLoadState,
  } = useGatewayPolling(
    clients,
    isCompactSurface ? 0 : rangeHistoryMinutes(overviewRange),
    surface === "logs",
    {
      includeTelemetry: !isCompactSurface,
      includeModels: surface === "accounts" || surface === "settings",
      paused: !secretResolved || (surface === "notch" && !notchExpanded),
      allowInitialWhenPaused: secretResolved && surface === "notch" && !notchExpanded,
    },
  );

  // The tray's Refresh Usage asks the console to refresh instead of reloading
  // the webview: a reload re-parses the whole bundle and repeats every window's
  // opening reads, while this path keeps state and costs one quota pass.
  useEffect(() => {
    const bridge = (
      window as {
        __TAURI__?: {
          event?: {
            listen: (
              event: string,
              handler: (message: { payload: unknown }) => void,
            ) => Promise<() => void>;
          };
        };
      }
    ).__TAURI__?.event;
    if (!bridge) return;
    let cancelled = false;
    const releases: Array<() => void> = [];
    void bridge
      .listen("mahoquot://refresh-usage", () => {
        void refreshNow();
      })
      .then((release) => {
        if (cancelled) release();
        else releases.push(release);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
      for (const release of releases) release();
    };
  }, [refreshNow]);

  const agentRequest = useCallback(
    (agentId: CliAgentId) => ({
      agent_id: agentId,
      gateway_url: endpoint,
      models: gatewayModels.map((model) => model.id),
    }),
    [endpoint, gatewayModels],
  );

  const previewAgent = useCallback(
    async (agentId: CliAgentId) => {
      setBusyAgent(agentId);
      try {
        setAgentPreview(await previewCliAgent(agentRequest(agentId)));
      } catch (error) {
        setAgentPreview(null);
        setNotice(actionFailed(error));
      } finally {
        setBusyAgent((current) => (current === agentId ? null : current));
      }
    },
    [agentRequest, setNotice],
  );

  const applyAgent = useCallback(
    async (agentId: CliAgentId, adoptCurrent: boolean) => {
      setBusyAgent(agentId);
      try {
        const result = await configureCliAgent({
          ...agentRequest(agentId),
          adopt_current: adoptCurrent,
        });
        setNotice(
          result.outcome === "conflict"
            ? "Configuration conflict — file left unchanged."
            : `${result.state.display_name} configured.`,
        );
        setAgentPreview(null);
        await reloadCliAgents();
      } catch (error) {
        setNotice(actionFailed(error));
      } finally {
        setBusyAgent((current) => (current === agentId ? null : current));
      }
    },
    [agentRequest, reloadCliAgents, setNotice],
  );

  const refreshModelRegistry = useCallback(async () => {
    setPending(pendingKey.registryRefresh);
    try {
      await clients.management.refreshModelRegistry();
      if (!mounted.current || latestClients.current !== clients) return;
      await refresh();
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice("Model registry catalog refreshed.");
    } catch (error) {
      if (mounted.current && latestClients.current === clients) setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients)
        releasePending(pendingKey.registryRefresh);
    }
  }, [clients, refresh, releasePending, setNotice]);

  // Bumped by every open and close so a slow load from an earlier open, a
  // closed panel, or a previous gateway cannot overwrite the current panel.
  const modelsRequest = useRef(0);
  const applyExcludedModels = useCallback((next: ExcludedModels) => {
    setExcludedModels(next);
  }, []);

  const modelWrites = useMemo(
    () => ({
      client: clients,
      acknowledged: {} as ExcludedModels,
      intents: [] as { provider: string; modelId: string; disabled: boolean }[],
      tail: Promise.resolve(),
    }),
    [clients],
  );
  const openProviderModels = useCallback(
    async (provider: string) => {
      const request = ++modelsRequest.current;
      setModelsProvider(provider);
      setModelsLoading(true);
      setModelsError(null);
      const current = () => request === modelsRequest.current && latestClients.current === clients;
      try {
        await modelWrites.tail;
        if (!current()) return;
        const [models, excluded] = await Promise.all([
          clients.management.registryModels(),
          clients.management.excludedModels(),
        ]);
        if (!current()) return;
        setRegistryModels(models);
        modelWrites.acknowledged = excluded;
        applyExcludedModels(excluded);
      } catch (error) {
        if (current()) setModelsError(actionFailed(error));
      } finally {
        if (current()) setModelsLoading(false);
      }
    },
    [applyExcludedModels, clients, modelWrites],
  );

  const closeProviderModels = useCallback(() => {
    modelsRequest.current += 1;
    setModelsProvider(null);
  }, []);

  const toggleModelDisabled = useCallback(
    (modelId: string, disabled: boolean) => {
      if (!modelsProvider) return;
      const intent = { provider: modelsProvider, modelId, disabled };
      modelWrites.intents.push(intent);
      const current = () => mounted.current && latestClients.current === clients;
      const publish = () => {
        if (!current()) return;
        const optimistic = modelWrites.intents.reduce(
          (map, item) => withModelDisabled(map, item.provider, item.modelId, item.disabled),
          modelWrites.acknowledged,
        );
        applyExcludedModels(optimistic);
        setPendingModel(modelWrites.intents.at(-1)?.modelId ?? null);
      };
      publish();
      modelWrites.tail = modelWrites.tail.then(async () => {
        if (!current()) return;
        try {
          const next = withModelDisabled(
            modelWrites.acknowledged,
            intent.provider,
            modelId,
            disabled,
          );
          await clients.management.saveExcludedModels(next);
          if (!current()) return;
          modelWrites.acknowledged = next;
        } catch (error) {
          if (current()) setNotice(actionFailed(error));
        } finally {
          modelWrites.intents = modelWrites.intents.filter((item) => item !== intent);
          publish();
        }
      });
      return modelWrites.tail;
    },
    [applyExcludedModels, clients, modelWrites, modelsProvider, setNotice],
  );

  const {
    proxyUrl,
    setProxyUrl,
    proxyProviders,
    updateProxyProviderPolicy,
    routingStrategy,
    setRoutingStrategy,
    requestRetry,
    setRequestRetry,
    loggingToFile,
    setLoggingToFile,
    codexFastMode,
    setCodexFastMode,
    setSettingsLoaded,
    saveProxySettings,
    saveProviderProxySettings,
  } = useConnectionSettings({
    clients,
    loadState,
    surface,
    enabled: secretResolved && !isCompactSurface,
    setNotice,
    setPending,
  });

  const [devinStatusBySlug, setDevinStatusBySlug] = useState<Record<string, DevinAccountStatus>>(
    {},
  );

  const fetchDevinStatus = useCallback(async () => {
    try {
      const res = await clients.management.getDevinModelsStatus();
      if (!mounted.current || latestClients.current !== clients) return;
      if (res.accounts && res.accounts.length > 0) {
        const map: Record<string, DevinAccountStatus> = {};
        for (const a of res.accounts) {
          map[a.identity_slug] = a;
        }
        setDevinStatusBySlug((prev) => ({ ...prev, ...map }));
      }
    } catch {
      // non-blocking
    }
  }, [clients]);

  useEffect(() => {
    if (surface === "accounts") {
      void fetchDevinStatus();
    }
  }, [surface, fetchDevinStatus]);

  const resetOnboarding = useCallback(() => {
    setProviderSearch("");
    setStep(ACCOUNT_KIND_STEP);
    authGeneration.current += 1;
    setAuthorization(null);
    setAuthCode("");
  }, [setStep]);

  const openOnboarding = useCallback(() => {
    resetOnboarding();
    setOnboardingOpen(true);
  }, [resetOnboarding]);

  const finishOnboarding = useCallback(
    (providerId: string) => {
      // Accounts are grouped by canonical id, so a raw catalog id (e.g.
      // zhipu-bigmodel) would select a provider tab that does not exist.
      setProvider(normalizeToQuotioProviderId(providerId));
      setOnboardingOpen(false);
      resetOnboarding();
    },
    [resetOnboarding],
  );

  useEffect(() => {
    void getGatewayLifecycle().then(setGatewayLifecycle);
  }, [setGatewayLifecycle]);

  // When the gateway never came up there is no management API and no logs
  // endpoint, so the native shell's record is the only available explanation.
  // The watchdog can also give up seconds after the poll already went degraded,
  // so this keeps re-reading while degraded and stops once the gateway answers.
  useEffect(() => {
    // A phone shell supervises no gateway, so there is no failure record to read.
    if (isCompactSurface || isRemoteOnlyShell()) return;
    if (loadState === "online") {
      setGatewayFailure(null);
      return;
    }
    if (loadState === "relay-locked") return;
    let cancelled = false;
    const read = () => {
      if (document.hidden) return;
      void getGatewayFailure()
        .then((failure) => {
          if (!cancelled && !jsonEqual(polled.current.gatewayFailure, failure)) {
            setGatewayFailure(failure);
          }
        })
        .catch(() => undefined);
    };
    read();
    if (loadState === "stopped") {
      return () => {
        cancelled = true;
      };
    }
    let timer = document.hidden ? undefined : window.setInterval(read, 3_000);
    const onVisibility = () => {
      if (document.hidden) {
        window.clearInterval(timer);
        timer = undefined;
      } else {
        read();
        if (timer === undefined) timer = window.setInterval(read, 3_000);
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [isCompactSurface, loadState]);

  useEffect(() => {
    if (surface !== "settings") return;
    void Promise.all([
      getTunnelStatus().then(setTunnelStatus),
      getNativeSettings().then(setNativeSettings),
    ]).catch((error: unknown) => setNotice(actionFailed(error)));
  }, [setNotice, surface]);

  useEffect(() => {
    // The notch and tray are secondary webviews that never own onboarding, so
    // they read the stored management key instead of running the console's
    // one-time legacy migration. Without it every gateway call 401s and the
    // notch renders its empty ring even though accounts exist.
    if (surface !== "notch" && surface !== "tray") return;
    let active = true;
    void readDesktopSecret(endpoint, "default", "management_key")
      .then((value) => {
        if (active) {
          setRelayKeyState(value ?? "");
          setSecretResolved(true);
        }
      })
      .catch(() => {
        // These surfaces have no settings UI to recover in; the console owns
        // surfacing secret-store failures.
        if (active) setSecretResolved(true);
      });
    return () => {
      active = false;
    };
  }, [endpoint, surface]);

  // Console navigation must not re-run the one-time migration: only a change
  // of window kind, committed gateway, or an explicit retry may.
  const secondaryWindow = surface === "notch" || surface === "tray";
  useEffect(() => {
    if (secondaryWindow) return;
    void secretRetry;
    let active = true;
    const legacyValue = getLegacyRelayKey();
    void migrateLegacyDesktopSecret(endpoint, "default", "management_key", legacyValue)
      .then((outcome) => {
        if (!active) return;
        if (outcome.remove_legacy) removeLegacyRelayKey();
        setRelayKeyState(outcome.value ?? "");
        setSecretStoreError(null);
        setSecretResolved(true);
      })
      .catch((error: unknown) => {
        if (!active) return;
        const typed =
          error instanceof SecretStoreError
            ? error
            : new SecretStoreError({ kind: "backend", detail: String(error) });
        setSecretStoreError(typed);
        setNotice(typed.message);
        setSecretResolved(true);
      });
    return () => {
      active = false;
    };
  }, [endpoint, secretRetry, secondaryWindow, setNotice]);

  useEffect(() => {
    // the quota display mode is flipped in the console settings; the tray and
    // notch windows live in separate webviews and only hear about it via events
    const api = (
      window as {
        __TAURI__?: {
          event?: {
            listen: (
              event: string,
              handler: (message: { payload: unknown }) => void,
            ) => Promise<() => void>;
          };
        };
      }
    ).__TAURI__;
    let dispose: (() => void) | undefined;
    let cancelled = false;
    void api?.event
      ?.listen("mahoquot-quota-mode", (message: { payload: unknown }) => {
        setShowRemainingState(Boolean(message.payload));
      })
      .then((unlisten) => {
        if (cancelled) unlisten();
        else dispose = unlisten;
      })
      .catch(() => {
        // Without the bridge this window keeps its own stored preference.
      });
    return () => {
      cancelled = true;
      dispose?.();
    };
  }, []);

  // Native hover is the sole notch-expansion owner (AGENTS). The shell
  // delivers it either through the synchronous DOM bridge or Tauri events;
  // App owns both subscriptions and NotchSurface only renders the result.
  const [nativeCursor, setNativeCursor] = useState<NotchLocalPoint | null>(null);
  const [notchScroll, setNotchScroll] = useState<NotchScrollDelta | null>(null);
  useEffect(() => {
    if (surface !== "notch") return;
    const hover = (event: Event) => {
      setNotchExpanded(Boolean((event as CustomEvent<unknown>).detail));
    };
    const cursor = (event: Event) => {
      setNativeCursor(((event as CustomEvent<unknown>).detail as NotchLocalPoint | null) ?? null);
    };
    const scroll = (event: Event) => {
      setNotchScroll(((event as CustomEvent<unknown>).detail as NotchScrollDelta | null) ?? null);
    };
    window.addEventListener("mahoquot:notch-hover", hover);
    window.addEventListener("mahoquot:notch-cursor", cursor);
    window.addEventListener("mahoquot:notch-scroll", scroll);
    const api = (
      window as {
        __TAURI__?: {
          event?: {
            listen: (
              event: string,
              handler: (message: { payload: unknown }) => void,
            ) => Promise<() => void>;
          };
        };
      }
    ).__TAURI__;
    const disposers: (() => void)[] = [];
    let cancelled = false;
    const subscribe = (event: string, handler: (payload: unknown) => void) => {
      void api?.event
        ?.listen(event, (message: { payload: unknown }) => handler(message.payload))
        .then((unlisten) => {
          if (cancelled) unlisten();
          else disposers.push(unlisten);
        })
        .catch(() => {
          // The DOM bridge above still delivers hover when the bridge is absent.
        });
    };
    subscribe("notch-hover", (payload) => setNotchExpanded(Boolean(payload)));
    subscribe("notch-cursor", (payload) =>
      setNativeCursor((payload as NotchLocalPoint | null) ?? null),
    );
    subscribe("notch-scroll", (payload) =>
      setNotchScroll((payload as NotchScrollDelta | null) ?? null),
    );
    return () => {
      cancelled = true;
      window.removeEventListener("mahoquot:notch-hover", hover);
      window.removeEventListener("mahoquot:notch-cursor", cursor);
      window.removeEventListener("mahoquot:notch-scroll", scroll);
      for (const dispose of disposers) dispose();
    };
  }, [surface]);

  useEffect(() => {
    // The notch window is a dark-only island: its tooltip keeps hard-coded
    // dark-card colours that a light theme turns unreadable, so the user's
    // theme must not reach this window.
    document.documentElement.dataset.theme = surface === "notch" ? "dark" : theme;
  }, [surface, theme]);

  useEffect(() => {
    if (surface === "notch" || surface === "tray") {
      document.documentElement.dataset.surface = surface;
      return () => {
        delete document.documentElement.dataset.surface;
      };
    }
  }, [surface]);

  useEffect(() => {
    window.sessionStorage.setItem("mahoquot.provider", provider);
  }, [provider]);

  const lapsedDeadlines = usePollValue(live, () => countLapsedDeadlines(stats.accounts));
  // biome-ignore lint/correctness/useExhaustiveDependencies: the merge reads the clock, so a lapsed deadline changes its result under an unchanged payload
  const accounts = useMemo(
    () => mergeAccountsAndCredentials(stats.accounts, credentials),
    [stats, credentials, lapsedDeadlines],
  );
  const fetchedAgoSecs = usePollValue(live, () => {
    const { fetchedAt } = live.getSnapshot();
    return surface !== "tray" || fetchedAt === null
      ? null
      : Math.round((Date.now() - fetchedAt) / 1000);
  });

  useEffect(() => {
    if (!isRemoteOnlyShell()) return;
    const write = () => {
      const { fetchedAt } = live.getSnapshot();
      if (fetchedAt === null) return;
      void writeWidgetSnapshot(
        buildWidgetSnapshot(accounts, clineQuotaDisplay, loadState === "online", fetchedAt),
      ).catch(() => undefined);
    };
    write();
    return live.subscribe(write);
  }, [accounts, clineQuotaDisplay, loadState, live]);

  const handleOverviewRangeChange = useCallback((nextRange: TelemetryRange) => {
    setOverviewRangeState(nextRange);
    setTelemetryRange(nextRange);
  }, []);

  const [overviewDimension, setOverviewDimensionState] =
    useState<OverviewDimension>(getOverviewDimension);
  const handleOverviewDimensionChange = useCallback((nextDimension: OverviewDimension) => {
    setOverviewDimensionState(nextDimension);
    setOverviewDimension(nextDimension);
  }, []);

  const [overviewMetric, setOverviewMetricState] = useState<OverviewMetric>(getOverviewMetric);
  const handleOverviewMetricChange = useCallback((nextMetric: OverviewMetric) => {
    setOverviewMetricState(nextMetric);
    setOverviewMetric(nextMetric);
  }, []);

  const { analytics, error } = useOverviewAnalytics({
    clients,
    range: overviewRange,
    dimension: overviewDimension,
    metric: overviewMetric,
    accounts,
    live,
    enabled: secretResolved && surface === "overview",
  });
  // Empty saved order keeps alphabetical tabs. A saved order is display-only.
  const providers = useMemo(
    () =>
      orderProviders(
        accounts.map((account) => account.provider),
        providerOrder,
      ),
    [accounts, providerOrder],
  );
  const selectedProvider = providers.includes(provider) ? provider : providers[0];
  const providerAccounts = useMemo(
    () => accounts.filter((account) => account.provider === selectedProvider),
    [accounts, selectedProvider],
  );
  // Claude reset boundaries can change display order without changing accounts.
  const visibleAccounts = orderClaudeSubscriptionsForDisplay(providerAccounts);
  const providerAccountCounts = useMemo(() => {
    const counts = new Map<string, number>();
    for (const account of accounts) {
      counts.set(account.provider, (counts.get(account.provider) ?? 0) + 1);
    }
    return counts;
  }, [accounts]);

  // Observed Cline daily buckets (the gateway reports every model it served);
  // combined with the live remote list into the Settings candidate set.
  const observedClineQuotaSlugs = useMemo(() => {
    const slugs = new Set<string>();
    for (const account of accounts) {
      if (account.provider !== "cline") continue;
      for (const group of account.usage?.groups ?? []) {
        if (group.display_name !== "Cline Free Limits") continue;
        for (const bucket of group.buckets ?? []) {
          if (bucket.bucket_id) slugs.add(clineQuotaSlug(bucket.bucket_id));
        }
      }
    }
    return [...slugs];
  }, [accounts]);
  const clineQuotaCandidates = useMemo(() => {
    const bySlug = new Map<string, string>();
    for (const slug of clineQuotaRemoteSlugs) bySlug.set(slug, `cline-free/${slug}`);
    for (const slug of observedClineQuotaSlugs) {
      if (!bySlug.has(slug)) bySlug.set(slug, `cline-free/${slug}`);
    }
    // A saved slug with no live list and no observed bucket stays checkable.
    for (const slug of clineQuotaDisplay) {
      if (!bySlug.has(slug)) bySlug.set(slug, slug);
    }
    return [...bySlug].map(([slug, label]) => ({ slug, label }));
  }, [clineQuotaRemoteSlugs, observedClineQuotaSlugs, clineQuotaDisplay]);

  const runAccountAction = async (
    action: "warm" | "reset",
    account: NormalizedAccount,
    options?: { readonly grantId?: string },
  ) => {
    if (!account.runtimeId) return;
    const key = pendingKey.account(action, account.id);
    setPending(key);
    setNotice("");
    try {
      if (action === "warm") {
        const result = await clients.admin.warm(account.runtimeId);
        if (warmupClient.current !== clients) return;
        setNotice(
          result.ok
            ? `Warm-up succeeded for ${account.label}.`
            : `Action failed: warm-up for ${account.label}: ${result.detail ?? `HTTP ${result.status}`}`,
        );
        await loadWarmup();
        if (warmupClient.current !== clients) return;
      } else {
        await clients.admin.reset(account.runtimeId, options?.grantId);
        if (!mounted.current || latestClients.current !== clients) return;
        setNotice(`Window reset for ${account.label} — refreshed quota active.`);
      }
      await refresh();
      if (!mounted.current || latestClients.current !== clients) return;
      await refreshUsage();
      if (!mounted.current || latestClients.current !== clients) return;
    } catch (error) {
      if (!mounted.current || latestClients.current !== clients) return;
      if (action === "warm" && warmupClient.current !== clients) return;
      setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients) {
        if (action !== "warm" || warmupClient.current === clients) releasePending(key);
      }
    }
  };

  /**
   * Writes the per-account opt-in and commits state only from the gateway's
   * ack, so a failed mutation leaves the visible toggle exactly where it was.
   */
  const toggleCreditsAfterLimit = async (account: NormalizedAccount, enabled: boolean) => {
    setPending(pendingKey.credits(account.id));
    setNotice("");
    try {
      const ack = await clients.management.setCodexCreditsOptIn(account.id, enabled);
      if (creditsClient.current !== clients) return;
      const applied = ack.credits_after_limit;
      setCreditFlags((current) => {
        const next = { ...current };
        if (applied) next[account.id] = true;
        else delete next[account.id];
        return next;
      });
      setNotice(
        applied
          ? `Credits after limit on for ${account.label} — proxy-local policy.`
          : `Credits after limit off for ${account.label}.`,
      );
    } catch (error) {
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients) {
        if (creditsClient.current === clients) releasePending(pendingKey.credits(account.id));
      }
    }
  };

  const removeCredential = async (account: NormalizedAccount) => {
    const credName =
      account.credentialName ||
      (account.provider === "devin" ? devinCredentialFileName(extractDevinSlug(account)) : null);
    if (!credName) return;
    setPending(pendingKey.remove(account.id));
    setNotice("");
    try {
      await clients.management.removeCredential(credName);
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(
        account.provider === "devin"
          ? `Devin account ${account.label} removed from the runtime pool.`
          : "Credential removed from the runtime pool.",
      );
      await refresh();
      if (!mounted.current || latestClients.current !== clients) return;
    } catch (error) {
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients) {
        releasePending(pendingKey.remove(account.id));
        setConfirmRemove("");
      }
    }
  };

  const setCredentialDisabled = async (account: NormalizedAccount, disabled: boolean) => {
    const credName =
      account.credentialName ||
      (account.provider === "devin" ? devinCredentialFileName(extractDevinSlug(account)) : null);
    if (!credName) return;
    setPending(pendingKey.status(account.id));
    try {
      await clients.management.setCredentialDisabled(credName, disabled);
      if (!mounted.current || latestClients.current !== clients) return;
      setCredentials((current) =>
        current.map((credential) =>
          credential.name === credName ? { ...credential, disabled } : credential,
        ),
      );
      if (!disabled) {
        await refreshUsage(true);
      }
      await refresh();
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(`${account.label} ${disabled ? "disabled" : "enabled"}.`);
    } catch (reason) {
      if (mounted.current && latestClients.current === clients) setNotice(actionFailed(reason));
    } finally {
      if (mounted.current && latestClients.current === clients)
        releasePending(pendingKey.status(account.id));
    }
  };

  const handleAccountRefresh = useCallback(
    async (account?: NormalizedAccount) => {
      if (account?.provider === "devin") {
        const slug = extractDevinSlug(account);
        try {
          await clients.management.refreshDevinModels(slug);
        } catch {
          // Model discovery refresh failure does not block usage polling
        }
      }
      await refreshUsage(true);
      await refresh();
    },
    [clients, refreshUsage, refresh],
  );

  const moveCredential = async (account: NormalizedAccount, direction: -1 | 1) => {
    if (!account.credentialName) return;
    const names = credentials.map((credential) => credential.name);
    const index = names.indexOf(account.credentialName);
    const nextIndex = index + direction;
    if (index < 0 || nextIndex < 0 || nextIndex >= names.length) return;
    [names[index], names[nextIndex]] = [names[nextIndex] as string, names[index] as string];
    await applyCredentialOrder(names, account.id);
  };

  const dropCredentialOn = async (target: NormalizedAccount) => {
    const source = dragging;
    setDragging("");
    if (!source || !target.credentialName || source === target.credentialName) return;
    const names = credentials.map((credential) => credential.name);
    const from = names.indexOf(source);
    const to = names.indexOf(target.credentialName);
    if (from < 0 || to < 0) return;
    names.splice(to, 0, ...names.splice(from, 1));
    await applyCredentialOrder(names, target.id);
  };

  const commitProviderOrder = (nextVisible: readonly string[]) => {
    const visible = new Set(nextVisible);
    const retained = providerOrder.filter((id) => !visible.has(id));
    const next = [...nextVisible, ...retained];
    setProviderOrder(next);
    setStoredProviderOrder(next);
  };

  const moveProvider = (providerId: string, direction: -1 | 1) => {
    const index = providers.indexOf(providerId);
    const nextIndex = index + direction;
    if (index < 0 || nextIndex < 0 || nextIndex >= providers.length) return;
    const next = [...providers];
    const current = next[index];
    const swapped = next[nextIndex];
    if (current === undefined || swapped === undefined) return;
    next[index] = swapped;
    next[nextIndex] = current;
    commitProviderOrder(next);
  };

  const dropProviderOn = (source: string, target: string) => {
    if (!source || source === target) return;
    const next = [...providers];
    const from = next.indexOf(source);
    const to = next.indexOf(target);
    if (from < 0 || to < 0) return;
    const [moved] = next.splice(from, 1);
    if (moved === undefined) return;
    next.splice(to, 0, moved);
    commitProviderOrder(next);
  };

  const applyCredentialOrder = async (names: readonly string[], accountId: string) => {
    setPending(pendingKey.order(accountId));
    setNotice("");
    try {
      const saved = await clients.management.saveCredentialOrder(names);
      if (!mounted.current || latestClients.current !== clients) return;
      // Re-sync from the server's saved order: a render-stale capture or an
      // interleaved poll must not be able to resurrect a reverted order.
      const order = saved.length ? saved : names;
      const ranks = new Map<string, number>();
      order.forEach((name, index) => {
        if (!ranks.has(name)) ranks.set(name, index);
      });
      setCredentials((prev) =>
        [...prev].sort((a, b) => (ranks.get(a.name) ?? -1) - (ranks.get(b.name) ?? -1)),
      );
      setNotice("Account priority saved. Top accounts are used first in Fill-first routing.");
    } catch (error) {
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients) {
        releasePending(pendingKey.order(accountId));
      }
    }
  };

  const beginOnboarding = async (methodId: string, credentialName?: string) => {
    const generation = ++authGeneration.current;
    const current = () =>
      mounted.current &&
      latestClients.current === clients &&
      generation === authGeneration.current &&
      onboardingOpenRef.current;
    setAuthorization(null);
    setAuthCode("");
    setPending(pendingKey.auth(methodId));
    setNotice("");
    try {
      const localImport = LOCAL_IMPORT_METHODS[methodId];
      if (localImport) {
        if (methodId === "cline-import") {
          await clients.management.importClineLogin();
        } else {
          await clients.management.importLocalTrae();
        }
        if (!current()) return;
        setNotice(localImport.notice);
        finishOnboarding(localImport.provider);
        await refreshUsage(true);
        await refresh();
        return;
      }
      const form = formStepFor(methodId);
      if (form) {
        setStep(form);
        return;
      }
      if (methodId === "custom-endpoint") {
        setStep({
          kind: "generic",
          provider: {
            id: "custom",
            label: "Custom API",
            authKind: "key",
            adapter: "openai-chat",
            baseUrl: "",
            models: [],
          },
          label: "Custom API",
          apiKey: "",
          baseUrl: "",
          plan: "",
        });
        return;
      }
      if (methodId.startsWith("generic:")) {
        const providerId = methodId.slice("generic:".length);
        const preset = GENERIC_PROVIDER_OPTIONS.find((provider) => provider.id === providerId);
        if (!preset) throw new Error(`Unknown provider preset: ${providerId}`);
        setStep({
          kind: "generic",
          provider: preset,
          label: preset.label,
          apiKey: "",
          baseUrl: preset.baseUrl,
          plan: "",
        });
        return;
      }
      const auth = await clients.management.beginProviderAuth(methodId, credentialName);
      if (!current()) return;
      const refreshOnFocus = () => {
        window.removeEventListener("focus", refreshOnFocus);
        void refresh();
      };
      window.addEventListener("focus", refreshOnFocus, { once: true });
      await openExternalUrl(auth.url);
      if (!current()) return;
      setAuthorization({ provider: methodId, state: auth.state, status: "pending" });
      setNotice("Authorization pending. Approve in the provider window; this updates itself.");
    } catch (error) {
      if (current()) setNotice(actionFailed(error));
    } finally {
      if (current()) releasePending(pendingKey.auth(methodId));
    }
  };

  const submitRawCredential = async () => {
    if (step.kind !== "raw-credential") return;
    const form = step;
    setPending(pendingKey.auth(form.provider));
    try {
      if (form.provider === "vertex") {
        await clients.management.importVertexServiceAccount(form.document);
        if (!mounted.current || latestClients.current !== clients) return;
      } else {
        const parsed = RawCredentialDocumentSchema.safeParse(JSON.parse(form.document) as unknown);
        if (!parsed.success) {
          throw new Error("credential document must be a non-empty JSON object");
        }
        await clients.management.importCredential(`kiro-import-${Date.now()}.json`, {
          ...parsed.data,
          type: "kiro",
        });
        if (!mounted.current || latestClients.current !== clients) return;
      }
      finishOnboarding(form.provider);
      setNotice("Credential imported and live in the runtime pool.");
      await refreshUsage(true);
      if (!mounted.current || latestClients.current !== clients) return;
      await refresh();
      if (!mounted.current || latestClients.current !== clients) return;
    } catch (error) {
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients) {
        releasePending(pendingKey.auth(form.provider));
      }
    }
  };

  /** The provider's live model list, or null when its endpoint cannot be read. */
  const discoverModelsForCreation = async (
    baseUrl: string,
    apiKey: string,
    staticHeaders?: Readonly<Record<string, string>>,
  ): Promise<readonly string[] | null> => {
    try {
      return await discoverProviderModels(baseUrl, apiKey || undefined, staticHeaders);
    } catch {
      return null;
    }
  };
  const discoveryFailedNotice = (label: string) =>
    `${label} account saved, but model discovery failed; it has no models until you re-run Discover models.`;

  const submitKeyImport = async () => {
    if (step.kind !== "key-import") return;
    const form = step;
    setPending(pendingKey.auth(form.provider));
    let discoveryFailed = false;
    try {
      if (form.provider === "command-code") {
        await clients.management.importCommandCode(form.apiKey.trim(), form.label.trim());
        if (!mounted.current || latestClients.current !== clients) return;
      } else if (form.provider === "cline-pass") {
        // ClinePass shares the Cline API-key surface: the same pasted key
        // opens both pay-as-you-go and the subscription quota windows,
        // distinguished by the model slug sent upstream.
        //
        // The slugs come from Cline's own model list at import time: a
        // hardcoded array here silently goes stale when upstream retires a
        // model or ships a new one (mimo-v2.6, deepseek-v4.1 arrived after
        // the literal list was written).
        const clineModels = await fetchClineModelLists();
        if (!mounted.current || latestClients.current !== clients) return;
        if (clineModels.clinePass.length === 0) {
          throw new Error("Cline's model list returned no ClinePass models");
        }
        await clients.management.createGenericCredential({
          provider: "cline-pass",
          label: form.label.trim() || "ClinePass",
          adapter: "openai-chat",
          baseUrl: "https://api.cline.bot/api/v1",
          apiKey: form.apiKey.trim(),
          models: clineModels.clinePass,
        });
        if (!mounted.current || latestClients.current !== clients) return;
      } else {
        const baseUrl = "https://api.iflow.cn/v1";
        const models = await discoverModelsForCreation(baseUrl, form.apiKey.trim());
        if (!mounted.current || latestClients.current !== clients) return;
        await clients.management.createGenericCredential({
          provider: "iflow",
          label: form.label.trim(),
          adapter: "openai-chat",
          baseUrl,
          apiKey: form.apiKey.trim(),
          models: models ?? [],
        });
        if (!mounted.current || latestClients.current !== clients) return;
        discoveryFailed = models === null;
      }
      finishOnboarding(form.provider);
      setNotice(
        discoveryFailed
          ? discoveryFailedNotice(form.label)
          : `${form.label} account saved and live in the runtime pool.`,
      );
      await refreshUsage(true);
      if (!mounted.current || latestClients.current !== clients) return;
      await refresh();
      if (!mounted.current || latestClients.current !== clients) return;
    } catch (error) {
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients) {
        releasePending(pendingKey.auth(form.provider));
      }
    }
  };

  const handleDiscoverModels = async () => {
    if (step.kind !== "generic") return;
    const form = step;
    const request = ++discoveryRequest.current;
    const current = () =>
      mounted.current &&
      latestClients.current === clients &&
      onboardingOpenRef.current &&
      stepRef.current === form &&
      discoveryRequest.current === request;
    setDiscoveringModels(true);
    try {
      const discovered = await discoverProviderModels(
        form.baseUrl.trim(),
        form.apiKey.trim() || undefined,
        form.provider.staticHeaders,
      );
      if (!current()) return;
      discoveryCache.current = { form, models: discovered };
      setDiscoveredModels(discovered);
      setNotice(`Discovered ${discovered.length} models from provider endpoint.`);
    } catch (error) {
      if (current()) setNotice(actionFailed(error));
    } finally {
      if (current()) setDiscoveringModels(false);
    }
  };

  const submitGenericCredential = async () => {
    if (step.kind !== "generic") return;
    const form = step;
    const current = () =>
      mounted.current &&
      latestClients.current === clients &&
      onboardingOpenRef.current &&
      stepRef.current === form;
    setPending(pendingKey.auth(`generic:${form.provider.id}`));
    setNotice("");
    try {
      const label = form.label.trim() || form.provider.label;
      const baseUrl = form.baseUrl.trim();
      if (isRelayTarget(baseUrl)) {
        // Hidden relay path: the nekos/ccapi usage poller only recognizes
        // claude-type credentials, so the relay doc bypasses the generic shape.
        const doc = buildRelayCredential({
          label,
          apiKey: form.apiKey.trim(),
          baseUrl,
          plan: form.plan,
        });
        await clients.management.importCredential(doc.name, doc.content);
        if (!current()) return;
        setNotice(`${label} relay account saved and live in the runtime pool.`);
      } else {
        // The catalog's model literals go stale; the provider's own list is
        // the authority. Reuse a Discover run from this form, else ask now.
        const models =
          (discoveryCache.current?.form === form ? discoveryCache.current.models : undefined) ??
          (await discoverModelsForCreation(
            baseUrl,
            form.apiKey.trim(),
            form.provider.staticHeaders,
          ));
        if (!current()) return;
        await clients.management.createGenericCredential({
          provider: form.provider.id,
          label,
          adapter: form.provider.adapter,
          baseUrl,
          apiKey: form.apiKey.trim(),
          models: models ?? [],
          ...(form.provider.staticHeaders ? { staticHeaders: form.provider.staticHeaders } : {}),
        });
        if (!current()) return;
        setNotice(
          models
            ? `${form.provider.label} account saved and live in the runtime pool.`
            : discoveryFailedNotice(form.provider.label),
        );
      }
      if (!current()) return;
      finishOnboarding(form.provider.id);
      await refreshUsage(true);
      await refresh();
    } catch (error) {
      if (current()) setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients)
        releasePending(pendingKey.auth(`generic:${form.provider.id}`));
    }
  };

  const submitDevinToken = async () => {
    if (step.kind !== "devin-token") return;
    const form = step;
    setPending(pendingKey.auth("devin-token"));
    setNotice("");
    try {
      const normalized = normalizeDevinManualCredential({
        identity_slug: form.identity.trim(),
        ...(form.label.trim() ? { label: form.label.trim() } : {}),
        access_token: form.token.trim(),
        ...(form.serverUrl.trim() ? { api_server_url: form.serverUrl.trim() } : {}),
        disabled: false,
      });
      const fileName = form.credentialName || devinCredentialFileName(form.identity.trim());
      // A re-auth with a blank server URL must not write the UI's default over
      // the account's stored server; let the gateway keep its own default.
      const { api_server_url: _defaultServer, ...withoutServer } = normalized;
      await clients.management.importCredential(
        fileName,
        form.credentialName && !form.serverUrl.trim() ? withoutServer : normalized,
      );
      if (!mounted.current || latestClients.current !== clients) return;
      finishOnboarding("devin");
      setNotice(
        form.credentialName
          ? `Devin account ${form.label || form.identity} updated and live in the runtime pool.`
          : "Devin account saved and live in the runtime pool.",
      );
      await refreshUsage(true);
      if (!mounted.current || latestClients.current !== clients) return;
      await refresh();
      if (!mounted.current || latestClients.current !== clients) return;
    } catch (error) {
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients) {
        releasePending(pendingKey.auth("devin-token"));
      }
    }
  };

  const submitDevinCliImport = async () => {
    if (step.kind !== "devin-cli-import") return;
    const form = step;
    setPending(pendingKey.auth("devin-cli-import"));
    setNotice("");
    try {
      const identity = form.identity.trim() || "devin-cli";
      const label = form.label.trim() || "Devin CLI";
      const res = await clients.management.importDevinCli({ identity, label });
      if (!mounted.current || latestClients.current !== clients) return;
      if (res.error) {
        setNotice(`Failed to import Devin CLI credentials: ${res.error}`);
      } else {
        finishOnboarding("devin");
        setNotice("Devin CLI credentials imported from proxy host.");
        await refreshUsage(true);
        if (!mounted.current || latestClients.current !== clients) return;
        await refresh();
        if (!mounted.current || latestClients.current !== clients) return;
      }
    } catch (error) {
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients) {
        releasePending(pendingKey.auth("devin-cli-import"));
      }
    }
  };

  const reimportDevinCredential = async (account: NormalizedAccount) => {
    const slug = extractDevinSlug(account);
    setPending(pendingKey.reimport(account.id));
    setNotice("");
    try {
      const res = await clients.management.importDevinCli({
        identity: slug,
        label: account.label,
      });
      if (!mounted.current || latestClients.current !== clients) return;
      if (res.error) {
        setNotice(`Failed to re-import Devin CLI credentials for ${account.label}: ${res.error}`);
      } else {
        setNotice(`Devin CLI credentials re-imported for ${account.label}.`);
        await refreshUsage(true);
        if (!mounted.current || latestClients.current !== clients) return;
        await refresh();
        if (!mounted.current || latestClients.current !== clients) return;
      }
    } catch (error) {
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients) {
        releasePending(pendingKey.reimport(account.id));
      }
    }
  };

  const refreshDevinDiscovery = async (account: NormalizedAccount) => {
    const slug = extractDevinSlug(account);
    setPending(pendingKey.discovery(account.id));
    setNotice("");
    try {
      const resp = await clients.management.refreshDevinModels(slug);
      if (!mounted.current || latestClients.current !== clients) return;
      for (const a of resp.accounts) {
        setDevinStatusBySlug((prev) => ({
          ...prev,
          [a.identity_slug]: {
            identity_slug: a.identity_slug,
            status: a.status === "error" ? "stale" : a.stale ? "stale" : "active",
            models: a.models,
            stale: a.stale,
            last_refresh_at: a.last_refresh_at,
            error: a.error,
          },
        }));
      }
      const acc = resp.accounts.find((a) => a.identity_slug === slug);
      if (acc) {
        if (acc.status === "error" || acc.error) {
          setNotice(
            `Devin model discovery failed for ${account.label}: ${acc.error || "discovery error"}`,
          );
        } else if (acc.stale) {
          setNotice(
            `Devin models refreshed for ${account.label} (stale models preserved): ${acc.models.length} available.`,
          );
        } else {
          setNotice(`Devin models refreshed for ${account.label}: ${acc.models.length} available.`);
        }
      } else if (resp.error || resp.outcome === "error") {
        setNotice(
          `Devin model discovery failed for ${account.label}: ${resp.error || "discovery error"}`,
        );
      } else {
        setNotice(
          `Devin models refreshed for ${account.label}${resp.models?.length ? `: ${resp.models.length} available` : ""}.`,
        );
      }
      await refresh();
      if (!mounted.current || latestClients.current !== clients) return;
    } catch (error) {
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients) {
        releasePending(pendingKey.discovery(account.id));
      }
    }
  };

  const reauthenticate = async (account: NormalizedAccount) => {
    if (account.provider === "devin") {
      const rawSlug = extractDevinSlug(account);
      setStep({
        kind: "devin-token",
        identity: rawSlug,
        label: account.label,
        token: "",
        // The runtime inventory does not expose the stored api_server_url, so
        // leave it blank rather than silently moving a custom server to the
        // default; submitDevinToken then omits the override.
        serverUrl: "",
        credentialName: account.credentialName ?? undefined,
      });
      setOnboardingOpen(true);
      return;
    }
    // Hermes / pi OAuth (google-ai-ultra) credentials live under the Antigravity tile.
    const tileGlyph = account.provider === "google-ai-ultra" ? "antigravity" : account.provider;
    const dedicated = ONBOARDING_PROVIDERS.find((provider) => provider.glyph === tileGlyph);
    if (!dedicated) {
      setStep(PROVIDER_STEP);
      setOnboardingOpen(true);
      await beginOnboarding(`generic:${account.provider}`);
      return;
    }
    setStep({ kind: "methods", provider: dedicated });
    setOnboardingOpen(true);
    // beginOnboarding takes a method id, which differs from the provider glyph
    // for several providers (kiro-import, iflow-key, ...). Auto-start only when
    // the choice is unambiguous: the tile's single method, or on a tile with
    // several ways in, the method that created this credential (Antigravity vs
    // Hermes / pi OAuth). Otherwise the methods step lets the user pick.
    const method =
      dedicated.methods.length === 1
        ? dedicated.methods[0]
        : dedicated.methods.find((candidate) => candidate.id === account.provider);
    if (!method) return;
    await beginOnboarding(
      method.id,
      // Google sign-ins re-sign the selected credential in place.
      account.provider === "antigravity" || account.provider === "google-ai-ultra"
        ? (account.credentialName ?? undefined)
        : undefined,
    );
  };

  /**
   * The single place an authorization outcome is applied. The 3s poller and
   * the manual "Check authorization status" button both route through it, so
   * a completion can never be handled twice with two slightly different
   * success paths.
   */
  // Only the current terminal state needs retention: older callbacks are
  // rejected by the client/session guards before consulting this set.
  const settledAuthStates = useRef(new Set<string>());
  const settleAuthorization = useCallback(
    async (session: AuthorizationSession, result: ProviderAuthStatus): Promise<void> => {
      if (
        !mounted.current ||
        latestClients.current !== clients ||
        !onboardingOpenRef.current ||
        authorizationRef.current?.state !== session.state ||
        authorizationRef.current?.provider !== session.provider
      )
        return;
      if (settledAuthStates.current.has(session.state)) return;
      if (result.status !== "pending") {
        settledAuthStates.current.clear();
        settledAuthStates.current.add(session.state);
      }
      setAuthorization({
        provider: session.provider,
        state: session.state,
        status: result.status,
        ...(result.error ? { error: result.error } : {}),
      });
      if (result.status === "ok") {
        setNotice(`${providerLabel(session.provider)} authorization completed.`);
        finishOnboarding(session.provider);
        await refreshUsage(true);
        await refresh();
      } else if (result.status === "error") {
        setNotice(`Action failed: ${result.error ?? "authorization failed"}`);
      }
    },
    [clients, finishOnboarding, refresh, refreshUsage, setNotice],
  );

  const readAuthorization = useCallback(
    async (session: AuthorizationSession): Promise<ProviderAuthStatus> =>
      clients.management.providerAuthStatus(session.state),
    [clients],
  );

  // The same poller receives native callbacks and observes provider approval.
  const authPending = authorization?.status === "pending";
  const authProvider = authorization?.provider ?? "";
  const authState = authorization?.state ?? "";
  useEffect(() => {
    if (!authPending) return;
    const session = { provider: authProvider, state: authState, status: "pending" } as const;
    let cancelled = false;
    const timer = window.setInterval(async () => {
      if (settledAuthStates.current.has(session.state)) return;
      try {
        const result = await readAuthorization(session);
        if (cancelled || result.status === "pending") return;
        await settleAuthorization(session, result);
      } catch {
        // A transient failure while the provider window is still open is not
        // an authorization outcome; the next tick retries.
      }
    }, 3000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [authPending, authProvider, authState, readAuthorization, settleAuthorization]);

  const checkAuthorization = async () => {
    if (!authorization) return;
    const session = authorization;
    const generation = authGeneration.current;
    const current = () =>
      mounted.current &&
      latestClients.current === clients &&
      onboardingOpenRef.current &&
      generation === authGeneration.current &&
      authorizationRef.current?.state === session.state;
    if (settledAuthStates.current.has(session.state)) return;
    setPending(pendingKey.authStatus(session.provider));
    try {
      const code = authCode.trim();
      if (session.provider === "xai" && code) {
        await clients.management.submitProviderAuthCode(session.state, code);
        if (!current()) return;
        setAuthCode("");
      }
      const result = await readAuthorization(session);
      if (!current()) return;
      await settleAuthorization(session, result);
      if (result.status === "pending") {
        setNotice("Authorization still pending. Approve in the provider window.");
      }
    } catch (error) {
      if (current()) setNotice(actionFailed(error));
    } finally {
      if (current()) releasePending(pendingKey.authStatus(session.provider));
    }
  };

  const toggleGateway = async () => {
    setPending(pendingKey.gateway);
    setNotice("");
    try {
      const next =
        gatewayLifecycle === "running" ? await stopManagedGateway() : await startManagedGateway();
      setGatewayLifecycle(next);
      setLoadState(next === "running" ? "starting" : "stopped");
      // A gateway cycle can change the live scalars; drop the latch so the
      // settings form re-reads them once the gateway is online again.
      setSettingsLoaded(false);
      if (next === "running") {
        await refresh();
      }
    } catch (error) {
      setNotice(
        `Action failed: ${error instanceof Error ? error.message : "gateway control failed"}`,
      );
    } finally {
      releasePending(pendingKey.gateway);
    }
  };

  const changeLoginStart = async (enabled: boolean): Promise<void> => {
    setNativeSettingsBusy(true);
    try {
      setNativeSettings(await setLoginStart(enabled));
      setNotice(enabled ? "Mahoquot will start at login." : "Login startup disabled.");
    } catch (error) {
      setNotice(actionFailed(error));
    } finally {
      setNativeSettingsBusy(false);
    }
  };

  const changeNotchPosition = async (anchor: NotchPosition): Promise<void> => {
    setNativeSettingsBusy(true);
    try {
      setNativeSettings(await setNotchPosition(anchor));
      setNotice(`Notch moved to the ${anchor} of the screen.`);
    } catch (error) {
      setNotice(actionFailed(error));
    } finally {
      setNativeSettingsBusy(false);
    }
  };

  const enableNativeNotifications = async (): Promise<void> => {
    setNativeSettingsBusy(true);
    try {
      const next = await requestNativeNotificationPermission();
      setNativeSettings(next);
      setNotice(
        next.notifications === "available"
          ? "Native notifications enabled."
          : (next.action ?? "Native notifications remain unavailable."),
      );
    } catch (error) {
      setNotice(actionFailed(error));
    } finally {
      setNativeSettingsBusy(false);
    }
  };

  const runTunnelAction = async (action: "download" | "enable" | "disable"): Promise<void> => {
    setTunnelBusy(true);
    try {
      const next =
        action === "download"
          ? await downloadCloudflared()
          : action === "enable"
            ? await startTunnel()
            : await stopTunnel();
      setTunnelStatus(next);
      setNotice(
        action === "download"
          ? "Verified cloudflared downloaded. Public tunnel remains disabled."
          : action === "enable"
            ? `Public tunnel enabled${next.public_url ? `: ${next.public_url}` : "."}`
            : "Public tunnel disabled and cloudflared stopped.",
      );
    } catch (error) {
      if (action === "enable") {
        setTunnelStatus((current) => ({
          ...current,
          enabled: false,
          running: false,
          public_url: null,
        }));
      } else {
        // A failed download or stop says nothing about a running tunnel; show
        // what the native shell actually reports instead of assuming "off".
        void getTunnelStatus()
          .then(setTunnelStatus)
          .catch(() => undefined);
      }
      setNotice(actionFailed(error));
    } finally {
      setTunnelBusy(false);
    }
  };

  const openConfigEditor = async () => {
    setNotice("");
    setPending(pendingKey.configLoad);
    try {
      const yaml = await clients.management.configYaml();
      if (!mounted.current || latestClients.current !== clients) return;
      setConfigYaml(yaml);
      setConfigSource("gateway");
      setConfigPath("");
      setConfigOpen(true);
    } catch (error) {
      if (!mounted.current || latestClients.current !== clients) return;
      setNotice(actionFailed(error));
    } finally {
      if (mounted.current && latestClients.current === clients) {
        releasePending(pendingKey.configLoad);
      }
    }
  };

  /** Repair path for a configuration the gateway refused to load: reads and
   * writes the file through the native shell, which stays reachable while the
   * gateway and its management API are down. */
  const openConfigRepair = async () => {
    setNotice("");
    setPending(pendingKey.configLoad);
    try {
      setConfigYaml(await readLocalGatewayConfig());
      setConfigSource("local");
      setConfigPath(gatewayFailure?.config_path ?? "");
      setConfigOpen(true);
    } catch (error) {
      setNotice(actionFailed(error));
    } finally {
      releasePending(pendingKey.configLoad);
    }
  };

  const retryGateway = async () => {
    setPending(pendingKey.gateway);
    setNotice("");
    try {
      const next = await startManagedGateway();
      setGatewayLifecycle(next);
      setLoadState(next === "running" ? "starting" : "stopped");
      // A gateway restart can change the live scalars; drop the latch so the
      // settings form re-reads them once the gateway is online again.
      setSettingsLoaded(false);
      if (next === "running") await refresh();
    } catch (error) {
      setNotice(actionFailed(error));
    } finally {
      setGatewayFailure(await getGatewayFailure().catch(() => null));
      releasePending(pendingKey.gateway);
    }
  };

  const saveConfig = async () => {
    // Local repair belongs to the native gateway, not the selected remote client.
    const current = () =>
      mounted.current && (configSource === "local" || latestClients.current === clients);
    setPending(pendingKey.configSave);
    setNotice("");
    try {
      if (configSource === "local") {
        const backup = await writeLocalGatewayConfig(configYaml);
        // The gateway only reads config.yaml at startup, and this editor exists
        // because it is down, so restarting is what applies the edit.
        const next = await restartManagedGateway();
        setGatewayLifecycle(next);
        setLoadState(next === "running" ? "starting" : "stopped");
        setConfigOpen(false);
        setNotice(`Configuration saved and the gateway restarted. Backup: ${backup}`);
        if (next === "running") await refresh();
      } else {
        await clients.management.saveConfigYaml(configYaml);
        if (!current()) return;
        setNotice("Configuration saved and applied.");
        setConfigOpen(false);
      }
      // config.yaml changed, so the gateway's live scalars may no longer
      // match the form; drop the latch so the surface re-reads them.
      if (!current()) return;
      setSettingsLoaded(false);
    } catch (error) {
      if (current()) setNotice(actionFailed(error));
    } finally {
      if (current()) {
        const failure = await getGatewayFailure().catch(() => null);
        if (current()) {
          setGatewayFailure(failure);
          releasePending(pendingKey.configSave);
        }
      }
    }
  };

  if (surface === "notch") {
    return (
      <PollLiveContext value={live}>
        <NotchSurface
          accounts={accounts}
          providerOrder={providerOrder}
          loadState={loadState}
          showRemaining={showRemaining}
          clineQuotaDisplay={clineQuotaDisplay}
          notchExpanded={notchExpanded}
          nativeCursor={nativeCursor}
          notchScroll={notchScroll}
        />
      </PollLiveContext>
    );
  }
  if (surface === "tray") {
    const api = (
      window as {
        __TAURI__?: {
          core?: { invoke: (command: string) => Promise<unknown> };
        };
      }
    ).__TAURI__;
    return (
      <PollLiveContext value={live}>
        <TrayPanel
          accounts={accounts}
          proxyUrl={endpoint}
          online={loadState === "online"}
          gatewayLifecycle={gatewayLifecycle}
          refreshing={refreshing}
          showRemaining={showRemaining}
          clineQuotaDisplay={clineQuotaDisplay}
          fetchedAgoSecs={fetchedAgoSecs}
          onRefresh={() => void refreshNow()}
          onOpenConsole={() => void api?.core?.invoke("open_console").catch(() => {})}
          onQuit={() => void api?.core?.invoke("quit_app").catch(() => {})}
          onStartGateway={() => void api?.core?.invoke("start_gateway").catch(() => {})}
          onStopGateway={() => void api?.core?.invoke("stop_gateway").catch(() => {})}
        />
      </PollLiveContext>
    );
  }

  return (
    <AppShell className="app" data-mahoquot-app="operations-console">
      {schemaMismatch && (
        <div role="alert" className="schema-banner" data-testid="schema-banner">
          {schemaMismatch}
        </div>
      )}
      {gatewayFailure && (
        <div role="alert" className="gateway-failure" data-testid="gateway-failure-banner">
          <div className="gateway-failure-body">
            <strong>
              <AlertTriangle size={14} /> The gateway is not running and will not retry on its own.
            </strong>
            <p data-testid="gateway-failure-reason">{gatewayFailure.reason}</p>
            {gatewayFailure.detail ? (
              <details>
                <summary>Gateway output</summary>
                <pre>{gatewayFailure.detail}</pre>
              </details>
            ) : null}
          </div>
          <div className="gateway-failure-actions">
            <Button disabled={blocks(pending, "config")} onClick={() => void openConfigRepair()}>
              {pending === pendingKey.configLoad ? "Opening…" : "Edit config.yaml"}
            </Button>
            <Button disabled={blocks(pending, "gateway")} onClick={() => void retryGateway()}>
              {pending === pendingKey.gateway ? "Starting…" : "Retry start"}
            </Button>
          </div>
        </div>
      )}
      <aside className="sidebar">
        <div className="titlebar-drag" data-tauri-drag-region />
        <div className="brand" data-tauri-drag-region>
          <span className="brand-mark">Q</span>
          <div>
            <strong>Mahoquot</strong>
            <small>Operations console</small>
          </div>
        </div>
        <nav aria-label="Primary navigation">
          {(
            [
              ["overview", CircleGauge, "Overview"],
              ["accounts", Users, "Accounts"],
              ["logs", TerminalSquare, "Logs"],
              ["settings", Settings2, "Settings"],
            ] as const
          ).map(([id, Icon, label]) => (
            <button
              type="button"
              key={id}
              aria-current={surface === id ? "page" : undefined}
              className={surface === id ? "nav-item active" : "nav-item"}
              onClick={() => setSurface(id)}
            >
              <Icon size={17} />
              {label}
              <ChevronRight size={14} />
            </button>
          ))}
        </nav>
      </aside>

      <main>
        <header className="topbar" data-tauri-drag-region>
          <h1 data-tauri-drag-region>{surface.charAt(0).toUpperCase() + surface.slice(1)}</h1>
          {surface === "accounts" || (isRemoteOnlyShell() && surface !== "settings") ? (
            <div className="top-actions">
              <Button
                aria-label="Refresh snapshot"
                disabled={refreshing}
                onClick={() => void refreshNow()}
              >
                <RefreshCw size={15} className={refreshing ? "spin" : ""} /> Refresh
              </Button>
              {surface === "accounts" ? (
                <Button aria-label="Add account" onClick={() => void openOnboarding()}>
                  <Plus size={16} />
                </Button>
              ) : null}
            </div>
          ) : null}
        </header>

        <nav className="mobile-nav" aria-label="Mobile navigation">
          {(
            [
              ["overview", CircleGauge],
              ["accounts", Users],
              ["logs", TerminalSquare],
              ["settings", Settings2],
            ] as const
          ).map(([item, Icon]) => (
            <button
              type="button"
              key={item}
              aria-current={surface === item ? "page" : undefined}
              className={surface === item ? "active" : ""}
              onClick={() => setSurface(item)}
            >
              <Icon size={20} aria-hidden="true" />
              <span>{item}</span>
            </button>
          ))}
        </nav>

        {loadState === "relay-locked" && secretResolved ? (
          <div className="state-panel warning">
            <KeyRound /> API key required to load gateway telemetry and management data.
          </div>
        ) : null}

        {surface === "overview" ? (
          <OverviewDashboard
            stats={stats}
            accounts={accounts}
            range={overviewRange}
            onRangeChange={handleOverviewRangeChange}
            analytics={analytics}
            dimension={overviewDimension}
            metric={overviewMetric}
            onDimensionChange={handleOverviewDimensionChange}
            onMetricChange={handleOverviewMetricChange}
            analyticsError={error}
          />
        ) : null}

        {surface === "accounts" ? (
          <PollLiveContext value={live}>
            <AccountsSurface
              warmup={{
                selection: warmupPopup,
                onOpen: (type, id) => {
                  warmupReturnFocus.current =
                    type === "account"
                      ? (Array.from(
                          document.querySelectorAll<HTMLElement>("[data-warm-account]"),
                        ).find((element) => element.dataset.warmAccount === id) ?? null)
                      : document.activeElement instanceof HTMLElement
                        ? document.activeElement
                        : null;
                  setWarmupPopup({ type, id });
                },
                returnFocus: warmupReturnFocus.current,
                onClose: () => setWarmupPopup(null),
                settings: warmupSettings
                  ? {
                      providers: { ...warmupSettings.providers, ...warmupProviderDrafts },
                      accounts: { ...warmupSettings.accounts, ...warmupAccountDrafts },
                    }
                  : null,
                status: warmupStatus,
                error: warmupError,
                pending: warmupPending,
                onProviderChange: (id: string, policy: WarmupProviderPolicy) =>
                  setWarmupProviderDrafts((current) => ({ ...current, [id]: policy })),
                onAccountChange: (id: string, policy: WarmupAccountPolicy) =>
                  setWarmupAccountDrafts((current) => ({ ...current, [id]: policy })),
                onSaveProvider: (id) => void saveWarmup("provider", id),
                onSaveAccount: (id) => void saveWarmup("account", id),
                onReload: () => void loadWarmup(),
              }}
              accounts={accounts}
              providers={providers}
              selectedProvider={selectedProvider}
              visibleAccounts={visibleAccounts}
              showRemaining={showRemaining}
              clineQuotaDisplay={clineQuotaDisplay}
              pending={pending}
              inventoryState={
                inventoryState === "loading" && loadState !== "loading" && loadState !== "online"
                  ? "error"
                  : inventoryState
              }
              credentialsError={credentialsError}
              dragging={dragging}
              confirmRemove={confirmRemove}
              gatewayModels={gatewayModels}
              modelRegistryStatus={modelRegistryStatus}
              devinStatusBySlug={devinStatusBySlug}
              onSelectProvider={setProvider}
              onRunAccountAction={runAccountAction}
              onRefresh={handleAccountRefresh}
              onSetCredentialDisabled={setCredentialDisabled}
              onReauthenticate={reauthenticate}
              onReimportCredential={reimportDevinCredential}
              onRefreshDiscovery={refreshDevinDiscovery}
              onRemoveCredential={removeCredential}
              onSetConfirmRemove={setConfirmRemove}
              onMoveCredential={moveCredential}
              onDropCredential={dropCredentialOn}
              onSetDragging={setDragging}
              onContextMenu={(event, account) => openMenu(event, accountMenuItems(account))}
              onMoveProvider={moveProvider}
              onDropProvider={dropProviderOn}
              onProviderContextMenu={(event, providerId) => {
                const index = providers.indexOf(providerId);
                openMenu(event, [
                  ...(index > 0
                    ? [{ label: "Move left", run: () => moveProvider(providerId, -1) }]
                    : []),
                  ...(index >= 0 && index < providers.length - 1
                    ? [{ label: "Move right", run: () => moveProvider(providerId, 1) }]
                    : []),
                  {
                    label: "Models…",
                    run: () => void openProviderModels(providerId),
                  },
                ]);
              }}
              credits={
                creditsReady
                  ? {
                      flags: creditFlags,
                      pending: pending.startsWith("credits:") ? pending : "",
                      onToggleAccount: toggleCreditsAfterLimit,
                    }
                  : undefined
              }
            />
          </PollLiveContext>
        ) : null}

        {surface === "logs" ? (
          <div className="content logs-surface">
            <DurableLogs
              records={logs}
              logsError={logsError}
              fromMemoryTail={!loggingToFile}
              loadHistory={clients.management.historyEvents}
              loadHistoryDetail={clients.management.historyEvent}
              liveTick={liveLogTick}
            />
          </div>
        ) : null}

        {surface === "settings" ? (
          <div className="content settings-surface">
            <SettingsSurface
              remoteOnly={isRemoteOnlyShell()}
              agentsSlot={
                isRemoteOnlyShell() ? undefined : (
                  <AgentsSurface
                    agents={cliAgents}
                    busyAgent={busyAgent}
                    pendingPreview={agentPreview}
                    onPreview={previewAgent}
                    onApply={applyAgent}
                    onCancelPreview={() => setAgentPreview(null)}
                    onRestore={restoreAgent}
                    codexAccounts={accounts
                      .filter((account) => account.provider === "codex")
                      .map((account) => ({ id: account.id, label: account.label }))}
                    codexInstances={codexInstances}
                    codexBusy={codexBusy}
                    runtimeModels={gatewayModels.map((m) => m.id)}
                    onLaunchCodex={launchCodex}
                    onStopCodex={stopCodex}
                  />
                )
              }
              totpVaultSlot={
                <TotpVaultSurface
                  entries={totp.entries}
                  codes={totp.codes}
                  remaining={totp.remaining}
                  error={totp.error}
                  onAdd={totp.add}
                  onEdit={totp.edit}
                  onRemove={totp.remove}
                  onImport={totp.importEntries}
                  onRetry={totp.reload}
                  onCopyCode={totp.copyCode}
                />
              }
              gatewayLifecycle={gatewayLifecycle}
              pending={pending}
              loadState={loadState}
              baseUrl={baseUrl}
              gatewayUrlError={gatewayUrlError}
              relayKey={relayKey}
              scopedKeys={scopedKeys}
              availableModels={gatewayModels}
              availableAccounts={accounts.map((a) => ({ id: a.id, provider: a.provider }))}
              onCreateScopedKey={async (payload) => {
                const res = await clients.management.createScopedKey(payload);
                await reloadScopedKeys();
                return res;
              }}
              onPatchScopedKey={async (id, payload) => {
                await clients.management.patchScopedKey(id, payload);
                await reloadScopedKeys();
              }}
              onDeleteScopedKey={async (id) => {
                await clients.management.deleteScopedKey(id);
                await reloadScopedKeys();
              }}
              onRefreshScopedKeys={reloadScopedKeys}
              routingStrategy={routingStrategy}
              requestRetry={requestRetry}
              proxyUrl={proxyUrl}
              proxyProviders={proxyProviders}
              onUpdateProxyProviderPolicy={updateProxyProviderPolicy}
              onSaveProviderProxySettings={saveProviderProxySettings}
              loggingToFile={loggingToFile}
              codexFastMode={codexFastMode}
              theme={theme}
              showRemaining={showRemaining}
              onShowRemainingChange={setShowRemaining}
              clineQuotaDisplay={clineQuotaDisplay}
              onClineQuotaDisplayChange={updateClineQuotaDisplay}
              clineQuotaCandidates={clineQuotaCandidates}
              onToggleGateway={toggleGateway}
              nativeSettings={nativeSettings}
              nativeSettingsBusy={nativeSettingsBusy}
              updateStatus={updateStatus}
              updateBusy={updateBusy}
              onCheckUpdate={() => {
                setUpdateBusy(true);
                void checkForUpdate()
                  .then(setUpdateStatus)
                  .catch((error) => setNotice(actionFailed(error)))
                  .finally(() => setUpdateBusy(false));
              }}
              onInstallUpdate={() => {
                setUpdateBusy(true);
                void installUpdate().catch((error) => {
                  setNotice(actionFailed(error));
                  setUpdateBusy(false);
                });
              }}
              onLoginStartChange={changeLoginStart}
              onNotchPositionChange={changeNotchPosition}
              onRequestNotificationPermission={enableNativeNotifications}
              onBaseUrlChange={(val) => {
                setBaseUrlState(val);
                setGatewayUrlError(null);
              }}
              secretStoreError={secretStoreError}
              onRetrySecretStore={() => setSecretRetry((value) => value + 1)}
              onRelayKeyChange={(value) => {
                setRelayKeyState(value);
                setSecretStoreError(null);
              }}
              onRelayKeyBlur={() => {
                void writeDesktopSecret(endpoint, "default", "management_key", relayKey.trim())
                  .then(() => setSecretStoreError(null))
                  .catch((error: unknown) => {
                    const typed =
                      error instanceof SecretStoreError
                        ? error
                        : new SecretStoreError({ kind: "backend", detail: String(error) });
                    setSecretStoreError(typed);
                    setNotice(typed.message);
                  });
              }}
              onCopyRelayKey={() => {
                void navigator.clipboard
                  .writeText(relayKey)
                  .then(() => setNotice("API key copied."))
                  .catch(() => setNotice("Action failed: clipboard unavailable"));
              }}
              onSaveConnection={() => {
                const error = validateGatewayBaseUrl(baseUrl);
                setGatewayUrlError(error);
                if (error) {
                  setNotice(error);
                  return;
                }
                const normalizedBase = baseUrl.trim().replace(/\/+$/, "");
                // The new `clients` memo restarts polling once the URL is
                // committed, so no extra refresh against the old gateway here.
                void saveGatewayConnection(normalizedBase).then(
                  () => {
                    setGatewayBaseUrl(normalizedBase);
                    setBaseUrlState(normalizedBase);
                    setCommittedBaseUrl(normalizedBase);
                    setNotice("Connection saved — active now for this console.");
                    // The saved scalars belong to the previous instance; force the
                    // settings surface to reload them from the new connection.
                    setSettingsLoaded(false);
                    return writeDesktopSecret(
                      resolveGatewayEndpoint(normalizedBase),
                      "default",
                      "management_key",
                      relayKey.trim(),
                    ).then(
                      () => setSecretStoreError(null),
                      (reason: unknown) => {
                        const typed =
                          reason instanceof SecretStoreError
                            ? reason
                            : new SecretStoreError({ kind: "backend", detail: String(reason) });
                        setSecretStoreError(typed);
                        setNotice(typed.message);
                      },
                    );
                  },
                  (reason: unknown) => setNotice(actionFailed(reason)),
                );
              }}
              onRoutingStrategyChange={setRoutingStrategy}
              onRequestRetryChange={setRequestRetry}
              onProxyUrlChange={setProxyUrl}
              onLoggingToFileChange={setLoggingToFile}
              onCodexFastModeChange={setCodexFastMode}
              onSaveProxySettings={saveProxySettings}
              onThemeChange={(nextTheme) => {
                persistTheme(nextTheme);
                setTheme(nextTheme);
              }}
              onOpenConfigEditor={openConfigEditor}
              historyHealth={historyHealth}
              historyStats={historyStats}
              historyError={historyError}
              countHistory={clients.management.historyCount}
              clearHistory={clearHistory}
              exportHistory={clients.management.exportHistory}
              onHistoryCleared={(deleted) =>
                setNotice(`Cleared ${deleted.toLocaleString("en-US")} request records.`)
              }
              schedulerSettings={schedulerSettings}
              schedulerStatus={schedulerStatus}
              schedulerAccountLabels={Object.fromEntries(
                accounts.map((account) => [account.id, account.label]),
              )}
              schedulerError={schedulerError}
              schedulerPending={schedulerPending}
              onSaveSchedulerSettings={saveSchedulerSettings}
              onSaveSchedulerOrder={saveSchedulerOrder}
              modelPrices={modelPrices}
              onSaveModelPrice={saveModelPrice}
              modelRegistryStatus={modelRegistryStatus}
              modelRegistryError={modelRegistryError}
              onRefreshModelRegistry={refreshModelRegistry}
              tunnelStatus={tunnelStatus}
              tunnelBusy={tunnelBusy}
              onDownloadCloudflared={() => runTunnelAction("download")}
              onEnableTunnel={() => runTunnelAction("enable")}
              onDisableTunnel={() => runTunnelAction("disable")}
              onCopyTunnelUrl={() => {
                if (!tunnelStatus.public_url) return;
                void navigator.clipboard
                  .writeText(tunnelStatus.public_url)
                  .then(() => setNotice("Public tunnel URL copied."))
                  .catch(() => setNotice("Action failed: clipboard unavailable"));
              }}
            />
          </div>
        ) : null}
      </main>

      {onboardingOpen ? (
        <ModalLayer
          className="layout-overlay-layer drawer-backdrop"
          aria-labelledby="onboarding-title"
          onClose={() => setOnboardingOpen(false)}
        >
          <aside className="drawer onboarding-drawer" aria-label="Provider onboarding">
            <div className="section-head">
              <div>
                <h2 id="onboarding-title">Add Account</h2>
                <span className="kicker">Click any provider to add multiple accounts</span>
              </div>
              <Button aria-label="Close onboarding" onClick={() => setOnboardingOpen(false)}>
                <X />
              </Button>
            </div>
            {step.kind === "raw-credential" ? (
              <div className="provider-methods">
                <button
                  type="button"
                  className="provider-methods-back"
                  onClick={() => setStep(PROVIDER_STEP)}
                >
                  <ChevronLeft size={15} /> All providers
                </button>
                <strong>
                  {step.provider === "vertex" ? "Vertex service account" : "Kiro credential JSON"}
                </strong>
                <textarea
                  className="input raw-credential-input"
                  aria-label="Credential JSON"
                  value={step.document}
                  onChange={(event) => setStep({ ...step, document: event.target.value })}
                />
                <Button
                  disabled={blocks(pending, "onboarding") || !step.document.trim()}
                  onClick={() => void submitRawCredential()}
                >
                  Import credential
                </Button>
              </div>
            ) : step.kind === "key-import" ? (
              <div className="provider-methods">
                <button
                  type="button"
                  className="provider-methods-back"
                  onClick={() => setStep(PROVIDER_STEP)}
                >
                  <ChevronLeft size={15} /> All providers
                </button>
                <strong>
                  {step.provider === "command-code"
                    ? "Command Code"
                    : step.provider === "cline-pass"
                      ? "ClinePass"
                      : "iFlow"}
                </strong>
                <label className="onboarding-field">
                  <span>Account label</span>
                  <input
                    aria-label="Imported account label"
                    value={step.label}
                    onChange={(event) => setStep({ ...step, label: event.target.value })}
                  />
                </label>
                <label className="onboarding-field">
                  <span>API key</span>
                  <input
                    aria-label="Imported provider API key"
                    type="password"
                    value={step.apiKey}
                    onChange={(event) => setStep({ ...step, apiKey: event.target.value })}
                  />
                </label>
                <Button
                  disabled={
                    blocks(pending, "onboarding") || !step.apiKey.trim() || !step.label.trim()
                  }
                  onClick={() => void submitKeyImport()}
                >
                  Save account
                </Button>
              </div>
            ) : step.kind === "generic" ? (
              <div className="provider-methods">
                <button
                  type="button"
                  className="provider-methods-back"
                  onClick={() => setStep(PROVIDER_STEP)}
                >
                  <ChevronLeft size={15} /> All providers
                </button>
                <div className="provider-methods-head">
                  <span className="provider-option-icon" aria-hidden="true">
                    <ProviderGlyph provider={step.provider.id} />
                  </span>
                  <strong>{step.provider.label}</strong>
                </div>
                <label className="onboarding-field">
                  <span>Account label</span>
                  <input
                    aria-label="Provider account label"
                    value={step.label}
                    onChange={(event) => setStep({ ...step, label: event.target.value })}
                  />
                </label>
                <label className="onboarding-field">
                  <span>Provider endpoint</span>
                  <input
                    aria-label="Provider endpoint"
                    value={step.baseUrl}
                    onChange={(event) => setStep({ ...step, baseUrl: event.target.value })}
                  />
                </label>
                {discoveredModels.length > 0 ||
                step.provider.models.length > 0 ||
                step.provider.defaultModel ? (
                  <div className="provider-preset-models" aria-label="Suggested models">
                    <span>Suggested models</span>
                    <small>
                      {discoveredModels.length > 0
                        ? discoveredModels.join(", ")
                        : step.provider.defaultModel
                          ? `${step.provider.defaultModel}${
                              step.provider.models.length > 0 &&
                              !step.provider.models.includes(step.provider.defaultModel)
                                ? ` (${step.provider.models.join(", ")})`
                                : ""
                            }`
                          : step.provider.models.join(", ")}
                    </small>
                  </div>
                ) : null}
                {isRelayTarget(step.baseUrl) ? (
                  <label className="onboarding-field">
                    <span>Plan</span>
                    <select
                      aria-label="Relay plan"
                      value={step.plan}
                      onChange={(event) => setStep({ ...step, plan: event.target.value })}
                    >
                      <option value="">No plan selected</option>
                      {RELAY_PLAN_GROUPS.map((group) => (
                        <optgroup key={group.name} label={group.name}>
                          {group.plans.map((plan) => (
                            <option key={plan.id} value={plan.id}>
                              {plan.label}
                            </option>
                          ))}
                        </optgroup>
                      ))}
                    </select>
                  </label>
                ) : null}
                {step.provider.authKind !== "local" ? (
                  <label className="onboarding-field">
                    <span>API key</span>
                    <input
                      aria-label="Provider API key"
                      type="password"
                      value={step.apiKey}
                      onChange={(event) => setStep({ ...step, apiKey: event.target.value })}
                    />
                  </label>
                ) : null}
                <Button
                  type="button"
                  disabled={!step.baseUrl.trim() || discoveringModels}
                  onClick={() => void handleDiscoverModels()}
                >
                  {discoveringModels ? "Discovering…" : "Discover models"}
                </Button>
                <Button
                  disabled={
                    blocks(pending, "onboarding") ||
                    !step.label.trim() ||
                    !step.baseUrl.trim() ||
                    step.baseUrl.includes("{") ||
                    (step.provider.authKind !== "local" &&
                      !step.provider.keyOptional &&
                      !step.apiKey.trim())
                  }
                  onClick={() => void submitGenericCredential()}
                >
                  {pending === pendingKey.auth(`generic:${step.provider.id}`)
                    ? "Saving…"
                    : "Save account"}
                </Button>
              </div>
            ) : step.kind === "devin-token" ? (
              <div className="provider-methods">
                <button
                  type="button"
                  className="provider-methods-back"
                  onClick={() => setStep(PROVIDER_STEP)}
                >
                  <ChevronLeft size={15} /> All providers
                </button>
                <div className="provider-methods-head">
                  <span className="provider-option-icon" aria-hidden="true">
                    <ProviderGlyph provider="devin" />
                  </span>
                  <strong>Devin (manual token)</strong>
                </div>
                <label className="onboarding-field">
                  <span>Identity slug</span>
                  <input
                    aria-label="Devin account identity"
                    placeholder="e.g. devin-work"
                    value={step.identity}
                    onChange={(event) => setStep({ ...step, identity: event.target.value })}
                  />
                </label>
                <label className="onboarding-field">
                  <span>Account label</span>
                  <input
                    aria-label="Devin account label"
                    placeholder="e.g. Devin Work"
                    value={step.label}
                    onChange={(event) => setStep({ ...step, label: event.target.value })}
                  />
                </label>
                <label className="onboarding-field">
                  <span>Devin CLI session token</span>
                  <input
                    aria-label="Devin CLI session token"
                    type="password"
                    placeholder="devin-session-token$..."
                    value={step.token}
                    onChange={(event) => setStep({ ...step, token: event.target.value })}
                  />
                </label>
                <label className="onboarding-field">
                  <span>API server URL</span>
                  <input
                    aria-label="Devin API server URL"
                    value={step.serverUrl}
                    onChange={(event) => setStep({ ...step, serverUrl: event.target.value })}
                  />
                </label>
                <Button
                  disabled={
                    blocks(pending, "onboarding") ||
                    !step.identity.trim() ||
                    !step.token.trim() ||
                    /\s/.test(step.token.trim()) ||
                    Array.from(step.token.trim()).some(
                      (c) => c.charCodeAt(0) < 32 || c.charCodeAt(0) === 127,
                    ) ||
                    step.token.trim().length > 4096
                  }
                  onClick={() => void submitDevinToken()}
                >
                  {pending === pendingKey.auth("devin-token") ? "Saving…" : "Save account"}
                </Button>
              </div>
            ) : step.kind === "devin-cli-import" ? (
              <div className="provider-methods">
                <button
                  type="button"
                  className="provider-methods-back"
                  onClick={() => setStep(PROVIDER_STEP)}
                >
                  <ChevronLeft size={15} /> All providers
                </button>
                <div className="provider-methods-head">
                  <span className="provider-option-icon" aria-hidden="true">
                    <ProviderGlyph provider="devin" />
                  </span>
                  <strong>Devin (proxy-host CLI import)</strong>
                </div>
                <p className="kicker">
                  Reads credentials.toml from the proxy host where mahoquot-proxy is running, not
                  this browser. Running devin auth login access is account-dependent and
                  experimental.
                </p>
                <label className="onboarding-field">
                  <span>Identity slug</span>
                  <input
                    aria-label="Devin account identity"
                    placeholder="devin-cli"
                    value={step.identity}
                    onChange={(event) => setStep({ ...step, identity: event.target.value })}
                  />
                </label>
                <label className="onboarding-field">
                  <span>Account label</span>
                  <input
                    aria-label="Devin account label"
                    placeholder="Devin CLI"
                    value={step.label}
                    onChange={(event) => setStep({ ...step, label: event.target.value })}
                  />
                </label>
                <Button
                  disabled={blocks(pending, "onboarding") || !step.identity.trim()}
                  onClick={() => void submitDevinCliImport()}
                >
                  {pending === pendingKey.auth("devin-cli-import")
                    ? "Importing…"
                    : "Import from proxy host"}
                </Button>
              </div>
            ) : step.kind === "methods" ? (
              <div className="provider-methods">
                <button
                  type="button"
                  className="provider-methods-back"
                  onClick={() => setStep(PROVIDER_STEP)}
                >
                  <ChevronLeft size={15} /> All providers
                </button>
                <div className="provider-methods-head">
                  <span className="provider-option-icon" aria-hidden="true">
                    <ProviderGlyph provider={step.provider.glyph} />
                  </span>
                  <div>
                    <h3>Add {step.provider.name} account</h3>
                  </div>
                </div>
                <span className="provider-detail-label">Add account</span>
                {step.provider.methods.map((method) => (
                  <button
                    type="button"
                    key={method.id}
                    className="provider-method"
                    aria-label={method.name}
                    disabled={blocks(pending, "onboarding")}
                    onClick={() => void beginOnboarding(method.id)}
                  >
                    <span>
                      <strong>
                        {pending === pendingKey.auth(method.id) ? "Starting…" : method.name}
                      </strong>
                      <small>{method.hint}</small>
                    </span>
                    <ChevronRight size={16} />
                  </button>
                ))}
                {authorization &&
                (authorization.provider === step.provider.glyph ||
                  step.provider.methods.some((method) => method.id === authorization.provider)) ? (
                  <div className="authorization-status">
                    <div>
                      <strong>{providerLabel(authorization.provider)} authorization</strong>
                      <span>
                        {authorization.status === "ok"
                          ? "Completed"
                          : authorization.status === "error"
                            ? (authorization.error ?? "Failed")
                            : "Waiting for provider approval…"}
                      </span>
                    </div>
                    {authorization.status === "pending" ? (
                      <Button
                        disabled={blocks(pending, "onboarding")}
                        onClick={() => void checkAuthorization()}
                      >
                        {pending.startsWith("auth-status:")
                          ? "Checking…"
                          : "Check authorization status"}
                      </Button>
                    ) : null}
                  </div>
                ) : null}
                {authorization &&
                authorization.provider === "xai" &&
                authorization.status === "pending" ? (
                  <label className="onboarding-field">
                    <span>
                      xAI shows the authorization code on its page after you approve. Paste it here,
                      then check the status.
                    </span>
                    <input
                      aria-label="xAI authorization code"
                      value={authCode}
                      onChange={(event) => setAuthCode(event.target.value)}
                    />
                  </label>
                ) : null}
              </div>
            ) : step.kind === "account-kind" ? (
              <div className="provider-options">
                <button
                  type="button"
                  className="provider-method"
                  aria-label="Coding plan"
                  disabled={blocks(pending, "onboarding")}
                  onClick={() => {
                    setOnboardingScope("plan");
                    setProviderSearch("");
                    setStep(PROVIDER_STEP);
                  }}
                >
                  <span>
                    <strong>Coding plan</strong>
                    <small>Subscription sign-ins and local session imports.</small>
                  </span>
                  <ChevronRight size={16} />
                </button>
                <button
                  type="button"
                  className="provider-method"
                  aria-label="API"
                  disabled={blocks(pending, "onboarding")}
                  onClick={() => {
                    setOnboardingScope("api");
                    setProviderSearch("");
                    setStep(PROVIDER_STEP);
                  }}
                >
                  <span>
                    <strong>API</strong>
                    <small>Paste a key or point at any endpoint.</small>
                  </span>
                  <ChevronRight size={16} />
                </button>
              </div>
            ) : (
              <div className="provider-options">
                <button
                  type="button"
                  className="provider-methods-back"
                  onClick={() => setStep(ACCOUNT_KIND_STEP)}
                >
                  <ChevronLeft size={15} /> Account type
                </button>
                <input
                  className="input provider-search"
                  aria-label="Search providers"
                  placeholder={
                    onboardingScope === "plan" ? "Search plan providers" : "Search API providers"
                  }
                  value={providerSearch}
                  onChange={(event) => setProviderSearch(event.target.value)}
                />
                {(onboardingScope === "plan"
                  ? ONBOARDING_PROVIDERS
                  : [
                      CUSTOM_API_PROVIDER_TILE,
                      ...GENERIC_PROVIDER_OPTIONS.map((provider) => ({
                        glyph: provider.id,
                        name: provider.label,
                        methods: [
                          {
                            id: `generic:${provider.id}`,
                            name:
                              provider.authKind === "local"
                                ? "Connect local endpoint"
                                : "Add API key",
                            hint:
                              provider.authKind === "local"
                                ? provider.baseUrl
                                : `Uses ${provider.adapter} at ${provider.baseUrl}`,
                          },
                        ],
                      })),
                    ]
                )
                  .filter((provider) =>
                    `${provider.name} ${provider.glyph}`
                      .toLowerCase()
                      .includes(providerSearch.trim().toLowerCase()),
                  )
                  .map((provider) => {
                    const glyph = normalizeToQuotioProviderId(provider.glyph);
                    const owned = providerAccountCounts.get(glyph) ?? 0;
                    return (
                      <button
                        type="button"
                        key={provider.glyph}
                        disabled={blocks(pending, "onboarding")}
                        onClick={() => setStep({ kind: "methods", provider })}
                      >
                        <span className="provider-option-icon" aria-hidden="true">
                          <ProviderGlyph provider={provider.glyph} />
                          {owned ? <i className="provider-option-count">{owned}</i> : null}
                        </span>
                        <span className="provider-option-label">{provider.name}</span>
                      </button>
                    );
                  })}
              </div>
            )}
          </aside>
        </ModalLayer>
      ) : null}
      {configOpen ? (
        <ModalLayer
          className="layout-overlay-layer drawer-backdrop"
          aria-labelledby="config-title"
          onClose={() => setConfigOpen(false)}
        >
          <aside className="drawer config-drawer" aria-label="Advanced configuration editor">
            <div className="section-head">
              <div>
                <span className="kicker">
                  {configSource === "local" ? "LOCAL FILE" : "RAW YAML"}
                </span>
                <h2 id="config-title">Gateway configuration</h2>
                {configSource === "local" && configPath ? (
                  <small className="config-drawer-path">{configPath}</small>
                ) : null}
              </div>
              <Button aria-label="Close configuration editor" onClick={() => setConfigOpen(false)}>
                <X />
              </Button>
            </div>
            <div className="state-panel warning">
              <AlertTriangle /> This document may contain API keys, proxy credentials, and other
              secrets. Review before copying or sharing.
            </div>
            <label className="yaml-field">
              <span>config.yaml</span>
              <textarea
                aria-label="Raw configuration YAML"
                value={configYaml}
                onChange={(event) => setConfigYaml(event.target.value)}
                spellCheck={false}
              />
            </label>
            <div className="drawer-actions">
              <Button onClick={() => setConfigOpen(false)}>Cancel</Button>
              <Button disabled={blocks(pending, "config")} onClick={() => void saveConfig()}>
                {pending === pendingKey.configSave
                  ? "Saving…"
                  : configSource === "local"
                    ? "Save and restart gateway"
                    : "Save configuration"}
              </Button>
            </div>
          </aside>
        </ModalLayer>
      ) : null}
      <ToastStack toasts={toasts} onDismiss={dismissToast} />
      {modelsProvider ? (
        <ProviderModelsPanel
          provider={modelsProvider}
          providerLabel={providerLabel(modelsProvider)}
          models={registryModels}
          excluded={excludedModels}
          loading={modelsLoading}
          error={modelsError}
          pendingModel={pendingModel}
          onToggle={toggleModelDisabled}
          onClose={closeProviderModels}
        />
      ) : null}
      <ContextMenu menu={menu} onClose={closeMenu} />
    </AppShell>
  );
}
