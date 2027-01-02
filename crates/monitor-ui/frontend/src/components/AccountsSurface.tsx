import { AlertTriangle, GripVertical, MoreHorizontal } from "lucide-react";
import { type MouseEvent, useLayoutEffect, useRef, useState } from "react";
import type { NormalizedAccount } from "../lib/accounts";
import { extractDevinSlug } from "../lib/accounts";
import { blocks } from "../lib/pending";
import { clinePoolQuotaSummary, formatQuotaPercent } from "../lib/quota-rows";
import type { DevinAccountStatus, GatewayModelEntry, ModelRegistryStatus } from "../lib/schemas";
import { CLINE_QUOTA_DISPLAY_DEFAULT } from "../lib/storage";
import { AccountCard, HealthBadge } from "./AccountCard";
import type { ContextMenuItem } from "./ContextMenu";
import { ProviderGlyph, providerLabel } from "./ProviderGlyph";
import {
  AccountWarmupControls,
  ProviderWarmupControls,
  type WarmupControlsState,
  WarmupDialog,
} from "./WarmupControls";
import { Stack } from "./layout";
import { Button } from "./ui";

export { HealthBadge, ProviderGlyph, providerLabel };

const resetClockLabel = (unixSecs: number): string =>
  new Date(unixSecs * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });

/**
 * Opt-in credit-spend policy state owned by App.tsx. `credits` stays optional
 * so surfaces render unchanged when the gateway does not expose the policy;
 * absent flags read as off (the default).
 */
export interface CreditSpendProps {
  readonly flags: Readonly<Record<string, boolean | undefined>>;
  /** Active mutation key: `credits:<accountId>` while one card's write is in flight. */
  readonly pending: string;
  readonly onToggleAccount: (account: NormalizedAccount, enabled: boolean) => void | Promise<void>;
}

export const accountMenuItems = (account: NormalizedAccount): ContextMenuItem[] => {
  const identifier = account.runtimeId ?? account.credentialName;
  const items: ContextMenuItem[] = [
    {
      label: "Copy account name",
      run: () => void navigator.clipboard.writeText(account.label).catch(() => {}),
    },
  ];
  if (identifier) {
    items.push({
      label: "Copy account ID",
      run: () => void navigator.clipboard.writeText(identifier).catch(() => {}),
    });
  }
  return items;
};

export interface AccountsSurfaceProps {
  readonly credits?: CreditSpendProps | undefined;
  readonly warmup?: WarmupControlsState | undefined;
  readonly onToggleReserve?: (account: NormalizedAccount, active: boolean) => void | Promise<void>;
  readonly accounts: readonly NormalizedAccount[];
  /** Initial inventory readiness; retain existing rows during refresh. */
  readonly inventoryState?: "loading" | "ready" | "error";
  readonly providers: readonly string[];
  readonly selectedProvider?: string | undefined;
  readonly visibleAccounts: readonly NormalizedAccount[];
  readonly pending: string;
  readonly showRemaining?: boolean;
  /** Bare slugs of Cline models whose daily bucket renders (Settings). */
  readonly clineQuotaDisplay?: readonly string[] | undefined;
  readonly credentialsError?: string | undefined;
  readonly dragging?: string | undefined;
  readonly confirmRemove?: string | undefined;
  readonly gatewayModels?: readonly GatewayModelEntry[] | undefined;
  readonly modelRegistryStatus?: ModelRegistryStatus | null | undefined;
  readonly devinStatusBySlug?: Readonly<Record<string, DevinAccountStatus>> | undefined;
  readonly onSelectProvider: (provider: string) => void;
  readonly onRunAccountAction: (
    action: "warm" | "reset",
    account: NormalizedAccount,
    options?: { readonly grantId?: string },
  ) => void | Promise<void>;
  readonly onRefresh: (account?: NormalizedAccount) => void | Promise<void>;
  readonly onSetCredentialDisabled: (
    account: NormalizedAccount,
    disabled: boolean,
  ) => void | Promise<void>;
  readonly onReauthenticate: (account: NormalizedAccount) => void | Promise<void>;
  readonly onReimportCredential?: (account: NormalizedAccount) => void | Promise<void>;
  readonly onRefreshDiscovery?: (account: NormalizedAccount) => void | Promise<void>;
  readonly onRemoveCredential: (account: NormalizedAccount) => void | Promise<void>;
  readonly onSetConfirmRemove: (accountId: string) => void;
  readonly onMoveCredential: (
    account: NormalizedAccount,
    direction: -1 | 1,
  ) => void | Promise<void>;
  readonly onDropCredential: (target: NormalizedAccount) => void | Promise<void>;
  readonly onSetDragging: (credentialName: string) => void;
  readonly onContextMenu: (event: MouseEvent, account: NormalizedAccount) => void;
  readonly onProviderContextMenu?: (event: MouseEvent, provider: string) => void;
  readonly onMoveProvider?: (provider: string, direction: -1 | 1) => void;
  readonly onDropProvider?: (source: string, target: string) => void;
}

