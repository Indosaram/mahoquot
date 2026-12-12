import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { DurableLogs, type DurableLogsProps } from "../components/DurableLogs";
import type { HistoryEventsResponse } from "../lib/schemas";

const totals = {
  requests: 2,
  "successful-requests": 1,
  "failed-requests": 1,
  "input-tokens": 120,
  "output-tokens": 30,
  "cached-input-tokens": 0,
  "cache-write-tokens": 0,
  "reasoning-tokens": 0,
  "total-tokens": 150,
  "estimated-cost-usd": 0.42,
};

const durableEvents = [
  {
    "event-id": "req-success",
    "occurred-at-ms": 1_788_192_000_000,
    account: "account-a",
    provider: "codex",
    model: "gpt-5.6-sol",
    "key-label": "key-prod",
    status: 200,
    succeeded: true,
    "input-tokens": 90,
    "output-tokens": 30,
    "cached-input-tokens": 0,
    "cache-write-tokens": 0,
    "reasoning-tokens": 0,
    "total-tokens": 120,
    "latency-ms": 87,
    "estimated-cost-usd": 0.3,
    "price-version": "2026-09",
  },
  {
    "event-id": "req-failed",
    "occurred-at-ms": 1_788_192_060_000,
    account: "account-b",
    provider: "anthropic",
    model: "claude-sonnet-4-5",
    "key-label": "key-batch",
    status: 429,
    succeeded: false,
    "input-tokens": 40,
    "output-tokens": 10,
    "cached-input-tokens": 0,
    "cache-write-tokens": 0,
    "reasoning-tokens": 0,
    "total-tokens": 50,
    "latency-ms": 140,
    "estimated-cost-usd": 0.12,
    "price-version": "2026-09",
  },
] as const;

const requestRecords = [
  {
    kind: "request",
    timestamp: 1_788_192_000,
    account: "account-a",
    provider: "codex",
    model: "gpt-5.6-sol",
    "key-label": "key-prod",
    status: 200,
    success: true,
    tokens: 100,
    "latency-ms": 87,
    method: "POST",
    path: "/v1/responses",
    "request-id": "req-success",
  },
  {
    kind: "request",
    timestamp: 1_788_192_060,
    account: "account-b",
    provider: "anthropic",
    model: "claude-sonnet-4-5",
    "key-label": "key-batch",
    status: 429,
    success: false,
    tokens: 50,
    "latency-ms": 140,
    method: "POST",
    path: "/v1/messages",
    "request-id": "req-failed",
    error: "rate limited",
  },
] as const;

const renderLogs = (overrides: Partial<DurableLogsProps> = {}) => {
  const loadHistory = vi.fn(async () => ({
    events: durableEvents as never,
    "next-cursor": 2,
    totals,
  }));
  const loadHistoryDetail = vi.fn(async () => ({
    ...durableEvents[1],
    "estimated-cost-usd": 0.12,
    "price-version": "2026-09",
  }));
  render(
    <DurableLogs
      records={requestRecords as never}
      loadHistory={loadHistory}
      loadHistoryDetail={loadHistoryDetail}
      {...overrides}
    />,
  );
  return { loadHistory, loadHistoryDetail };
};

