import { normalizeToQuotioProviderId } from "./provider-catalog";
import {
  type AccountStats,
  type AuthFileItem,
  type ClaudeAccountSafety,
  type LastError,
  type ResetCredit,
  type Usage,
  devinCredentialFileName,
} from "./schemas";

/** One banked reset credit, with the dates and grant name the gateway resolved. */
export interface ResetCreditView {
  readonly id?: string | null;
  readonly grantedAtUnix: number | null;
  readonly expiresAtUnix: number | null;
  readonly label: string | null;
}

export type AccountHealth =
  | "healthy"
  | "cooldown"
  | "error"
  | "auth_required"
  | "not_loaded"
  | "disabled";
export type QuotaCapability = "supported" | "unsupported";

export interface NormalizedAccount {
  readonly id: string; // Unique key for lists
  readonly runtimeId: string | null;
  readonly credentialName: string | null;
  readonly disabled: boolean;
  readonly authIndex: string | null;
  readonly provider: string;
  readonly authKind?: AccountStats["auth_kind"];
  readonly plan: string | null;
  readonly email: string;
  readonly label: string;
  readonly health: AccountHealth;
  readonly healthRaw: string;
  readonly cooldownUntilUnixMs: number | null;
  readonly cooldownRemainingSecs: number | null;
  readonly ok: number;
  readonly fails: number;
  readonly inputTokens: number;
  readonly outputTokens: number;
  readonly totalTokens: number;
  readonly failureRate: number;
  readonly p50Ms: number | null;
  readonly lastError: LastError | null;
  readonly usage: Usage | null;
  readonly modelRoutability?: Readonly<Record<string, boolean>> | undefined;
  readonly quotaCapability: QuotaCapability;
  readonly isCredentialOnly: boolean;
  readonly canReset: boolean;
  readonly resetCreditsAvailable: number;
  /**
   * Whether this account's provider reports banked resets at all, which is
   * not the same as having one to spend. Derived from the presence of the
   * count rather than from the provider id, so a provider that gains reset
   * support needs no change here.
   */
  readonly supportsReset: boolean;
  readonly resetCredits: readonly ResetCreditView[];
  /** Live quota-reserve status from the gateway's Claude safety block. */
  readonly quotaReserve?: ClaudeAccountSafety["quota_reserve"];
  readonly identitySlug?: string | null;
  readonly models?: readonly string[] | undefined;
  readonly credentialMeta?:
    | {
        readonly size: number;
        readonly path: string;
        readonly modtime?: number | undefined;
        readonly projectId?: string | undefined;
      }
    | undefined;
}

const KNOWN_PROVIDER_PREFIXES = [
  "generic-cline-oauth-",
  "cline-",
  "antigravity-",
  "claude-",
  "codex-",
  "kiro-",
  "cursor-",
  "generic-",
];

export const extractEmail = (idOrEmail: string): string => {
  let clean = idOrEmail.trim();
  for (const p of KNOWN_PROVIDER_PREFIXES) {
    if (clean.toLowerCase().startsWith(p)) {
      clean = clean.slice(p.length);
      break;
    }
  }
  let atIndex = clean.lastIndexOf("@");
  if (atIndex < 0) {
    const match = clean.match(/^([a-zA-Z0-9._%+-]+)_([a-zA-Z0-9.-]+\.[a-zA-Z]{2,})(?:-.*)?$/);
    if (match?.[1] && match[2]) {
      clean = `${match[1]}@${match[2]}`;
      atIndex = clean.lastIndexOf("@");
    }
  }
  if (atIndex > 0) {
    let prefix = clean.slice(0, atIndex);
    let domain = clean.slice(atIndex + 1);
    domain = domain
      .replace(/-(?:plus|prolite|pro|team|free|enterprise)(?:\.json)?$/i, "")
      .replace(/\.json$/i, "");
    const hashMatch = prefix.match(/^[a-f0-9]{8,64}-(.+)$/i);
    if (hashMatch) {
      prefix = hashMatch[1];
    }
    return `${prefix}@${domain}`.toLowerCase();
  }
  return clean.toLowerCase();
};

// Providers whose upstream reports a usable quota window on every account.
// The catalog already folds `openai`->`codex` and `anthropic`->`claude`, so
// matching canonical ids exactly beats substring tests that would also fire
// on unrelated names such as an "openai-compatible" generic endpoint.
const ALWAYS_QUOTA_PROVIDERS: ReadonlySet<string> = new Set(["codex", "claude"]);

// Antigravity only reports quota once the gateway has observed its per-model
// buckets; without them the account is unknown, never 0%. ClinePass likewise
// reports its 5-hour / weekly / monthly windows as groups from usage-limits.
const GROUPED_QUOTA_PROVIDERS: ReadonlySet<string> = new Set([
  "antigravity",
  "cline-pass",
  "ai-studio",
  "kiro",
  "cursor",
  "xai",
  "zai",
  "zhipu",
]);

export const getQuotaCapability = (
  provider: string,
  usage: Usage | null | undefined,
): QuotaCapability => {
  const id = providerOf(provider);
  if (ALWAYS_QUOTA_PROVIDERS.has(id)) {
    return "supported";
  }
  if (GROUPED_QUOTA_PROVIDERS.has(id)) {
    return usage && (usage.groups?.length ?? 0) > 0 ? "supported" : "unsupported";
  }
  return "unsupported";
};

export interface ClineFreeQuotaDeadline {
  readonly untilUnixMs: number;
  readonly remainingSecs: number;
  readonly active: boolean;
}

