import type { NormalizedAccount } from "@/lib/accounts";
import type { GatewayClients } from "@/lib/api";
import { GatewayError } from "@/lib/api";
import {
  EMPTY_ANALYTICS,
  type OverviewAnalytics,
  type OverviewDimension,
  type OverviewMetric,
  buildAnalytics,
  buildOverviewQueries,
  telemetryAnalytics,
} from "@/lib/overview-analytics";
import { EMPTY_POLL_LIVE, type PollLiveStore } from "@/lib/poll-live";
import type { HistoryStatsResponse } from "@/lib/schemas";
import type { TelemetryRange } from "@/lib/telemetry";
import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";

/// Turns a failed analytics round into something an operator can act on.
///
/// The gateway payload is parsed with Zod at the boundary, and a ZodError's
/// `message` is the serialized issue array. Rendering that verbatim put a JSON
/// dump of `code`/`expected`/`path` objects in the dashboard where a sentence
/// belongs, which says nothing about what broke or what to do next.
const describeAnalyticsFailure = (error: unknown): string => {
  if (error instanceof Error && error.name === "ZodError") {
    return "The gateway returned usage data this console does not understand. Update the gateway or the app so both speak the same schema.";
  }
  if (error instanceof Error && error.message.trim() !== "") {
    return error.message;
  }
  return "Usage history is unavailable right now.";
};

/// Only failures an operator can act on (auth, version skew) earn a banner;
/// rate limits, 5xx and timeouts are operational and fall back silently.
const isActionableAnalyticsFailure = (error: unknown): boolean =>
  (error instanceof Error && error.name === "ZodError") ||
  (error instanceof GatewayError && (error.status === 401 || error.status === 403));

const isOperationalAnalyticsFailure = (error: unknown): boolean =>
  error instanceof GatewayError &&
  (error.status === 0 || error.status === 429 || error.status >= 500);

export interface UseOverviewAnalyticsArgs {
  readonly clients: GatewayClients;
  readonly range: TelemetryRange;
  readonly dimension: OverviewDimension;
  readonly metric: OverviewMetric;
  readonly accounts: readonly NormalizedAccount[];
  /** Polled telemetry the fallback is built from while history is unavailable. */
  readonly live: PollLiveStore;
  readonly enabled: boolean;
  readonly nowMs?: number;
}

export interface UseOverviewAnalyticsResult {
  readonly analytics: OverviewAnalytics;
  readonly isLoading: boolean;
  readonly error: string;
  readonly refresh: () => Promise<void>;
}

interface CachedRawResponses {
  readonly ranking: HistoryStatsResponse;
  readonly series: HistoryStatsResponse;
  readonly totalSeries: HistoryStatsResponse;
  readonly nowMs: number;
}

/** Inputs that produced the analytics object currently held in state. When a
 * rebuild would run over exactly these inputs, its result is content-identical
 * to what is already rendered — only the object identity churns, which resets
 * the chart entrance animation for nothing (stats polls refresh the `accounts`
 * identity every cycle without changing its content). */
interface BuiltFrom {
  readonly cacheKey: string;
  readonly metric: OverviewMetric;
  readonly ranking: HistoryStatsResponse;
  readonly series: HistoryStatsResponse;
  readonly totalSeries: HistoryStatsResponse;
  readonly nowMs: number;
  readonly accountsKey: string;
}

// resolveAccountIdentity matches accounts by id/email/credentialName and takes
// label/provider from the match, so only those fields can change a rebuild's
// output. Everything else (quota, health, counters) is presentation-only.
const accountIdentityKey = (accounts: readonly NormalizedAccount[]): string =>
  JSON.stringify(
    accounts.map((account) => [
      account.id,
      account.email,
      account.label,
      account.provider,
      account.credentialName,
    ]),
  );

const buildsMatch = (last: BuiltFrom | null, built: BuiltFrom): boolean =>
  last !== null &&
  last.cacheKey === built.cacheKey &&
  last.metric === built.metric &&
  last.ranking === built.ranking &&
  last.series === built.series &&
  last.totalSeries === built.totalSeries &&
  last.nowMs === built.nowMs &&
  last.accountsKey === built.accountsKey;

const buildCachedAnalytics = (
  cached: CachedRawResponses,
  dimension: OverviewDimension,
  metric: OverviewMetric,
  range: TelemetryRange,
  accounts: readonly NormalizedAccount[],
): { analytics: OverviewAnalytics; built: BuiltFrom } => {
  const analytics = buildAnalytics({
    ranking: cached.ranking,
    series: cached.series,
    totalSeries: cached.totalSeries,
    dimension,
    metric,
    range,
    nowMs: cached.nowMs,
    accounts,
  });
  return {
    analytics,
    built: {
      cacheKey: `${range}|${dimension}`,
      metric,
      ranking: cached.ranking,
      series: cached.series,
      totalSeries: cached.totalSeries,
      nowMs: cached.nowMs,
      accountsKey: accountIdentityKey(accounts),
    },
  };
};