/**
 * Keeps the provider strip showing cards: a roster that shrinks (gateway
 * switch, filtered inventory) can leave the scroll offset past its new maximum,
 * which paints an empty band with every card parked off-screen. Returns the
 * offset the strip should settle on so the selected card stays reachable.
 */
export const clampProviderStrip = (
  scrollLeft: number,
  scrollWidth: number,
  clientWidth: number,
): number => Math.min(Math.max(0, scrollLeft), Math.max(0, scrollWidth - clientWidth));

export const AccountsSurface = ({
  credits,
  warmup,
  onToggleReserve,
  accounts,
  inventoryState = "ready",
  providers,
  selectedProvider,
  visibleAccounts,
  pending,
  showRemaining = true,
  clineQuotaDisplay = CLINE_QUOTA_DISPLAY_DEFAULT,
  credentialsError,
  dragging,
  confirmRemove,
  devinStatusBySlug,
  onSelectProvider,
  onRunAccountAction,
  onRefresh,
  onSetCredentialDisabled,
  onReauthenticate,
  onReimportCredential,
  onRefreshDiscovery,
  onRemoveCredential,
  onSetConfirmRemove,
  onMoveCredential,
  onDropCredential,
  onSetDragging,
  onContextMenu,
  onProviderContextMenu,
  onMoveProvider,
  onDropProvider,
}: AccountsSurfaceProps) => {
  const draggingProviderId = useRef("");
  const stripRef = useRef<HTMLDivElement | null>(null);
  const rosterSignature = useRef("");
  const [draggingProvider, setDraggingProvider] = useState("");
  const setDraggingProviderId = (id: string) => {
    draggingProviderId.current = id;
    setDraggingProvider(id);
  };
  const popupAccount =
    warmup?.selection?.type === "account"
      ? accounts.find((account) => account.id === warmup.selection?.id)
      : undefined;
  const popupProvider = warmup?.selection?.type === "provider" ? warmup.selection.id : undefined;
  const sections =
    selectedProvider === "claude"
      ? [
          {
            title: "Subscriptions",
            items: visibleAccounts.filter((a) => a.authKind === "subscription"),
          },
          { title: "API keys", items: visibleAccounts.filter((a) => a.authKind === "api_key") },
          { title: "", items: visibleAccounts.filter((a) => !a.authKind) },
        ]
      : [{ title: "", items: visibleAccounts }];
  const poolSummary =
    selectedProvider === "cline"
      ? clinePoolQuotaSummary(accounts, Date.now(), clineQuotaDisplay)
      : [];
  // One pass over the inventory feeds every tab's count, health dot, and
  // accessible name; re-filtering per attribute scanned the whole list three
  // times per tab on every render.
  const providerTabStats = new Map<string, { total: number; healthy: number }>();
  for (const account of accounts) {
    const stats = providerTabStats.get(account.provider) ?? { total: 0, healthy: 0 };
    stats.total += 1;
    if (account.health === "healthy") stats.healthy += 1;
    providerTabStats.set(account.provider, stats);
  }
  const providersKey = providers.join("\0");
  // Runs before paint so a shrunk roster never flashes the stale offset. The
  // roster signature comes from the DOM rather than props: a poll round that
  // republishes the same providers must not yank a strip the user scrolled.
  useLayoutEffect(() => {
    void providersKey;
    void selectedProvider;
    const strip = stripRef.current;
    if (!strip) return;
    const checked = strip.querySelector<HTMLInputElement>('input[name="provider"]:checked');
    const signature = `${strip.childElementCount}:${checked?.value ?? ""}`;
    const rosterChanged = signature !== rosterSignature.current;
    rosterSignature.current = signature;
    const clamped = clampProviderStrip(strip.scrollLeft, strip.scrollWidth, strip.clientWidth);
    if (clamped === strip.scrollLeft) {
      if (!rosterChanged) return;
    } else {
      strip.scrollLeft = clamped;
    }
    // A correct offset can still park the window away from the selected card;
    // after a roster change, put it back in view.
    const card = checked?.parentElement;
    if (!card) return;
    const cardBox = card.getBoundingClientRect();
    const stripBox = strip.getBoundingClientRect();
    if (cardBox.width === 0) return;
    const settled = strip.scrollLeft;
    if (cardBox.left < stripBox.left) strip.scrollLeft = settled - (stripBox.left - cardBox.left);
    else if (cardBox.right > stripBox.right)
      strip.scrollLeft = settled + (cardBox.right - stripBox.right);
  }, [providersKey, selectedProvider]);
  return (
    <Stack className="content accounts">
      <div className="provider-tabs" role="radiogroup" aria-label="Providers" ref={stripRef}>
        {providers.map((item) => {
          const stats = providerTabStats.get(item) ?? { total: 0, healthy: 0 };
          const reorderable = Boolean(onDropProvider);
          return (
            <label
              className="provider-tab"
              key={item}
              data-provider={item}
              draggable={reorderable ? true : undefined}
              data-dragging={draggingProvider === item ? "true" : undefined}
              title={reorderable ? "Drag to reorder" : undefined}
              onContextMenu={(event) => onProviderContextMenu?.(event, item)}
              onDragStart={(event) => {
                if (!reorderable) return;
                if (event.dataTransfer) {
                  event.dataTransfer.effectAllowed = "move";
                  event.dataTransfer.setData("text/plain", item);
                }
                setDraggingProviderId(item);
              }}
              onDragOver={(event) => {
                const source = draggingProviderId.current;
                if (source && source !== item) event.preventDefault();
              }}
              onDrop={(event) => {
                event.preventDefault();
                const source = draggingProviderId.current;
                setDraggingProviderId("");
                if (source && source !== item) onDropProvider?.(source, item);
              }}
              onDragEnd={() => setDraggingProviderId("")}
            >
              <input
                type="radio"
                name="provider"
                value={item}
                aria-label={`${providerLabel(item)} ${stats.total} account${stats.total === 1 ? "" : "s"}`}
                checked={selectedProvider === item}
                onChange={(event) => onSelectProvider(event.currentTarget.value)}
                onKeyDown={(event) => {
                  if (
                    onProviderContextMenu &&
                    (event.key === "ContextMenu" || (event.shiftKey && event.key === "F10"))
                  ) {
                    event.preventDefault();
                    event.currentTarget.dispatchEvent(
                      new window.MouseEvent("contextmenu", { bubbles: true, cancelable: true }),
                    );
                    return;
                  }
                  if (!onMoveProvider || !event.altKey) return;
                  if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
                  event.preventDefault();
                  onMoveProvider(item, event.key === "ArrowLeft" ? -1 : 1);
                }}
              />
              <span className="provider-tab-content">
                {reorderable ? (
                  <GripVertical className="provider-tab-grip" aria-hidden="true" size={12} />
                ) : null}
                <span className="provider-tab-icon">
                  <ProviderGlyph provider={item} />
                </span>
                <strong>{providerLabel(item)}</strong>
                <span className="provider-count">{stats.total}</span>
                <i className={stats.healthy > 0 ? "healthy" : ""} />
              </span>
              {onProviderContextMenu && selectedProvider === item ? (
                <button
                  type="button"
                  className="provider-tab-menu"
                  aria-label={`${providerLabel(item)} options`}
                  aria-haspopup="menu"
                  onClick={(event) => {
                    event.preventDefault();
                    onProviderContextMenu(event, item);
                  }}
                >
                  <MoreHorizontal size={14} aria-hidden="true" />
                </button>
              ) : null}
            </label>
          );
        })}
      </div>
      {credentialsError ? (
        <div className="state-panel warning">
          <AlertTriangle /> Credential inventory unavailable, so adding, removing, and
          re-authenticating are disabled: {credentialsError}
        </div>
      ) : null}
      {warmup ? (
        <>
          {selectedProvider ? (
            <Button
              size="sm"
              aria-label={`Warm settings for provider ${selectedProvider}`}
              onClick={() => warmup.onOpen("provider", selectedProvider)}
            >
              Warm settings · {providerLabel(selectedProvider)}
            </Button>
          ) : null}
          {popupProvider || popupAccount ? (
            <WarmupDialog
              title={`Warm settings for ${popupProvider ? `provider ${providerLabel(popupProvider)}` : popupAccount?.label}`}
              onClose={warmup.onClose}
              returnFocus={warmup.returnFocus}
              footer={
                popupProvider ? (
                  <>
                    <Button size="sm" variant="ghost" onClick={warmup.onClose}>
                      Cancel
                    </Button>
                    <Button
                      size="sm"
                      disabled={warmup.pending}
                      onClick={() => warmup.onSaveProvider(popupProvider)}
                    >
                      Save
                    </Button>
                  </>
                ) : popupAccount ? (
                  <>
                    <Button
                      size="sm"
                      disabled={
                        !popupAccount.runtimeId ||
                        blocks(pending, "account", popupAccount.id) ||
                        popupAccount.health !== "healthy" ||
                        warmup.status?.accounts[popupAccount.runtimeId]?.capability !== "supported"
                      }
                      title={
                        popupAccount.health !== "healthy"
                          ? `Cannot warm up account in ${popupAccount.health} status. It will warm up automatically when healthy.`
                          : undefined
                      }
                      onClick={() => void onRunAccountAction("warm", popupAccount)}
                    >
                      Run warmup now
                    </Button>
                    <div style={{ display: "flex", gap: "8px" }}>
                      <Button size="sm" variant="ghost" onClick={warmup.onClose}>
                        Cancel
                      </Button>
                      <Button
                        size="sm"
                        disabled={!popupAccount.runtimeId || warmup.pending}
                        onClick={() =>
                          popupAccount.runtimeId && warmup.onSaveAccount(popupAccount.runtimeId)
                        }
                      >
                        Save
                      </Button>
                    </div>
                  </>
                ) : null
              }
            >
              <div className="warmup-dialog-body-inner">
                {warmup.error ? (
                  <div className="state-panel warning" role="alert">
                    Warmup unavailable: {warmup.error}
                  </div>
                ) : null}
                {popupProvider ? (
                  <ProviderWarmupControls
                    provider={popupProvider}
                    warmup={warmup}
                    models={[
                      ...new Set(
                        accounts
                          .filter((account) => account.provider === popupProvider)
                          .flatMap((account) =>
                            account.runtimeId
                              ? (warmup.status?.accounts[account.runtimeId]?.available_models ?? [])
                              : [],
                          ),
                      ),
                    ]}
                  />
                ) : null}
                {popupAccount ? (
                  <AccountWarmupControls
                    id={popupAccount.runtimeId}
                    label={popupAccount.label}
                    provider={popupAccount.provider}
                    warmup={warmup}
                  />
                ) : null}
              </div>
            </WarmupDialog>
          ) : null}
        </>
      ) : null}

      {selectedProvider === "cline" && poolSummary.length > 0 && (
        <div
          className="state-panel pool-quota"
          data-testid="cline-pool-quota-summary"
          aria-label="Cline pool quota summary"
        >
          <div>Cline pool · all {poolSummary[0]?.total ?? 0} accounts · quota estimated</div>
          {poolSummary.map((summary) => {
            const total = Math.max(1, summary.total);
            const segment = (count: number) => `${(count / total) * 100}%`;
            return (
              <div
                key={summary.model}
                className="quota-row pool-quota-row"
                title={`measured sum ${formatQuotaPercent(summary.remainingSumPercent)}%`}
              >
                <span className="quota-name">{summary.model}</span>
                <span className="quota-track pool-quota-track" aria-hidden="true">
                  <i data-tone="ok" style={{ width: segment(summary.available) }} />
                  <i data-tone="idle" style={{ width: segment(summary.unmeasured) }} />
                  <i data-tone="bad" style={{ width: segment(summary.exhausted) }} />
                </span>
                <span className="quota-meta">
                  <strong>{summary.available} available</strong>
                  <small>
                    {summary.unmeasured} unknown · {summary.exhausted} unavailable
                  </small>
                  {summary.nextResetAtUnix !== null ? (
                    <small>resets {resetClockLabel(summary.nextResetAtUnix)}</small>
                  ) : null}
                </span>
              </div>
            );
          })}
        </div>
      )}

      {sections.map(
        ({ title, items }) =>
          items.length > 0 && (
            <div className="account-list" key={title}>
              {title && <h3 className="account-kind-title">{title}</h3>}
              {items.map((account) => {
                const isDevin = account.provider === "devin";
                const devinSlug = isDevin ? account.identitySlug || extractDevinSlug(account) : "";
                const statusEntry =
                  isDevin && devinStatusBySlug ? devinStatusBySlug[devinSlug] : undefined;
                const hasDiscoveryError = Boolean(
                  statusEntry?.error ||
                    (account.lastError && /model|discover/i.test(account.lastError.message)),
                );
                const devinModels = isDevin ? (statusEntry?.models ?? account.models) : undefined;
                const discoveryState = isDevin
                  ? hasDiscoveryError
                    ? ("error" as const)
                    : statusEntry?.status === "stale" || statusEntry?.stale
                      ? ("stale" as const)
                      : statusEntry?.status === "uninitialized"
                        ? ("never_loaded" as const)
                        : devinModels === undefined
                          ? ("unknown" as const)
                          : devinModels.length === 0
                            ? ("empty" as const)
                            : ("available" as const)
                  : undefined;

                return (
                  <AccountCard
                    key={account.id}
                    account={account}
                    clineQuotaDisplay={clineQuotaDisplay}
                    credits={
                      credits && account.provider === "codex"
                        ? {
                            enabled: credits.flags[account.id] === true,
                            pending: credits.pending === `credits:${account.id}`,
                            onToggle: (enabled) => credits.onToggleAccount(account, enabled),
                          }
                        : undefined
                    }
                    warmup={warmup}
                    pending={pending}
                    showRemaining={showRemaining}
                    dragging={dragging}
                    confirmRemove={confirmRemove}
                    devinModels={devinModels}
                    discoveryState={discoveryState}
                    onRunAccountAction={onRunAccountAction}
                    onToggleReserve={onToggleReserve}
                    onRefresh={onRefresh}
                    onSetCredentialDisabled={onSetCredentialDisabled}
                    onReauthenticate={onReauthenticate}
                    onReimportCredential={onReimportCredential}
                    onRefreshDiscovery={onRefreshDiscovery}
                    onRemoveCredential={onRemoveCredential}
                    onSetConfirmRemove={onSetConfirmRemove}
                    onMoveCredential={onMoveCredential}
                    onDropCredential={onDropCredential}
                    onSetDragging={onSetDragging}
                    onContextMenu={onContextMenu}
                  />
                );
              })}
            </div>
          ),
      )}
      {!visibleAccounts.length ? (
        <output
          className="state-panel"
          data-inventory-state={inventoryState}
          aria-busy={inventoryState === "loading"}
        >
          {accounts.length
            ? "No accounts match this filter."
            : inventoryState === "loading"
              ? "Loading accounts…"
              : inventoryState === "error" || credentialsError
                ? "Account inventory unavailable."
                : "No accounts or credentials found."}
        </output>
      ) : null}
    </Stack>
  );
};
