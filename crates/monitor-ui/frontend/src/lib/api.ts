import { z } from "zod";
import {
  type AdminStats,
  type AuthFileItem,
  type CreateScopedKeyResponse,
  CreateScopedKeyResponseSchema,
  type DevinCliImportPayload,
  type DevinCliImportResponse,
  DevinCliImportResponseSchema,
  type DevinModelRefreshResponse,
  DevinModelRefreshResponseSchema,
  type DevinModelsStatusResponse,
  DevinModelsStatusResponseSchema,
  type ExcludedModels,
  ExcludedModelsSchema,
  type GatewayHealth,
  GatewayHealthSchema,
  type GatewayModelEntry,
  GatewayModelEntrySchema,
  type HistoryEvent,
  HistoryEventDetailResponseSchema,
  type HistoryEventsResponse,
  HistoryEventsResponseSchema,
  type HistoryHealth,
  HistoryHealthSchema,
  type HistoryStatsResponse,
  HistoryStatsResponseSchema,
  type LogRecord,
  type LogsResponse,
  type ModelPrice,
  ModelPriceSchema,
  ModelPricesResponseSchema,
  type ModelRegistryRefreshResponse,
  ModelRegistryRefreshResponseSchema,
  type ModelRegistryStatus,
  PatchScopedKeyResponseSchema,
  type RegistryModelEntry,
  type SchedulerSettings,
  SchedulerSettingsSchema,
  type SchedulerStatus,
  SchedulerStatusSchema,
  type ScopedApiKey,
  type WarmupAccountPolicy,
  WarmupAccountPolicySchema,
  type WarmupProviderPolicy,
  WarmupProviderPolicySchema,
  type WarmupResult,
  WarmupResultSchema,
  type WarmupSettings,
  WarmupSettingsSchema,
  type WarmupStatusResponse,
  WarmupStatusResponseSchema,
  parseAdminStats,
  parseAuthFiles,
  parseGatewayModels,
  parseLogRecordLine,
  parseLogs,
  parseModelRegistryStatus,
  parseRegistryModels,
  parseScopedKeys,
  tolerantEnum,
} from "./schemas";

const providerAuthStartSchema = z.object({
  url: z.string().url(),
  state: z.string().min(1),
});

const providerAuthStatusSchema = z.object({
  // An unrecognised state is not an outcome: keep polling as if still pending.
  status: tolerantEnum(["pending", "ok", "error"], "pending"),
  provider: z.string().optional(),
  error: z.string().optional(),
});

export type ProviderAuthStatus = z.infer<typeof providerAuthStatusSchema>;
export type ScalarValue = string | number | boolean | Record<string, unknown>;

export interface HistoryStatsQuery {
  readonly startMs?: number;
  readonly endMs?: number;
  readonly accounts?: readonly string[];
  readonly providers?: readonly string[];
  readonly models?: readonly string[];
  readonly keyLabels?: readonly string[];
  readonly statusCodes?: readonly number[];
  readonly outcomes?: readonly ("succeeded" | "failed")[];
  readonly search?: string;
  readonly timeBucket?: "minute" | "hour" | "day";
  readonly groupBy?: readonly ("account" | "provider" | "model" | "key" | "status")[];
  readonly limit?: number;
  readonly cursor?: number | null;
}

const schedulerUpdateResponseSchema = z.object({
  status: z.string(),
  scheduler: SchedulerStatusSchema,
});

const schedulerOrderResponseSchema = z.object({
  status: z.string().optional(),
  order: z.array(z.string()),
});

/** GET /v0/management/accounts/credits: accounts opted into post-limit credit spend. */
const codexCreditsOptInListSchema = z.object({
  ids: z.array(z.string()),
  credit_codex_account_ids: z.array(z.string()).optional(),
});

/** Per-account PUT ack: the gateway echoes the applied value before we trust it.
 * Either spelling of the applied flag is accepted; at least one is required. */
const codexCreditsAccountAckSchema = z
  .object({
    id: z.string(),
    credits_after_limit: z.boolean().optional(),
    creditsAfterLimit: z.boolean().optional(),
    ok: z.boolean().optional(),
  })
  .transform((ack, ctx) => {
    const applied = ack.credits_after_limit ?? ack.creditsAfterLimit;
    if (applied === undefined) {
      ctx.addIssue({ code: z.ZodIssueCode.custom, message: "credits_after_limit is required" });
      return z.NEVER;
    }
    return { ...ack, credits_after_limit: applied };
  });

const credentialOrderAckSchema = z.object({ names: z.array(z.string()) });

/** GET returns `{"oauth-excluded-models": map}`; a bare map (the PUT shape) is
 * also accepted. Anything else is a contract break, not "no exclusions". */
const excludedModelsResponseSchema = z.union([
  z
    .object({ "oauth-excluded-models": ExcludedModelsSchema })
    .transform((body) => body["oauth-excluded-models"]),
  ExcludedModelsSchema,
]);

/** Management scalar routes are fixed lowercase slugs; anything else could
 * escape the management namespace or smuggle a query/fragment. */
const SCALAR_PATH = /^[a-z0-9-]+(\/[a-z0-9-]+)*$/;
const scalarPath = (path: string): string => {
  if (!SCALAR_PATH.test(path)) throw new GatewayError(`Invalid management path: ${path}`, 400);
  return path;
};

/** Bulk PUT ack: `ids` is the server-resolved codex set the write touched. */
const codexCreditsAllAckSchema = z.object({
  all: z.boolean(),
  ids: z.array(z.string()),
  ok: z.boolean().optional(),
});

