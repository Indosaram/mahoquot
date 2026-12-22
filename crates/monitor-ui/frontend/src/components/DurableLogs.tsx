import { Zap } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { HistoryStatsQuery } from "../lib/api";
import {
  type CacheTokenReading,
  aggregateEventCacheTokens,
  cacheCoverageNote,
  eventCacheTokens,
  formatCacheTokens,
  totalsCacheTokens,
} from "../lib/cache-usage";
import type { HistoryEvent, HistoryEventsResponse, HistoryTotals, LogRecord } from "../lib/schemas";
import { Button } from "./ui";

export interface DurableLogsProps {
  readonly records: readonly LogRecord[];
  readonly fromMemoryTail?: boolean;
  /** Set when the gateway logs fetch failed; renders an error instead of a false empty state. */
  readonly logsError?: string;
  readonly loadHistory?: (query: HistoryStatsQuery) => Promise<HistoryEventsResponse>;
  readonly loadHistoryDetail?: (eventId: string) => Promise<HistoryEvent>;
  /** Increments when the gateway streams a new request line. */
  readonly liveTick?: number;
}

const PAGE_LIMIT = 50;

type HistoryPage = {
  readonly events: readonly HistoryEvent[];
  readonly nextCursor: number | null;
  readonly loadedBefore: number;
};

const toHistoryEvent = (record: LogRecord, index: number): HistoryEvent => ({
  "event-id":
    typeof (record as Record<string, unknown>)["request-id"] === "string"
      ? String((record as Record<string, unknown>)["request-id"])
      : `live-${record.timestamp ?? 0}-${index}`,
  "occurred-at-ms": Math.round((record.timestamp ?? 0) * 1000),
  account: record.account ?? "-",
  provider: record.provider ?? "unknown",
  model: record.model ?? "-",
  "key-label":
    typeof (record as Record<string, unknown>)["key-label"] === "string"
      ? String((record as Record<string, unknown>)["key-label"])
      : null,
  status: record.status ?? 0,
  succeeded: record.success ?? false,
  "input-tokens": 0,
  "output-tokens": record.tokens ?? 0,
  "cached-input-tokens": 0,
  "cache-write-tokens": 0,
  "cached-input-tokens-known": false,
  "cache-write-tokens-known": false,
  "reasoning-tokens": 0,
  "total-tokens": record.tokens ?? 0,
  "latency-ms": record["latency-ms"] ?? 0,
  "estimated-cost-usd": 0,
  "price-version": null,
  fast: record.fast === true,
});

const timeFormatter24 = new Intl.DateTimeFormat([], {
  hour: "2-digit",
  minute: "2-digit",
  second: "2-digit",
  hour12: false,
});

const proxyTimeFormatter = new Intl.DateTimeFormat([], {
  hour: "numeric",
  minute: "2-digit",
  second: "2-digit",
});

const dateTimeFormatter = new Intl.DateTimeFormat(undefined, {
  year: "numeric",
  month: "numeric",
  day: "numeric",
  hour: "numeric",
  minute: "2-digit",
  second: "2-digit",
});

const statusTone = (event: HistoryEvent): "ok" | "warn" | "bad" => {
  if (event.succeeded || (event.status >= 200 && event.status < 300)) return "ok";
  if (event.status >= 400 && event.status < 500) return "warn";
  return "bad";
};

const normalizeProviderKey = (provider: string): string => provider.trim().toLowerCase();

const proxyLevel = (eventName: string | null, message: string): "error" | "warn" | "info" => {
  const text = `${eventName ?? ""} ${message}`.toLowerCase();
  if (
    /failover|warn|retry|throttle|rate.?limit|cooldown|backoff|back-off|stale|degraded/.test(text)
  ) {
    return "warn";
  }
  if (/error|fail|crash|fatal|panic|denied|timeout|unavailable|abort/.test(text)) {
    return "error";
  }
  return "info";
};

