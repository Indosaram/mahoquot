import { useMemo, useState } from "react";
import type { NormalizedAccount } from "../lib/accounts";
import { assignDimensionSeeds, dimensionColor } from "../lib/dimension-colors";
import type {
  OverviewAnalytics,
  OverviewDimension,
  OverviewMetric,
} from "../lib/overview-analytics";
import { focusAnalytics, telemetryAnalytics } from "../lib/overview-analytics";
import type { AdminStats } from "../lib/schemas";
import {
  getOverviewDimension,
  getOverviewMetric,
  getTelemetryRange,
  setOverviewDimension,
  setOverviewMetric,
  setTelemetryRange,
} from "../lib/storage";
import type { TelemetryRange, TelemetrySample } from "../lib/telemetry";
import { OverviewBreakdownChart } from "./OverviewBreakdownChart";
import { OverviewBreakdownTable } from "./OverviewBreakdownTable";
import { Cluster, IntrinsicGrid, Stack } from "./layout";

const compact = new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 });

const latency = (stats: AdminStats, pick: "p50_ms" | "p90_ms"): string => {
  const value = typeof stats.ttft === "number" ? stats.ttft : stats.ttft?.[pick];
  return value === undefined || value <= 0 ? "—" : `${Math.round(value)} ms`;
};

const providerName = (provider: string): string =>
  provider === "antigravity" ? "Antigravity" : provider.charAt(0).toUpperCase() + provider.slice(1);

export interface OverviewDashboardProps {
  readonly stats: AdminStats;
  /** Used only when `analytics` is absent. */
  readonly samples?: readonly TelemetrySample[];
  readonly accounts?: readonly NormalizedAccount[];
  readonly range?: TelemetryRange;
  readonly onRangeChange?: (range: TelemetryRange) => void;
  readonly asOfMs?: number;
  readonly analytics?: OverviewAnalytics;
  readonly dimension?: OverviewDimension;
  readonly onDimensionChange?: (dimension: OverviewDimension) => void;
  readonly metric?: OverviewMetric;
  readonly onMetricChange?: (metric: OverviewMetric) => void;
  readonly analyticsError?: string;
}

const NO_SAMPLES: readonly TelemetrySample[] = [];