const historyQueryString = (query: HistoryStatsQuery = {}): string => {
  const params = new URLSearchParams();
  if (query.startMs !== undefined) params.set("start-ms", String(query.startMs));
  if (query.endMs !== undefined) params.set("end-ms", String(query.endMs));
  const setList = (name: string, values: readonly (string | number)[] | undefined) => {
    if (values?.length) params.set(name, values.join(","));
  };
  setList("account", query.accounts);
  setList("provider", query.providers);
  setList("model", query.models);
  setList("key-label", query.keyLabels);
  setList("status", query.statusCodes);
  setList("outcome", query.outcomes);
  if (query.search) params.set("text", query.search);
  if (query.limit !== undefined) params.set("limit", String(query.limit));
  if (query.cursor !== undefined && query.cursor !== null)
    params.set("cursor", String(query.cursor));
  if (query.timeBucket) params.set("time-bucket", query.timeBucket);
  setList("group-by", query.groupBy);
  const rendered = params.toString();
  return rendered ? `?${rendered}` : "";
};

export class GatewayError extends Error {
  constructor(
    message: string,
    readonly status: number,
  ) {
    super(message);
  }
}

export interface RequestOptions {
  readonly signal?: AbortSignal;
}

export interface GatewayClients {
  readonly admin: {
    /** `historyMinutes` bounds the `history` array the gateway renders: omit it
     * for the full retained range, or pass `0` to skip the buckets entirely and
     * receive live counters only. */
    stats(options?: {
      readonly historyMinutes?: number;
      readonly signal?: AbortSignal;
    }): Promise<AdminStats>;
    health(options?: RequestOptions): Promise<GatewayHealth>;
    warm(id: string): Promise<WarmupResult>;
    reset(id: string, grantId?: string): Promise<void>;
  };
  readonly management: {
    warmupSettings(): Promise<WarmupSettings>;
    warmupStatus(): Promise<WarmupStatusResponse>;
    saveWarmupProvider(
      provider: string,
      policy: WarmupProviderPolicy,
    ): Promise<WarmupProviderPolicy>;
    saveWarmupAccount(id: string, policy: WarmupAccountPolicy): Promise<WarmupAccountPolicy>;
    credentials(options?: RequestOptions): Promise<readonly AuthFileItem[]>;
    logs(limit?: number, options?: RequestOptions): Promise<LogsResponse>;
    /** Live gateway log lines. Returns an unsubscribe callback. `onError`
     * receives `closed: true` when the stream gave up (e.g. 401) rather than
     * reconnecting. */
    subscribeLogs(
      onRecord: (record: LogRecord) => void,
      onError?: (closed: boolean) => void,
    ): () => void;
    schedulerSettings(): Promise<SchedulerSettings>;
    schedulerStatus(): Promise<SchedulerStatus>;
    saveSchedulerSettings(patch: Partial<SchedulerSettings>): Promise<SchedulerStatus>;
    saveSchedulerOrder(order: readonly string[]): Promise<readonly string[]>;
    historyStats(
      query?: HistoryStatsQuery,
      options?: RequestOptions,
    ): Promise<HistoryStatsResponse>;
    historyEvents(
      query?: HistoryStatsQuery,
      options?: RequestOptions,
    ): Promise<HistoryEventsResponse>;
    historyEvent(eventId: string): Promise<HistoryEvent>;
    historyCount(query?: HistoryStatsQuery): Promise<number>;
    clearHistory(query?: HistoryStatsQuery): Promise<number>;
    exportHistory(
      format: "csv" | "json",
      query: HistoryStatsQuery,
      authorization: string,
    ): Promise<Blob | undefined>;
    historyHealth(options?: RequestOptions): Promise<HistoryHealth>;
    modelPrices(): Promise<readonly ModelPrice[]>;
    saveModelPrice(price: ModelPrice): Promise<ModelPrice>;
    configYaml(): Promise<string>;
    saveConfigYaml(yaml: string): Promise<void>;
    usageRefresh(): Promise<void>;
    /** Catalog models with the providers that can serve each one. */
    registryModels(): Promise<readonly RegistryModelEntry[]>;
    /** Provider id -> disabled model ids. */
    excludedModels(): Promise<ExcludedModels>;
    saveExcludedModels(excluded: ExcludedModels): Promise<void>;
    removeCredential(name: string): Promise<void>;
    setCredentialDisabled(name: string, disabled: boolean): Promise<void>;
    createGenericCredential(input: {
      readonly provider: string;
      readonly label: string;
      readonly adapter: string;
      readonly baseUrl: string;
      readonly apiKey: string;
      readonly models: readonly string[];
      readonly staticHeaders?: Readonly<Record<string, string>>;
    }): Promise<void>;
    importCommandCode(apiKey: string, label: string): Promise<void>;
    importLocalTrae(): Promise<void>;
    importClineLogin(): Promise<void>;
    importDevinCli(payload?: DevinCliImportPayload): Promise<DevinCliImportResponse>;
    refreshDevinModels(identitySlug?: string): Promise<DevinModelRefreshResponse>;
    getDevinModelsStatus(): Promise<DevinModelsStatusResponse>;
    importCredential(name: string, content: Record<string, unknown>): Promise<void>;
    importVertexServiceAccount(document: string): Promise<void>;
    saveCredentialOrder(names: readonly string[]): Promise<readonly string[]>;

    codexCreditsOptIn(): Promise<{ readonly ids: readonly string[] }>;
    setCodexCreditsOptIn(
      id: string,
      enabled: boolean,
    ): Promise<{ readonly id: string; readonly credits_after_limit: boolean }>;
    setCodexCreditsOptInAll(enabled: boolean): Promise<{ readonly ids: readonly string[] }>;

    beginProviderAuth(
      provider: string,
      credentialName?: string,
    ): Promise<{ readonly url: string; readonly state: string }>;
    providerAuthStatus(state: string): Promise<ProviderAuthStatus>;
    /** Completes a session whose provider shows the authorization code on screen. */
    submitProviderAuthCode(state: string, code: string): Promise<void>;
    scalar(path: string, options?: RequestOptions): Promise<Record<string, unknown>>;
    saveScalar(path: string, value: ScalarValue): Promise<void>;
    models(options?: RequestOptions): Promise<readonly GatewayModelEntry[]>;
    modelDetail(id: string): Promise<GatewayModelEntry>;
    modelRegistryStatus(options?: RequestOptions): Promise<ModelRegistryStatus>;
    refreshModelRegistry(): Promise<ModelRegistryRefreshResponse>;
    scopedKeys(options?: RequestOptions): Promise<readonly ScopedApiKey[]>;
    createScopedKey(payload: {
      readonly name: string;
      readonly allowed_providers?: readonly string[];
      readonly allowed_accounts?: readonly string[];
      readonly allowed_models?: readonly string[];
      readonly token_limit?: number;
      readonly expires_at_ms?: number | null;
    }): Promise<CreateScopedKeyResponse>;
    patchScopedKey(
      id: string,
      payload: {
        readonly name?: string;
        readonly allowed_providers?: readonly string[];
        readonly allowed_accounts?: readonly string[];
        readonly allowed_models?: readonly string[];
        readonly token_limit?: number;
        readonly is_active?: boolean;
        readonly expires_at_ms?: number | null;
      },
    ): Promise<ScopedApiKey>;
    deleteScopedKey(id: string): Promise<void>;
  };
}