const formatTime = (occurredAtMs: number): string => {
  if (occurredAtMs <= 0) return "-";
  return timeFormatter24.format(occurredAtMs);
};

const formatDateTime = (occurredAtMs: number): string =>
  occurredAtMs > 0 ? dateTimeFormatter.format(occurredAtMs) : "-";

const formatCost = (value: number): string => `$${value.toFixed(2)}`;

const totalsOf = (events: readonly HistoryEvent[]): HistoryTotals => {
  const latencies = events.map((event) => event["latency-ms"]);
  const totalLatency = latencies.reduce((sum, value) => sum + value, 0);
  const cachedInput = aggregateEventCacheTokens(events, "cached-input-tokens");
  const cacheWrite = aggregateEventCacheTokens(events, "cache-write-tokens");
  return {
    requests: events.length,
    "successful-requests": events.filter((event) => event.succeeded).length,
    "failed-requests": events.filter((event) => !event.succeeded).length,
    "input-tokens": 0,
    "output-tokens": events.reduce((sum, event) => sum + event["output-tokens"], 0),
    "cached-input-tokens": cachedInput.state === "unknown" ? 0 : cachedInput.tokens,
    "cache-write-tokens": cacheWrite.state === "unknown" ? 0 : cacheWrite.tokens,
    "cached-input-tokens-known-requests": cachedInput.knownRequests,
    "cache-write-tokens-known-requests": cacheWrite.knownRequests,
    "reasoning-tokens": 0,
    "total-tokens": events.reduce((sum, event) => sum + event["total-tokens"], 0),
    "total-latency-ms": totalLatency,
    "average-latency-ms": events.length ? totalLatency / events.length : 0,
    "estimated-cost-usd": events.reduce((sum, event) => sum + event["estimated-cost-usd"], 0),
  };
};

function CacheTokenValue({ reading }: { readonly reading: CacheTokenReading }) {
  const note = cacheCoverageNote(reading);
  return (
    <>
      <strong className={reading.state === "unknown" ? "unavailable" : undefined}>
        {formatCacheTokens(reading)}
      </strong>
      {note ? <small className="cache-coverage-note">{note}</small> : null}
    </>
  );
}

