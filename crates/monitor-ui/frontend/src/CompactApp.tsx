import { useEffect, useMemo, useState } from "react";
import {
  type NotchLocalPoint,
  type NotchScrollDelta,
  NotchSurface,
} from "./components/NotchSurface";
import { TrayPanel } from "./components/TrayPanel";
import { useGatewayPolling } from "./hooks/useGatewayPolling";
import { useContextMenuGuard, useTauriEvent } from "./hooks/useShellEvents";
import { countLapsedDeadlines, mergeAccountsAndCredentials } from "./lib/accounts";
import { createGatewayClients } from "./lib/api";
import { getGatewayLifecycle, readDesktopSecret } from "./lib/native";
import { PollLiveContext, usePollValue } from "./lib/poll-live";
import {
  getClineQuotaDisplay,
  getGatewayBaseUrl,
  getLegacyRelayKey,
  getProviderOrder,
  getQuotaShowRemaining,
  getTheme,
  resolveGatewayEndpoint,
} from "./lib/storage";

export type CompactSurface = "notch" | "tray";

export const getCompactSurface = (): CompactSurface | null => {
  const param = new URLSearchParams(window.location.search).get("surface");
  return param === "notch" || param === "tray" ? param : null;
};

const invokeShell = (command: string): void => {
  const core = (
    window as { __TAURI__?: { core?: { invoke: (command: string) => Promise<unknown> } } }
  ).__TAURI__?.core;
  void core?.invoke(command).catch(() => {});
};

/**
 * State for the notch and tray webviews. They show quota and nothing else, so
 * this module must not import console surfaces: surface.html ships exactly what
 * is reachable from here, and both windows parse it at app launch.
 */
export function CompactApp({ surface }: { readonly surface: CompactSurface }) {
  const [endpoint] = useState(() => resolveGatewayEndpoint(getGatewayBaseUrl()));
  const [relayKey, setRelayKey] = useState(() => getLegacyRelayKey() ?? "");
  const [secretResolved, setSecretResolved] = useState(
    () => Boolean(getLegacyRelayKey()) || !Reflect.get(window, "__TAURI_INTERNALS__"),
  );
  const [showRemaining, setShowRemaining] = useState(getQuotaShowRemaining);
  const [clineQuotaDisplay] = useState(getClineQuotaDisplay);
  const [providerOrder] = useState(getProviderOrder);
  const [notchExpanded, setNotchExpanded] = useState(false);
  const [nativeCursor, setNativeCursor] = useState<NotchLocalPoint | null>(null);
  const [notchScroll, setNotchScroll] = useState<NotchScrollDelta | null>(null);

  useContextMenuGuard();

  // These secondary webviews never own onboarding, so they read the stored
  // management key instead of running the console's one-time legacy migration.
  // Without it every gateway call 401s and the notch renders its empty ring
  // even though accounts exist.
  useEffect(() => {
    let active = true;
    void readDesktopSecret(endpoint, "default", "management_key")
      .then((value) => {
        if (active) {
          setRelayKey(value ?? "");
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
  }, [endpoint]);

  const clients = useMemo(() => createGatewayClients(endpoint, relayKey), [endpoint, relayKey]);
  const collapsedNotch = surface === "notch" && !notchExpanded;
  const {
    stats,
    credentials,
    loadState,
    live,
    refreshing,
    gatewayLifecycle,
    setGatewayLifecycle,
    refreshNow,
  } = useGatewayPolling(clients, 0, false, {
    includeTelemetry: false,
    includeModels: false,
    paused: !secretResolved || collapsedNotch,
    allowInitialWhenPaused: secretResolved && collapsedNotch,
  });

  useEffect(() => {
    void getGatewayLifecycle().then(setGatewayLifecycle);
  }, [setGatewayLifecycle]);

  // The tray's Refresh Usage asks every window to refresh in place instead of
  // reloading the webview, which would repeat its opening reads.
  useTauriEvent("mahoquot://refresh-usage", () => void refreshNow());
  // The quota display mode is flipped in the console settings, which lives in
  // a separate webview.
  useTauriEvent("mahoquot-quota-mode", (payload) => setShowRemaining(Boolean(payload)));

  // Native hover is the sole notch-expansion owner (AGENTS). The shell
  // delivers it either through the synchronous DOM bridge or Tauri events;
  // both subscriptions live here and NotchSurface only renders the result.
  useTauriEvent("notch-hover", (payload) => setNotchExpanded(Boolean(payload)));
  useTauriEvent("notch-cursor", (payload) =>
    setNativeCursor((payload as NotchLocalPoint | null) ?? null),
  );
  useTauriEvent("notch-scroll", (payload) =>
    setNotchScroll((payload as NotchScrollDelta | null) ?? null),
  );
  useEffect(() => {
    const hover = (event: Event) => setNotchExpanded(Boolean((event as CustomEvent).detail));
    const cursor = (event: Event) =>
      setNativeCursor((event as CustomEvent<NotchLocalPoint | null>).detail ?? null);
    const scroll = (event: Event) =>
      setNotchScroll((event as CustomEvent<NotchScrollDelta | null>).detail ?? null);
    window.addEventListener("mahoquot:notch-hover", hover);
    window.addEventListener("mahoquot:notch-cursor", cursor);
    window.addEventListener("mahoquot:notch-scroll", scroll);
    return () => {
      window.removeEventListener("mahoquot:notch-hover", hover);
      window.removeEventListener("mahoquot:notch-cursor", cursor);
      window.removeEventListener("mahoquot:notch-scroll", scroll);
    };
  }, []);

  useEffect(() => {
    const root = document.documentElement;
    // The notch window is a dark-only island: its tooltip keeps hard-coded
    // dark-card colours that a light theme turns unreadable, so the user's
    // theme must not reach this window.
    root.dataset.theme = surface === "notch" ? "dark" : getTheme();
    root.dataset.surface = surface;
    return () => {
      delete root.dataset.surface;
    };
  }, [surface]);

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
        onOpenConsole={() => invokeShell("open_console")}
        onQuit={() => invokeShell("quit_app")}
        onStartGateway={() => invokeShell("start_gateway")}
        onStopGateway={() => invokeShell("stop_gateway")}
      />
    </PollLiveContext>
  );
}