/** Gateway failures arrive as `{"error": "..."}`; surfaces show the message,
 * not the envelope. Empty bodies fall back to the status code. */
const describeFailure = async (response: Response): Promise<string> => {
  const body = (await response.text()).trim();
  if (body === "") return `HTTP ${response.status}`;
  try {
    const parsed = JSON.parse(body) as { error?: unknown; message?: unknown };
    if (typeof parsed.error === "string" && parsed.error.trim() !== "") return parsed.error;
    if (parsed.error && typeof parsed.error === "object") {
      const nested = parsed.error as { message?: unknown };
      if (typeof nested.message === "string" && nested.message.trim() !== "") {
        return nested.message;
      }
    }
    if (typeof parsed.message === "string" && parsed.message.trim() !== "") return parsed.message;
  } catch {
    // Plain-text body: surface it as-is.
  }
  return body;
};

const REQUEST_TIMEOUT_MS = 20_000;

/** `/admin/stats` is not a small document: the gateway serializes its whole
 * telemetry store with it unless the caller bounds it (a month of per-minute
 * buckets, tens of MB on a busy gateway). Twenty seconds is a normal
 * management deadline, not a stats deadline, so the console's snapshot read
 * gets its own budget. */
const STATS_TIMEOUT_MS = 120_000;

declare global {
  interface Window {
    __MAHOQUOT_MANAGEMENT__?: { readonly endpoint: string; readonly key: string };
  }
}

const storedGatewayEndpoint = (): string => {
  try {
    return localStorage.getItem("mahoquot.base") ?? "";
  } catch {
    return "";
  }
};

/** Flattens any `HeadersInit` into a record without normalizing key casing.
 * `Headers` lowercases every name, which would break callers that read or
 * forward `Authorization` exactly as they wrote it. */
const toHeaderRecord = (init?: HeadersInit): Record<string, string> => {
  const out: Record<string, string> = {};
  if (!init) return out;
  if (init instanceof Headers) {
    init.forEach((value, name) => {
      out[name] = value;
    });
    return out;
  }
  if (Array.isArray(init)) {
    for (const [name, value] of init) out[name] = value;
    return out;
  }
  for (const [name, value] of Object.entries(init)) out[name] = value;
  return out;
};

const SECRET_CACHE_TTL_MS = 30_000;
const PARSED_CACHE_MAX = 64;
const PARSED_CACHE_MAX_RAW_LENGTH = 512 * 1024;

const isUncacheableParsedUrl = (url: string): boolean =>
  url.includes("/history/stats") &&
  (url.includes("start-ms=") ||
    url.includes("end-ms=") ||
    url.includes("start_ms=") ||
    url.includes("end_ms="));

const tauriInternalsSchema = z.object({
  invoke: z.custom<(command: string, args: Record<string, unknown>) => Promise<unknown>>(
    (value) => typeof value === "function",
  ),
});
const nullableSecretSchema = z.string().nullable();
const scalarRecordSchema = z.record(z.unknown());

type CachedSecret = { readonly value: string | null; readonly expiresAt: number };
const secretCacheByInvoke = new WeakMap<object, Map<string, CachedSecret>>();
let secretCacheEpoch = 0;

