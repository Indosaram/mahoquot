import { normalizeToQuotioProviderId } from "./provider-catalog";
import { orderProviders } from "./storage";

export interface LocalPoint {
  readonly x: number;
  readonly y: number;
}

export interface HoverTarget {
  readonly provider: string;
  readonly rect: {
    readonly left: number;
    readonly top: number;
    readonly right: number;
    readonly bottom: number;
  };
}

/**
 * Wheel travel, in logical pixels, that advances the island by one provider.
 * A classic mouse notch is ~3 lines; the native shell normalises lines to 16px
 * so one notch clears this threshold while a trackpad gesture steps smoothly.
 */
export const NOTCH_WHEEL_STEP_PX = 40;

export interface NotchWheelState {
  /** Index of the first provider rendered at the top of the dial column. */
  readonly pageStart: number;
  /** Sub-threshold remainder, so slow trackpad motion still accumulates. */
  readonly carried: number;
}

export interface NotchScrollDelta {
  readonly deltaY: number;
  /** Monotonic stamp: identical deltas must still reach the surface. */
  readonly seq: number;
}

/**
 * The column scrolls provider by provider rather than in fixed pages, so the
 * last providers are reachable without a partly empty trailing page. The start
 * clamps to `total - pageSize` because the column always renders a full page.
 */
export const clampPageStart = (pageStart: number, total: number, pageSize: number): number => {
  if (total <= pageSize) return 0;
  const maxStart = total - pageSize;
  if (!Number.isFinite(pageStart)) return 0;
  return Math.min(Math.max(0, Math.trunc(pageStart)), maxStart);
};

/**
 * One wheel notch moves one provider. macOS delivers dozens of sub-pixel
 * deltas per gesture, so the remainder carries between events instead of each
 * one rounding to zero; a direction flip starts fresh rather than paying off
 * the previous gesture's debt. Excess travel is dropped after a step so a fast
 * flick cannot queue up a burst of later jumps.
 */
export const advanceNotchPage = (
  state: NotchWheelState,
  deltaY: number,
  total: number,
  pageSize: number,
): NotchWheelState => {
  const pageStart = clampPageStart(state.pageStart, total, pageSize);
  if (total <= pageSize || !Number.isFinite(deltaY) || deltaY === 0) {
    return { pageStart, carried: 0 };
  }
  const sameDirection = state.carried === 0 || Math.sign(state.carried) === Math.sign(deltaY);
  const pending = (sameDirection ? state.carried : 0) + deltaY;
  if (Math.abs(pending) < NOTCH_WHEEL_STEP_PX) return { pageStart, carried: pending };
  return { pageStart: clampPageStart(pageStart + Math.sign(pending), total, pageSize), carried: 0 };
};

export const providerAtPoint = (
  point: LocalPoint | null | undefined,
  targets: readonly HoverTarget[],
): string | null => {
  if (!point) return null;
  const hit = targets.find(
    ({ rect }) =>
      point.x >= rect.left &&
      point.x <= rect.right &&
      point.y >= rect.top &&
      point.y <= rect.bottom,
  );
  return hit?.provider ?? null;
};

export interface NotchQuotaRow {
  readonly name: string;
  /** `null` = unmeasured; never render it as 0, which would read as "full". */
  readonly usedPercent: number | null;
  readonly resetSeconds: number | null;
}

export interface NotchLaneStatus {
  /** Normalized account health; drives the dial's reachability dot. */
  readonly health?: string | null;
  readonly cooldownSeconds?: number | null;
  readonly errorStatus?: number | null;
  readonly bankedResets?: number;
}

export interface NotchProviderEntry extends NotchLaneStatus {
  readonly provider: string;
  readonly label?: string;
  /** Unique account id; keeps React keys stable when labels collide. */
  readonly id?: string;
  readonly rows: readonly NotchQuotaRow[];
}

