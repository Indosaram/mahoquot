import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { useGatewayPolling } from "../hooks/useGatewayPolling";
import { createGatewayClients } from "../lib/api";
import type { AdminStats } from "../lib/schemas";

const baseStats: AdminStats = {
  uptime_secs: 10,
  in_flight: 0,
  served: 10,
  failed_over: 0,
  refreshed: 1,
  ttft: null,
  accounts: [],
  history: [],
};

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("useGatewayPolling generation guard", () => {
  it("discards slow in-flight stats when a newer client or poll completes first", async () => {
    let resolveSlowStats: (response: Response) => void = () => undefined;
    const slowStatsPromise = new Promise<Response>((resolve) => {
      resolveSlowStats = resolve;
    });

    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url.includes("18801") && url.includes("/admin/stats")) {
          return slowStatsPromise;
        }
        if (url.includes("18802") && url.includes("/admin/stats")) {
          return new Response(JSON.stringify({ ...baseStats, uptime_secs: 999, served: 999 }));
        }
        if (url.includes("/healthz")) {
          return new Response(JSON.stringify({ status: "ok", version: "1.0", api_schema: 1 }));
        }
        if (url.includes("auth-files")) return new Response(JSON.stringify({ files: [] }));
        if (url.includes("/logs")) {
          return new Response(
            JSON.stringify({ records: [], "request-count": 0, "proxy-count": 0 }),
          );
        }
        if (url.includes("model-registry")) {
          return new Response(
            JSON.stringify({
              source: "remote_signed",
              "catalog-version": 1,
              generation: 1,
              "generated-at": 0,
              "loaded-at": 0,
              stale: false,
              "last-refresh": {
                outcome: "success",
                "attempted-at": 0,
                "duration-ms": 0,
                "rejection-reason": null,
              },
              "provider-count": 1,
              "model-count": 1,
              "refresh-in-flight": false,
            }),
          );
        }
        if (url.includes("/v1/models")) return new Response(JSON.stringify({ data: [] }));
        return new Response(JSON.stringify({ ok: true }));
      }),
    );

    const clientA = createGatewayClients("http://127.0.0.1:18801", "keyA");
    const clientB = createGatewayClients("http://127.0.0.1:18802", "keyB");

    const { result, rerender } = renderHook(({ clients }) => useGatewayPolling(clients), {
      initialProps: { clients: clientA },
    });

    // Client A request is in-flight (waiting on slowStatsPromise)
    expect(result.current.stats.uptime_secs).toBe(0);

    // Rerender with Client B
    rerender({ clients: clientB });

    // Client B resolves quickly
    await waitFor(() => {
      expect(result.current.stats.uptime_secs).toBe(999);
    });

    // Now resolve Client A's slow promise
    await act(async () => {
      resolveSlowStats(
        new Response(JSON.stringify({ ...baseStats, uptime_secs: 111, served: 111 })),
      );
    });

    // Ensure Client A's stale response did NOT overwrite Client B's state
    expect(result.current.stats.uptime_secs).toBe(999);
  });

  it("R4 regression: clears telemetry and stats when switching gateway clients", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url.includes("18801") && url.includes("/admin/stats")) {
          return new Response(
            JSON.stringify({
              ...baseStats,
              uptime_secs: 100,
              history: [
                {
                  minute_unix: 1_800,
                  requests: 4,
                  successes: 4,
                  failures: 0,
                  input_tokens: 120,
                  output_tokens: 30,
                  providers: [],
                  accounts: [],
                },
              ],
            }),
          );
        }
        if (url.includes("18802") && url.includes("/admin/stats")) {
          return new Response(
            JSON.stringify({
              ...baseStats,
              uptime_secs: 200,
              history: [],
            }),
          );
        }
        if (url.includes("/healthz")) {
          return new Response(JSON.stringify({ status: "ok", version: "1.0", api_schema: 1 }));
        }
        return new Response(JSON.stringify({ ok: true }));
      }),
    );

    const clientA = createGatewayClients("http://127.0.0.1:18801", "keyA");
    const clientB = createGatewayClients("http://127.0.0.1:18802", "keyB");

    const { result, rerender } = renderHook(({ clients }) => useGatewayPolling(clients), {
      initialProps: { clients: clientA },
    });

    await waitFor(() => {
      expect(result.current.live.getSnapshot().telemetry).toHaveLength(1);
      expect(result.current.live.getSnapshot().telemetry[0].inputTokens).toBe(120);
    });

    // Switch to client B
    act(() => {
      rerender({ clients: clientB });
    });

    await waitFor(() => {
      expect(result.current.stats.uptime_secs).toBe(200);
      expect(result.current.live.getSnapshot().telemetry).toHaveLength(0);
    });
  });

  it("clears the previous gateway's data the moment clients change, before any response lands", async () => {
    let releaseSecondStats: (response: Response) => void = () => undefined;
    const pendingSecondStats = new Promise<Response>((resolve) => {
      releaseSecondStats = resolve;
    });

    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url.includes("18801") && url.includes("/admin/stats")) {
          return new Response(
            JSON.stringify({
              ...baseStats,
              uptime_secs: 100,
              served: 42,
              history: [
                {
                  minute_unix: 1_800,
                  requests: 4,
                  successes: 4,
                  failures: 0,
                  input_tokens: 120,
                  output_tokens: 30,
                  providers: [],
                  accounts: [],
                },
              ],
            }),
          );
        }
        // The second gateway never answers during the assertion window, so the
        // only thing that can clear the first gateway's numbers is the reset.
        if (url.includes("18802") && url.includes("/admin/stats")) {
          return pendingSecondStats;
        }
        if (url.includes("/healthz")) {
          return new Response(JSON.stringify({ status: "ok", version: "1.0", api_schema: 1 }));
        }
        return new Response(JSON.stringify({ ok: true }));
      }),
    );

    const clientA = createGatewayClients("http://127.0.0.1:18801", "keyA");
    const clientB = createGatewayClients("http://127.0.0.1:18802", "keyB");

    const { result, rerender } = renderHook(({ clients }) => useGatewayPolling(clients), {
      initialProps: { clients: clientA },
    });

    await waitFor(() => {
      expect(result.current.stats.served).toBe(42);
      expect(result.current.live.getSnapshot().telemetry).toHaveLength(1);
    });

    act(() => {
      rerender({ clients: clientB });
    });

    // One gateway's traffic must never be shown under another gateway's identity,
    // so the switch itself clears the surface instead of waiting for a response.
    expect(result.current.stats.served).toBe(0);
    expect(result.current.stats.uptime_secs).toBe(0);
    expect(result.current.live.getSnapshot().telemetry).toHaveLength(0);
    expect(result.current.live.getSnapshot().fetchedAt).toBeNull();
    expect(result.current.loadState).toBe("loading");

    releaseSecondStats(new Response(JSON.stringify({ ...baseStats, uptime_secs: 200 })));
  });

  it("clears logs, credentials, logsError, registry status, and models the moment clients change", async () => {
    let releaseSecond: (response: Response) => void = () => undefined;
    const pendingSecond = new Promise<Response>((resolve) => {
      releaseSecond = resolve;
    });

    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url.includes("18801")) {
          if (url.includes("/v0/management/logs")) {
            return new Response("log store offline", { status: 500 });
          }
          if (url.includes("/admin/stats")) {
            return new Response(JSON.stringify(baseStats));
          }
          if (url.includes("/healthz")) {
            return new Response(JSON.stringify({ status: "ok", version: "1.0", api_schema: 1 }));
          }
          return new Response(JSON.stringify({ ok: true }));
        }
        // The second gateway answers nothing during the assertion window, so only
        // the clients-change reset can clear the seeded first-gateway state.
        return pendingSecond;
      }),
    );

    const clientA = createGatewayClients("http://127.0.0.1:18801", "keyA");
    const clientB = createGatewayClients("http://127.0.0.1:18802", "keyB");

    const { result, rerender } = renderHook(({ clients }) => useGatewayPolling(clients), {
      initialProps: { clients: clientA },
    });

    // Seed every non-stats surface the reset must clear: a failed logs fetch
    // raises logsError, then the setters populate the rest.
    await waitFor(() => expect(result.current.logsError).not.toBe(""));
    act(() => {
      result.current.setLogs([{ kind: "proxy", timestamp: 1, message: "old gateway line" }]);
      result.current.setCredentials([{ account: "old-account" } as never]);
      result.current.setModelRegistryStatus({ status: "ok" } as never);
      result.current.setGatewayModels([{ id: "old-model" } as never]);
    });
    expect(result.current.logs).toHaveLength(1);
    expect(result.current.credentials).toHaveLength(1);
    expect(result.current.gatewayModels).toHaveLength(1);
    expect(result.current.modelRegistryStatus).not.toBeNull();

    act(() => {
      rerender({ clients: clientB });
    });

    expect(result.current.logs).toHaveLength(0);
    expect(result.current.credentials).toHaveLength(0);
    expect(result.current.logsError).toBe("");
    expect(result.current.modelRegistryStatus).toBeNull();
    expect(result.current.gatewayModels).toHaveLength(0);

    releaseSecond(new Response(JSON.stringify(baseStats)));
  });

  it("preserves the Tauri window receiver when subscribing to focus changes", async () => {
    type FocusHandler = (event: { payload: boolean }) => void;
    class NativeWindow {
      unlisten = vi.fn();
      listen = vi.fn(async (_event: string, _handler: FocusHandler) => this.unlisten);

      async onFocusChanged(handler: FocusHandler): Promise<() => void> {
        return this.listen("tauri://focus", handler);
      }
    }

    const native = new NativeWindow();
    vi.stubGlobal(
      "fetch",
      vi.fn(() => new Promise<Response>(() => undefined)),
    );
    vi.stubGlobal("__TAURI__", { window: { getCurrentWindow: () => native } });
    const clients = createGatewayClients("http://127.0.0.1:18801", "test-key");

    const { unmount } = renderHook(() => useGatewayPolling(clients));
    await waitFor(() => expect(native.listen).toHaveBeenCalledOnce());
    unmount();
    await waitFor(() => expect(native.unlisten).toHaveBeenCalledOnce());
  });
});