export const clearCachedManagementSecret = (endpoint?: string) => {
  secretCacheEpoch += 1;
  if (typeof window === "undefined") return;
  const bridge = tauriInternalsSchema.safeParse(Reflect.get(window, "__TAURI_INTERNALS__"));
  if (!bridge.success) return;
  if (endpoint === undefined) {
    secretCacheByInvoke.delete(bridge.data.invoke);
    return;
  }
  const bridgeCache = secretCacheByInvoke.get(bridge.data.invoke);
  if (!bridgeCache) return;
  const normalized = endpoint.replace(/\/+$/, "");
  for (const key of bridgeCache.keys()) {
    const cachedEndpoint = key.split("\0", 1)[0] ?? "";
    if (cachedEndpoint === endpoint || cachedEndpoint.replace(/\/+$/, "") === normalized) {
      bridgeCache.delete(key);
    }
  }
};

const managementHeaders = async (url: string, headers: HeadersInit): Promise<HeadersInit> => {
  let target: URL;
  try {
    target = new URL(url, globalThis.location?.href ?? "http://localhost/");
  } catch {
    return headers;
  }
  if (
    !target.pathname.startsWith("/v0/management/") &&
    !target.pathname.startsWith("/v8/management/") &&
    !target.pathname.startsWith("/admin/") &&
    !target.pathname.startsWith("/api/codex-auth/") &&
    // The catalog is a management surface too: the gateway rejects an
    // unauthenticated `/v1/models` with 401, and the shell holds its key in the
    // secret store rather than in `relayKey`, so leaving this path out made
    // every model read anonymous. On mobile that meant the catalog silently
    // came back empty, and each poll spent one of the gateway's failed-auth
    // attempts.
    target.pathname !== "/v1/models"
  )
    return headers;
  const native = window.__MAHOQUOT_MANAGEMENT__;
  // The mobile shell injects no bridge, so fall back to the committed endpoint.
  const endpoint = native?.endpoint ?? storedGatewayEndpoint();
  let endpointOrigin: string;
  try {
    if (!endpoint) return headers;
    endpointOrigin = new URL(endpoint).origin;
  } catch {
    return headers;
  }
  if (target.origin !== endpointOrigin) return headers;
  const stripAuth = (): Record<string, string> => {
    const {
      Authorization: _upperAuth,
      authorization: _lowerAuth,
      ...resolved
    } = toHeaderRecord(headers);
    return resolved;
  };
  // A management bridge owns this boundary: its key replaces whatever the
  // caller supplied. Without one, the caller's own header must survive.
  if (native?.key) {
    const resolved = stripAuth();
    resolved.Authorization = `Bearer ${native.key}`;
    return resolved;
  }
  const bridge = tauriInternalsSchema.safeParse(Reflect.get(window, "__TAURI_INTERNALS__"));
  if (!bridge.success) return headers;
  const profile = "default";
  const cacheKey = `${endpoint}\0${profile}`;
  const now = Date.now();
  const epoch = secretCacheEpoch;
  let bridgeCache = secretCacheByInvoke.get(bridge.data.invoke);
  const cached = bridgeCache?.get(cacheKey);
  let result: string | null;
  if (cached && cached.expiresAt > now) {
    result = cached.value;
  } else {
    result = nullableSecretSchema.parse(
      await bridge.data.invoke("read_secret", {
        request: { endpoint, profile, kind: "management_key" },
      }),
    );
    if (epoch === secretCacheEpoch) {
      bridgeCache = secretCacheByInvoke.get(bridge.data.invoke);
      if (!bridgeCache) {
        bridgeCache = new Map();
        secretCacheByInvoke.set(bridge.data.invoke, bridgeCache);
      }
      bridgeCache.set(cacheKey, { value: result, expiresAt: Date.now() + SECRET_CACHE_TTL_MS });
    }
  }
  if (!result) return native ? stripAuth() : headers;
  const resolved = stripAuth();
  resolved.Authorization = `Bearer ${result}`;
  return resolved;
};

/** Runs `fetch` and `read` (the body read) under one deadline, so a gateway
 * that sends headers and then stalls mid-body still times out. */
const requestBody = async <T>(
  url: string,
  headers: HeadersInit,
  init: RequestInit | undefined,
  read: (response: Response) => Promise<T>,
  timeoutMs = REQUEST_TIMEOUT_MS,
): Promise<T> => {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  // A caller-supplied signal must not displace the timeout: both have to be
  // able to abort the request, so the caller's aborts are forwarded into the
  // same controller the timer owns.
  const callerSignal = init?.signal;
  const forwardAbort = () => controller.abort();
  if (callerSignal) {
    if (callerSignal.aborted) controller.abort();
    else callerSignal.addEventListener("abort", forwardAbort, { once: true });
  }
  try {
    const mergedHeaders = {
      ...toHeaderRecord(headers),
      ...toHeaderRecord(init?.headers),
    };
    const response = await fetch(url, {
      ...init,
      signal: controller.signal,
      headers: await managementHeaders(url, mergedHeaders),
    });
    if (!response.ok) {
      if (response.status === 401) clearCachedManagementSecret();
      throw new GatewayError(await describeFailure(response), response.status);
    }
    return await read(response);
  } catch (error) {
    if (controller.signal.aborted && !(callerSignal?.aborted ?? false)) {
      throw new GatewayError(`gateway request timed out after ${timeoutMs}ms`, 0);
    }
    throw error;
  } finally {
    clearTimeout(timer);
    callerSignal?.removeEventListener("abort", forwardAbort);
  }
};

/** An empty body (204, or a 200 with no content) is `null`, not a parse error. */
const requestJson = (
  url: string,
  headers: HeadersInit,
  init?: RequestInit,
  timeoutMs?: number,
): Promise<unknown> =>
  requestBody(
    url,
    headers,
    init,
    async (response) => {
      if (response.status === 204) return null;
      const text = await response.text();
      return text.trim() === "" ? null : (JSON.parse(text) as unknown);
    },
    timeoutMs,
  );

