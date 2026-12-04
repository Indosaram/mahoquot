import { describe, expect, it } from "vitest";

import {
  NOTCH_WHEEL_STEP_PX,
  advanceNotchPage,
  clampPageStart,
  groupNotchProviders,
  providerAtPoint,
} from "../lib/notch";

describe("providerAtPoint", () => {
  const icons = [
    { provider: "codex", rect: { left: 330, top: 24, right: 386, bottom: 80 } },
    { provider: "claude", rect: { left: 330, top: 96, right: 386, bottom: 152 } },
  ];

  it("resolves the icon under the forwarded pointer", () => {
    expect(providerAtPoint({ x: 358, y: 50 }, icons)).toBe("codex");
    expect(providerAtPoint({ x: 358, y: 120 }, icons)).toBe("claude");
  });

  it("reports nothing between icons or with no pointer", () => {
    expect(providerAtPoint({ x: 358, y: 88 }, icons)).toBeNull();
    expect(providerAtPoint(null, icons)).toBeNull();
  });

  it("keeps the provider open while the pointer rests on its tooltip", () => {
    const withTooltip = [
      ...icons,
      { provider: "codex", rect: { left: 30, top: 20, right: 310, bottom: 440 } },
    ];

    expect(providerAtPoint({ x: 170, y: 300 }, withTooltip)).toBe("codex");
  });
});

describe("groupNotchProviders", () => {
  it("collapses every account of a provider into a single icon entry", () => {
    const groups = groupNotchProviders([
      {
        provider: "antigravity",
        rows: [{ name: "Primary window", usedPercent: 10, resetSeconds: 600 }],
      },
      {
        provider: "antigravity",
        rows: [{ name: "Primary window", usedPercent: 30, resetSeconds: 300 }],
      },
      {
        provider: "codex",
        rows: [{ name: "Primary window", usedPercent: 50, resetSeconds: 900 }],
      },
      {
        provider: "antigravity",
        rows: [{ name: "Primary window", usedPercent: 20, resetSeconds: 1200 }],
      },
    ]);

    expect(groups.map((group) => group.provider)).toEqual(["antigravity", "codex"]);
    expect(groups[0]?.accountCount).toBe(3);
    // The pooled row must advertise the worst account, not the average.
    expect(groups[0]?.rows[0]?.usedPercent).toBe(30);
    expect(groups[0]?.rows[0]?.resetSeconds).toBe(300);
    expect(groups[1]?.accountCount).toBe(1);
  });

  it("keeps every account reachable inside its provider group", () => {
    const groups = groupNotchProviders([
      {
        provider: "antigravity",
        label: "one@example.com",
        rows: [{ name: "Primary window", usedPercent: 88, resetSeconds: 300 }],
      },
      {
        provider: "antigravity",
        label: "two@example.com",
        rows: [{ name: "Primary window", usedPercent: 12, resetSeconds: 900 }],
      },
    ]);

    expect(groups).toHaveLength(1);
    expect(groups[0]?.accounts.map((account) => account.label)).toEqual([
      "one@example.com",
      "two@example.com",
    ]);
    expect(groups[0]?.accounts[0]?.rows[0]?.usedPercent).toBe(88);
    expect(groups[0]?.accounts[1]?.rows[0]?.usedPercent).toBe(12);
  });

  it("keeps a provider whose accounts report no quota so its icon still shows", () => {
    const groups = groupNotchProviders([
      { provider: "codex", rows: [] },
      { provider: "codex", rows: [] },
    ]);

    expect(groups).toHaveLength(1);
    expect(groups[0]?.accountCount).toBe(2);
    expect(groups[0]?.rows).toEqual([]);
  });

  it("aggregates each quota window separately and preserves their order", () => {
    const groups = groupNotchProviders([
      {
        provider: "claude",
        rows: [
          { name: "Primary window", usedPercent: 40, resetSeconds: 60 },
          { name: "Weekly window", usedPercent: 10, resetSeconds: null },
        ],
      },
      {
        provider: "claude",
        rows: [
          { name: "Weekly window", usedPercent: 30, resetSeconds: 120 },
          { name: "Primary window", usedPercent: 60, resetSeconds: null },
        ],
      },
    ]);

    expect(groups[0]?.rows.map((row) => row.name)).toEqual(["Primary window", "Weekly window"]);
    expect(groups[0]?.rows[0]?.usedPercent).toBe(60);
    expect(groups[0]?.rows[1]?.usedPercent).toBe(30);
    expect(groups[0]?.rows[1]?.resetSeconds).toBe(120);
  });

  it("coalesces runtime aliases into one provider with every account", () => {
    const grouped = groupNotchProviders([
      { provider: "codex", label: "one", rows: [] },
      { provider: "openai", label: "two", rows: [] },
    ]);

    expect(grouped).toHaveLength(1);
    expect(grouped[0]?.provider).toBe("codex");
    expect(grouped[0]?.accounts.map((account) => account.label)).toEqual(["one", "two"]);
  });

  it("propagates account ids so colliding labels stay distinguishable", () => {
    const grouped = groupNotchProviders([
      { provider: "codex", id: "cred-a", label: "same@example.test", rows: [] },
      { provider: "codex", id: "cred-b", label: "same@example.test", rows: [] },
    ]);

    expect(grouped).toHaveLength(1);
    expect(grouped[0]?.accounts.map((account) => account.id)).toEqual(["cred-a", "cred-b"]);
  });

  it("keeps worst-usage aggregation correct across measured and unmeasured accounts", () => {
    const groups = groupNotchProviders([
      {
        provider: "claude",
        label: "unmeasured",
        rows: [{ name: "Primary window", usedPercent: null, resetSeconds: 600 }],
      },
      {
        provider: "claude",
        label: "worst",
        rows: [{ name: "Primary window", usedPercent: 70, resetSeconds: 300 }],
      },
      {
        provider: "claude",
        label: "lower",
        rows: [{ name: "Primary window", usedPercent: 40, resetSeconds: 900 }],
      },
    ]);

    expect(groups).toHaveLength(1);
    expect(groups[0]?.accountCount).toBe(3);
    expect(groups[0]?.rows[0]?.usedPercent).toBe(70);
    expect(groups[0]?.rows[0]?.resetSeconds).toBe(300);
  });

  it("reads in the console's provider-tab order, not gateway array order", () => {
    const entries = ["zulu", "alpha", "mike"].map((provider) => ({ provider, rows: [] }));

    // No saved order: the console falls back to alphabetical, and so must the dock.
    expect(groupNotchProviders(entries).map((group) => group.provider)).toEqual([
      "alpha",
      "mike",
      "zulu",
    ]);

    // A dragged tab order wins on both surfaces, and unknown providers trail alphabetically.
    expect(
      groupNotchProviders(entries, ["mike", "gone", "zulu"]).map((group) => group.provider),
    ).toEqual(["mike", "zulu", "alpha"]);
  });
});

