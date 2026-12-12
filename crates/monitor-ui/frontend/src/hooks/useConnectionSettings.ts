import type { LoadState } from "@/hooks/useGatewayPolling";
import { actionFailed } from "@/lib/action-failure";
import type { GatewayClients } from "@/lib/api";
import { pendingKey } from "@/lib/pending";
import type { ProviderProxyPolicy, ProxyProvidersMap } from "@/lib/schemas";
import { ProxyProvidersMapSchema } from "@/lib/schemas";
import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { z } from "zod";

// Each scalar must answer under its own key with the expected type: a missing
// or wrong-typed key would otherwise leave the form on hardcoded defaults that
// a Save then writes over the gateway's live values.
const ScalarsSchema = z.tuple([
  z.object({ "proxy-url": z.string() }),
  z.object({ strategy: z.string() }),
  z.object({ "request-retry": z.number().int().nonnegative() }),
  z.object({ "logging-to-file": z.boolean() }),
  z.object({ "codex-fast-mode": z.boolean() }),
]);

/** Strict provider-table read: null means "not loaded", never an empty table. */
const parseLoadedProxyProviders = (data: Record<string, unknown>): ProxyProvidersMap | null => {
  const parsed = ProxyProvidersMapSchema.safeParse(
    "proxy-providers" in data ? data["proxy-providers"] : data,
  );
  return parsed.success ? parsed.data : null;
};

type SetText = (value: string) => void;

/**
 * Load state of the six gateway scalars read by this hook.
 * `loading` covers both "waiting to start" and "read in flight".
 */
export type SettingsScalarsStatus = "loading" | "loaded" | "error";

let settingsScalarsStatus: SettingsScalarsStatus = "loading";
const settingsScalarsListeners = new Set<() => void>();

const setSettingsScalarsStatus = (next: SettingsScalarsStatus) => {
  if (next === settingsScalarsStatus) return;
  settingsScalarsStatus = next;
  for (const listener of settingsScalarsListeners) listener();
};

/** Synchronous read so save paths can gate without waiting for a re-render. */
export const getSettingsScalarsStatus = (): SettingsScalarsStatus => settingsScalarsStatus;

export const subscribeSettingsScalarsStatus = (listener: () => void): (() => void) => {
  settingsScalarsListeners.add(listener);
  return () => {
    settingsScalarsListeners.delete(listener);
  };
};

/**
 * Surfaces the hook-owned scalar load state to components (SettingsSurface
 * gates Save on it) without prop wiring through App.tsx.
 */
export function useSettingsScalarsStatus(): SettingsScalarsStatus {
  return useSyncExternalStore(
    subscribeSettingsScalarsStatus,
    getSettingsScalarsStatus,
    getSettingsScalarsStatus,
  );
}

interface ConnectionSettingsArgs {
  clients: GatewayClients;
  loadState: LoadState;
  surface: string;
  enabled?: boolean;
  setNotice: SetText;
  setPending: SetText;
}

/**
 * Connection/scalar settings surface state: reading the gateway's scalars once
 * per surface visit, persisting edits, and re-reading them after a save that
 * may have repointed the console at a different gateway instance.
 */