export const createGatewayClients = (baseUrl: string, apiKey: string): GatewayClients => {
  const base = baseUrl.replace(/\/$/, "");
  const authHeaders: Record<string, string> = apiKey ? { Authorization: `Bearer ${apiKey}` } : {};
  const parsedCache = new Map<string, { readonly raw: string; readonly parsed: unknown }>();
  const requestParsed = <T>(
    url: string,
    parse: (payload: unknown) => T,
    options?: RequestOptions,
    timeoutMs?: number,
  ): Promise<T> =>
    requestBody(
      url,
      authHeaders,
      options?.signal ? { signal: options.signal } : undefined,
      async (response) => {
        const raw = response.status === 204 ? "" : await response.text();
        const cacheable = !isUncacheableParsedUrl(url) && raw.length <= PARSED_CACHE_MAX_RAW_LENGTH;
        if (cacheable) {
          const cached = parsedCache.get(url);
          if (cached && cached.raw === raw) {
            parsedCache.delete(url);
            parsedCache.set(url, cached);
            return cached.parsed as T;
          }
        }
        const payload = raw.trim() === "" ? null : (JSON.parse(raw) as unknown);
        const parsed = parse(payload);
        if (cacheable) {
          parsedCache.delete(url);
          if (parsedCache.size >= PARSED_CACHE_MAX) {
            const oldest = parsedCache.keys().next().value;
            if (oldest !== undefined) parsedCache.delete(oldest);
          }
          parsedCache.set(url, { raw, parsed });
        } else {
          parsedCache.delete(url);
        }
        return parsed;
      },
      timeoutMs,
    );
  return {
    admin: {
      stats: async (options?: {
        readonly historyMinutes?: number;
        readonly signal?: AbortSignal;
      }) =>
        requestParsed(
          options?.historyMinutes === undefined
            ? `${base}/admin/stats`
            : `${base}/admin/stats?history_minutes=${options.historyMinutes}`,
          parseAdminStats,
          options,
          STATS_TIMEOUT_MS,
        ),
      health: async (options?: RequestOptions) =>
        requestParsed(`${base}/healthz`, (payload) => GatewayHealthSchema.parse(payload), options),
      warm: async (id) => {
        return WarmupResultSchema.parse(
          await requestJson(
            `${base}/admin/accounts/${encodeURIComponent(id)}/warmup`,
            authHeaders,
            {
              method: "POST",
            },
          ),
        );
      },
      reset: async (id, grantId) => {
        const trimmedGrantId = grantId?.trim();
        await requestJson(`${base}/admin/accounts/${encodeURIComponent(id)}/reset`, authHeaders, {
          method: "POST",
          ...(trimmedGrantId
            ? {
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ grant_id: trimmedGrantId }),
              }
            : {}),
        });
      },
    },
    management: {
      warmupSettings: async () =>
        WarmupSettingsSchema.parse(
          await requestJson(`${base}/v0/management/warmup/settings`, authHeaders),
        ),
      warmupStatus: async () =>
        WarmupStatusResponseSchema.parse(
          await requestJson(`${base}/v0/management/warmup/status`, authHeaders),
        ),
      saveWarmupProvider: async (provider, policy) =>
        WarmupProviderPolicySchema.parse(
          await requestJson(
            `${base}/v0/management/warmup/settings/provider/${encodeURIComponent(provider)}`,
            authHeaders,
            {
              method: "PUT",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify(WarmupProviderPolicySchema.parse(policy)),
            },
          ),
        ),
      saveWarmupAccount: async (id, policy) =>
        WarmupAccountPolicySchema.parse(
          await requestJson(
            `${base}/v0/management/warmup/settings/account/${encodeURIComponent(id)}`,
            authHeaders,
            {
              method: "PUT",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify(WarmupAccountPolicySchema.parse(policy)),
            },
          ),
        ),
      credentials: async (options?: RequestOptions) =>
        requestParsed(
          `${base}/v0/management/auth-files`,
          (payload) => parseAuthFiles(payload).files,
          options,
        ),
      logs: async (limit, options?: RequestOptions) =>
        requestParsed(
          `${base}/v0/management/logs${limit === undefined ? "" : `?limit=${limit}`}`,
          parseLogs,
          options,
        ),
      subscribeLogs: (onRecord, onError) => {
        const controller = new AbortController();
        const url = `${base}/v0/management/logs/stream`;
        let retryTimer: ReturnType<typeof setTimeout> | undefined;
        let retryDelay = 1000;
        const connect = async () => {
          let terminal = false;
          try {
            const headers = await managementHeaders(url, authHeaders);
            if (controller.signal.aborted) return;
            const response = await fetch(url, { headers, signal: controller.signal });
            if (controller.signal.aborted) return;
            if (!response.ok) {
              if (response.status === 401) clearCachedManagementSecret();
              throw new GatewayError(await describeFailure(response), response.status);
            }
            const reader = response.body?.getReader();
            if (!reader) return;
            const decoder = new TextDecoder();
            let buffer = "";
            try {
              for (;;) {
                const chunk = await reader.read();
                if (controller.signal.aborted || chunk.done) break;
                buffer += decoder.decode(chunk.value, { stream: true });
                const frames = buffer.split(/\r?\n\r?\n/);
                buffer = frames.pop() ?? "";
                for (const frame of frames) {
                  const data = frame
                    .split(/\r?\n/)
                    .filter((line) => line.startsWith("data:"))
                    .map((line) => line.slice(5).trimStart())
                    .join("\n");
                  const record = parseLogRecordLine(data);
                  if (record && !controller.signal.aborted) {
                    retryDelay = 1000;
                    onRecord(record);
                  }
                }
              }
            } finally {
              reader.releaseLock();
            }
          } catch (error: unknown) {
            if (!controller.signal.aborted) console.error("Gateway log stream failed", error);
            terminal =
              error instanceof GatewayError && (error.status === 401 || error.status === 403);
          } finally {
            if (!controller.signal.aborted) {
              if (!terminal) {
                retryTimer = setTimeout(() => void connect(), retryDelay);
                retryDelay = Math.min(retryDelay * 2, 30_000);
              }
              onError?.(terminal);
            }
          }
        };
        void connect();
        return () => {
          controller.abort();
          clearTimeout(retryTimer);
        };
      },
      schedulerSettings: async () =>
        SchedulerSettingsSchema.parse(
          await requestJson(`${base}/v0/management/scheduler/settings`, authHeaders),
        ),
      schedulerStatus: async () =>
        SchedulerStatusSchema.parse(
          await requestJson(`${base}/v0/management/scheduler/status`, authHeaders),
        ),
      saveSchedulerSettings: async (patch) =>
        schedulerUpdateResponseSchema.parse(
          await requestJson(`${base}/v0/management/scheduler/settings`, authHeaders, {
            method: "PUT",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(patch),
          }),
        ).scheduler,
      saveSchedulerOrder: async (order) => {
        const response = await requestJson(`${base}/v0/management/scheduler/order`, authHeaders, {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ order }),
        });
        return schedulerOrderResponseSchema.parse(response).order;
      },
      historyStats: async (query = {}, options?: RequestOptions) =>
        requestParsed(
          `${base}/v0/management/history/stats${historyQueryString(query)}`,
          (payload) => HistoryStatsResponseSchema.parse(payload),
          options,
        ),
      historyEvents: async (query = {}, options?: RequestOptions) =>
        requestParsed(
          `${base}/v0/management/history/events${historyQueryString(query)}`,
          (payload) => HistoryEventsResponseSchema.parse(payload),
          options,
        ),
      historyEvent: async (eventId) =>
        HistoryEventDetailResponseSchema.parse(
          await requestJson(
            `${base}/v0/management/history/events/${encodeURIComponent(eventId)}`,
            authHeaders,
          ),
        ).event,
      historyCount: async (query = {}) =>
        z
          .object({ count: z.number().int().nonnegative() })
          .parse(
            await requestJson(
              `${base}/v0/management/history/count${historyQueryString({ ...query, cursor: undefined, limit: undefined })}`,
              authHeaders,
            ),
          ).count,
      clearHistory: async (query = {}) => {
        const queryString = historyQueryString({ ...query, cursor: undefined, limit: undefined });
        const response = z
          .object({ deleted: z.number().int().nonnegative() })
          .parse(
            await requestJson(
              `${base}/v0/management/history/events${queryString}${queryString ? "&" : "?"}confirm=true`,
              authHeaders,
              { method: "DELETE" },
            ),
          );
        return response.deleted;
      },
      // The export secret is collected by the caller; the client never prompts.
      exportHistory: async (format, query, authorization) => {
        const queryString = historyQueryString({ ...query, cursor: undefined, limit: undefined });
        const exportHeaders = {
          ...authHeaders,
          "x-mahoquot-export-authorization": authorization,
        };
        return requestBody(
          `${base}/v0/management/history/export${queryString}${queryString ? "&" : "?"}format=${format}`,
          exportHeaders,
          undefined,
          async (response) => {
            if (format === "json") {
              const document = await response.json();
              return new Blob([JSON.stringify(document)], { type: "application/json" });
            }
            return response.blob();
          },
        );
      },
      historyHealth: async (options?: RequestOptions) =>
        requestParsed(
          `${base}/v0/management/history/health`,
          (payload) => HistoryHealthSchema.parse(payload),
          options,
        ),
      modelPrices: async () =>
        ModelPricesResponseSchema.parse(
          await requestJson(`${base}/v0/management/prices`, authHeaders),
        ).prices,
      saveModelPrice: async (price) =>
        ModelPriceSchema.parse(
          await requestJson(
            `${base}/v0/management/prices/${encodeURIComponent(price.model)}`,
            authHeaders,
            {
              method: "PUT",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({
                version: price.version,
                "input-per-million": price["input-per-million"],
                "output-per-million": price["output-per-million"],
                "cached-input-per-million": price["cached-input-per-million"],
                "effective-from-ms": price["effective-from-ms"],
              }),
            },
          ),
        ),
      configYaml: async () =>
        requestBody(`${base}/v0/management/config.yaml`, authHeaders, undefined, (response) =>
          response.text(),
        ),
      saveConfigYaml: async (yaml) => {
        await requestJson(`${base}/v0/management/config.yaml`, authHeaders, {
          method: "PUT",
          headers: { "Content-Type": "application/yaml" },
          body: yaml,
        });
      },
      createGenericCredential: async (input) => {
        const slug = input.provider.replace(/[^a-z0-9-]+/gi, "-").toLowerCase();
        await requestJson(`${base}/v0/management/auth-files`, authHeaders, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            name: `generic-${slug}-${Date.now()}.json`,
            content: {
              type: "generic",
              provider: input.provider,
              label: input.label,
              adapter: input.adapter,
              base_url: input.baseUrl,
              api_key: input.apiKey,
              models: input.models,
              static_headers: input.staticHeaders,
              disabled: false,
            },
          }),
        });
      },
      importCommandCode: async (apiKey, label) => {
        await requestJson(`${base}/v0/management/command-code/import`, authHeaders, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ api_key: apiKey, label }),
        });
      },
      importLocalTrae: async () => {
        await requestJson(`${base}/v0/management/trae/import-local`, authHeaders, {
          method: "POST",
        });
      },
      importClineLogin: async () => {
        await requestJson(`${base}/v0/management/cline/import`, authHeaders, {
          method: "POST",
        });
      },
      importDevinCli: async (payload = {}) => {
        const body: Record<string, string> = {};
        if (payload.identity) body.identity = payload.identity;
        if (payload.identity_slug) body.identity_slug = payload.identity_slug;
        if (payload.label) body.label = payload.label;
        const result = await requestJson(`${base}/v0/management/devin/import-cli`, authHeaders, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(body),
        });
        return DevinCliImportResponseSchema.parse(result);
      },
      refreshDevinModels: async (identitySlug?: string) => {
        const query = identitySlug ? `?identity_slug=${encodeURIComponent(identitySlug)}` : "";
        const result = await requestJson(
          `${base}/v0/management/devin/models/refresh${query}`,
          authHeaders,
          { method: "POST" },
        );
        return DevinModelRefreshResponseSchema.parse(result);
      },
      getDevinModelsStatus: async () => {
        const result = await requestJson(`${base}/v0/management/devin/models/status`, authHeaders, {
          method: "GET",
        });
        return DevinModelsStatusResponseSchema.parse(result);
      },
      importCredential: async (name, content) => {
        await requestJson(`${base}/v0/management/auth-files`, authHeaders, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ name, content }),
        });
      },
      importVertexServiceAccount: async (document) => {
        await requestJson(`${base}/v0/management/vertex/import`, authHeaders, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ file: document }),
        });
      },
      // The refresh waits on every account's upstream quota call, so it is not
      // a normal management deadline. Without the stats budget this always
      // aborted at 20s and the browser fallback could never refresh at all.
      usageRefresh: async () => {
        await requestJson(
          `${base}/admin/usage/refresh`,
          authHeaders,
          { method: "POST" },
          STATS_TIMEOUT_MS,
        );
      },
      registryModels: async () =>
        parseRegistryModels(
          await requestJson(`${base}/v0/management/model-registry/models`, authHeaders),
        ).models,
      excludedModels: async () =>
        excludedModelsResponseSchema.parse(
          await requestJson(`${base}/v0/management/oauth-excluded-models`, authHeaders),
        ),
      // The endpoint reads the bare map and falls back to an empty document for
      // anything else, so a wrapped body would silently disable every model.
      saveExcludedModels: async (excluded) => {
        await requestJson(`${base}/v0/management/oauth-excluded-models`, authHeaders, {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(ExcludedModelsSchema.parse(excluded)),
        });
      },
      codexCreditsOptIn: async () =>
        codexCreditsOptInListSchema.parse(
          await requestJson(`${base}/v0/management/accounts/credits`, authHeaders),
        ),
      setCodexCreditsOptIn: async (id, enabled) =>
        codexCreditsAccountAckSchema.parse(
          await requestJson(`${base}/v0/management/accounts/credits`, authHeaders, {
            method: "PUT",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ id, credits_after_limit: enabled }),
          }),
        ),
      setCodexCreditsOptInAll: async (enabled) =>
        codexCreditsAllAckSchema.parse(
          await requestJson(`${base}/v0/management/accounts/credits`, authHeaders, {
            method: "PUT",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ all: enabled }),
          }),
        ),
      removeCredential: async (name) => {
        await requestJson(
          `${base}/v0/management/auth-files?name=${encodeURIComponent(name)}`,
          authHeaders,
          { method: "DELETE" },
        );
      },
      setCredentialDisabled: async (name, disabled) => {
        await requestJson(`${base}/v0/management/auth-files/status`, authHeaders, {
          method: "PATCH",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ name, disabled }),
        });
      },
      saveCredentialOrder: async (names) =>
        credentialOrderAckSchema.parse(
          await requestJson(`${base}/v0/management/auth-files/order`, authHeaders, {
            method: "PUT",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ names }),
          }),
        ).names,
      beginProviderAuth: async (provider, credentialName) => {
        const endpoint: Record<string, string> = {
          codex: "codex-auth-url",
          antigravity: "antigravity-auth-url",
          "google-ai-ultra": "google-ai-ultra-auth-url",
          claude: "anthropic-auth-url",
          cursor: "cursor-auth-url",
          kimi: "kimi-auth-url",
          "kimi-ai": "kimi-ai-auth-url",
          qwen: "qwen-auth-url",
          nous: "nous-auth-url",
          "github-copilot": "github-copilot-auth-url",
          "command-code": "command-code-auth-url",
          xai: "xai-auth-url",
          devin: "devin-auth-url",
        };
        const route = endpoint[provider];
        if (!route) throw new GatewayError(`Unsupported provider: ${provider}`, 400);
        return providerAuthStartSchema.parse(
          await requestJson(
            `${base}/v0/management/${route}${credentialName ? `?credential_name=${encodeURIComponent(credentialName)}` : ""}`,
            authHeaders,
          ),
        );
      },
      providerAuthStatus: async (state) =>
        providerAuthStatusSchema.parse(
          await requestJson(
            `${base}/v0/management/get-auth-status?state=${encodeURIComponent(state)}`,
            authHeaders,
          ),
        ),
      submitProviderAuthCode: async (state, code) => {
        await requestBody(
          `${base}/v0/management/oauth-callback?${new URLSearchParams({ state, code })}`,
          authHeaders,
          undefined,
          async () => undefined,
        );
      },
      scalar: async (path, options?: RequestOptions) =>
        requestParsed(
          `${base}/v0/management/${scalarPath(path)}`,
          (payload) => scalarRecordSchema.parse(payload),
          options,
        ),
      saveScalar: async (path, value) => {
        await requestJson(`${base}/v0/management/${scalarPath(path)}`, authHeaders, {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ value }),
        });
      },
      models: async (options?: RequestOptions) =>
        requestParsed(`${base}/v1/models`, (payload) => parseGatewayModels(payload).data, options),
      modelDetail: async (id: string) => {
        const response = await requestJson(
          `${base}/v1/models/${encodeURIComponent(id)}`,
          authHeaders,
        );
        return GatewayModelEntrySchema.parse(response);
      },
      modelRegistryStatus: async (options?: RequestOptions) =>
        requestParsed(`${base}/v0/management/model-registry`, parseModelRegistryStatus, options),
      refreshModelRegistry: async () =>
        ModelRegistryRefreshResponseSchema.parse(
          await requestJson(`${base}/v0/management/model-registry`, authHeaders, {
            method: "POST",
          }),
        ),
      scopedKeys: async (options?: RequestOptions) =>
        requestParsed(`${base}/v0/management/scoped-keys`, parseScopedKeys, options),
      createScopedKey: async (payload) =>
        CreateScopedKeyResponseSchema.parse(
          await requestJson(`${base}/v0/management/scoped-keys`, authHeaders, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(payload),
          }),
        ),
      patchScopedKey: async (id, payload) =>
        PatchScopedKeyResponseSchema.parse(
          await requestJson(
            `${base}/v0/management/scoped-keys/${encodeURIComponent(id)}`,
            authHeaders,
            {
              method: "PATCH",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify(payload),
            },
          ),
        ).key,
      deleteScopedKey: async (id) => {
        await requestJson(
          `${base}/v0/management/scoped-keys/${encodeURIComponent(id)}`,
          authHeaders,
          { method: "DELETE" },
        );
      },
    },
  };
};