export interface NotchAccountEntry extends NotchLaneStatus {
  readonly label: string;
  /** Unique account id; keeps React keys stable when labels collide. */
  readonly id?: string;
  readonly rows: readonly NotchQuotaRow[];
}

export interface NotchProviderGroup {
  readonly provider: string;
  readonly accountCount: number;
  readonly accounts: readonly NotchAccountEntry[];
  readonly rows: readonly NotchQuotaRow[];
}

interface RowAccumulator {
  name: string;
  /** `null` while no account has reported a number for this row yet. */
  worst: number | null;
  resetSeconds: number | null;
}

/// The pooled icon must advertise the worst-off account: an average would
/// hide that half a pool running at 88% is about to lose capacity. The reset
/// time likewise follows the worst account, not the soonest arbitrary one.
///
/// An unmeasured sample (`null`) carries no usage signal, so it neither wins
/// the pick nor gets coerced to 0 or 100 — it only fails to update the running
/// worst.
const worstAccount = (
  currentWorst: number | null,
  currentReset: number | null,
  accountWorst: number | null,
  accountReset: number | null,
): { worst: number | null; resetSeconds: number | null } => {
  if (accountWorst === null) return { worst: currentWorst, resetSeconds: currentReset };
  if (currentWorst === null) {
    return {
      worst: accountWorst,
      resetSeconds: typeof accountReset === "number" ? accountReset : currentReset,
    };
  }
  if (accountWorst > currentWorst) {
    // The reset follows the worst account even when that account has none: a
    // stale countdown from a less-loaded account would mislabel this row.
    return { worst: accountWorst, resetSeconds: accountReset };
  }
  return { worst: Math.max(currentWorst, accountWorst), resetSeconds: currentReset };
};

export const groupNotchProviders = (
  entries: readonly NotchProviderEntry[],
  savedOrder: readonly string[] = [],
): readonly NotchProviderGroup[] => {
  const order: string[] = [];
  const counts = new Map<string, number>();
  const rowsByProvider = new Map<string, Map<string, RowAccumulator>>();
  const accountsByProvider = new Map<string, NotchAccountEntry[]>();

  for (const entry of entries) {
    const provider = normalizeToQuotioProviderId(entry.provider);
    if (!counts.has(provider)) {
      order.push(provider);
      rowsByProvider.set(provider, new Map());
      accountsByProvider.set(provider, []);
    }
    counts.set(provider, (counts.get(provider) ?? 0) + 1);
    accountsByProvider.get(provider)?.push({
      label: entry.label ?? provider,
      id: entry.id,
      health: entry.health ?? null,
      cooldownSeconds: entry.cooldownSeconds ?? null,
      errorStatus: entry.errorStatus ?? null,
      bankedResets: entry.bankedResets ?? 0,
      rows: entry.rows,
    });

    const accumulators = rowsByProvider.get(provider) as Map<string, RowAccumulator>;
    for (const row of entry.rows) {
      const existing = accumulators.get(row.name);
      if (existing) {
        const winner = worstAccount(
          existing.worst,
          existing.resetSeconds,
          row.usedPercent,
          row.resetSeconds,
        );
        existing.worst = winner.worst;
        existing.resetSeconds = winner.resetSeconds;
      } else {
        accumulators.set(row.name, {
          name: row.name,
          worst: row.usedPercent,
          resetSeconds: row.resetSeconds,
        });
      }
    }
  }

  // The dock must read in the same order as the console's provider tabs. First
  // appearance is the gateway's array order, which says nothing about how the
  // user arranged the tabs, so the same saved-order rule is applied here.
  const displayOrder = orderProviders(order, savedOrder);

  return displayOrder.map((provider) => ({
    provider,
    accountCount: counts.get(provider) ?? 0,
    accounts: accountsByProvider.get(provider) ?? [],
    rows: [...(rowsByProvider.get(provider)?.values() ?? [])].map((accumulator) => ({
      name: accumulator.name,
      usedPercent: accumulator.worst,
      resetSeconds: accumulator.resetSeconds,
    })),
  }));
};