export type ClineGlmQuotaDeadline = ClineFreeQuotaDeadline;

export const getClineGeminiQuotaDeadline = (
  usage: Usage | null | undefined,
  nowMs = Date.now(),
): ClineFreeQuotaDeadline | null => {
  if (!usage?.groups) return null;
  const clineGroup = usage.groups.find(
    (g) =>
      g.display_name === "Cline Free Limits" ||
      g.display_name?.toLowerCase() === "cline free limits",
  );
  if (!clineGroup) return null;

  const geminiBuckets = clineGroup.buckets.filter((b) => {
    if (b.bucket_id) {
      return /gemini/i.test(b.bucket_id);
    }
    return (
      (typeof b.display_name === "string" && /gemini/i.test(b.display_name)) ||
      (typeof b.window === "string" && /gemini/i.test(b.window))
    );
  });
  if (geminiBuckets.length === 0) return null;

  const nowSecs = Math.floor(nowMs / 1000);
  let expiredMatch: ClineFreeQuotaDeadline | null = null;

  for (const bucket of geminiBuckets) {
    if (typeof bucket.used_percent !== "number" || bucket.used_percent < 99.9) {
      continue;
    }
    if (typeof bucket.reset_at_unix === "number" && bucket.reset_at_unix > 0) {
      const active = bucket.reset_at_unix > nowSecs;
      const deadline: ClineFreeQuotaDeadline = {
        untilUnixMs: bucket.reset_at_unix * 1000,
        remainingSecs: Math.max(0, bucket.reset_at_unix - nowSecs),
        active,
      };
      if (active) return deadline;
      expiredMatch ??= deadline;
    } else if (
      typeof bucket.reset_after_seconds === "number" &&
      bucket.reset_after_seconds > 0 &&
      typeof usage.observed_at_unix === "number"
    ) {
      const deadlineSecs = usage.observed_at_unix + bucket.reset_after_seconds;
      const active = deadlineSecs > nowSecs;
      const deadline: ClineFreeQuotaDeadline = {
        untilUnixMs: deadlineSecs * 1000,
        remainingSecs: Math.max(0, deadlineSecs - nowSecs),
        active,
      };
      if (active) return deadline;
      expiredMatch ??= deadline;
    }
  }

  return expiredMatch;
};

export const getClineGlmQuotaDeadline = getClineGeminiQuotaDeadline;

export const getClineFreeQuotaDeadline = (
  usage: Usage | null | undefined,
  nowMs = Date.now(),
): ClineFreeQuotaDeadline | null => {
  if (!usage?.groups) return null;
  const clineGroup = usage.groups.find(
    (g) =>
      g.display_name === "Cline Free Limits" ||
      g.display_name?.toLowerCase() === "cline free limits",
  );
  if (!clineGroup) return null;

  const freeBuckets = clineGroup.buckets.filter((b) => {
    const s = `${b.bucket_id ?? ""} ${b.display_name ?? ""} ${b.window ?? ""}`.toLowerCase();
    return s.includes("gemini") || s.includes("deepseek");
  });
  if (freeBuckets.length === 0) return null;

  const nowSecs = Math.floor(nowMs / 1000);

  // Group by distinct free model lane: "gemini" vs "deepseek"
  const lanes = new Map<string, { usedPercent: number; resetAtSecs: number }>();
  for (const b of freeBuckets) {
    const s = `${b.bucket_id ?? ""} ${b.display_name ?? ""}`.toLowerCase();
    const laneKey = s.includes("deepseek") ? "deepseek" : "gemini";
    const used = typeof b.used_percent === "number" ? b.used_percent : 0;
    const reset =
      typeof b.reset_at_unix === "number" && b.reset_at_unix > 0
        ? b.reset_at_unix
        : typeof b.reset_after_seconds === "number" &&
            b.reset_after_seconds > 0 &&
            typeof usage.observed_at_unix === "number"
          ? usage.observed_at_unix + b.reset_after_seconds
          : 0;

    const existing = lanes.get(laneKey);
    if (!existing || used > existing.usedPercent) {
      lanes.set(laneKey, { usedPercent: used, resetAtSecs: reset });
    }
  }

  let allExhausted = true;
  let earliestResetSecs = Number.POSITIVE_INFINITY;
  let expiredMatch: ClineFreeQuotaDeadline | null = null;

  for (const [, lane] of lanes) {
    const isExhausted = lane.usedPercent >= 99.9;
    const isActive = isExhausted && lane.resetAtSecs > nowSecs;
    if (!isActive) {
      allExhausted = false;
      if (isExhausted && lane.resetAtSecs > 0) {
        expiredMatch ??= {
          untilUnixMs: lane.resetAtSecs * 1000,
          remainingSecs: 0,
          active: false,
        };
      }
      break;
    }
    if (lane.resetAtSecs < earliestResetSecs) {
      earliestResetSecs = lane.resetAtSecs;
    }
  }

  if (allExhausted && earliestResetSecs !== Number.POSITIVE_INFINITY) {
    return {
      untilUnixMs: earliestResetSecs * 1000,
      remainingSecs: Math.max(0, earliestResetSecs - nowSecs),
      active: true,
    };
  }

  return expiredMatch;
};

