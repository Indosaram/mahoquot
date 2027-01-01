import { act, cleanup, render, renderHook, screen } from "@testing-library/react";
import { Profiler } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import App from "../App";
import { useGatewayPolling } from "../hooks/useGatewayPolling";
import { countLapsedDeadlines } from "../lib/accounts";
import { createGatewayClients } from "../lib/api";
import * as native from "../lib/native";

const POLL_MS = 10_000;
const START_MS = 1_800_000_000_000;
const START_SECS = START_MS / 1000;

const account = (over: Record<string, unknown> = {}) => ({
  id: "codex-one@x.dev",
  provider: "codex",
  health: "available",
  ok: 1,
  fails: 0,
  usage: {
    observed_at_unix: START_SECS,
    primary: { used_percent: 10, window_minutes: 300, reset_at_unix: START_SECS + 7_200 },
  },
  ...over,
});

let accounts: unknown[] = [];
let files: unknown[] = [];
let inFlight = 0;
let statsStatus = 200;
let credentialsStatus = 200;
let historyStatus = 503;
let polls: (string | null)[] = [];
let commits = 0;

const advance = async (ms: number) => {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
};
const mount = async (surface: string) => {
  window.history.replaceState({}, "", `/?surface=${surface}`);
  await act(async () => {
    render(
      <Profiler
        id="app"
        onRender={() => {
          commits += 1;
        }}
      >
        <App />
      </Profiler>,
    );
  });
  await advance(POLL_MS);
  commits = 0;
};

beforeEach(() => {
  accounts = [account()];
  files = [];
  inFlight = 0;
  statsStatus = 200;
  credentialsStatus = 200;
  historyStatus = 503;
  polls = [];
  commits = 0;
  localStorage.clear();
  sessionStorage.clear();
  localStorage.setItem("mahoquot.base", "http://127.0.0.1:18841");
  vi.useFakeTimers();
  vi.setSystemTime(START_MS);
  vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  vi.spyOn(native, "migrateLegacyDesktopSecret").mockResolvedValue({
    value: "",
    remove_legacy: false,
    reconnect: false,
  });
  vi.spyOn(native, "readDesktopSecret").mockResolvedValue(null);
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = new URL(String(input), window.location.origin);
      if (url.pathname === "/admin/stats") {
        polls.push(new Headers(init?.headers).get("authorization"));
        return Response.json(
          {
            uptime_secs: Math.floor((Date.now() - START_MS) / 1000),
            in_flight: inFlight,
            accounts,
            history: [],
          },
          { status: statsStatus },
        );
      }
      if (url.pathname.endsWith("/auth-files"))
        return Response.json({ files }, { status: credentialsStatus });
      if (url.pathname.endsWith("/history/stats"))
        return Response.json({}, { status: historyStatus });
      // Never settles, which keeps the separate warmup poll out of the counts.
      if (url.pathname.endsWith("/warmup/status")) return new Promise<Response>(() => {});
      if (url.pathname.endsWith("/logs")) return Response.json({ records: [] });
      return Response.json({ ok: true });
    }),
  );
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  window.history.replaceState({}, "", "/");
});

describe("main poll commits", () => {
  it("polls at cadence without committing while nothing displayed changes", async () => {
    accounts = [];
    await mount("accounts");
    polls = [];
    for (let tick = 1; tick <= 30; tick += 1) {
      await advance(POLL_MS);
      expect(polls).toHaveLength(tick);
    }
    expect(commits).toBe(0);
  });

  it("commits changed stats and credentials on the next round", async () => {
    await mount("accounts");
    expect(screen.getByText(/90%/)).toBeInTheDocument();
    accounts = [
      account({
        usage: { primary: { used_percent: 60, window_minutes: 300 } },
      }),
    ];
    files = [{ name: "kiro-two@x.dev.json", type: "kiro" }];
    await advance(POLL_MS);
    expect(screen.getByText(/40%/)).toBeInTheDocument();
    expect(screen.getAllByLabelText(/ 1 account$/)).toHaveLength(2);
  });

  it("commits changed live counters on the overview", async () => {
    await mount("overview");
    inFlight = 7;
    await advance(POLL_MS);
    expect(document.querySelector('[data-kpi="in-flight"] strong')).toHaveTextContent("7");
  });

  it("keeps countdowns moving under an unchanged payload", async () => {
    await mount("accounts");
    expect(screen.getByText("1h 59m")).toBeInTheDocument();
    for (let tick = 0; tick < 6; tick += 1) await advance(POLL_MS);
    expect(screen.getByText("1h 58m")).toBeInTheDocument();
    expect(commits).toBe(1);
  });

  it("drops a cooldown when its deadline lapses under an unchanged payload", async () => {
    accounts = [account({ health: "cooldown", reset_at_unix_ms: START_MS + 25_000 })];
    await mount("accounts");
    expect(screen.getByText("cooldown")).toBeInTheDocument();
    await advance(POLL_MS);
    expect(screen.getByText("cooldown")).toBeInTheDocument();
    await advance(POLL_MS);
    expect(screen.queryByText("cooldown")).not.toBeInTheDocument();
  });

  it("keeps the tray's freshness and countdowns current", async () => {
    await mount("tray");
    expect(screen.getByText("0 seconds ago")).toBeInTheDocument();
    expect(screen.getByText("1h 59m")).toBeInTheDocument();
    for (let tick = 0; tick < 6; tick += 1) await advance(POLL_MS);
    expect(screen.getByText("1h 58m")).toBeInTheDocument();

    statsStatus = 500;
    await advance(POLL_MS);
    expect(screen.getByText("10 seconds ago")).toBeInTheDocument();
    statsStatus = 200;
    await advance(20_000);
    expect(screen.getByText("0 seconds ago")).toBeInTheDocument();
  });
});

