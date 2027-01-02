import { act, cleanup, render, screen } from "@testing-library/react";
import { Profiler } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import App from "../App";
import * as native from "../lib/native";

const WARMUP_MS = 15_000;
const FAILURE_MS = 3_000;
const HOUR_MS = 3_600_000;

const warmupStatus = (ok: boolean) => ({
  accounts: {
    "codex-1": {
      source: "inherit",
      effective: { enabled: false, model: "m", idle_secs: 3600, min_interval_secs: 300 },
      capability: "supported",
      available_models: ["m"],
      last_attempt_at: 1,
      last_result: {
        id: "codex-1",
        provider: "codex",
        ok,
        status: ok ? 200 : 500,
        latency_ms: 1,
        stream_validated: ok,
      },
    },
  },
});
const failure = (reason: string) => ({ reason, detail: "", config_path: "/c.yaml", at_ms: 1 });

let hidden = false;
let online = false;
let status: unknown;
let authorizations: (string | null)[] = [];
let commits = 0;
let wakeups = 0;
let live = new Set<unknown>();

const setHidden = async (next: boolean) => {
  hidden = next;
  await act(async () => {
    document.dispatchEvent(new Event("visibilitychange"));
  });
};
const advance = async (ms: number) => {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
};
const mount = async () => {
  let view!: ReturnType<typeof render>;
  await act(async () => {
    view = render(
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
  authorizations = [];
  return view;
};

beforeEach(() => {
  hidden = false;
  online = false;
  status = warmupStatus(true);
  commits = 0;
  wakeups = 0;
  live = new Set();
  localStorage.clear();
  sessionStorage.clear();
  localStorage.setItem("mahoquot.base", "http://127.0.0.1:18841");
  window.history.replaceState({}, "", "/?surface=accounts");
  vi.useFakeTimers();
  vi.spyOn(document, "hidden", "get").mockImplementation(() => hidden);
  vi.spyOn(native, "migrateLegacyDesktopSecret").mockResolvedValue({
    value: "",
    remove_legacy: false,
    reconnect: false,
  });
  vi.spyOn(native, "readDesktopSecret").mockResolvedValue(null);
  const setInterval = window.setInterval.bind(window);
  const clearInterval = window.clearInterval.bind(window);
  vi.spyOn(window, "setInterval").mockImplementation(((run: () => void, ms?: number) => {
    if (ms !== WARMUP_MS) return setInterval(run, ms);
    const id = setInterval(() => {
      wakeups += 1;
      run();
    }, ms);
    live.add(id);
    return id;
  }) as typeof window.setInterval);
  vi.spyOn(window, "clearInterval").mockImplementation((id) => {
    live.delete(id);
    clearInterval(id);
  });
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = new URL(String(input), window.location.origin);
      // Unless a test goes online the snapshot never settles, which keeps the
      // main poll out of the commit counts.
      if (url.pathname === "/admin/stats")
        return online
          ? Response.json({ accounts: [], history: [] })
          : new Promise<Response>(() => {});
      if (url.pathname.endsWith("/auth-files")) return Response.json({ files: [] });
      if (url.pathname.endsWith("/warmup/settings"))
        return Response.json({ accounts: {}, providers: {} });
      if (url.pathname.endsWith("/warmup/status")) {
        authorizations.push(new Headers(init?.headers).get("authorization"));
        return Response.json(status);
      }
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

describe("warmup poll gating", () => {
  it("holds no timer while hidden and refreshes once on becoming visible", async () => {
    await mount();
    await setHidden(true);
    expect(live.size).toBe(0);
    await advance(HOUR_MS);
    expect(wakeups).toBe(0);
    expect(authorizations).toHaveLength(0);

    await setHidden(false);
    expect(authorizations).toHaveLength(1);
    expect(live.size).toBe(1);
    await advance(WARMUP_MS - 1);
    expect(authorizations).toHaveLength(1);
    await advance(1);
    expect(authorizations).toHaveLength(2);
  });

  it("arms no timer when mounted hidden", async () => {
    hidden = true;
    await mount();
    expect(live.size).toBe(0);
    await setHidden(false);
    expect(live.size).toBe(1);
  });

  it("polls every 15s while visible and stops on unmount", async () => {
    const view = await mount();
    for (let tick = 1; tick <= 4; tick += 1) {
      await advance(WARMUP_MS);
      expect(authorizations).toHaveLength(tick);
    }
    view.unmount();
    expect(live.size).toBe(0);
  });

  it("commits only when the polled status changes", async () => {
    await mount();
    await advance(WARMUP_MS);
    commits = 0;
    for (let tick = 0; tick < 4; tick += 1) await advance(WARMUP_MS);
    expect(authorizations).toHaveLength(5);
    expect(commits).toBe(0);
    status = warmupStatus(false);
    await advance(WARMUP_MS);
    expect(commits).toBeGreaterThan(0);
  });

  it("skips an identical status right after the main poll committed", async () => {
    online = true;
    await mount();
    await advance(10_000);
    commits = 0;
    await advance(WARMUP_MS - 10_000);
    expect(authorizations).toHaveLength(1);
    expect(commits).toBe(0);
  });

  it("keeps a single timer when the clients change under the mounted surface", async () => {
    let resolveSecret!: (
      secret: Awaited<ReturnType<typeof native.migrateLegacyDesktopSecret>>,
    ) => void;
    vi.mocked(native.migrateLegacyDesktopSecret).mockReturnValue(
      new Promise((resolve) => {
        resolveSecret = resolve;
      }),
    );
    await mount();
    expect(live.size).toBe(1);
    const [before] = live;
    await act(async () => {
      resolveSecret({ value: "fixture-key", remove_legacy: false, reconnect: false });
    });
    expect(live.size).toBe(1);
    expect(live.has(before)).toBe(false);
    authorizations = [];
    await advance(WARMUP_MS);
    expect(authorizations).toEqual(["Bearer fixture-key"]);
  });
});

it("commits a polled gateway failure only when it changes", async () => {
  let reason = "first failure";
  vi.spyOn(native, "getGatewayFailure").mockImplementation(async () => failure(reason));
  await mount();
  await advance(FAILURE_MS);
  expect(screen.getByTestId("gateway-failure-reason")).toHaveTextContent("first failure");
  commits = 0;
  for (let tick = 0; tick < 3; tick += 1) await advance(FAILURE_MS);
  expect(commits).toBe(0);
  reason = "second failure";
  await advance(FAILURE_MS);
  expect(screen.getByTestId("gateway-failure-reason")).toHaveTextContent("second failure");
});