export const deriveAccountHealth = (
  healthRaw: unknown,
  resetAtUnixMs: number | null | undefined,
  _ok: number,
  _fails: number,
  provider?: string,
  usage?: Usage | null,
  nowMs = Date.now(),
): AccountHealth => {
  const statusStr =
    typeof healthRaw === "string"
      ? healthRaw.toLowerCase()
      : healthRaw && typeof healthRaw === "object"
        ? String(
            (healthRaw as Record<string, unknown>).status ??
              Object.values(healthRaw as Record<string, unknown>)[0] ??
              "unknown",
          ).toLowerCase()
        : "unknown";

  if (statusStr.includes("disabled")) {
    return "disabled";
  }
  if (
    statusStr.includes("auth") ||
    statusStr.includes("unauthenticated") ||
    statusStr.includes("unauth") ||
    statusStr.includes("token_expired") ||
    statusStr.includes("reauth") ||
    statusStr.includes("login") ||
    statusStr.includes("token")
  ) {
    return "auth_required";
  }

  const isCline = providerOf(provider || "") === "cline";
  const hasClineFreeGroup =
    isCline &&
    usage?.groups?.some(
      (g) =>
        g.display_name === "Cline Free Limits" ||
        g.display_name?.toLowerCase() === "cline free limits",
    );

  if (isCline && hasClineFreeGroup) {
    if (
      statusStr.includes("fail") ||
      statusStr.includes("error") ||
      statusStr.includes("bad") ||
      statusStr === "unavailable"
    ) {
      return "error";
    }
    const freeDeadline = getClineFreeQuotaDeadline(usage, nowMs);
    if (freeDeadline?.active) {
      return "cooldown";
    }
    // ok/fails are lifetime request counters, not a health verdict: one
    // infrastructure outage pins every account above 50% failures until
    // successes catch up, which read as a fleet-wide "degraded" that the
    // gateway itself never reported. Only gateway-reported states decide
    // the badge; the counters stay display-only.
    return "healthy";
  }

  const now = nowMs;
  if (resetAtUnixMs && resetAtUnixMs > now) {
    return "cooldown";
  }
  if (resetAtUnixMs && statusStr.includes("cooldown")) {
    // The gateway never flips Health::Cooldown back to Available; expiry is
    // evaluated at routing time via Health::is_available. Mirror that here so
    // an expired deadline does not pin the Cooldown badge forever.
    return "healthy";
  }
  if (statusStr.includes("cooldown")) {
    return "cooldown";
  }
  if (
    statusStr.includes("fail") ||
    statusStr.includes("error") ||
    statusStr.includes("bad") ||
    statusStr === "unavailable"
  ) {
    return "error";
  }
  // See the cline branch above: ok/fails never decide the badge.
  if (statusStr.includes("avail") || statusStr.includes("ok") || statusStr.includes("healthy")) {
    return "healthy";
  }
  return "healthy";
};

export const formatResetTime = (sec: number | null | undefined): string => {
  if (sec == null) return "-";
  if (sec <= 0) return "now";
  const d = Math.floor(sec / 86400);
  const h = Math.floor((sec % 86400) / 3600);
  const m = Math.floor((sec % 3600) / 60);
  const s = Math.floor(sec % 60);

  if (d > 0) return `${d}d ${h}h`;
  if (h > 0) return `${h}h ${m}m`;
  if (m > 0) return `${m}m`;
  return `${s}s`;
};

export const isQuotaStale = (usage?: Usage | null): boolean => {
  if (!usage) return false;
  return usage.refresh_status === "stale" || usage.refresh_status === "rate_limited";
};

export const hasQuotaRefreshError = (usage?: Usage | null): boolean => {
  if (!usage) return false;
  return (
    usage.refresh_status === "error" ||
    (typeof usage.last_refresh_error === "string" && usage.last_refresh_error.length > 0)
  );
};

/**
 * Order banked reset credits by how soon they lapse.
 *
 * The nearest expiry is what decides whether to spend a credit today, so it
 * leads regardless of the order the gateway sent. A credit with no expiry is
 * unknown rather than urgent, so it sorts last instead of first.
 */
const normalizeResetCredits = (
  raw: readonly ResetCredit[] | undefined,
): readonly ResetCreditView[] =>
  (raw ?? [])
    .map((credit) => ({
      id: credit.id ?? null,
      grantedAtUnix: credit.granted_at_unix ?? null,
      expiresAtUnix: credit.expires_at_unix ?? null,
      label: credit.label ?? null,
    }))
    .sort(
      (left, right) =>
        (left.expiresAtUnix ?? Number.POSITIVE_INFINITY) -
        (right.expiresAtUnix ?? Number.POSITIVE_INFINITY),
    );

const providerOf = (value: string | undefined): string => normalizeToQuotioProviderId(value || "");

const credentialProvider = (credential: AuthFileItem): string =>
  providerOf(
    credential.type === "generic" && credential.provider
      ? credential.provider
      : credential.type || credential.provider,
  );

/**
 * Bind each runtime pool member to the credential file it was loaded from.
 *
 * Most providers expose the account email as the runtime id, so identity matching
 * covers them. Subscription imports such as Claude Code report an opaque runtime id
 * (`claude-code`) that shares neither email nor filename with its credential file,
 * which used to split one account into an unmanageable runtime card plus a phantom
 * "not loaded" credential card. When a provider has exactly one unbound account and
 * one unbound credential left, that pairing is unambiguous, so bind it.
 */