describe("main poll state", () => {
  const clients = createGatewayClients("http://127.0.0.1:18841", "key-a");

  it("refreshes fetchedAt and telemetry every round while keeping equal payloads", async () => {
    const { result } = renderHook(() => useGatewayPolling(clients));
    await advance(0);
    const { stats, credentials, logs } = result.current;
    for (let tick = 1; tick <= 3; tick += 1) {
      await advance(POLL_MS);
      expect(result.current.live.getSnapshot().fetchedAt).toBe(START_MS + tick * POLL_MS);
      expect(result.current.live.getSnapshot().telemetry).toHaveLength(tick);
    }
    expect(result.current.stats).toBe(stats);
    expect(result.current.credentials).toBe(credentials);
    expect(result.current.logs).toBe(logs);
  });

  it("renders once per changed payload and not at all for the equal rounds after it", async () => {
    let renders = 0;
    renderHook(() => {
      renders += 1;
      return useGatewayPolling(clients);
    });
    await advance(0);
    await advance(POLL_MS);
    renders = 0;
    inFlight = 3;
    await advance(POLL_MS);
    expect(renders).toBe(1);
    await advance(3 * POLL_MS);
    expect(renders).toBe(1);
  });

  it("surfaces a credential failure, keeps the inventory and recovers on an equal payload", async () => {
    files = [{ name: "codex-one.json", type: "codex" }];
    const { result } = renderHook(() => useGatewayPolling(clients));
    await advance(0);
    credentialsStatus = 500;
    await advance(POLL_MS);
    expect(result.current.inventoryState).toBe("error");
    expect(result.current.credentialsError).not.toBe("");
    expect(result.current.credentials).toHaveLength(1);
    credentialsStatus = 200;
    await advance(POLL_MS);
    expect(result.current.inventoryState).toBe("ready");
    expect(result.current.credentialsError).toBe("");
  });

  it("backs off to 60s on failure, keeps the last fetchedAt and returns to 10s", async () => {
    const { result } = renderHook(() => useGatewayPolling(clients));
    await advance(0);
    statsStatus = 500;
    await advance(POLL_MS);
    expect(result.current.loadState).toBe("starting");
    for (const delay of [20_000, 40_000, 60_000, 60_000]) {
      const before = polls.length;
      await advance(delay - 1);
      expect(polls).toHaveLength(before);
      await advance(1);
      expect(polls).toHaveLength(before + 1);
    }
    expect(result.current.live.getSnapshot().fetchedAt).toBe(START_MS);
    statsStatus = 200;
    await advance(60_000);
    expect(result.current.loadState).toBe("online");
    const before = polls.length;
    await advance(POLL_MS);
    expect(polls).toHaveLength(before + 1);
  });

  it("runs one poll loop after the clients change and reloads an identical inventory", async () => {
    files = [{ name: "codex-one.json", type: "codex" }];
    const { result, rerender, unmount } = renderHook((props) => useGatewayPolling(props.clients), {
      initialProps: { clients },
    });
    await advance(0);
    rerender({ clients: createGatewayClients("http://127.0.0.1:18841", "key-b") });
    await advance(0);
    expect(result.current.credentials).toHaveLength(1);
    expect(result.current.stats.accounts).toHaveLength(1);
    polls = [];
    await advance(3 * POLL_MS);
    expect(polls).toEqual(["Bearer key-b", "Bearer key-b", "Bearer key-b"]);
    unmount();
    expect(vi.getTimerCount()).toBe(0);
  });
});

it("counts every kind of reset deadline once it lapses", () => {
  const stats = [
    {
      reset_at_unix_ms: 5_000,
      usage: {
        observed_at_unix: 1,
        primary: { reset_at_unix: 5 },
        secondary: { reset_after_seconds: 4 },
        groups: [{ buckets: [{ reset_at_unix: 5 }, {}] }],
      },
    },
  ] as unknown as Parameters<typeof countLapsedDeadlines>[0];
  expect(countLapsedDeadlines(stats, 4_999)).toBe(0);
  expect(countLapsedDeadlines(stats, 5_000)).toBe(4);
});