export const OverviewDashboard = ({
  stats,
  samples = NO_SAMPLES,
  accounts = [],
  range: controlledRange,
  onRangeChange,
  asOfMs,
  analytics,
  dimension: controlledDimension,
  onDimensionChange,
  metric: controlledMetric,
  onMetricChange,
  analyticsError,
}: OverviewDashboardProps) => {
  const [localRange, setLocalRange] = useState<TelemetryRange>(getTelemetryRange);
  const range = controlledRange ?? localRange;

  const [localDimension, setLocalDimension] = useState<OverviewDimension>(getOverviewDimension);
  const dimension = controlledDimension ?? analytics?.dimension ?? localDimension;

  const [localMetric, setLocalMetric] = useState<OverviewMetric>(getOverviewMetric);
  const metric = controlledMetric ?? analytics?.metric ?? localMetric;

  // Which single row the dashboard is narrowed to, or null for everything. Kept
  // local and unpersisted: it is a way of reading the current window, not a
  // setting, and a focus restored days later would point at a vanished key.
  const [focusKey, setFocusKey] = useState<string | null>(null);

  const handleRangeChange = (nextRange: TelemetryRange) => {
    if (onRangeChange) {
      onRangeChange(nextRange);
    } else {
      setLocalRange(nextRange);
      setTelemetryRange(nextRange);
    }
  };

  const handleDimensionChange = (nextDimension: OverviewDimension) => {
    // Keys are only meaningful within one dimension, so a provider focus must
    // not survive into the model breakdown.
    setFocusKey(null);
    if (onDimensionChange) {
      onDimensionChange(nextDimension);
    }
    if (controlledDimension === undefined) {
      setLocalDimension(nextDimension);
      setOverviewDimension(nextDimension);
    }
  };

  const handleMetricChange = (nextMetric: OverviewMetric) => {
    if (onMetricChange) {
      onMetricChange(nextMetric);
    }
    if (controlledMetric === undefined) {
      setLocalMetric(nextMetric);
      setOverviewMetric(nextMetric);
    }
  };

  const derivedAnalytics = useMemo(() => {
    if (analytics) return analytics;
    return telemetryAnalytics({
      samples,
      dimension,
      metric,
      range,
      nowMs: asOfMs ?? Date.now(),
      accounts,
    });
  }, [accounts, analytics, asOfMs, dimension, metric, range, samples]);

  const effectiveAnalytics = analytics ?? derivedAnalytics;

  const viewAnalytics = useMemo(
    () => focusAnalytics(effectiveAnalytics, focusKey),
    [effectiveAnalytics, focusKey],
  );
  // Focus resolves over `allRows` (the table lists every row, across pages),
  // not just the top-N stack — keep the chip lookup in lockstep with
  // focusAnalytics so a rank ≥7 focus both narrows and shows its clear chip (F-H1).
  const focusedRow = focusKey
    ? ((effectiveAnalytics.allRows ?? effectiveAnalytics.rows).find(
        (row) => row.key === focusKey,
      ) ?? null)
    : null;

  // True while the owning hook fetches this window: the rows below are either
  // an EMPTY placeholder or the previous window's data — neither may present
  // itself as the current window (F-M1).
  const isLoading = effectiveAnalytics.isLoading === true;

  const outcomes = viewAnalytics.totals.successes + viewAnalytics.totals.failures;
  // Zero outcomes is "no data", not "perfect": the table prints "—" for an
  // idle row, and a fabricated 100% claimed outcomes this window never had (F-M2).
  const successRate = outcomes > 0 ? (viewAnalytics.totals.successes / outcomes) * 100 : null;
  const successRateLabel = successRate === null ? "—" : `${successRate.toFixed(1)}%`;

  // The mix paints nothing while loading: stale segments would attribute the
  // previous window's traffic to the range named above them (F-M1).
  const mixRows = isLoading ? [] : viewAnalytics.rows;

  // Resolved over the FULL, unfocused analytics: focusing a row narrows the
  // stack to one key, and deriving the map from that narrowed view would drop
  // every other key's claim and repaint the survivor in a different hue.
  const seeds = useMemo(() => assignDimensionSeeds(effectiveAnalytics), [effectiveAnalytics]);
  const seedColor = (key: string, provider: string): string =>
    dimensionColor(effectiveAnalytics.dimension, key, provider, seeds.get(key));

  const mixTitle =
    effectiveAnalytics.dimension === "model"
      ? "Model mix"
      : effectiveAnalytics.dimension === "account"
        ? "Account mix"
        : "Provider mix";

  return (
    <Stack className="content overview operations-dashboard minimal-dashboard">
      <Cluster className="overview-controls">
        <Cluster className="range-selector" role="radiogroup" aria-label="Telemetry range">
          {(["30m", "1h", "1d", "7d", "30d"] as const).map((item) => (
            <label key={item}>
              <input
                type="radio"
                name="telemetry-range"
                value={item}
                checked={range === item}
                onChange={() => handleRangeChange(item)}
              />
              <span>{item}</span>
            </label>
          ))}
        </Cluster>

        <Cluster className="overview-dimension-selector" role="radiogroup" aria-label="Group by">
          {(
            [
              { id: "provider", label: "Provider" },
              { id: "model", label: "Model" },
              { id: "account", label: "Account" },
            ] as const
          ).map((item) => (
            <label key={item.id}>
              <input
                type="radio"
                name="overview-dimension"
                value={item.id}
                checked={dimension === item.id}
                onChange={() => handleDimensionChange(item.id)}
              />
              <span>{item.label}</span>
            </label>
          ))}
        </Cluster>

        <Cluster className="overview-metric-selector" role="radiogroup" aria-label="Metric">
          {(
            [
              { id: "requests", label: "Requests" },
              { id: "tokens", label: "Tokens" },
            ] as const
          ).map((item) => (
            <label key={item.id}>
              <input
                type="radio"
                name="overview-metric"
                value={item.id}
                checked={metric === item.id}
                onChange={() => handleMetricChange(item.id)}
              />
              <span>{item.label}</span>
            </label>
          ))}
        </Cluster>

        {focusedRow ? (
          <button
            type="button"
            className="overview-focus-chip"
            onClick={() => setFocusKey(null)}
            title={`Showing ${focusedRow.label} only — click to show all`}
            aria-label={`Clear filter: showing ${focusedRow.label} only`}
          >
            <i
              style={{
                background: seedColor(focusedRow.key, focusedRow.provider),
              }}
            />
            <span>{focusedRow.label}</span>
            <b>×</b>
          </button>
        ) : null}
      </Cluster>

      <section className="overview-summary" aria-label="Window summary">
        <header className="flex flex-wrap items-baseline justify-between gap-2 pb-2">
          <h2 className="text-sm font-semibold">Window summary</h2>
          <output className="text-xs text-muted-foreground" aria-live="polite">
            {isLoading
              ? "Loading selected window…"
              : viewAnalytics.totals.requests === 0
                ? "No requests in this window"
                : `${range} window`}
            {" · Current in flight and latency"}
          </output>
        </header>
        <IntrinsicGrid
          className="minimal-kpis"
          aria-busy={isLoading}
          data-state={isLoading ? "loading" : "ready"}
        >
          <div className="overview-kpi-primary" data-kpi="requests">
            <span>Requests</span>
            <strong>{isLoading ? "—" : compact.format(viewAnalytics.totals.requests)}</strong>
          </div>
          <div className="overview-kpi-primary" data-kpi="success">
            <span>Success</span>
            <strong>{isLoading ? "—" : successRateLabel}</strong>
          </div>
          <div
            className="overview-kpi-primary"
            data-kpi="failed"
            data-tone={!isLoading && viewAnalytics.totals.failures > 0 ? "bad" : undefined}
          >
            <span>Failed</span>
            <strong>{isLoading ? "—" : compact.format(viewAnalytics.totals.failures)}</strong>
          </div>
          <div data-kpi="in-flight">
            <span>In flight</span>
            <strong>{stats.in_flight}</strong>
          </div>
          <div data-kpi="p50">
            <span>p50</span>
            <strong>{latency(stats, "p50_ms")}</strong>
          </div>
          <div data-kpi="p90">
            <span>p90</span>
            <strong>{latency(stats, "p90_ms")}</strong>
          </div>
        </IntrinsicGrid>
      </section>

      <Stack className="overview-activity-group">
        <section className="minimal-chart-section">
          <header>
            <h2>Request activity</h2>
            <span>{range}</span>
          </header>
          <OverviewBreakdownChart analytics={viewAnalytics} loading={isLoading} />
        </section>

        <section className="minimal-provider-mix" aria-label={mixTitle}>
          <header>
            <h2>{mixTitle}</h2>
            <span>{range}</span>
          </header>
          <div className="provider-mix-track" aria-hidden="true">
            {mixRows.map((row) => (
              <i
                key={row.key}
                style={{
                  width: `${row.share * 100}%`,
                  background: seedColor(row.key, row.provider),
                }}
              />
            ))}
          </div>
          <Cluster className="provider-mix-labels">
            {mixRows.length ? (
              mixRows.map((row) => {
                const color = seedColor(row.key, row.provider);
                return (
                  <span key={row.key}>
                    <i className="provider-mix-dot" style={{ background: color }} />
                    <strong>
                      {effectiveAnalytics.dimension === "provider"
                        ? providerName(row.label)
                        : row.label}
                    </strong>
                    {Math.round(row.share * 100)}%
                  </span>
                );
              })
            ) : (
              <span>
                {isLoading ? "Loading usage…" : `No ${effectiveAnalytics.dimension} traffic`}
              </span>
            )}
          </Cluster>
        </section>
      </Stack>

      <OverviewBreakdownTable
        analytics={effectiveAnalytics}
        focusKey={focusKey}
        onFocusChange={setFocusKey}
        loading={isLoading}
      />

      {analyticsError && analyticsError.trim() !== "" ? (
        <div className="state-panel warning" role="alert">
          {analyticsError}
        </div>
      ) : null}
    </Stack>
  );
};