describe("useGatewayPolling stats decoupling", () => {
  it("keeps credentials and logs when the stats snapshot fails", async () => {
    // Regression: the round used to return early when /admin/stats failed, so a
    // slow or oversized snapshot left Accounts and Logs empty even though the
    // gateway answered both endpoints.
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url.includes("/admin/stats")) {
          return new Response("upstream exploded", { status: 500 });
        }
        if (url.includes("/healthz")) {
          return new Response(JSON.stringify({ status: "ok", version: "1.0", api_schema: 1 }));
        }
        if (url.includes("auth-files")) {
          return new Response(
            JSON.stringify({
              files: [
                { name: "acct.json", auth_index: "idx-1", label: "acct", provider: "claude" },
              ],
            }),
          );
        }
        if (url.includes("/v0/management/logs")) {
          return new Response(
            JSON.stringify({
              records: [{ kind: "request", timestamp: 1, provider: "claude" }],
              "request-count": 1,
              "proxy-count": 0,
            }),
          );
        }
        if (url.includes("model-registry")) {
          return new Response(
            JSON.stringify({
              source: "remote_signed",
              "catalog-version": 1,
              generation: 1,
              "generated-at": 0,
              "loaded-at": 0,
              stale: false,
              "last-refresh": {
                outcome: "success",
                "attempted-at": 0,
                "duration-ms": 0,
                "rejection-reason": null,
              },
              "provider-count": 0,
              "model-count": 0,
              "refresh-in-flight": false,
            }),
          );
        }
        if (url.includes("/v1/models")) return new Response(JSON.stringify({ data: [] }));
        return new Response(JSON.stringify({ ok: true }));
      }),
    );

    const clients = createGatewayClients("http://127.0.0.1:18801", "test-key");
    const { result } = renderHook(() => useGatewayPolling(clients));

    // The two surfaces that were blank must populate despite the failed stats.
    await waitFor(() => expect(result.current.credentials).toHaveLength(1));
    await waitFor(() => expect(result.current.logs.length).toBeGreaterThan(0));
    expect(result.current.inventoryState).toBe("ready");
    expect(result.current.logsError).toBe("");
  });

  it("caps the one history backfill and then asks for live counters only", async () => {
    // The history in /admin/stats only backfills the charts when the dedicated
    // history source is unavailable, so the stored chart range must not size the
    // opening request: a month of retention is 21.6MB and 82s to serialize,
    // while a day is 556KB and 5.3s. A 30d selection is therefore capped.
    const statsUrls: string[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url.includes("/admin/stats")) {
          statsUrls.push(url);
          return new Response(
            JSON.stringify({
              uptime_secs: 1,
              accounts: [],
              history: [
                {
                  minute_unix: 1,
                  requests: 1,
                  successes: 1,
                  failures: 0,
                  providers: [],
                  accounts: [],
                },
              ],
            }),
          );
        }
        if (url.includes("/healthz")) {
          return new Response(JSON.stringify({ status: "ok", version: "1.0", api_schema: 1 }));
        }
        if (url.includes("/v1/models")) return new Response(JSON.stringify({ data: [] }));
        return new Response(JSON.stringify({ ok: true }));
      }),
    );

    const clients = createGatewayClients("http://127.0.0.1:18801", "test-key");
    const { result } = renderHook(() => useGatewayPolling(clients, 43_200));

    await waitFor(() => expect(statsUrls.length).toBeGreaterThan(0));
    // 30d is stored, but the backfill is capped at a day.
    expect(statsUrls[0]).toContain("history_minutes=1440");

    await result.current.refreshNow();
    await waitFor(() => expect(statsUrls.length).toBeGreaterThan(1));
    expect(statsUrls.every((url, i) => i === 0 || url.includes("history_minutes=0"))).toBe(true);
  });
});