const pairAccountsWithCredentials = (
  runtimeAccounts: readonly AccountStats[],
  credentialFiles: readonly AuthFileItem[],
  matched: Set<string>,
): Map<string, AuthFileItem> => {
  const pairing = new Map<string, AuthFileItem>();
  type Queue = { indices: number[]; cursor: number };
  const index = new Map<string, Queue>();
  const providers = credentialFiles.map(credentialProvider);
  const keyOf = (provider: string | null, kind: string, value: string) =>
    JSON.stringify([provider, kind, value]);
  const add = (provider: string | null, kind: string, value: string, position: number) => {
    const key = keyOf(provider, kind, value);
    const queue = index.get(key) ?? { indices: [], cursor: 0 };
    queue.indices.push(position);
    index.set(key, queue);
    if (provider !== null) add(null, kind, value, position);
  };
  credentialFiles.forEach((credential, position) => {
    const provider = providers[position];
    const stem = credential.name.replace(/\.json$/i, "");
    const withoutPlan = stem.replace(/-(?:plus|prolite|pro|team|free|enterprise)$/i, "");
    const names = new Set([
      credential.name,
      stem,
      withoutPlan,
      withoutPlan.replace(/^[a-zA-Z0-9]+-/, ""),
    ]);
    if (credential.auth_kind === "api_key") {
      names.add(credential.identity_slug || credential.label);
    }
    add(
      provider,
      "email",
      extractEmail(credential.email || credential.account || credential.name),
      position,
    );
    for (const name of names) add(provider, "name", name, position);
    const slug =
      credential.identity_slug ||
      ((credential as Record<string, unknown>).identity as string | undefined);
    if (slug) add(provider, "devin", slug, position);
    else {
      for (const name of names) add(provider, "devin", name, position);
      add(provider, "devin-file", credential.name, position);
    }
  });
  const first = (provider: string | null, kind: string, value: string): number => {
    const queue = index.get(keyOf(provider, kind, value));
    if (!queue) return Number.POSITIVE_INFINITY;
    while (queue.cursor < queue.indices.length) {
      const position = queue.indices[queue.cursor];
      if (!matched.has(credentialFiles[position].name)) return position;
      queue.cursor += 1;
    }
    return Number.POSITIVE_INFINITY;
  };
  const runtimeProviders = runtimeAccounts.map((account) =>
    providerOf(account.provider || "unknown"),
  );
  runtimeAccounts.forEach((account, position) => {
    const provider = runtimeProviders[position];
    const identities =
      provider === "devin"
        ? [
            ["devin", account.id],
            ["devin-file", devinCredentialFileName(account.id)],
          ]
        : [
            ["email", extractEmail(account.id)],
            ["name", account.id],
          ];
    let candidate = Number.POSITIVE_INFINITY;
    for (const [kind, value] of identities) {
      candidate = Math.min(candidate, first(provider || null, kind, value), first("", kind, value));
    }
    const credential = credentialFiles[candidate];
    if (credential) {
      matched.add(credential.name);
      pairing.set(account.id, credential);
    }
  });
  const unpairedCounts = new Map<string, number>();
  runtimeAccounts.forEach((account, position) => {
    if (!pairing.has(account.id)) {
      const provider = runtimeProviders[position];
      unpairedCounts.set(provider, (unpairedCounts.get(provider) ?? 0) + 1);
    }
  });
  const remaining = new Map<string, AuthFileItem[]>();
  credentialFiles.forEach((credential, position) => {
    if (matched.has(credential.name)) return;
    const provider = providers[position];
    const group = remaining.get(provider) ?? [];
    group.push(credential);
    remaining.set(provider, group);
  });
  runtimeAccounts.forEach((account, position) => {
    if (pairing.has(account.id)) return;
    const provider = runtimeProviders[position];
    const candidates = remaining.get(provider);
    if (unpairedCounts.get(provider) === 1 && candidates?.length === 1) {
      const credential = candidates[0];
      if (!matched.has(credential.name)) {
        matched.add(credential.name);
        pairing.set(account.id, credential);
      }
    }
  });
  return pairing;
};

// Gateway runtime caches live beside credentials in the auth dir; they are
// state the app regenerates, never loadable accounts.
const RUNTIME_CACHE_CREDENTIAL_FILES: ReadonlySet<string> = new Set([
  "telemetry.json",
  "usage-samples.json",
]);

function cleanAccountLabel(raw: string, provider: string): string {
  let label = raw;
  if (provider === "devin") {
    let clean = label;
    if (clean.endsWith(".json")) {
      clean = clean.slice(0, -5);
    }
    return clean || label;
  }
  if (provider === "antigravity" && label.startsWith("antigravity-")) {
    label = label.slice("antigravity-".length);
  }
  if (provider === "kiro" || provider === "cursor") {
    const prefix = `${provider}-`;
    if (label.toLowerCase().startsWith(prefix)) {
      label = label.slice(prefix.length);
    }
    if (label.endsWith(".json")) {
      label = label.slice(0, -5);
    }
    if (!label.includes("@")) {
      const match = label.match(/^([a-zA-Z0-9._%+-]+)_([a-zA-Z0-9.-]+\.[a-zA-Z]{2,})$/);
      if (match?.[1] && match[2]) {
        label = `${match[1]}@${match[2]}`;
      }
    }
    return label || raw;
  }
  if (provider === "cline") {
    if (label.startsWith("cline-")) {
      return label.slice("cline-".length);
    }
    if (label.startsWith("generic-cline-oauth-")) {
      const email = extractEmail(label);
      if (email?.includes("@")) return email;
      return label;
    }
  }
  if (
    provider === "codex" ||
    provider === "openai" ||
    provider === "claude" ||
    provider === "anthropic"
  ) {
    const isClaude = provider === "claude" || provider === "anthropic";
    const prefix = isClaude ? "claude-" : "codex-";
    if (label.toLowerCase().startsWith(prefix)) {
      label = label.slice(prefix.length);
    }
    let at = label.lastIndexOf("@");
    if (at < 0) {
      const match = label.match(/^([a-zA-Z0-9._%+-]+)_([a-zA-Z0-9.-]+\.[a-zA-Z]{2,})(?:-.*)?$/);
      if (match?.[1] && match[2]) {
        label = `${match[1]}@${match[2]}`;
        at = label.lastIndexOf("@");
      }
    }
    if (at > 0) {
      let prefixPart = label.slice(0, at);
      const suffix = label
        .slice(at + 1)
        .replace(/-(?:plus|prolite|pro|team|free|enterprise)(?:\.json)?$/i, "");
      const hashMatch = prefixPart.match(/^[a-f0-9]{8,64}-(.+)$/i);
      if (hashMatch) {
        prefixPart = hashMatch[1];
      } else {
        const hyphenIdx = prefixPart.indexOf("-");
        if (hyphenIdx > 0 && hyphenIdx < prefixPart.length - 1) {
          prefixPart = prefixPart.slice(hyphenIdx + 1);
        }
      }
      label = `${prefixPart}@${suffix}`;
    } else if (isClaude) {
      label = raw;
    }
  }
  return label;
}