describe("clampPageStart", () => {
  it("pins the window at zero when every provider fits", () => {
    expect(clampPageStart(3, 4, 6)).toBe(0);
    expect(clampPageStart(-2, 6, 6)).toBe(0);
  });

  it("keeps the last page full instead of trailing empty rows", () => {
    expect(clampPageStart(0, 9, 6)).toBe(0);
    expect(clampPageStart(5, 9, 6)).toBe(3);
    expect(clampPageStart(99, 9, 6)).toBe(3);
  });

  it("normalises a non-numeric offset to the first page", () => {
    expect(clampPageStart(Number.NaN, 9, 6)).toBe(0);
  });
});

describe("advanceNotchPage", () => {
  const start = { pageStart: 0, carried: 0 };

  it("moves one provider per wheel step", () => {
    expect(advanceNotchPage(start, NOTCH_WHEEL_STEP_PX, 9, 6)).toEqual({
      pageStart: 1,
      carried: 0,
    });
    expect(advanceNotchPage(start, -NOTCH_WHEEL_STEP_PX, 9, 6)).toEqual({
      pageStart: 0,
      carried: 0,
    });
  });

  it("accumulates sub-step trackpad motion until it crosses a step", () => {
    const first = advanceNotchPage(start, 24, 9, 6);
    expect(first).toEqual({ pageStart: 0, carried: 24 });
    const second = advanceNotchPage(first, 24, 9, 6);
    expect(second).toEqual({ pageStart: 1, carried: 0 });
  });

  it("drops the remainder after a step so a flick cannot queue jumps", () => {
    expect(advanceNotchPage(start, NOTCH_WHEEL_STEP_PX * 4, 9, 6)).toEqual({
      pageStart: 1,
      carried: 0,
    });
  });

  it("starts fresh when the direction flips mid-gesture", () => {
    const carried = advanceNotchPage(start, 30, 9, 6);
    expect(carried.carried).toBe(30);
    expect(advanceNotchPage(carried, -NOTCH_WHEEL_STEP_PX, 9, 6)).toEqual({
      pageStart: 0,
      carried: 0,
    });
  });

  it("ignores wheel input when every provider fits", () => {
    expect(advanceNotchPage(start, NOTCH_WHEEL_STEP_PX, 6, 6)).toEqual({
      pageStart: 0,
      carried: 0,
    });
    expect(advanceNotchPage(start, 0, 9, 6)).toEqual({ pageStart: 0, carried: 0 });
  });
});
