import { type NormalizedAccount, formatResetTime } from "./accounts";
import type { QuotaWindow } from "./schemas";
import { CLINE_QUOTA_DISPLAY_DEFAULT, clineQuotaSlug } from "./storage";

export type QuotaRow = {
  readonly name: string;
  readonly group: string | null;
  /**
   * `null` = the provider reported no number (unmeasured). Deliberately not
   * `0`: printing "0% used" for an unmeasured window claims the quota is
   * untouched when nobody measured it, which is the ambiguity that makes a
   * card showing one lane confusing next to a summary counting it as unmeasured.
   */
  readonly usedPercent: number | null;
  readonly resetSeconds: number | null;
};

/** Remaining-vs-used conversion; `null` in stays `null` out. */
export const quotaDisplay = (usedPercent: number | null, showRemaining: boolean): number | null => {
  if (usedPercent === null) return null;
  return showRemaining ? Math.max(0, 100 - usedPercent) : usedPercent;
};

export const formatQuotaPercent = (percent: number): string => {
  if (percent > 0 && percent < 0.01) return "<0.01";
  if (percent < 1) return percent.toFixed(2).replace(/0+$/, "").replace(/\.$/, "");
  return Math.round(percent).toString();
};

export const windowLabel = (raw: string): string =>
  raw
    .replace(/\s*limit(\s+remaining)?$/i, "")
    .replace(/\s*remaining$/i, "")
    .trim() || raw;

export const resetSeconds = (
  resetAtUnix?: number | null,
  after?: number | null,
  nowSecs = Math.floor(Date.now() / 1000),
): number | null => {
  if (typeof resetAtUnix === "number") {
    if (resetAtUnix <= nowSecs) return null;
    return resetAtUnix - nowSecs;
  }
  return typeof after === "number" && after > 0 ? after : null;
};

/**
 * Cline CLI OAuth does not report live quota windows; a 100% bucket is inferred
 * only while a 429 daily cap cooldown is active under "Cline Free Limits".
 * Once that explicit deadline lapses, the inferred 100% quota has expired and
 * becomes unknown (not a fabricated 0%).
 * Unknown-deadline reported 100 is preserved unless explicit evidence expires it.
 * Non-Cline providers and other group labels are strictly preserved.
 */
export const isClineInferredQuotaExpired = (
  account: NormalizedAccount,
  groupDisplayName: string | null | undefined,
  resetAtUnix?: number | null,
  resetAfterSeconds?: number | null,
  nowMs = Date.now(),
): boolean => {
  if (account.provider !== "cline") {
    return false;
  }
  if (groupDisplayName !== "Cline Free Limits") {
    return false;
  }

  const nowSecs = Math.floor(nowMs / 1000);
  if (typeof resetAtUnix === "number") {
    return resetAtUnix <= nowSecs;
  }
  if (typeof resetAfterSeconds === "number") {
    if (typeof account.usage?.observed_at_unix === "number") {
      return account.usage.observed_at_unix + resetAfterSeconds <= nowSecs;
    }
    return resetAfterSeconds <= 0;
  }

  return false;
};

/**
 * Format explicit window duration matching Codex / AI quota window conventions.
 * Derived strictly from actual window_minutes or explicit bucket window contract string (e.g. "5h", "300m", "week", "10080m").
 * NEVER falls back to reset_after_seconds (which is a remaining countdown, NOT window duration).
 */
export const formatQuotaDuration = (
  minutes?: number | null,
  windowContract?: string | null,
): string | null => {
  let m: number | null =
    typeof minutes === "number" && Number.isFinite(minutes) && minutes > 0 ? minutes : null;

  if (m === null && typeof windowContract === "string") {
    const trimmed = windowContract.trim().toLowerCase();
    if (trimmed === "5h") return "5h";
    if (trimmed === "weekly" || trimmed === "week" || trimmed === "7d") return "week";
    if (trimmed.endsWith("m")) {
      const parsed = Number.parseInt(trimmed.slice(0, -1), 10);
      if (Number.isFinite(parsed) && parsed > 0) m = parsed;
    } else if (trimmed.endsWith("h")) {
      const parsed = Number.parseInt(trimmed.slice(0, -1), 10);
      if (Number.isFinite(parsed) && parsed > 0) m = parsed * 60;
    } else if (trimmed.endsWith("d")) {
      const parsed = Number.parseInt(trimmed.slice(0, -1), 10);
      if (Number.isFinite(parsed) && parsed > 0) m = parsed * 24 * 60;
    } else if (/^\d+$/.test(trimmed)) {
      const parsed = Number.parseInt(trimmed, 10);
      if (Number.isFinite(parsed) && parsed > 0) m = parsed;
    } else if (trimmed.length > 0) {
      return trimmed;
    }
  }

  if (m === null || m <= 0) return null;

  if (m === 300) return "5h";
  if (m === 10080) return "week";
  if (m % (24 * 60) === 0) {
    const days = m / (24 * 60);
    return days === 7 ? "week" : `${days}d`;
  }
  if (m % 60 === 0) {
    const hours = m / 60;
    return `${hours}h`;
  }
  return `${m}m`;
};