export const mergeAccountsAndCredentials = (
  runtimeAccounts: readonly AccountStats[],
  credentialFiles: readonly AuthFileItem[],
): NormalizedAccount[] => {
  const result: NormalizedAccount[] = [];
  const matchedCreds = new Set<string>();
  const nowMs = Date.now();
  const pairing = pairAccountsWithCredentials(runtimeAccounts, credentialFiles, matchedCreds);

  for (const r of runtimeAccounts) {
    const isDevin = providerOf(r.provider || "unknown") === "devin";
    const rEmail = isDevin ? "" : extractEmail(r.id);
    const cred = pairing.get(r.id);
    const devinIdentity = isDevin
      ? (cred?.identity_slug as string | undefined) ||
        ((cred as Record<string, unknown> | undefined)?.identity as string | undefined) ||
        r.id
      : null;

    const statusStr =
      typeof r.health === "string"
        ? r.health.toLowerCase()
        : r.health && typeof r.health === "object"
          ? String(
              (r.health as Record<string, unknown>).status ??
                Object.values(r.health as Record<string, unknown>)[0] ??
                "unknown",
            ).toLowerCase()
          : "unknown";

    const isAccountDisabled = (cred?.disabled ?? false) || statusStr.includes("disabled");

    const hasAuthError =
      statusStr.includes("auth") ||
      statusStr.includes("unauthenticated") ||
      statusStr.includes("unauth") ||
      statusStr.includes("token_expired") ||
      statusStr.includes("reauth") ||
      statusStr.includes("login") ||
      statusStr.includes("token") ||
      r.last_error?.status === 401 ||
      (r.last_error?.message &&
        /unauthenticated|auth.*required|invalid.*token|re-?auth/i.test(r.last_error.message));

    const hasErrorStatus =
      statusStr.includes("fail") ||
      statusStr.includes("error") ||
      statusStr.includes("bad") ||
      statusStr === "unavailable";

    const providerId = providerOf(r.provider || "unknown");
    const isCline = providerId === "cline";
    const hasClineFreeGroup =
      isCline &&
      r.usage?.groups?.some(
        (g) =>
          g.display_name === "Cline Free Limits" ||
          g.display_name?.toLowerCase() === "cline free limits",
      );

    let health: AccountHealth;
    let cooldownUntilUnixMs: number | null = null;
    let cooldownRemainingSecs: number | null = null;

    if (isAccountDisabled) {
      health = "disabled";
    } else if (hasAuthError) {
      health = "auth_required";
    } else if (isCline && hasClineFreeGroup) {
      if (hasErrorStatus) {
        health = "error";
      } else {
        const freeDeadline = r.model_routability
          ? r.model_routability["cline-free/gemini-3.8-flash"] === false
            ? getClineGeminiQuotaDeadline(r.usage, nowMs)
            : null
          : getClineFreeQuotaDeadline(r.usage, nowMs);
        if (freeDeadline?.active) {
          health = "cooldown";
          cooldownUntilUnixMs = freeDeadline.untilUnixMs;
          cooldownRemainingSecs = freeDeadline.remainingSecs;
        } else {
          if (freeDeadline && !freeDeadline.active) {
            cooldownUntilUnixMs = freeDeadline.untilUnixMs;
            cooldownRemainingSecs = 0;
          }
          health = r.model_routability
            ? deriveAccountHealth(
                r.health,
                r.reset_at_unix_ms,
                r.ok,
                r.fails,
                r.provider,
                null,
                nowMs,
              )
            : deriveAccountHealth(
                r.health,
                r.reset_at_unix_ms,
                r.ok,
                r.fails,
                r.provider,
                r.usage,
                nowMs,
              );
        }
      }
    } else {
      health = deriveAccountHealth(
        r.health,
        r.reset_at_unix_ms,
        r.ok,
        r.fails,
        r.provider,
        r.usage,
        nowMs,
      );
      cooldownUntilUnixMs = r.reset_at_unix_ms ?? null;
      cooldownRemainingSecs = r.reset_at_unix_ms
        ? Math.max(0, Math.floor((r.reset_at_unix_ms - nowMs) / 1000))
        : null;
    }

    const total = r.ok + r.fails;
    const failureRate = total > 0 ? r.fails / total : 0;
    const p50 =
      typeof r.ttft === "number"
        ? r.ttft
        : r.ttft?.p50_ms && r.ttft.p50_ms > 0
          ? r.ttft.p50_ms
          : null;

    const quotaCap = getQuotaCapability(r.provider, r.usage);
    const resetCredits = r.usage?.reset_credits_available ?? 0;

    const credLabel =
      cred?.label && !cred.label.startsWith("generic-cline-oauth-") ? cred.label : null;
    const rawLabel = credLabel || r.id;

    result.push({
      id: r.id,
      runtimeId: r.id,
      credentialName: cred ? cred.name : null,
      disabled: isAccountDisabled,
      authIndex: cred ? cred.auth_index : null,
      provider: providerOf(r.provider || "unknown"),
      authKind: r.auth_kind ?? cred?.auth_kind,
      plan: r.plan ?? null,
      email: rEmail,
      label: cleanAccountLabel(rawLabel, providerOf(r.provider || "unknown")),
      health,
      healthRaw: typeof r.health === "string" ? r.health : JSON.stringify(r.health),
      cooldownUntilUnixMs,
      cooldownRemainingSecs,
      ok: r.ok,
      fails: r.fails,
      inputTokens: r.input_tokens ?? 0,
      outputTokens: r.output_tokens ?? 0,
      totalTokens: r.total_tokens ?? 0,
      failureRate,
      p50Ms: p50,
      lastError: r.last_error ?? null,
      usage: r.usage ?? null,
      modelRoutability: r.model_routability,
      quotaCapability: quotaCap,
      isCredentialOnly: false,
      identitySlug: devinIdentity,
      models: Array.isArray(r.models) ? r.models : undefined,
      canReset: resetCredits > 0,
      resetCreditsAvailable: resetCredits,
      supportsReset: r.usage?.reset_credits_available != null,
      resetCredits: normalizeResetCredits(r.usage?.reset_credits),
      quotaReserve: r.claude?.quota_reserve ?? null,
      credentialMeta: cred
        ? {
            size: cred.size,
            path: cred.path,
            modtime: cred.modtime,
            projectId: cred.project_id,
          }
        : undefined,
    });
  }

  // Unmatched credential files (failed to load into runtime pool)
  for (const c of credentialFiles) {
    if (matchedCreds.has(c.name)) continue;
    if (RUNTIME_CACHE_CREDENTIAL_FILES.has(c.name)) continue;

    const isDevin = providerOf(c.type || c.provider || "unknown") === "devin";
    const cEmail = isDevin ? "" : extractEmail(c.email || c.account || c.name);
    const devinIdentity = isDevin
      ? (c.identity_slug as string | undefined) ||
        ((c as Record<string, unknown>).identity as string | undefined) ||
        (c.name.endsWith(".json") ? c.name.slice(0, -5) : c.name)
      : null;
    result.push({
      id: `cred-${c.name}`,
      runtimeId: null,
      credentialName: c.name,
      disabled: c.disabled,
      authIndex: c.auth_index,
      provider: providerOf(c.type || c.provider || "unknown"),
      authKind: c.auth_kind,
      plan: null,
      email: cEmail,
      label: cleanAccountLabel(c.label || c.name, providerOf(c.type || c.provider || "unknown")),
      health: c.disabled ? "disabled" : "not_loaded",
      healthRaw: c.disabled ? "Disabled" : "Not loaded into pool",
      cooldownUntilUnixMs: null,
      cooldownRemainingSecs: null,
      ok: 0,
      fails: 0,
      inputTokens: 0,
      outputTokens: 0,
      totalTokens: 0,
      failureRate: 0,
      p50Ms: null,
      lastError: null,
      usage: null,
      quotaCapability: "unsupported",
      isCredentialOnly: true,
      identitySlug: devinIdentity,
      models: undefined,
      canReset: false,
      resetCreditsAvailable: 0,
      supportsReset: false,
      resetCredits: [],
      quotaReserve: null,
      credentialMeta: {
        size: c.size,
        path: c.path,
        modtime: c.modtime,
        projectId: c.project_id,
      },
    });
  }

  // Display order follows the credential inventory, which the console reorders
  // on its own. The runtime pool sorts itself, so this never moves routing.
  const rank = new Map(credentialFiles.map((c, index) => [c.name, index]));
  const rankOf = (account: NormalizedAccount): number =>
    (account.credentialName ? rank.get(account.credentialName) : undefined) ??
    Number.MAX_SAFE_INTEGER;
  result.sort((a, b) => rankOf(a) - rankOf(b));

  return result;
};