export function DurableLogs({
  records,
  fromMemoryTail = false,
  loadHistory,
  loadHistoryDetail,
  liveTick = 0,
  logsError,
}: DurableLogsProps) {
  const [tab, setTab] = useState<"requests" | "proxy">("requests");
  const [provider, setProvider] = useState("all");
  const [query, setQuery] = useState("");
  const [events, setEvents] = useState<readonly HistoryEvent[]>(() =>
    records.filter((record) => record.kind === "request").map(toHistoryEvent),
  );
  const [totals, setTotals] = useState<HistoryTotals | null>(null);
  const [providerOptions, setProviderOptions] = useState<readonly string[]>([]);
  const [nextCursor, setNextCursor] = useState<number | null>(() =>
    records.some((record) => record.kind === "request") ? 1 : null,
  );
  const [pageHistory, setPageHistory] = useState<readonly HistoryPage[]>([]);
  const [loadedBefore, setLoadedBefore] = useState(0);
  const [selected, setSelected] = useState<HistoryEvent | null>(null);
  const [pending, setPending] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [actionError, setActionError] = useState("");
  // Durable history can be unavailable (disabled, failing); the in-memory tail
  // is then the only source, so it must keep feeding the table.
  const [historyUnavailable, setHistoryUnavailable] = useState(false);

  const pageHistoryRef = useRef(pageHistory);
  pageHistoryRef.current = pageHistory;

  const providerRef = useRef(provider);
  providerRef.current = provider;

  // The initial load and each liveTick refresh race on the same endpoint, so a
  // slower earlier response could land last and overwrite newer rows. Only a
  // response at least as new as the latest settled request may publish, while
  // normal FIFO completions still publish instead of being cancelled by a
  // later in-flight tick.
  const requestSeqRef = useRef(0);
  const settledSeqRef = useRef(0);
  // Explicit actions own their results and pending state, not live freshness.
  const actionSeqRef = useRef(0);
  const detailSeqRef = useRef(0);
  const pendingActionRef = useRef<number | null>(null);
  const bgInFlightRef = useRef(false);
  const bgQueuedRef = useRef(false);
  const abortControllerRef = useRef<AbortController | null>(null);

  useEffect(() => {
    const controller = new AbortController();
    abortControllerRef.current = controller;
    return () => {
      controller.abort();
      bgInFlightRef.current = false;
      bgQueuedRef.current = false;
    };
  }, []);

  const proxyRecords = useMemo(() => {
    if (tab !== "proxy") return [];
    const seen = new Map<string, number>();
    const keyed: Array<{ readonly record: LogRecord; readonly rowKey: string }> = [];
    for (const record of records) {
      if (record.kind !== "proxy") continue;
      const raw = record as Record<string, unknown>;
      const event = raw.event;
      const requestId =
        typeof raw["request-id"] === "string" && raw["request-id"]
          ? String(raw["request-id"])
          : null;
      const baseKey =
        requestId !== null
          ? `req-${requestId}`
          : `${record.timestamp ?? 0}|${typeof event === "string" ? event : ""}|${record.message ?? ""}`;
      const occurrence = seen.get(baseKey) ?? 0;
      seen.set(baseKey, occurrence + 1);
      // Suffix duplicate chronological occurrences so identical timestamps
      // never collide without shifting keys of older rows when new ones append.
      const rowKey = occurrence === 0 ? baseKey : `${baseKey}|${occurrence}`;
      keyed.push({ record, rowKey });
    }
    return keyed.reverse();
  }, [records, tab]);

  const fetchLatestPage = useCallback(
    async (isBackground = false) => {
      if (!loadHistory) return;
      if (isBackground) {
        if (typeof document !== "undefined" && document.hidden) return;
        if (pendingActionRef.current !== null) return;
        if (bgInFlightRef.current) {
          bgQueuedRef.current = true;
          return;
        }
        bgInFlightRef.current = true;
      }
      const signal = abortControllerRef.current?.signal;
      const actionSeq = isBackground ? actionSeqRef.current : ++actionSeqRef.current;
      if (!isBackground) setPending(true);
      else setRefreshing(true);
      requestSeqRef.current += 1;
      const seq = requestSeqRef.current;
      try {
        const page = await loadHistory({
          providers: providerRef.current === "all" ? undefined : [providerRef.current],
          limit: PAGE_LIMIT,
        });
        if (signal?.aborted || seq < settledSeqRef.current || actionSeq !== actionSeqRef.current)
          return;
        settledSeqRef.current = seq;
        // A successful load supersedes any earlier failure banner.
        setActionError("");
        setHistoryUnavailable(false);
        // Only update the event list if user is still on the first page
        if (pageHistoryRef.current.length === 0) {
          setEvents(page.events);
          setNextCursor(page["next-cursor"]);
          setLoadedBefore(0);
        }
        setTotals(page.totals);
        setProviderOptions((prev) => {
          const distinct = new Set([...prev, ...page.events.map((e) => e.provider)]);
          return [...distinct].sort();
        });
      } catch (error) {
        if (
          !signal?.aborted &&
          !isBackground &&
          seq >= settledSeqRef.current &&
          actionSeq === actionSeqRef.current
        ) {
          setActionError(error instanceof Error ? error.message : "History unavailable");
          setHistoryUnavailable(true);
        }
      } finally {
        if (!signal?.aborted) {
          if (!isBackground && actionSeq === actionSeqRef.current) setPending(false);
          if (isBackground && seq >= settledSeqRef.current) setRefreshing(false);
        }
        if (isBackground) {
          bgInFlightRef.current = false;
          if (
            bgQueuedRef.current &&
            !signal?.aborted &&
            pageHistoryRef.current.length === 0 &&
            pendingActionRef.current === null &&
            (typeof document === "undefined" || !document.hidden)
          ) {
            bgQueuedRef.current = false;
            void fetchLatestPage(true);
          } else {
            bgQueuedRef.current = false;
          }
        }
      }
    },
    [loadHistory],
  );

  useEffect(() => {
    if (
      loadHistory &&
      !historyUnavailable &&
      (settledSeqRef.current > 0 || !records.some((record) => record.kind === "request"))
    )
      return;
    const initialEvents = records.filter((record) => record.kind === "request").map(toHistoryEvent);
    setEvents(initialEvents);
    setNextCursor(initialEvents.length ? 1 : null);
    setProviderOptions([...new Set(initialEvents.map((event) => event.provider))].sort());
  }, [historyUnavailable, records, loadHistory]);

  // Initial load
  useEffect(() => {
    if (!loadHistory) return;
    settledSeqRef.current = 0;
    setPageHistory([]);
    setLoadedBefore(0);
    void fetchLatestPage(false);
  }, [fetchLatestPage, loadHistory]);

  // The gateway pushes each new request line, so the first page refreshes from
  // the stream instead of a timer. Paged-back views stay frozen on purpose.
  useEffect(() => {
    if (!loadHistory || !liveTick) return;
    if (pageHistoryRef.current.length !== 0) return;
    void fetchLatestPage(true);
  }, [fetchLatestPage, liveTick, loadHistory]);

  const applyProvider = async (next: string) => {
    setProvider(next);
    setSelected(null);
    setPageHistory([]);
    setLoadedBefore(0);
    setActionError("");
    if (!loadHistory) return;
    setPending(true);
    const seq = ++actionSeqRef.current;
    pendingActionRef.current = seq;
    try {
      const page = await loadHistory({
        providers: next === "all" ? undefined : [next],
        limit: PAGE_LIMIT,
      });
      if (seq !== actionSeqRef.current) return;
      setEvents(page.events);
      setTotals(page.totals);
      setNextCursor(page["next-cursor"]);
    } catch (error) {
      if (seq !== actionSeqRef.current) return;
      setActionError(error instanceof Error ? error.message : "History unavailable");
    } finally {
      if (seq === actionSeqRef.current) {
        pendingActionRef.current = null;
        setPending(false);
      }
    }
  };

  const loadMore = async () => {
    if (!loadHistory || nextCursor === null) return;
    setPending(true);
    setActionError("");
    const seq = ++actionSeqRef.current;
    pendingActionRef.current = seq;
    try {
      const page = await loadHistory({
        providers: provider === "all" ? undefined : [provider],
        limit: PAGE_LIMIT,
        cursor: nextCursor,
      });
      if (seq !== actionSeqRef.current) return;
      setPageHistory((history) => [...history, { events, nextCursor, loadedBefore }].slice(-20));
      setEvents(page.events);
      setTotals(page.totals);
      setLoadedBefore((current) => current + events.length);
      setNextCursor(page["next-cursor"]);
    } catch (error) {
      if (seq !== actionSeqRef.current) return;
      setActionError(error instanceof Error ? error.message : "History unavailable");
    } finally {
      if (seq === actionSeqRef.current) {
        pendingActionRef.current = null;
        setPending(false);
      }
    }
  };

  const loadPrevious = () => {
    const previous = pageHistory.at(-1);
    if (!previous) return;
    setEvents(previous.events);
    setNextCursor(previous.nextCursor);
    setLoadedBefore(previous.loadedBefore);
    setPageHistory((history) => history.slice(0, -1));
  };

  const openDetail = async (event: HistoryEvent) => {
    setActionError("");
    if (!loadHistoryDetail) {
      setSelected(event);
      return;
    }
    detailSeqRef.current += 1;
    const seq = detailSeqRef.current;
    try {
      const detail = await loadHistoryDetail(event["event-id"]);
      if (seq !== detailSeqRef.current) return;
      setSelected(detail);
    } catch (error) {
      if (seq !== detailSeqRef.current) return;
      setActionError(error instanceof Error ? error.message : "Request detail unavailable");
    }
  };

  const providerEvents =
    (loadHistory && !historyUnavailable) || provider === "all"
      ? events
      : events.filter((event) => event.provider === provider);
  const searchActive = query.length > 0;
  const normalizedQuery = query.trim().toLowerCase();
  const visibleEvents = searchActive
    ? providerEvents.filter((event) =>
        [
          event["event-id"],
          event.provider,
          event.model,
          String(event.status),
          event.succeeded ? "success" : "failed",
        ].some((value) => value.toLowerCase().includes(normalizedQuery)),
      )
    : providerEvents;
  // The KPI strip describes the window the gateway reported, never the filtered
  // subset: a query that matches nothing must not print "0 tokens / 0 success"
  // while 24k requests exist. The match count belongs to the pagination line,
  // which reads visibleEvents.
  const activeTotals = totals
    ? { ...totals, "cache-write-tokens": totals["cache-write-tokens"] ?? 0 }
    : totalsOf(providerEvents);
  const cacheWriteReading = totalsCacheTokens(activeTotals, "cache-write-tokens");
  // Two different denominators, deliberately: the KPI strip reports the window
  // the gateway measured, while the pagination line reports the rows actually on
  // screen. Under a query the pager must never claim "0-0 of 24,918".
  const windowTotal = activeTotals.requests;
  const pageMatchTotal = searchActive ? visibleEvents.length : activeTotals.requests;
  const visibleOffset = searchActive ? 0 : loadedBefore;
  const firstVisible = visibleEvents.length ? visibleOffset + 1 : 0;
  const lastVisible = visibleEvents.length ? visibleOffset + visibleEvents.length : 0;

  return (
    <div className="durable-logs" data-has-selection={selected ? "true" : undefined}>
      <section className="durable-logs-console">
        <header className="durable-logs-head">
          <div className="durable-logs-tabs" role="tablist" aria-label="Log view">
            <button
              type="button"
              role="tab"
              aria-selected={tab === "requests"}
              className={tab === "requests" ? "active" : ""}
              onClick={() => setTab("requests")}
            >
              Requests
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={tab === "proxy"}
              className={tab === "proxy" ? "active" : ""}
              onClick={() => setTab("proxy")}
            >
              Proxy Logs
            </button>
          </div>
          {fromMemoryTail ? (
            <p className="logs-memory-tail-note">
              File logging is off — showing the in-memory tail.
            </p>
          ) : null}
          <div className="logs-head-controls">
            <output className="logs-live-indicator">
              <span className={`logs-live-dot${refreshing ? " active" : ""}`} aria-hidden="true" />
              Live
            </output>
            <label className="logs-provider-filter">
              <span>Provider</span>
              <select
                className="input"
                aria-label="Log provider filter"
                value={provider}
                onChange={(event) => void applyProvider(event.target.value)}
              >
                <option value="all">All providers</option>
                {providerOptions.map((item) => (
                  <option value={item} key={item}>
                    {item}
                  </option>
                ))}
              </select>
            </label>
            <label className="logs-search-field">
              <span>Search</span>
              <input
                className="input"
                type="search"
                placeholder="Filter loaded rows"
                aria-label="Search loaded requests"
                value={query}
                onChange={(event) => setQuery(event.target.value)}
              />
            </label>
            {searchActive ? (
              <Button aria-label="Clear log search" onClick={() => setQuery("")}>
                Clear search
              </Button>
            ) : null}
          </div>
        </header>

        {actionError ? (
          <div className="state-panel warning">
            <strong>Request history unavailable</strong>
            <p>{actionError}</p>
          </div>
        ) : null}

        {tab === "requests" ? (
          <section aria-label="Request history" aria-busy={pending}>
            {!actionError && !pending ? (
              <section className="durable-logs-summary" aria-label="Request totals">
                <div data-metric="total">
                  <span>Total</span>
                  <strong>{windowTotal.toLocaleString("en-US")}</strong>
                </div>
                <div data-metric="success">
                  <span>Success</span>
                  <strong className={activeTotals["successful-requests"] > 0 ? "ok" : undefined}>
                    {activeTotals["successful-requests"].toLocaleString("en-US")}
                  </strong>
                </div>
                <div data-metric="failed">
                  <span>Failed</span>
                  <strong className={activeTotals["failed-requests"] > 0 ? "bad" : undefined}>
                    {activeTotals["failed-requests"].toLocaleString("en-US")}
                  </strong>
                </div>
                <div data-metric="latency">
                  <span>Avg Time</span>
                  <strong
                    className={
                      (activeTotals["average-latency-ms"] ?? 0) >= 2000 ? "warn" : undefined
                    }
                  >
                    {Math.round(activeTotals["average-latency-ms"] ?? 0).toLocaleString("en-US")} ms
                  </strong>
                </div>
                <div data-metric="tokens">
                  <span>Tokens</span>
                  <strong>{activeTotals["total-tokens"].toLocaleString("en-US")}</strong>
                </div>
                <div data-metric="cache">
                  <span>Cache Write</span>
                  <CacheTokenValue reading={cacheWriteReading} />
                </div>
              </section>
            ) : null}

            <div className="durable-logs-table-wrap">
              <table className="durable-logs-table history-events-table">
                <thead>
                  <tr>
                    <th>Time</th>
                    <th>Status</th>
                    <th>Provider / account</th>
                    <th>Model</th>
                    <th className="num">Tokens</th>
                    <th className="num">Latency</th>
                    <th>Event</th>
                  </tr>
                </thead>
                <tbody>
                  {visibleEvents.map((event) => {
                    const tone = statusTone(event);
                    const isSelected = selected?.["event-id"] === event["event-id"];
                    return (
                      <tr
                        key={event["event-id"]}
                        data-provider={normalizeProviderKey(event.provider)}
                        data-status-tone={tone}
                        data-selected={isSelected ? "true" : undefined}
                        data-fast={event.fast ? "true" : undefined}
                      >
                        <td className="dim mono">{formatTime(event["occurred-at-ms"])}</td>
                        <td>
                          <span className={`badge badge-${tone}`}>{event.status || "-"}</span>
                        </td>
                        <td>
                          <strong>{event.provider}</strong>
                          <small>{event.account}</small>
                        </td>
                        <td className="mono">
                          {event.fast ? (
                            <Zap
                              size={12}
                              role="img"
                              className="durable-fast-icon"
                              aria-label="Sent with the priority service tier"
                              data-testid="fast-marker"
                            />
                          ) : null}
                          {event.model}
                        </td>
                        <td className="num mono">
                          {event["total-tokens"].toLocaleString("en-US")}
                        </td>
                        <td className="num mono">
                          {event["latency-ms"].toLocaleString("en-US")} ms
                        </td>
                        <td>
                          <button
                            type="button"
                            className="durable-log-detail-trigger mono"
                            aria-label={`View ${event["event-id"]} details`}
                            onClick={() => void openDetail(event)}
                          >
                            {event["event-id"]}
                          </button>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
              {visibleEvents.length === 0 && !actionError ? (
                <div className="logs-empty">
                  {searchActive ? (
                    <>
                      <span>No requests match “{query}” on this page.</span>
                      <Button onClick={() => setQuery("")}>Clear search</Button>
                    </>
                  ) : (
                    <>
                      <span>No request records.</span>
                      <small>No durable request history.</small>
                    </>
                  )}
                </div>
              ) : null}
            </div>

            {visibleEvents.length || nextCursor !== null || pageHistory.length ? (
              <div className="durable-logs-pagination">
                <span>
                  {firstVisible.toLocaleString("en-US")}–{lastVisible.toLocaleString("en-US")} of{" "}
                  {pageMatchTotal.toLocaleString("en-US")}
                  {searchActive ? " matches on this page" : null}
                </span>
                <div className="durable-logs-page-actions">
                  <Button
                    aria-label="Previous history page"
                    disabled={pending || pageHistory.length === 0}
                    onClick={loadPrevious}
                  >
                    Previous page
                  </Button>
                  <Button
                    aria-label="Next history page"
                    disabled={pending || nextCursor === null}
                    onClick={() => void loadMore()}
                  >
                    Next page
                  </Button>
                </div>
              </div>
            ) : null}
          </section>
        ) : (
          <div className="durable-proxy-tail" role="log" aria-label="Proxy memory tail">
            {fromMemoryTail ? (
              <div className="state-panel">
                File logging is disabled. Showing the bounded memory tail.
              </div>
            ) : null}
            {proxyRecords.map(({ record, rowKey }) => {
              const event = (record as Record<string, unknown>).event;
              const eventName = typeof event === "string" ? event : null;
              const level = proxyLevel(eventName, record.message ?? "");
              return (
                <article key={rowKey} data-level={level} data-event={eventName ?? undefined}>
                  <time>
                    {record.timestamp ? proxyTimeFormatter.format(record.timestamp * 1000) : "-"}
                  </time>
                  {eventName ? <strong>{eventName}</strong> : null}
                  <span>{record.message ?? "-"}</span>
                </article>
              );
            })}
            {logsError ? (
              <div className="state-panel warning">
                <strong>Proxy logs unavailable</strong>
                <p>{logsError}</p>
              </div>
            ) : proxyRecords.length === 0 ? (
              <div className="logs-empty">No proxy events.</div>
            ) : null}
          </div>
        )}
      </section>

      {selected ? (
        <section
          className="durable-log-detail"
          aria-label="Request detail"
          data-status-tone={statusTone(selected)}
          data-provider={normalizeProviderKey(selected.provider)}
        >
          <header>
            <h2>Request detail</h2>
            <Button aria-label="Close request detail" onClick={() => setSelected(null)}>
              Close
            </Button>
          </header>
          <dl>
            <div>
              <dt>Event</dt>
              <dd>{selected["event-id"]}</dd>
            </div>
            <div>
              <dt>Account</dt>
              <dd>{selected.account}</dd>
            </div>
            <div>
              <dt>Provider</dt>
              <dd>{selected.provider}</dd>
            </div>
            <div>
              <dt>Model</dt>
              <dd>{selected.model}</dd>
            </div>
            <div>
              <dt>Inbound key</dt>
              <dd>{selected["key-label"] ?? "-"}</dd>
            </div>
            <div>
              <dt>Status</dt>
              <dd data-tone={statusTone(selected)}>{selected.status}</dd>
            </div>
            <div>
              <dt>Occurred</dt>
              <dd>{formatDateTime(selected["occurred-at-ms"])}</dd>
            </div>
            <div>
              <dt>Input tokens</dt>
              <dd>{selected["input-tokens"].toLocaleString("en-US")}</dd>
            </div>
            <div>
              <dt>Output tokens</dt>
              <dd>{selected["output-tokens"].toLocaleString("en-US")}</dd>
            </div>
            <div>
              <dt>Cache write tokens</dt>
              <dd>{formatCacheTokens(eventCacheTokens(selected, "cache-write-tokens"))}</dd>
            </div>
            <div>
              <dt>Latency</dt>
              <dd>{selected["latency-ms"].toLocaleString("en-US")} ms</dd>
            </div>
            <div>
              <dt>Estimated cost</dt>
              <dd>{formatCost(selected["estimated-cost-usd"])}</dd>
            </div>
          </dl>
        </section>
      ) : null}
    </div>
  );
}