export function useConnectionSettings({
  clients,
  loadState,
  surface,
  enabled = true,
  setNotice,
  setPending,
}: ConnectionSettingsArgs) {
  const [proxyUrl, setProxyUrl] = useState("");
  const [proxyProviders, setProxyProviders] = useState<ProxyProvidersMap>({});
  const [routingStrategy, setRoutingStrategy] = useState("round-robin");
  const [requestRetry, setRequestRetry] = useState("3");
  const [loggingToFile, setLoggingToFile] = useState(false);
  const [codexFastMode, setCodexFastMode] = useState(false);
  const [settingsLoaded, setSettingsLoadedState] = useState(false);
  // Tracked apart from the other scalars: a failed provider-table read must not
  // block them, but must block saving a table the form never read.
  const [providersLoaded, setProvidersLoaded] = useState(false);

  // App.tsx drops this latch directly after connection/config/gateway changes;
  // wrap it so every drop also flips the external status the Save gate reads.
  const setSettingsLoaded = useCallback((loaded: boolean) => {
    setSettingsLoadedState(loaded);
    if (!loaded) setProvidersLoaded(false);
    setSettingsScalarsStatus(loaded ? "loaded" : "loading");
  }, []);

  // Gateway restarts and connection losses outside App's own actions (crash,
  // manual restart) invalidate the latched scalars. Drop the latch only on an
  // online → offline TRANSITION: a drop on every non-online render would
  // ping-pong with the read effect below (read succeeds → loaded → drop →
  // read …), starving the event loop whenever reads answer while the gateway
  // reports anything but "online".
  const gatewayWasOnlineRef = useRef(false);
  useEffect(() => {
    const wasOnline = gatewayWasOnlineRef.current;
    gatewayWasOnlineRef.current = loadState === "online";
    if (wasOnline && loadState !== "online" && settingsLoaded) setSettingsLoaded(false);
  }, [loadState, setSettingsLoaded, settingsLoaded]);

  const surfaceRef = useRef(surface);
  surfaceRef.current = surface;
  const setNoticeRef = useRef(setNotice);
  setNoticeRef.current = setNotice;
  const inFlightRef = useRef<{
    readonly clients: GatewayClients;
    readonly controller: AbortController;
  } | null>(null);

  useEffect(
    () => () => {
      inFlightRef.current?.controller.abort();
      inFlightRef.current = null;
    },
    [],
  );

  useEffect(() => {
    void surface;
    if (!enabled) {
      inFlightRef.current?.controller.abort();
      inFlightRef.current = null;
      return;
    }
    // Start the scalar read at mount (H1): the Save gate must be armed before
    // the settings card first renders, so reads cannot wait for a settings
    // visit or for loadState to settle. A failure stays silent off-surface and
    // retries whenever clients/loadState/surface change (gateway comes online,
    // connection saved, settings reopened).
    // A relay lock answers scalar reads with 401 — skip while locked so the
    // status keeps its honest "waiting" state, and re-run when loadState moves.
    // A prior run may have populated the form while this run was orphaned by a
    // dep change; reconcile the store instead of leaving it on "loading".
    if (settingsLoaded) {
      inFlightRef.current?.controller.abort();
      inFlightRef.current = null;
      if (getSettingsScalarsStatus() !== "error") setSettingsScalarsStatus("loaded");
      return;
    }
    if (loadState === "relay-locked") {
      inFlightRef.current?.controller.abort();
      inFlightRef.current = null;
      return;
    }
    // Keep an in-flight batch for the same gateway client instead of restarting
    // all six GETs solely because loadState moved from "loading" to "online".
    if (inFlightRef.current && inFlightRef.current.clients === clients) return;
    inFlightRef.current?.controller.abort();
    const controller = new AbortController();
    const { signal } = controller;
    inFlightRef.current = { clients, controller };
    setSettingsScalarsStatus("loading");
    void Promise.all([
      clients.management.scalar("proxy-url", { signal }),
      clients.management.scalar("routing/strategy", { signal }),
      clients.management.scalar("request-retry", { signal }),
      clients.management.scalar("logging-to-file", { signal }),
      clients.management.scalar("codex-fast-mode", { signal }),
      clients.management
        .scalar("proxy-providers", { signal })
        .then(parseLoadedProxyProviders, () => null),
    ])
      .then(([proxy, routing, retry, logging, fastMode, providers]) => {
        if (inFlightRef.current?.controller !== controller || signal.aborted) return;
        const [proxyValue, routingValue, retryValue, loggingValue, fastModeValue] =
          ScalarsSchema.parse([proxy, routing, retry, logging, fastMode]);
        inFlightRef.current = null;
        setProxyUrl(proxyValue["proxy-url"]);
        setRoutingStrategy(routingValue.strategy);
        setRequestRetry(String(retryValue["request-retry"]));
        setLoggingToFile(loggingValue["logging-to-file"]);
        setCodexFastMode(fastModeValue["codex-fast-mode"]);
        if (providers) setProxyProviders(providers);
        setSettingsLoaded(true);
        setProvidersLoaded(providers !== null);
      })
      .catch((error: unknown) => {
        if (inFlightRef.current?.controller !== controller || signal.aborted) return;
        inFlightRef.current = null;
        setSettingsScalarsStatus("error");
        // Only surface the failure while the settings card is visible; elsewhere
        // the Save gate + inline alert cover it when the user arrives.
        if (surfaceRef.current === "settings") {
          setNoticeRef.current(actionFailed(error));
        }
      });
  }, [clients, enabled, loadState, settingsLoaded, setSettingsLoaded, surface]);

  // The provider table failed while the other scalars loaded: retry just that
  // read on the same triggers (gateway back online, settings reopened) so the
  // provider Save gate can open without re-reading the whole batch.
  useEffect(() => {
    void surface;
    if (!enabled || !settingsLoaded || providersLoaded || loadState === "relay-locked") return;
    let active = true;
    const controller = new AbortController();
    void clients.management
      .scalar("proxy-providers", { signal: controller.signal })
      .then(parseLoadedProxyProviders, () => null)
      .then((providers) => {
        if (!active || !providers) return;
        setProxyProviders(providers);
        setProvidersLoaded(true);
      });
    return () => {
      active = false;
      controller.abort();
    };
  }, [clients, enabled, loadState, providersLoaded, settingsLoaded, surface]);

  const saveProxySettings = useCallback(async () => {
    const retry = Number(requestRetry);
    if (!Number.isInteger(retry) || retry < 0) {
      setNotice("Request retry count must be a non-negative integer.");
      return;
    }
    // H1: before the scalar read completes (or after it fails) the form holds
    // hardcoded defaults — never persist them over the gateway's live values.
    if (getSettingsScalarsStatus() !== "loaded") {
      setNotice("Gateway settings have not loaded yet; wait for them before saving.");
      return;
    }
    setPending(pendingKey.settingsSave);
    setNotice("");
    try {
      await Promise.all([
        clients.management.saveScalar("proxy-url", proxyUrl.trim()),
        clients.management.saveScalar("routing/strategy", routingStrategy),
        clients.management.saveScalar("request-retry", retry),
        clients.management.saveScalar("logging-to-file", loggingToFile),
        clients.management.saveScalar("codex-fast-mode", codexFastMode),
      ]);
      setNotice("Proxy settings saved and applied.");
      // The save may have repointed the console at a different gateway
      // instance; drop the loaded-settings latch so its scalars re-read.
      setSettingsLoaded(false);
    } catch (error) {
      setNotice(actionFailed(error));
    } finally {
      setPending("");
    }
  }, [
    clients,
    codexFastMode,
    loggingToFile,
    proxyUrl,
    requestRetry,
    routingStrategy,
    setNotice,
    setPending,
    setSettingsLoaded,
  ]);

  const saveProviderProxySettings = useCallback(async () => {
    // Same H1 gate as saveProxySettings: the provider table is part of the
    // same scalar batch, so an unloaded form must not overwrite it either.
    if (getSettingsScalarsStatus() !== "loaded") {
      setNotice("Gateway settings have not loaded yet; wait for them before saving.");
      return;
    }
    // The provider table failed to load (or is re-loading): saving the form's
    // table would replace the gateway's routing with whatever the form holds.
    if (!providersLoaded) {
      setNotice("Provider proxy routing has not loaded yet; wait for it before saving.");
      return;
    }
    setPending(pendingKey.settingsSave);
    setNotice("");
    try {
      await clients.management.saveScalar(
        "proxy-providers",
        proxyProviders as unknown as Record<string, unknown>,
      );
      setNotice("Provider proxy routing saved and applied live.");
    } catch (error) {
      setNotice(actionFailed(error));
    } finally {
      setPending("");
    }
  }, [clients, providersLoaded, proxyProviders, setNotice, setPending]);

  const updateProxyProviderPolicy = useCallback(
    (provider: string, patch: Partial<ProviderProxyPolicy>) => {
      setProxyProviders((prev) => {
        const current = prev[provider] ?? {
          enabled: false,
          sticky: true,
          "ttl-secs": 0,
          url: "",
        };
        return {
          ...prev,
          [provider]: {
            ...current,
            ...patch,
          },
        };
      });
    },
    [],
  );

  return {
    proxyUrl,
    setProxyUrl,
    proxyProviders,
    setProxyProviders,
    updateProxyProviderPolicy,
    routingStrategy,
    setRoutingStrategy,
    requestRetry,
    setRequestRetry,
    loggingToFile,
    setLoggingToFile,
    codexFastMode,
    setCodexFastMode,
    settingsLoaded,
    setSettingsLoaded,
    providersLoaded,
    saveProxySettings,
    saveProviderProxySettings,
  };
}