export const extractDevinSlug = (account: NormalizedAccount): string => {
  if (account.identitySlug) {
    return account.identitySlug;
  }
  if (account.runtimeId) {
    return account.runtimeId;
  }
  if (account.credentialName) {
    return account.credentialName.replace(/\.json$/i, "");
  }
  return account.id.replace(/^cred-/, "").replace(/\.json$/i, "");
};

/**
 * How many reported reset deadlines have passed at `nowMs`. Health, expired
 * quota rows and the Claude display order only change with time when one of
 * these lapses, so a new count is the signal to derive them again.
 */
export const countLapsedDeadlines = (
  accounts: readonly AccountStats[],
  nowMs = Date.now(),
): number => {
  let lapsed = 0;
  const check = (deadlineMs: number | null | undefined) => {
    if (typeof deadlineMs === "number" && deadlineMs <= nowMs) lapsed += 1;
  };
  for (const { reset_at_unix_ms, usage } of accounts) {
    check(reset_at_unix_ms);
    if (!usage) continue;
    const buckets = (usage.groups ?? []).flatMap((group) => group.buckets);
    for (const window of [usage.primary, usage.secondary, ...buckets]) {
      if (typeof window?.reset_at_unix === "number") check(window.reset_at_unix * 1000);
      else if (
        typeof window?.reset_after_seconds === "number" &&
        typeof usage.observed_at_unix === "number"
      )
        check((usage.observed_at_unix + window.reset_after_seconds) * 1000);
    }
  }
  return lapsed;
};