export const isGenericQuotaWindowName = (name?: string | null): boolean => {
  if (!name) return true;
  return /^(primary|secondary)(\s*(window|limit))?$/i.test(name.trim());
};

const alreadyHasDuration = (name: string, duration: string): boolean => {
  const lower = name.toLowerCase();
  if (lower.includes(duration.toLowerCase())) return true;
  if (duration === "5h" && /5\s*h(our)?/i.test(lower)) return true;
  if (duration === "5h" && lower === "session") return true;
  if (duration === "week" && /week/i.test(lower)) return true;
  if (/(\d+)\s*(h|hour|m|min|d|day|week|month)/i.test(lower)) return true;
  return false;
};

export const formatQuotaWindowName = (
  window: QuotaWindow | null | undefined,
  fallbackSlotName: "Primary window" | "Secondary window",
): string => {
  if (!window) return fallbackSlotName;
  const duration = formatQuotaDuration(window.window_minutes);
  const rawName = window.limit_name?.trim();

  // If a meaningful limit name is provided (not generic Primary/Secondary):
  if (rawName && !isGenericQuotaWindowName(rawName)) {
    // If duration is also known and not already contained in rawName, qualify with duration:
    if (duration && !alreadyHasDuration(rawName, duration)) {
      return `${rawName} (${duration})`;
    }
    return rawName;
  }

  // Generic or missing limit_name: label with actual duration if known
  if (duration) {
    return duration;
  }

  return rawName || fallbackSlotName;
};

export const quotaRows = (
  account: NormalizedAccount,
  clineQuotaDisplay: readonly string[] = CLINE_QUOTA_DISPLAY_DEFAULT,
): readonly QuotaRow[] => {
  const usage = account.usage;
  if (!usage) return [];

  const isWindowActive = (w?: QuotaWindow | null): boolean => {
    if (!w) return false;
    return (
      typeof w.used_percent === "number" ||
      (typeof w.window_minutes === "number" && w.window_minutes > 0) ||
      (typeof w.reset_after_seconds === "number" && w.reset_after_seconds > 0) ||
      typeof w.reset_at_unix === "number" ||
      (typeof w.limit_name === "string" && w.limit_name.trim().length > 0)
    );
  };

  const flatRows: QuotaRow[] = [];
  const flatResetSeconds = (window: QuotaWindow | null | undefined): number | null => {
    if (
      account.provider === "codex" &&
      window?.used_percent === 0 &&
      typeof window.window_minutes === "number" &&
      window.reset_after_seconds === window.window_minutes * 60
    )
      return null;
    return resetSeconds(window?.reset_at_unix, window?.reset_after_seconds);
  };
  if (isWindowActive(usage.primary)) {
    const raw = usage.primary?.used_percent;
    flatRows.push({
      name: formatQuotaWindowName(usage.primary, "Primary window"),
      group: null,
      usedPercent: typeof raw === "number" ? raw : null,
      resetSeconds: flatResetSeconds(usage.primary),
    });
  }
  if (isWindowActive(usage.secondary)) {
    const raw = usage.secondary?.used_percent;
    flatRows.push({
      name: formatQuotaWindowName(usage.secondary, "Secondary window"),
      group: null,
      usedPercent: typeof raw === "number" ? raw : null,
      resetSeconds: flatResetSeconds(usage.secondary),
    });
  }

  const groupRows: QuotaRow[] = [];
  for (const group of usage.groups ?? []) {
    for (const [index, bucket] of group.buckets.entries()) {
      // Display selection: the gateway records a daily bucket for every Cline
      // model it serves; only the slugs picked in Settings render. A bucket
      // without an id stays visible rather than vanish by accident.
      if (
        account.provider === "cline" &&
        group.display_name === "Cline Free Limits" &&
        bucket.bucket_id &&
        !clineQuotaDisplay.includes(clineQuotaSlug(bucket.bucket_id))
      ) {
        continue;
      }
      if (
        isClineInferredQuotaExpired(
          account,
          group.display_name,
          bucket.reset_at_unix,
          bucket.reset_after_seconds,
        )
      ) {
        continue;
      }
      const raw = bucket.used_percent;
      const measured = typeof raw === "number";
      const bucketDuration = formatQuotaDuration(bucket.window_minutes, bucket.window);
      const rawBucketName =
        bucket.display_name ||
        bucket.bucket_id ||
        (bucket.window ? `${bucket.window}` : null) ||
        `Quota ${index + 1}`;
      const bucketName = windowLabel(rawBucketName);
      const displayName =
        bucketDuration &&
        !alreadyHasDuration(bucketName, bucketDuration) &&
        !isGenericQuotaWindowName(bucketName)
          ? `${bucketName} (${bucketDuration})`
          : bucketDuration && isGenericQuotaWindowName(bucketName)
            ? bucketDuration
            : bucketName;

      groupRows.push({
        name: displayName,
        group: group.display_name || group.models || null,
        usedPercent: measured ? raw : null,
        resetSeconds: resetSeconds(bucket.reset_at_unix, bucket.reset_after_seconds),
      });
    }
  }

  // Documented aggregate projection suppression:
  // Antigravity, Relay limits (claude-ccapi), and Grok (xAI) synthesize
  // primary/secondary flat windows from their grouped buckets for rotation
  // logic. When those groups are present, suppress the synthetic flat
  // projections so the same window is not rendered twice on one card.
  const hasSyntheticFlatMirror = (usage.groups ?? []).some(
    (g) => g.display_name === "Relay limits" || g.display_name === "Grok",
  );
  if ((account.provider === "antigravity" || hasSyntheticFlatMirror) && groupRows.length > 0) {
    return groupRows;
  }

  // For Codex and all other providers: preserve both basic flat limits and additional
  // group limits regardless of coincident values. Do not dedup across group identities.
  return [...flatRows, ...groupRows];
};