describe("Durable logs surface", () => {
  it("pages durable history through the provider filter and cursor", async () => {
    const { loadHistory } = renderLogs();

    await waitFor(() => expect(loadHistory).toHaveBeenCalledWith({ limit: 50 }));
    expect(await screen.findByText("req-success")).toBeInTheDocument();

    fireEvent.change(screen.getByLabelText("Log provider filter"), {
      target: { value: "codex" },
    });
    await waitFor(() =>
      expect(loadHistory).toHaveBeenLastCalledWith({ providers: ["codex"], limit: 50 }),
    );

    const next = await screen.findByRole("button", { name: /next history page/i });
    expect(next).toBeEnabled();
    fireEvent.click(next);
    await waitFor(() =>
      expect(loadHistory).toHaveBeenLastCalledWith({
        providers: ["codex"],
        limit: 50,
        cursor: 2,
      }),
    );

    const summary = screen.getByRole("region", { name: /request totals/i });
    expect(within(summary).getByText("Total")).toBeInTheDocument();
    expect(within(summary).getByText("150")).toBeInTheDocument();
  });

  it("marks only the requests that left with the priority tier", async () => {
    const loadHistory = vi.fn(async () => ({
      events: [
        {
          "event-id": "req-fast",
          "occurred-at-ms": 1_788_192_000_000,
          account: "account-a",
          provider: "codex",
          model: "gpt-5.6-sol",
          "key-label": "k",
          status: 200,
          succeeded: true,
          fast: true,
          "input-tokens": 1,
          "output-tokens": 1,
          "cached-input-tokens": 0,
          "cache-write-tokens": 0,
          "reasoning-tokens": 0,
          "total-tokens": 2,
          "latency-ms": 5,
          "estimated-cost-usd": 0.1,
          "price-version": "2026-09",
        },
        {
          "event-id": "req-plain",
          "occurred-at-ms": 1_788_192_001_000,
          account: "account-a",
          provider: "codex",
          model: "gpt-5.6-sol",
          "key-label": "k",
          status: 200,
          succeeded: true,
          "input-tokens": 1,
          "output-tokens": 1,
          "cached-input-tokens": 0,
          "cache-write-tokens": 0,
          "reasoning-tokens": 0,
          "total-tokens": 2,
          "latency-ms": 5,
          "estimated-cost-usd": 0.1,
          "price-version": "2026-09",
        },
      ] as never,
      "next-cursor": null,
      totals,
    }));

    render(<DurableLogs records={[]} loadHistory={loadHistory} />);
    await act(async () => {});

    const markers = await screen.findAllByTestId("fast-marker");
    expect(markers).toHaveLength(1);
    const row = markers[0].closest("tr");
    expect(row).not.toBeNull();
    expect(within(row as HTMLElement).getByText("gpt-5.6-sol")).toBeInTheDocument();
  });

  it("keeps a provider-filtered page when a slower background request resolves late", async () => {
    let releaseStale = () => {};
    const stalePending = new Promise<void>((resolve) => {
      releaseStale = resolve;
    });
    const loadHistory = vi.fn(async (query: { providers?: string[] }) => {
      if (query.providers?.[0] === "anthropic") {
        return {
          events: [
            {
              "event-id": "FRESH-ANTHROPIC",
              "occurred-at-ms": 1_788_192_000_000,
              account: "acct",
              provider: "anthropic",
              model: "claude",
              "key-label": "k",
              status: 200,
              succeeded: true,
              "input-tokens": 1,
              "output-tokens": 1,
              "cached-input-tokens": 0,
              "cache-write-tokens": 0,
              "reasoning-tokens": 0,
              "total-tokens": 2,
              "latency-ms": 5,
              "estimated-cost-usd": 0.1,
              "price-version": "2026-09",
            },
          ] as never,
          "next-cursor": null,
          totals,
        };
      }
      if (loadHistory.mock.calls.length > 1) {
        await stalePending;
        return {
          events: [
            {
              "event-id": "STALE-ALL",
              "occurred-at-ms": 1_788_192_000_000,
              account: "acct",
              provider: "codex",
              model: "gpt",
              "key-label": "k",
              status: 200,
              succeeded: true,
              "input-tokens": 1,
              "output-tokens": 1,
              "cached-input-tokens": 0,
              "cache-write-tokens": 0,
              "reasoning-tokens": 0,
              "total-tokens": 2,
              "latency-ms": 5,
              "estimated-cost-usd": 0.1,
              "price-version": "2026-09",
            },
          ] as never,
          "next-cursor": 9,
          totals,
        };
      }
      return { events: durableEvents as never, "next-cursor": 2, totals };
    });
    const { rerender } = render(
      <DurableLogs
        records={requestRecords as never}
        loadHistory={loadHistory as never}
        liveTick={0}
      />,
    );
    expect(await screen.findByText("req-success")).toBeInTheDocument();

    rerender(
      <DurableLogs
        records={requestRecords as never}
        loadHistory={loadHistory as never}
        liveTick={1}
      />,
    );
    await waitFor(() => expect(loadHistory).toHaveBeenCalledTimes(2));

    fireEvent.change(screen.getByLabelText("Log provider filter"), {
      target: { value: "anthropic" },
    });
    expect(await screen.findByText("FRESH-ANTHROPIC")).toBeInTheDocument();

    await act(async () => {
      releaseStale();
      await stalePending;
    });

    expect(screen.queryByText("STALE-ALL")).not.toBeInTheDocument();
    expect(screen.getByText("FRESH-ANTHROPIC")).toBeInTheDocument();
  });

  it("opens the request detail view without cost or eyebrow decoration", async () => {
    const { loadHistoryDetail } = renderLogs();

    fireEvent.click(await screen.findByRole("button", { name: /view req-failed details/i }));

    const detail = await screen.findByRole("region", { name: /request detail/i });
    expect(loadHistoryDetail).toHaveBeenCalledWith("req-failed");
    expect(within(detail).getByText("req-failed")).toBeInTheDocument();
    expect(within(detail).getByText("account-b")).toBeInTheDocument();
    expect(within(detail).getByText("claude-sonnet-4-5")).toBeInTheDocument();
    expect(screen.queryByText(/REQUEST LEDGER/i)).not.toBeInTheDocument();
  });

  it("falls back to the in-memory tail with a client-side provider filter", () => {
    renderLogs({ loadHistory: undefined });

    expect(screen.getByText("req-success")).toBeInTheDocument();
    fireEvent.change(screen.getByLabelText("Log provider filter"), {
      target: { value: "anthropic" },
    });
    expect(screen.queryByText("req-success")).not.toBeInTheDocument();
    expect(screen.getByText("req-failed")).toBeInTheDocument();
  });

  it("keeps memory-tail operational events visible when file logging is off", () => {
    renderLogs({
      loadHistory: undefined,
      fromMemoryTail: true,
      records: [
        ...requestRecords,
        {
          kind: "proxy",
          timestamp: 1_788_192_120,
          event: "upstream_failover",
          provider: "codex",
          message: "account-a failed over to account-b",
        },
      ] as never,
    });

    expect(screen.getByText(/memory tail/i)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("tab", { name: /proxy logs/i }));
    expect(screen.getByText("upstream_failover")).toBeInTheDocument();
    expect(screen.getByText("account-a failed over to account-b")).toBeInTheDocument();
  });

  it("keeps showing the in-memory tail when durable history fails to load", async () => {
    const loadHistory = vi.fn(async () => {
      throw new Error("history disabled");
    });
    const { rerender } = render(
      <DurableLogs records={[]} loadHistory={loadHistory as never} liveTick={0} />,
    );

    await screen.findByText("Request history unavailable");
    // The tail arrives after history already failed: it must still reach the table.
    rerender(
      <DurableLogs
        records={requestRecords as never}
        loadHistory={loadHistory as never}
        liveTick={0}
      />,
    );
    expect(await screen.findByText("req-success")).toBeInTheDocument();
    expect(screen.getByText("req-failed")).toBeInTheDocument();
  });

  it("clears the stale history-error banner after a later successful refresh", async () => {
    let failing = true;
    const loadHistory = vi.fn(async () => {
      if (failing) throw new Error("gateway down");
      return { events: durableEvents as never, "next-cursor": 2, totals };
    });
    const { rerender } = render(
      <DurableLogs records={requestRecords as never} loadHistory={loadHistory} liveTick={0} />,
    );

    await screen.findByText("Request history unavailable");

    failing = false;
    rerender(
      <DurableLogs records={requestRecords as never} loadHistory={loadHistory} liveTick={1} />,
    );

    await waitFor(() =>
      expect(screen.queryByText("Request history unavailable")).not.toBeInTheDocument(),
    );
    expect(await screen.findByText("req-success")).toBeInTheDocument();
  });

  it("surfaces the logs fetch error instead of a false empty state", () => {
    renderLogs({ logsError: "log stream unavailable" });

    fireEvent.click(screen.getByRole("tab", { name: /proxy logs/i }));

    expect(screen.getByText("Proxy logs unavailable")).toBeInTheDocument();
    expect(screen.getByText("log stream unavailable")).toBeInTheDocument();
    expect(screen.queryByText("No proxy events.")).not.toBeInTheDocument();
  });

  it("ignores a slower earlier detail response after a newer one is opened", async () => {
    const resolvers: ((value: never) => void)[] = [];
    const loadHistory = vi.fn(async () => ({
      events: durableEvents as never,
      "next-cursor": 2,
      totals,
    }));
    const loadHistoryDetail = vi.fn(
      () =>
        new Promise<never>((resolve) => {
          resolvers.push(resolve);
        }),
    );
    render(
      <DurableLogs
        records={requestRecords as never}
        loadHistory={loadHistory}
        loadHistoryDetail={loadHistoryDetail}
      />,
    );

    const failedRow = await screen.findByRole("button", { name: /view req-failed details/i });
    const successRow = await screen.findByRole("button", { name: /view req-success details/i });

    fireEvent.click(failedRow); // older request (seq 1)
    fireEvent.click(successRow); // newer request (seq 2)
    expect(resolvers).toHaveLength(2);

    // The newer request answers first and must own the selection.
    await act(async () => {
      resolvers[1]({ ...durableEvents[0] } as never);
    });
    const detail = await screen.findByRole("region", { name: /request detail/i });
    expect(within(detail).getByText("account-a")).toBeInTheDocument();

    // The slower earlier response must not overwrite the newer selection.
    await act(async () => {
      resolvers[0]({ ...durableEvents[1] } as never);
    });
    const settled = screen.getByRole("region", { name: /request detail/i });
    expect(within(settled).getByText("account-a")).toBeInTheDocument();
    expect(within(settled).queryByText("account-b")).not.toBeInTheDocument();
  });

  it("keeps proxy rows mounted when a new line arrives via stable keys", () => {
    const older = [
      {
        kind: "proxy",
        timestamp: 1_788_192_100,
        event: "boot",
        message: "gateway booted",
        "request-id": "rid-1",
      },
      {
        kind: "proxy",
        timestamp: 1_788_192_200,
        event: "failover",
        message: "account-a failed over",
      },
    ];
    const { rerender } = render(<DurableLogs records={older as never} />);
    fireEvent.click(screen.getByRole("tab", { name: /proxy logs/i }));

    const idRow = screen.getByText("gateway booted").closest("article");
    const fallbackRow = screen.getByText("account-a failed over").closest("article");

    rerender(
      <DurableLogs
        records={
          [
            ...older,
            { kind: "proxy", timestamp: 1_788_192_300, event: "boot", message: "newest line" },
          ] as never
        }
      />,
    );

    expect(screen.getByText("newest line")).toBeInTheDocument();
    expect(screen.getByText("gateway booted").closest("article")).toBe(idRow);
    expect(screen.getByText("account-a failed over").closest("article")).toBe(fallbackRow);
  });
});