/** Remaining share below which the gateway stops opening new sessions on an account. */
const CLAUDE_NEW_SESSION_MIN_REMAINING_PERCENT = 10;

/**
 * Key the gateway's `claude-quota-reserves` map uses for one account: the
 * exact policy key when already configured, else the account email.
 */
export const reserveKeyForAccount = (
  account: NormalizedAccount,
  configured: Readonly<Record<string, unknown>>,
): string => {
  const runtimeId = account.runtimeId;
  if (runtimeId && Object.hasOwn(configured, runtimeId)) return runtimeId;
  if (account.email && Object.hasOwn(configured, account.email)) return account.email;
  return account.email || runtimeId || account.id;
};

/** Gateway quota-reserve policy for one Claude account, parsed from config.yaml. */
export interface QuotaReservePolicy {
  readonly reserveFiveHourPercent: number;
  readonly reserveWeeklyPercent: number;
  readonly weeklyDrainLeadHours: number;
  readonly finalFullDrainLeadHours: number;
  /** Unix timestamp until which the reserve is temporarily released, if set. */
  readonly suspendedUntil: number | null;
}

export const DEFAULT_QUOTA_RESERVE_POLICY: QuotaReservePolicy = {
  reserveFiveHourPercent: 30,
  reserveWeeklyPercent: 30,
  weeklyDrainLeadHours: 30,
  finalFullDrainLeadHours: 3,
  suspendedUntil: null,
};

const asNumber = (value: unknown): number | null =>
  typeof value === "number" && Number.isFinite(value) ? value : null;

