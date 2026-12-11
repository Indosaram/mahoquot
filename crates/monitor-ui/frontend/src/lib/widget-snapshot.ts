import { quotaRows } from "@/components/AccountsSurface";
import { providerLabel } from "@/components/ProviderGlyph";
import type { NormalizedAccount } from "./accounts";

export interface WidgetAccount {
  readonly provider: string;
  readonly label: string;
  readonly window: string;
  readonly remainingPercent: number;
  readonly resetSeconds: number | null;
}

export interface WidgetSnapshot {
  readonly version: 1;
  readonly updatedAtMs: number;
  readonly online: boolean;
  readonly accounts: readonly WidgetAccount[];
}

const WIDGET_ACCOUNT_LIMIT = 6;

export const buildWidgetSnapshot = (
  accounts: readonly NormalizedAccount[],
  clineQuotaDisplay: readonly string[],
  online: boolean,
  updatedAtMs: number,
): WidgetSnapshot => {
  const entries: WidgetAccount[] = [];
  for (const account of accounts) {
    if (account.disabled) continue;
    let tightest: { name: string; used: number; reset: number | null } | null = null;
    for (const row of quotaRows(account, clineQuotaDisplay)) {
      if (row.usedPercent === null) continue;
      if (!tightest || row.usedPercent > tightest.used)
        tightest = { name: row.name, used: row.usedPercent, reset: row.resetSeconds };
    }
    if (!tightest) continue;
    entries.push({
      provider: providerLabel(account.provider),
      label: account.label,
      window: tightest.name,
      remainingPercent: Math.max(0, Math.min(100, 100 - tightest.used)),
      resetSeconds: tightest.reset,
    });
  }
  entries.sort((a, b) => a.remainingPercent - b.remainingPercent);
  return {
    version: 1,
    updatedAtMs,
    online,
    accounts: entries.slice(0, WIDGET_ACCOUNT_LIMIT),
  };
};