const extractModelIds = (payload: unknown): readonly string[] => {
  let rawList: unknown[] = [];
  if (Array.isArray(payload)) {
    rawList = payload;
  } else if (payload && typeof payload === "object") {
    const candidate = payload as { data?: unknown; models?: unknown };
    if (Array.isArray(candidate.data)) {
      rawList = candidate.data;
    } else if (Array.isArray(candidate.models)) {
      rawList = candidate.models;
    }
  }

  const seen = new Set<string>();
  const ids: string[] = [];
  for (const item of rawList) {
    let id: string | undefined;
    if (typeof item === "string" && item.trim()) {
      id = item.trim();
    } else if (item && typeof item === "object") {
      const entry = item as { id?: unknown; name?: unknown };
      if (typeof entry.id === "string" && entry.id.trim()) {
        id = entry.id.trim();
      } else if (typeof entry.name === "string" && entry.name.trim()) {
        id = entry.name.trim();
      }
    }
    if (id && !seen.has(id)) {
      seen.add(id);
      ids.push(id);
    }
  }
  return ids;
};

/** Cline's own API base. The public `/v1/models` catalog carries only vendor
 * slugs; the `cline-*` lists live behind this base's recommended-models route. */
export const CLINE_API_BASE_URL = "https://api.cline.bot/api/v1";