/** Parse the `claude-quota-reserves` block out of raw gateway config.yaml text. */
export const parseQuotaReserves = (raw: string): Record<string, QuotaReservePolicy> => {
  const lines = raw.split(/\r?\n/);
  const policies: Record<string, QuotaReservePolicy> = {};
  let inReserves = false;
  let reservesIndent = 0;
  let currentKey: string | null = null;
  let currentIndent = 0;

  for (const line of lines) {
    if (!line.trim() || line.trimStart().startsWith("#")) continue;
    const indent = line.length - line.trimStart().length;
    const trimmed = line.trim();

    if (!inReserves) {
      const m = trimmed.match(/^claude-quota-reserves\s*:(.*)$/);
      if (m) {
        inReserves = true;
        reservesIndent = indent;
        if (m[1].trim().startsWith("{")) inReserves = false; // inline empty map
      }
      continue;
    }
    if (indent <= reservesIndent) break; // block ended

    if (currentKey === null) {
      const m = trimmed.match(/^["']?([^"':\s][^"':]*)["']?\s*:\s*$/);
      if (m) {
        currentKey = m[1].trim();
        currentIndent = indent;
        policies[currentKey] = { ...DEFAULT_QUOTA_RESERVE_POLICY };
      }
      continue;
    }
    if (indent <= currentIndent) {
      const m = trimmed.match(/^["']?([^"':\s][^"':]*)["']?\s*:\s*$/);
      if (m) {
        currentKey = m[1].trim();
        currentIndent = indent;
        policies[currentKey] = { ...DEFAULT_QUOTA_RESERVE_POLICY };
        continue;
      }
    }
    const entry = policies[currentKey];
    const fm = trimmed.match(/^reserve-five-hour-percent\s*:\s*([0-9.]+)/);
    if (fm && entry) {
      const n = asNumber(Number(fm[1]));
      if (n !== null) policies[currentKey] = { ...entry, reserveFiveHourPercent: n };
      continue;
    }
    const wm = trimmed.match(/^reserve-weekly-percent\s*:\s*([0-9.]+)/);
    if (wm && entry) {
      const n = asNumber(Number(wm[1]));
      if (n !== null) policies[currentKey] = { ...entry, reserveWeeklyPercent: n };
      continue;
    }
    const lm = trimmed.match(/^weekly-drain-lead-hours\s*:\s*([0-9.]+)/);
    if (lm && entry) {
      const n = asNumber(Number(lm[1]));
      if (n !== null) policies[currentKey] = { ...entry, weeklyDrainLeadHours: n };
      continue;
    }
    const fdm = trimmed.match(/^final-full-drain-lead-hours\s*:\s*([0-9.]+)/);
    if (fdm && entry) {
      const n = asNumber(Number(fdm[1]));
      if (n !== null) policies[currentKey] = { ...entry, finalFullDrainLeadHours: n };
      continue;
    }
    const sm = trimmed.match(/^suspended-until\s*:\s*([0-9]+)/);
    if (sm && entry) {
      const n = asNumber(Number(sm[1]));
      if (n !== null) policies[currentKey] = { ...entry, suspendedUntil: n };
    }
  }
  return policies;
};

export const removeQuotaReserveEntry = (raw: string, accountKey: string): string => {
  const lines = raw.split("\n");
  const out: string[] = [];
  let inReserves = false;
  let reservesIndent = 0;
  let skipAccount = false;
  let skipIndent = 0;
  let blockRemovedAll = false;

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    const trimmed = line.trim();
    const indent = line.length - line.trimStart().length;

    if (!inReserves) {
      if (/^claude-quota-reserves\s*:/.test(trimmed)) {
        inReserves = true;
        reservesIndent = indent;
        out.push(line);
        continue;
      }
      out.push(line);
      continue;
    }
    if (trimmed && indent <= reservesIndent) {
      inReserves = false;
      skipAccount = false;
      out.push(line);
      continue;
    }
    if (skipAccount) {
      if (!trimmed || indent > skipIndent) continue; // inside removed account
      skipAccount = false;
    }
    const accountMatch = trimmed.match(/^["']?([^"':\s][^"':]*)["']?\s*:\s*$/);
    if (accountMatch) {
      if (accountMatch[1].trim() === accountKey) {
        skipAccount = true;
        skipIndent = indent;
        continue;
      }
      out.push(line);
      continue;
    }
    out.push(line);
  }

  // If the block now has no account entries left, remove the block header too.
  const joined = out.join("\n");
  const m = joined.match(/^claude-quota-reserves\s*:\s*$/m);
  if (m && m.index !== undefined) {
    const after = joined.slice(m.index + m[0].length);
    const headerIndent = m[0].length - m[0].trimStart().length;
    const remaining = after.split("\n").filter((l) => {
      if (!l.trim()) return false;
      const ind = l.length - l.trimStart().length;
      return ind > headerIndent;
    });
    if (remaining.length === 0) {
      blockRemovedAll = true;
    }
  }
  if (blockRemovedAll) {
    return joined.replace(/^claude-quota-reserves\s*:\s*\n?/m, "");
  }
  return joined;
};

const renderPolicyLines = (policy: QuotaReservePolicy, indent: string): string[] => {
  const lines = [
    `${indent}reserve-five-hour-percent: ${policy.reserveFiveHourPercent}`,
    `${indent}reserve-weekly-percent: ${policy.reserveWeeklyPercent}`,
    `${indent}weekly-drain-lead-hours: ${policy.weeklyDrainLeadHours}`,
    `${indent}final-full-drain-lead-hours: ${policy.finalFullDrainLeadHours}`,
  ];
  if (policy.suspendedUntil !== null) {
    lines.push(`${indent}suspended-until: ${policy.suspendedUntil}`);
  }
  return lines;
};

export const upsertQuotaReserveEntry = (
  raw: string,
  accountKey: string,
  policy: QuotaReservePolicy,
): string => {
  const cleaned = removeQuotaReserveEntry(raw, accountKey);
  const lines = cleaned.split("\n");
  const headerIndex = lines.findIndex((l) => /^\s*claude-quota-reserves\s*:/.test(l));
  if (headerIndex >= 0) {
    const headerIndent = lines[headerIndex].length - lines[headerIndex].trimStart().length;
    const base = " ".repeat(headerIndent);
    const block = [`${base}  ${accountKey}:`, ...renderPolicyLines(policy, `${base}    `)];
    // Insert after the header, before the next top-level key.
    let insertAt = lines.length;
    for (let i = headerIndex + 1; i < lines.length; i += 1) {
      const t = lines[i].trim();
      if (!t) continue;
      const ind = lines[i].length - lines[i].trimStart().length;
      if (ind <= headerIndent) {
        insertAt = i;
        break;
      }
    }
    lines.splice(insertAt, 0, ...block);
    return lines.join("\n");
  }
  // No block yet: append a fresh one at the end.
  const block = [
    "claude-quota-reserves:",
    `  ${accountKey}:`,
    ...renderPolicyLines(policy, "    "),
  ];
  return `${cleaned.replace(/\s*$/, "")}\n${block.join("\n")}\n`;
};

/** Only OAuth subscriptions use the reset-order router; relay accounts carry a plan label. */
export const isClaudeSubscriptionAccount = (account: NormalizedAccount): boolean =>
  account.provider === "claude" && !account.plan;

/** Only the 5-hour window counts; a low weekly balance is what the reset order drains first. */
const isClaudeNearlySpent = (account: NormalizedAccount, nowUnix: number): boolean => {
  const window = account.usage?.primary;
  const live = typeof window?.reset_at_unix !== "number" || window.reset_at_unix > nowUnix;
  return (
    live &&
    typeof window?.used_percent === "number" &&
    100 - window.used_percent < CLAUDE_NEW_SESSION_MIN_REMAINING_PERCENT
  );
};

const activeClaudeWeeklyResetUnix = (account: NormalizedAccount, nowUnix: number): number => {
  const reset = account.usage?.secondary?.reset_at_unix;
  return typeof reset === "number" && reset > nowUnix ? reset : Number.MAX_SAFE_INTEGER;
};

/** Displays Claude subscriptions in gateway weekly-reset order while every other card keeps its slot. */
export const orderClaudeSubscriptionsForDisplay = (
  accounts: readonly NormalizedAccount[],
  nowUnix = Math.floor(Date.now() / 1000),
): NormalizedAccount[] => {
  const ordered = [...accounts];
  const slots = ordered.flatMap((account, index) =>
    isClaudeSubscriptionAccount(account) ? [index] : [],
  );
  const claude = slots
    .map((slot) => ({ account: ordered[slot] as NormalizedAccount, slot }))
    .sort(
      (a, b) =>
        Number(isClaudeNearlySpent(a.account, nowUnix)) -
          Number(isClaudeNearlySpent(b.account, nowUnix)) ||
        activeClaudeWeeklyResetUnix(a.account, nowUnix) -
          activeClaudeWeeklyResetUnix(b.account, nowUnix) ||
        a.slot - b.slot,
    );
  slots.forEach((slot, index) => {
    ordered[slot] = claude[index]?.account as NormalizedAccount;
  });
  return ordered;
};