export function useOverviewAnalytics({
  clients,
  range,
  dimension,
  metric,
  accounts,
  live,
  enabled,
  nowMs,
}: UseOverviewAnalyticsArgs): UseOverviewAnalyticsResult {
  const cacheKey = `${range}|${dimension}`;

  const cacheRef = useRef<Map<string, CachedRawResponses>>(new Map());
  const generationRef = useRef<number>(0);
  const mountedRef = useRef<boolean>(true);
  const roundAbortRef = useRef<AbortController | null>(null);
  // Null means the current analytics object did not come from a cache build
  // (initial empty state or a telemetry fallback); every analytics replacement
  // must either record the inputs it was built from or null this out.
  const lastBuildRef = useRef<BuiltFrom | null>(null);
  const prevClientsRef = useRef(clients);
  const clientsSwitchedRef = useRef(false);
  const analyticsSourceRef = useRef<OverviewAnalytics["source"]>("telemetry");

  const emptyAnalytics = useMemo(
    () => EMPTY_ANALYTICS(dimension, metric, range),
    [dimension, metric, range],
  );
  const [analytics, setAnalytics] = useState<OverviewAnalytics>(emptyAnalytics);
  const [isLoading, setIsLoading] = useState<boolean>(enabled);
  const [error, setError] = useState<string>("");
  // Samples grow on every poll, and only the telemetry fallback reads them.
  const readsSamples = enabled && analytics.source === "telemetry";
  const samples = useSyncExternalStore(
    live.subscribe,
    () => (readsSamples ? live.getSnapshot() : EMPTY_POLL_LIVE).telemetry,
  );

  const emptyAnalyticsRef = useRef(emptyAnalytics);
  emptyAnalyticsRef.current = emptyAnalytics;
  analyticsSourceRef.current = analytics.source;

  useEffect(() => {
    if (prevClientsRef.current !== clients) {
      prevClientsRef.current = clients;
      clientsSwitchedRef.current = true;
      cacheRef.current.clear();
      generationRef.current += 1;
      roundAbortRef.current?.abort();
      roundAbortRef.current = null;
      lastBuildRef.current = null;
      analyticsSourceRef.current = emptyAnalyticsRef.current.source;
      setAnalytics(emptyAnalyticsRef.current);
      setError("");
      setIsLoading(enabled);
    } else if (!enabled) {
      generationRef.current += 1;
      roundAbortRef.current?.abort();
      roundAbortRef.current = null;
    }
  }, [clients, enabled]);

  const didMountInputsRef = useRef(false);
  const prevRoundKeyRef = useRef(`${cacheKey}|${enabled}`);
  useEffect(() => {
    const roundKey = `${cacheKey}|${enabled}`;
    const roundKeyChanged = prevRoundKeyRef.current !== roundKey;
    prevRoundKeyRef.current = roundKey;
    if (!didMountInputsRef.current) {
      didMountInputsRef.current = true;
      return;
    }
    if (clientsSwitchedRef.current) {
      clientsSwitchedRef.current = false;
      return;
    }
    if (!enabled) return;
    const cached = cacheRef.current.get(cacheKey);
    if (cached) {
      const built: BuiltFrom = {
        cacheKey,
        metric,
        ranking: cached.ranking,
        series: cached.series,
        totalSeries: cached.totalSeries,
        nowMs: cached.nowMs,
        accountsKey: accountIdentityKey(accounts),
      };
      if (!buildsMatch(lastBuildRef.current, built)) {
        const next = buildCachedAnalytics(cached, dimension, metric, range, accounts);
        lastBuildRef.current = next.built;
        analyticsSourceRef.current = next.analytics.source;
        setAnalytics(next.analytics);
      }
      setIsLoading(false);
    } else if (analyticsSourceRef.current === "telemetry" && prevClientsRef.current === clients) {
      const next = telemetryAnalytics({
        samples,
        dimension,
        metric,
        range,
        nowMs: nowMs ?? Date.now(),
        accounts,
      });
      lastBuildRef.current = null;
      analyticsSourceRef.current = next.source;
      setAnalytics(next);
    } else if (roundKeyChanged) {
      setIsLoading(true);
    }
  }, [accounts, cacheKey, clients, dimension, enabled, metric, nowMs, range, samples]);

  // Keep latest values in refs for async callbacks
  const metricRef = useRef(metric);
  metricRef.current = metric;

  const accountsRef = useRef(accounts);
  accountsRef.current = accounts;

  const liveRef = useRef(live);
  liveRef.current = live;

  const nowMsRef = useRef(nowMs);
  nowMsRef.current = nowMs;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      roundAbortRef.current?.abort();
      roundAbortRef.current = null;
    };
  }, []);

  const executeRound = useCallback(
    async (_forceFresh = false): Promise<void> => {
      if (!enabled) return;

      const currentKey = `${range}|${dimension}`;
      const isFirstRound = !cacheRef.current.has(currentKey);

      if (isFirstRound) {
        setIsLoading(true);
      }

      const generation = ++generationRef.current;
      roundAbortRef.current?.abort();
      const controller = new AbortController();
      roundAbortRef.current = controller;
      const { signal } = controller;
      const roundNow = nowMsRef.current ?? Date.now();

      try {
        const initialQueries = buildOverviewQueries({
          range,
          dimension,
          nowMs: roundNow,
        });

        // The series query stays unfiltered on purpose: filtering it to the
        // fetch-time top-N keys froze the cached series to whichever metric
        // was selected during that round, so a later metric switch rendered
        // the previous metric's key set instead of the selected metric's
        // amounts. Full-key series let every metric switch recompute
        // truthfully from the cached raw responses without a refetch.
        const [rankingResp, seriesResp, totalSeriesResp] = await Promise.all([
          clients.management.historyStats(initialQueries.ranking, { signal }),
          clients.management.historyStats(initialQueries.series, { signal }),
          clients.management.historyStats(initialQueries.totalSeries, { signal }),
        ]);

        if (!mountedRef.current || generation !== generationRef.current) {
          return;
        }

        const cachedResponses: CachedRawResponses = {
          ranking: rankingResp,
          series: seriesResp,
          totalSeries: totalSeriesResp,
          nowMs: roundNow,
        };
        cacheRef.current.set(currentKey, cachedResponses);

        const { analytics: nextAnalytics, built } = buildCachedAnalytics(
          cachedResponses,
          dimension,
          metricRef.current,
          range,
          accountsRef.current,
        );

        lastBuildRef.current = built;
        analyticsSourceRef.current = nextAnalytics.source;
        setAnalytics(nextAnalytics);
        setError("");
      } catch (err) {
        if (!mountedRef.current || generation !== generationRef.current) {
          return;
        }

        // A cached round for this key is still truthful history: keep showing
        // it instead of swapping to the telemetry fallback. Only a failure the
        // operator must act on raises the banner over it.
        const actionable = isActionableAnalyticsFailure(err);
        if (cacheRef.current.has(currentKey)) {
          if (actionable) setError(describeAnalyticsFailure(err));
          return;
        }
        setError(
          actionable || !isOperationalAnalyticsFailure(err) ? describeAnalyticsFailure(err) : "",
        );

        const fallback = telemetryAnalytics({
          samples: liveRef.current.getSnapshot().telemetry,
          dimension,
          metric: metricRef.current,
          range,
          nowMs: roundNow,
          accounts: accountsRef.current,
        });

        lastBuildRef.current = null;
        analyticsSourceRef.current = fallback.source;
        setAnalytics(fallback);
      } finally {
        if (roundAbortRef.current === controller) {
          roundAbortRef.current = null;
        }
        if (mountedRef.current && generation === generationRef.current) {
          setIsLoading(false);
        }
      }
    },
    [clients, range, dimension, enabled],
  );

  const executeRoundRef = useRef(executeRound);
  executeRoundRef.current = executeRound;

  // Trigger a round on mount when enabled is true, and whenever range, dimension, clients, or enabled change
  useEffect(() => {
    if (!enabled) return;
    if (typeof document === "undefined" || !document.hidden) {
      void executeRound();
    }
    return () => {
      generationRef.current += 1;
      roundAbortRef.current?.abort();
      roundAbortRef.current = null;
    };
  }, [enabled, executeRound]);

  // Schedule a repeat round every 60000 ms while enabled, skipping when document.hidden is true
  useEffect(() => {
    if (!enabled) return;

    const timer = window.setInterval(() => {
      if (typeof document !== "undefined" && document.hidden) {
        return;
      }
      void executeRoundRef.current();
    }, 60000);

    // Rounds are skipped while hidden; catch up the moment the window is shown
    // instead of serving history up to a minute behind the stats poll.
    const onVisibility = () => {
      if (!document.hidden) void executeRoundRef.current();
    };
    document.addEventListener("visibilitychange", onVisibility);

    return () => {
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [enabled]);

  const refresh = useCallback(async (): Promise<void> => {
    await executeRoundRef.current(true);
  }, []);

  // App.tsx only forwards `analytics` and `error` into OverviewDashboard, so a
  // top-level `isLoading` would be discarded before any surface can use it
  // (F-M1). Carry the flag inside the analytics object instead: rows keep
  // their identity, but no surface presents them as the current window while a
  // round for the current cache key is in flight.
  const presentedAnalytics = useMemo(
    () => (isLoading ? { ...analytics, isLoading: true } : analytics),
    [analytics, isLoading],
  );

  if (!enabled) {
    return {
      analytics: emptyAnalytics,
      isLoading: false,
      error: "",
      refresh,
    };
  }

  return {
    analytics: presentedAnalytics,
    isLoading,
    error,
    refresh,
  };
}