describe("DurableLogs stale response ordering", () => {
  it("R08 does not let an older filter completion clear the newer filter pending state", async () => {
    let releaseOld!: () => void;
    let releaseNew!: () => void;
    const oldGate = new Promise<void>((resolve) => {
      releaseOld = resolve;
    });
    const newGate = new Promise<void>((resolve) => {
      releaseNew = resolve;
    });
    const initial = { events: [...durableEvents], "next-cursor": 2, totals };
    const loadHistory = vi
      .fn<NonNullable<DurableLogsProps["loadHistory"]>>()
      .mockResolvedValueOnce(initial)
      .mockImplementationOnce(async () => {
        await oldGate;
        return initial;
      })
      .mockImplementationOnce(async () => {
        await newGate;
        return { ...initial, events: [durableEvents[1]] };
      });
    render(<DurableLogs records={[]} loadHistory={loadHistory} />);
    await act(async () => {});
    fireEvent.change(screen.getByLabelText("Log provider filter"), { target: { value: "codex" } });
    fireEvent.change(screen.getByLabelText("Log provider filter"), {
      target: { value: "anthropic" },
    });
    await act(async () => {
      releaseOld();
      await oldGate;
    });
    expect(screen.getByRole("button", { name: "Next history page" })).toBeDisabled();
    await act(async () => {
      releaseNew();
      await newGate;
    });
    expect(screen.getByRole("button", { name: "Next history page" })).toBeEnabled();
    expect(screen.queryByText("req-success")).not.toBeInTheDocument();
    expect(screen.getByText("req-failed")).toBeInTheDocument();
  });

  for (const action of ["page", "filter"] as const) {
    for (const first of ["background", "action"] as const) {
      it(`R08 preserves ${action} results and pending ownership when ${first} completes first`, async () => {
        const deferred = () => {
          let resolve!: (value: HistoryEventsResponse) => void;
          const promise = new Promise<Parameters<typeof resolve>[0]>((done) => {
            resolve = done;
          });
          return { promise, resolve };
        };
        const user = deferred();
        const background = deferred();
        const initial = { events: [...durableEvents], "next-cursor": 2, totals };
        const loadHistory = vi
          .fn<NonNullable<DurableLogsProps["loadHistory"]>>()
          .mockResolvedValueOnce(initial)
          .mockImplementationOnce(() => background.promise)
          .mockImplementationOnce(() => user.promise);
        const view = render(<DurableLogs records={[]} loadHistory={loadHistory} />);
        await act(async () => {});
        view.rerender(<DurableLogs records={[]} loadHistory={loadHistory} liveTick={1} />);
        if (action === "page")
          fireEvent.click(screen.getByRole("button", { name: "Next history page" }));
        else
          fireEvent.change(screen.getByLabelText("Log provider filter"), {
            target: { value: "anthropic" },
          });
        expect(loadHistory).toHaveBeenCalledTimes(3);
        expect(loadHistory.mock.calls[2][0]).toEqual(
          action === "page"
            ? { providers: undefined, limit: 50, cursor: 2 }
            : { providers: ["anthropic"], limit: 50 },
        );
        const result = {
          ...initial,
          events: [{ ...durableEvents[1], "event-id": "explicit-result" }],
        };
        const finish = async (which: "background" | "action") => {
          await act(async () => {
            const gate = which === "action" ? user : background;
            gate.resolve(which === "action" ? result : initial);
            await gate.promise;
          });
        };
        await finish(first);
        expect(screen.getByRole("button", { name: "Next history page" })).toHaveProperty(
          "disabled",
          first === "background",
        );
        await finish(first === "background" ? "action" : "background");
        expect(screen.getByText("explicit-result")).toBeInTheDocument();
        expect(screen.queryByText("req-success")).not.toBeInTheDocument();
        expect(screen.getByRole("button", { name: "Next history page" })).toBeEnabled();
        if (action === "page")
          expect(screen.getByRole("button", { name: "Previous history page" })).toBeEnabled();
      });
    }
  }

  for (const action of ["page", "filter"] as const) {
    it(`skips wasted background loadHistory call when liveTick arrives during a pending ${action} action`, async () => {
      let resolveUser!: (value: HistoryEventsResponse) => void;
      const userPromise = new Promise<HistoryEventsResponse>((resolve) => {
        resolveUser = resolve;
      });
      const initial = { events: [...durableEvents], "next-cursor": 2, totals };
      const loadHistory = vi
        .fn<NonNullable<DurableLogsProps["loadHistory"]>>()
        .mockResolvedValueOnce(initial)
        .mockImplementationOnce(() => userPromise);
      const view = render(<DurableLogs records={[]} loadHistory={loadHistory} />);
      await act(async () => {});
      if (action === "page")
        fireEvent.click(screen.getByRole("button", { name: "Next history page" }));
      else
        fireEvent.change(screen.getByLabelText("Log provider filter"), {
          target: { value: "anthropic" },
        });
      expect(loadHistory).toHaveBeenCalledTimes(2);

      view.rerender(<DurableLogs records={[]} loadHistory={loadHistory} liveTick={1} />);
      expect(loadHistory).toHaveBeenCalledTimes(2);

      const result = {
        ...initial,
        events: [{ ...durableEvents[1], "event-id": "explicit-result" }],
      };
      await act(async () => {
        resolveUser(result);
        await userPromise;
      });
      expect(screen.getByText("explicit-result")).toBeInTheDocument();
      expect(screen.getByRole("button", { name: "Next history page" })).toBeEnabled();
    });
  }

  it("does not let a slow earlier request overwrite a newer one", async () => {
    // The initial load and the liveTick refresh both call loadHistory. Without a
    // sequencing guard the slower FIRST response lands last and overwrites the
    // newer page, showing operators stale rows that never self-correct.
    const staleEvent = {
      ...durableEvents[0],
      "event-id": "stale-row",
      model: "STALE-MODEL",
    };
    const freshEvent = {
      ...durableEvents[0],
      "event-id": "fresh-row",
      model: "FRESH-MODEL",
    };

    let releaseFirst: (() => void) | undefined;
    const firstGate = new Promise<void>((resolve) => {
      releaseFirst = resolve;
    });

    let call = 0;
    const loadHistory = vi.fn(async () => {
      call += 1;
      if (call === 1) {
        await firstGate;
        return { events: [staleEvent] as never, "next-cursor": null, totals };
      }
      return { events: [freshEvent] as never, "next-cursor": null, totals };
    });

    const view = render(
      <DurableLogs records={[] as never} loadHistory={loadHistory} loadHistoryDetail={vi.fn()} />,
    );

    // The newer refresh resolves first.
    view.rerender(
      <DurableLogs
        records={[] as never}
        loadHistory={loadHistory}
        loadHistoryDetail={vi.fn()}
        liveTick={1}
      />,
    );
    await waitFor(() => expect(screen.getByText("FRESH-MODEL")).toBeTruthy());

    // Now the original, older request finally resolves.
    await act(async () => {
      releaseFirst?.();
      await firstGate;
    });

    await waitFor(() => {
      expect(
        screen.queryByText("STALE-MODEL"),
        "a slower earlier response overwrote the newer page",
      ).toBeNull();
    });
    expect(screen.getByText("FRESH-MODEL")).toBeTruthy();
  });

  it("publishes initial history completion when a newer liveTick is still in flight", async () => {
    const initialEvent = {
      ...durableEvents[0],
      "event-id": "initial-row",
      model: "INITIAL-MODEL",
    };
    const tickEvent = {
      ...durableEvents[0],
      "event-id": "tick-row",
      model: "TICK-MODEL",
    };

    let releaseFirst: (() => void) | undefined;
    const firstGate = new Promise<void>((resolve) => {
      releaseFirst = resolve;
    });
    let releaseSecond: (() => void) | undefined;
    const secondGate = new Promise<void>((resolve) => {
      releaseSecond = resolve;
    });

    let call = 0;
    const loadHistory = vi.fn(async () => {
      call += 1;
      if (call === 1) {
        await firstGate;
        return { events: [initialEvent] as never, "next-cursor": null, totals };
      }
      await secondGate;
      return { events: [tickEvent] as never, "next-cursor": null, totals };
    });

    const view = render(
      <DurableLogs records={[] as never} loadHistory={loadHistory} loadHistoryDetail={vi.fn()} />,
    );

    // A live stream tick arrives while the initial load is still in flight.
    view.rerender(
      <DurableLogs
        records={[] as never}
        loadHistory={loadHistory}
        loadHistoryDetail={vi.fn()}
        liveTick={1}
      />,
    );

    // The initial request completes first (normal FIFO order) and must publish.
    await act(async () => {
      releaseFirst?.();
      await firstGate;
    });
    expect(screen.getByText("INITIAL-MODEL")).toBeTruthy();

    // When the later tick request completes, it updates the table to the newer snapshot.
    await act(async () => {
      releaseSecond?.();
      await secondGate;
    });
    expect(screen.getByText("TICK-MODEL")).toBeTruthy();
  });
});
