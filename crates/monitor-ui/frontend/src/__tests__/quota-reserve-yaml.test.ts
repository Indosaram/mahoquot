import {
  DEFAULT_QUOTA_RESERVE_POLICY,
  parseQuotaReserves,
  upsertQuotaReserveEntry,
} from "@/lib/accounts";
import { describe, expect, it } from "vitest";

const BASE_YAML = `port: 18801
claude-quota-reserves:
  alex@mahobrowser.com:
    reserve-five-hour-percent: 25
    reserve-weekly-percent: 20
    weekly-drain-lead-hours: 24
    final-full-drain-lead-hours: 2
routing:
  strategy: fill-first
`;

describe("quota reserve yaml round trip", () => {
  it("suspending keeps the entry and its custom percentages", () => {
    const parsed = parseQuotaReserves(BASE_YAML);
    const existing = parsed["alex@mahobrowser.com"];
    expect(existing).toBeDefined();
    const suspended = upsertQuotaReserveEntry(BASE_YAML, "alex@mahobrowser.com", {
      ...existing,
      suspendedUntil: 1_900_000_000,
    });
    const reparsed = parseQuotaReserves(suspended);
    const entry = reparsed["alex@mahobrowser.com"];
    expect(entry).toBeDefined();
    expect(entry.reserveFiveHourPercent).toBe(25);
    expect(entry.reserveWeeklyPercent).toBe(20);
    expect(entry.weeklyDrainLeadHours).toBe(24);
    expect(entry.finalFullDrainLeadHours).toBe(2);
    expect(entry.suspendedUntil).toBe(1_900_000_000);
    expect(suspended).toContain("claude-quota-reserves:");
    expect(suspended).toContain("alex@mahobrowser.com:");
    expect(suspended).toContain("suspended-until: 1900000000");
    expect(suspended).toContain("strategy: fill-first");
  });

  it("re-arming clears the deadline but keeps custom percentages", () => {
    const suspended = upsertQuotaReserveEntry(BASE_YAML, "alex@mahobrowser.com", {
      ...parseQuotaReserves(BASE_YAML)["alex@mahobrowser.com"],
      suspendedUntil: 1_900_000_000,
    });
    const reArmed = upsertQuotaReserveEntry(suspended, "alex@mahobrowser.com", {
      ...parseQuotaReserves(suspended)["alex@mahobrowser.com"],
      suspendedUntil: null,
    });
    const entry = parseQuotaReserves(reArmed)["alex@mahobrowser.com"];
    expect(entry.suspendedUntil).toBeNull();
    expect(entry.reserveFiveHourPercent).toBe(25);
    expect(entry.reserveWeeklyPercent).toBe(20);
    expect(reArmed).not.toContain("suspended-until");
  });

  it("enabling a new account uses the default policy", () => {
    const added = upsertQuotaReserveEntry(
      BASE_YAML,
      "jamie@noveling.dev",
      DEFAULT_QUOTA_RESERVE_POLICY,
    );
    const entry = parseQuotaReserves(added)["jamie@noveling.dev"];
    expect(entry).toEqual(DEFAULT_QUOTA_RESERVE_POLICY);
    expect(parseQuotaReserves(added)["alex@mahobrowser.com"].reserveWeeklyPercent).toBe(20);
  });

  it("parses a policy without a suspension as null", () => {
    const entry = parseQuotaReserves(BASE_YAML)["alex@mahobrowser.com"];
    expect(entry.suspendedUntil).toBeNull();
  });
});