/** The countdowns `quotaRows` renders, for re-rendering only when one changes. */
export const quotaCountdownText = (
  account: NormalizedAccount,
  clineQuotaDisplay?: readonly string[],
): string =>
  quotaRows(account, clineQuotaDisplay)
    .map((row) => formatResetTime(row.resetSeconds))
    .join("|");

export type ClinePoolModelSummary = {
  readonly model: string;
  readonly total: number;
  readonly available: number;
  readonly unmeasured: number;
  readonly exhausted: number;
  readonly remainingSumPercent: number;
  readonly nextResetAtUnix: number | null;
};

// The pooled Cline free models summarized across every account — one row per
// slug the operator chose to display (Settings → Cline daily quota display).
// Buckets match on the bare model name so both vendor-prefixed labels
// ("deepseek/..." from upstream cap errors and "cline-free/..." from live
// requests) fold into one figure. Quota percentages are gateway estimates.
const escapeRegExp = (value: string): string => value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

export const clinePoolQuotaSummary = (
  accounts: readonly NormalizedAccount[],
  nowMs = Date.now(),
  clineQuotaDisplay: readonly string[] = CLINE_QUOTA_DISPLAY_DEFAULT,
): readonly ClinePoolModelSummary[] => {
  const clineAccounts = accounts.filter((account) => account.provider === "cline");
  if (clineAccounts.length === 0) return [];
  const nowSecs = Math.floor(nowMs / 1000);

  return clineQuotaDisplay.map((slug) => {
    const model = `cline-free/${slug}`;
    const pattern = new RegExp(escapeRegExp(slug), "i");
    let available = 0;
    let unmeasured = 0;
    let exhausted = 0;
    let remainingSumPercent = 0;
    let nextResetAtUnix: number | null = null;

    for (const account of clineAccounts) {
      const clineGroup = account.usage?.groups?.find(
        (group) =>
          group.display_name === "Cline Free Limits" ||
          group.display_name?.toLowerCase() === "cline free limits",
      );
      let measured = false;
      let accountRemaining: number | null = null;
      let accountResetAtUnix: number | null = null;

      for (const bucket of clineGroup?.buckets ?? []) {
        const label = bucket.display_name || bucket.bucket_id || bucket.window || "";
        if (!pattern.test(label)) continue;
        if (typeof bucket.used_percent !== "number") continue;
        if (
          isClineInferredQuotaExpired(
            account,
            clineGroup?.display_name,
            bucket.reset_at_unix,
            bucket.reset_after_seconds,
            nowMs,
          )
        ) {
          continue;
        }
        measured = true;
        const remaining = Math.max(0, 100 - bucket.used_percent);
        accountRemaining =
          accountRemaining === null ? remaining : Math.min(accountRemaining, remaining);
        if (bucket.used_percent >= 100) {
          let deadline: number | null = null;
          if (typeof bucket.reset_at_unix === "number" && bucket.reset_at_unix > nowSecs) {
            deadline = bucket.reset_at_unix;
          } else if (
            typeof bucket.reset_after_seconds === "number" &&
            bucket.reset_after_seconds > 0 &&
            typeof account.usage?.observed_at_unix === "number" &&
            account.usage.observed_at_unix + bucket.reset_after_seconds > nowSecs
          ) {
            deadline = account.usage.observed_at_unix + bucket.reset_after_seconds;
          }
          if (deadline !== null) {
            accountResetAtUnix =
              accountResetAtUnix === null ? deadline : Math.min(accountResetAtUnix, deadline);
          }
        }
      }

      if (measured) remainingSumPercent += accountRemaining ?? 100;
      if (account.modelRoutability?.[model] === false) {
        exhausted += 1;
        if (accountResetAtUnix !== null) {
          nextResetAtUnix =
            nextResetAtUnix === null
              ? accountResetAtUnix
              : Math.min(nextResetAtUnix, accountResetAtUnix);
        }
      } else if (account.modelRoutability?.[model] === true) {
        available += 1;
      } else {
        unmeasured += 1;
      }
    }

    return {
      model,
      total: clineAccounts.length,
      available,
      unmeasured,
      exhausted,
      remainingSumPercent,
      nextResetAtUnix,
    };
  });
};