/** Section ids from Cline's remote model list, keyed by the section the
 * endpoint returns. Every list is read live: a hardcoded copy here goes stale
 * the moment upstream adds or retires a model. */
export interface ClineModelLists {
  readonly recommended: readonly string[];
  readonly free: readonly string[];
  readonly clinePass: readonly string[];
  readonly clineCloud: readonly string[];
}

export const fetchClineModelLists = async (): Promise<ClineModelLists> => {
  const response = await fetch(`${CLINE_API_BASE_URL}/ai/cline/recommended-models`, {
    signal: AbortSignal.timeout(REQUEST_TIMEOUT_MS),
  });
  if (!response.ok) {
    throw new GatewayError(await describeFailure(response), response.status);
  }
  const payload = (await response.json()) as unknown;
  const section = (key: keyof ClineModelLists): readonly string[] => {
    if (!payload || typeof payload !== "object") return [];
    return extractModelIds((payload as Record<string, unknown>)[key]);
  };
  return {
    recommended: section("recommended"),
    free: section("free"),
    clinePass: section("clinePass"),
    clineCloud: section("clineCloud"),
  };
};

export const discoverProviderModels = async (
  baseUrl: string,
  apiKey?: string,
  staticHeaders?: Readonly<Record<string, string>>,
): Promise<readonly string[]> => {
  const cleanBase = baseUrl.replace(/\/+$/, "");
  const url = cleanBase.endsWith("/v1") ? `${cleanBase}/models` : `${cleanBase}/v1/models`;
  const headers: Record<string, string> = {
    ...staticHeaders,
  };
  if (apiKey?.trim()) {
    headers.Authorization = `Bearer ${apiKey.trim()}`;
  }
  const response = await fetch(url, { headers, signal: AbortSignal.timeout(REQUEST_TIMEOUT_MS) });
  if (!response.ok) {
    throw new GatewayError(await describeFailure(response), response.status);
  }
  const data = (await response.json()) as unknown;
  return extractModelIds(data);
};
