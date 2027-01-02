import {
  AlertTriangle,
  GripVertical,
  KeyRound,
  MoreHorizontal,
  Power,
  RefreshCw,
  RotateCcw,
  Shield,
  Sparkles,
  Square,
  SquareCheck,
  Trash2,
  X,
} from "lucide-react";
import {
  Fragment,
  type MouseEvent,
  type KeyboardEvent as ReactKeyboardEvent,
  type ReactNode,
  memo,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { createPortal } from "react-dom";
import {
  type NormalizedAccount,
  type ResetCreditView,
  formatResetTime,
  hasQuotaRefreshError,
  isClaudeSubscriptionAccount,
} from "../lib/accounts";
import { computeAnchoredPosition } from "../lib/floating";
import { blocks, pendingKey } from "../lib/pending";
import { getPlanTierColor } from "../lib/plan-tier";
import { usePollText } from "../lib/poll-live";
import { formatQuotaPercent, quotaCountdownText, quotaDisplay, quotaRows } from "../lib/quota-rows";
import { quotaTone } from "../lib/quota-tone";
import { relayPlanLabel } from "../lib/relay-plans";
import type { Usage, WarmupAccountStatus } from "../lib/schemas";
import { CLINE_QUOTA_DISPLAY_DEFAULT } from "../lib/storage";
import { AccountResetCredits } from "./AccountResetCredits";
import { type AccountCreditsControl, CreditBalanceRow } from "./CreditsSpendControls";
import { ProviderGlyph } from "./ProviderGlyph";
import type { WarmupControlsState } from "./WarmupControls";
import { Badge, Button, Card } from "./ui";

const compact = new Intl.NumberFormat("en", {
  notation: "compact",
  maximumFractionDigits: 2,
});

export const HealthBadge = ({ account }: { readonly account: NormalizedAccount }) => {
  const tone =
    account.health === "healthy"
      ? "ok"
      : account.health === "cooldown" || account.health === "auth_required"
        ? "warn"
        : account.health === "disabled"
          ? "neutral"
          : "bad";
  return (
    <Badge tone={tone}>
      {account.health === "auth_required" ? "auth required" : account.health.replace("_", " ")}
    </Badge>
  );
};

export const WarmupBadge = ({
  status,
  health,
}: {
  readonly status: WarmupAccountStatus | undefined;
  readonly health?: string;
}) => {
  // Only show Warmed badge if quota window is active AND account is in healthy status
  if (!status?.window_active || health !== "healthy") return null;
  const resetTimeStr = status.window_reset_at
    ? new Date(status.window_reset_at * 1000).toLocaleTimeString()
    : null;
  const title = resetTimeStr
    ? `Warmed: quota window active (resets at ${resetTimeStr})`
    : "Warmed: quota window active";

  return (
    <Badge tone="ok" title={title}>
      <Sparkles size={11} style={{ marginRight: 3, verticalAlign: "-1px" }} />
      Warmed
    </Badge>
  );
};

export const QuotaFreshnessBadge = ({ usage }: { readonly usage?: Usage | null }) => {
  if (!usage) return null;
  if (usage.refresh_status === "stale") {
    const timeStr = usage.refreshed_at_unix
      ? new Date(usage.refreshed_at_unix * 1000).toLocaleTimeString()
      : null;
    return (
      <Badge
        tone="warn"
        data-testid="quota-stale-badge"
        title={timeStr ? `Quota last refreshed at ${timeStr}` : "Quota data may be stale"}
      >
        Stale quota
      </Badge>
    );
  }
  if (usage.refresh_status === "rate_limited") {
    return (
      <Badge
        tone="warn"
        data-testid="quota-rate-limited-badge"
        title="Quota refresh was rate limited by the provider"
      >
        Quota rate limited
      </Badge>
    );
  }
  if (
    usage.refresh_status === "error" ||
    (usage.last_refresh_error && usage.last_refresh_error.length > 0)
  ) {
    return (
      <Badge
        tone="bad"
        data-testid="quota-refresh-error-badge"
        title={usage.last_refresh_error || "Quota refresh failed"}
      >
        Refresh failed
      </Badge>
    );
  }
  return null;
};

// Bars kept from before a failed refresh are history, not the account's
// current allowance; the caption says when they were last true.
const lastReportedLabel = (usage?: Usage | null): string => {
  const at = usage?.refreshed_at_unix ?? usage?.observed_at_unix;
  if (!at) return "Last reported values; current quota unknown";
  const ago = formatResetTime(Math.max(0, Math.floor(Date.now() / 1000) - at));
  return `Last reported ${ago} ago; current quota unknown`;
};

// Throttling, upstream outages and timeouts clear on their own and are already
// summarized by the health and freshness badges; they never earn an error row.
const TRANSIENT_ERROR_PATTERN =
  /rate.?limit|too many requests|overloaded|unavailable|time(?:d)?[\s-]?out|\b(?:408|429|5\d\d)\b/i;
const ACTIONABLE_ERROR_PATTERN =
  /unauthori[sz]ed|forbidden|\bauth(?:entication|orization)?\b|credential|api[\s_-]?key|login|sign[\s-]?in|config|schema|expired|revoked/i;

const isTransientFailure = (status: number | undefined, message: string): boolean =>
  status === 408 ||
  status === 429 ||
  (status !== undefined && status >= 500) ||
  TRANSIENT_ERROR_PATTERN.test(message);

/** Only auth/config failures the operator can act on may surface as an error row. */
export const isActionableAccountError = (error: {
  readonly status: number;
  readonly message: string;
}): boolean => {
  if (error.status === 401 || error.status === 403) return true;
  if (isTransientFailure(error.status, error.message)) return false;
  return ACTIONABLE_ERROR_PATTERN.test(error.message);
};

export interface AccountCardProps {
  readonly warmup?: WarmupControlsState | undefined;
  readonly account: NormalizedAccount;
  readonly credits?: AccountCreditsControl | undefined;
  readonly pending: string;
  readonly showRemaining?: boolean;
  /** Bare slugs of Cline models whose daily bucket renders (Settings). */
  readonly clineQuotaDisplay?: readonly string[] | undefined;
  readonly dragging?: string | undefined;
  readonly confirmRemove?: string | undefined;
  readonly devinModels?: readonly string[] | undefined;
  readonly discoveryState?:
    | "never_loaded"
    | "stale"
    | "error"
    | "available"
    | "empty"
    | "unknown"
    | undefined;
  readonly onRunAccountAction: (
    action: "warm" | "reset",
    account: NormalizedAccount,
    options?: { readonly grantId?: string },
  ) => void | Promise<void>;
  readonly onToggleReserve?: (account: NormalizedAccount, active: boolean) => void | Promise<void>;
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
}

interface OverflowAction {
  readonly key: string;
  readonly label: string;
  readonly ariaLabel: string;
  readonly icon: ReactNode;
  readonly disabled: boolean;
  readonly danger?: boolean;
  readonly title?: string;
  /** Present only on stateful items: renders menuitemcheckbox plus aria-checked. */
  readonly checked?: boolean;
  /** Present only on stateful items while their write is still in flight. */
  readonly busy?: boolean;
  readonly testId?: string;
  readonly run: () => void;
}

const enabledMenuItems = (menu: HTMLElement | null): HTMLButtonElement[] =>
  Array.from(menu?.querySelectorAll<HTMLButtonElement>("button:not(:disabled)") ?? []);

const focusMenuTrigger = (root: HTMLElement | null) =>
  root?.querySelector<HTMLButtonElement>("button[aria-haspopup]")?.focus();

/**
 * The lifecycle actions a card offers outnumber the width its header can spend
 * on labels, so the rare ones live behind one trigger. Keeping them in a menu
 * rather than shrinking every button is what stops the title from being
 * squeezed into an unreadable stub.
 */
const AccountOverflowMenu = ({
  label,
  actions,
}: { readonly label: string; readonly actions: readonly OverflowAction[] }) => {
  const [open, setOpen] = useState(false);
  const rootRef = useRef<HTMLSpanElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);

  useLayoutEffect(() => {
    if (!open) return;
    const syncPosition = () => {
      const trigger = rootRef.current;
      const menu = menuRef.current;
      if (!trigger || !menu) return;
      const menuRect = menu.getBoundingClientRect();
      const pos = computeAnchoredPosition(
        trigger.getBoundingClientRect(),
        {
          width: menuRect.width || menu.offsetWidth || 194,
          height: menuRect.height || menu.offsetHeight || 0,
        },
        { width: window.innerWidth, height: window.innerHeight },
        "end",
      );
      if (!pos.visible) {
        setOpen(false);
        return;
      }
      menu.style.top = `${pos.top}px`;
      menu.style.left = `${pos.left}px`;
    };

    syncPosition();
    enabledMenuItems(menuRef.current)[0]?.focus({ preventScroll: true });

    const dismiss = () => setOpen(false);
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target;
      if (
        target instanceof Node &&
        (menuRef.current?.contains(target) || rootRef.current?.contains(target))
      ) {
        return;
      }
      setOpen(false);
    };
    const onScroll = (event: Event) => {
      if (event.target instanceof Node && menuRef.current?.contains(event.target)) return;
      syncPosition();
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        setOpen(false);
        focusMenuTrigger(rootRef.current);
      }
    };
    window.addEventListener("pointerdown", onPointerDown);
    window.addEventListener("blur", dismiss);
    window.addEventListener("resize", dismiss);
    window.addEventListener("scroll", onScroll, true);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("pointerdown", onPointerDown);
      window.removeEventListener("blur", dismiss);
      window.removeEventListener("resize", dismiss);
      window.removeEventListener("scroll", onScroll, true);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [open]);

  if (actions.length === 0) return null;

  const onMenuKeyDown = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    const items = enabledMenuItems(menuRef.current);
    if (items.length === 0) return;
    const current = items.indexOf(document.activeElement as HTMLButtonElement);
    let next: number;
    if (event.key === "ArrowDown") next = (current + 1) % items.length;
    else if (event.key === "ArrowUp") next = (current <= 0 ? items.length : current) - 1;
    else if (event.key === "Home") next = 0;
    else if (event.key === "End") next = items.length - 1;
    else return;
    event.preventDefault();
    items[next]?.focus();
  };

  return (
    <span ref={rootRef} className="account-overflow">
      <Button
        size="sm"
        className="button-icon"
        aria-label={`More actions for ${label}`}
        aria-expanded={open}
        aria-haspopup="menu"
        onClick={() => setOpen((current) => !current)}
      >
        <MoreHorizontal size={14} />
      </Button>
      {open
        ? createPortal(
            <div
              ref={menuRef}
              className="account-overflow-menu"
              role="menu"
              onKeyDown={onMenuKeyDown}
            >
              {actions.map((action) => (
                <button
                  key={action.key}
                  type="button"
                  role={action.checked === undefined ? "menuitem" : "menuitemcheckbox"}
                  aria-checked={action.checked === undefined ? undefined : action.checked}
                  aria-busy={action.busy ? "true" : undefined}
                  className="account-overflow-item"
                  data-danger={action.danger ? "true" : undefined}
                  data-testid={action.testId}
                  aria-label={action.ariaLabel}
                  title={action.title}
                  disabled={action.disabled}
                  onClick={() => {
                    setOpen(false);
                    focusMenuTrigger(rootRef.current);
                    action.run();
                  }}
                >
                  {action.icon}
                  <span>{action.label}</span>
                </button>
              ))}
            </div>,
            document.body,
          )
        : null}
    </span>
  );
};

export const AccountCard = memo(function AccountCard({
  warmup,
  account,
  credits,
  pending,
  showRemaining = true,
  clineQuotaDisplay = CLINE_QUOTA_DISPLAY_DEFAULT,
  dragging,
  confirmRemove,
  devinModels,
  discoveryState,
  onRunAccountAction,
  onToggleReserve,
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
}: AccountCardProps) {
  // Only work targeting this account disables this card; a mutation on a
  // sibling card, or a settings save, leaves it interactive.
  const isPending = blocks(pending, "account", account.id);
  // Claude subscriptions display in the gateway's weekly reset order, so a
  // manual position would be overwritten on the next render.
  const reorderLocked = isClaudeSubscriptionAccount(account);
  usePollText(
    () =>
      quotaCountdownText(account, clineQuotaDisplay) +
      (hasQuotaRefreshError(account.usage) ? lastReportedLabel(account.usage) : ""),
  );
  const rows = quotaRows(account, clineQuotaDisplay);
  const [refreshing, setRefreshing] = useState(false);
  const refreshTimerRef = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(refreshTimerRef.current), []);
  const [dismissedErrorKey, setDismissedErrorKey] = useState<string | null>(null);
  // Inline spend confirmation. A window.confirm cannot gate this action:
  // macOS WKWebView implements no confirm panel, so it answers false without
  // asking and the spend used to cancel silently.
  const [confirmingReset, setConfirmingReset] = useState(false);
  const [selectedResetGrantId, setSelectedResetGrantId] = useState<string | null>(null);
  const selectableResetCredits = account.resetCredits.filter(
    (credit): credit is ResetCreditView & { readonly id: string } =>
      typeof credit.id === "string" && credit.id.length > 0,
  );
  const formatResetGrantOption = (credit: ResetCreditView): string => {
    const name = credit.label?.trim() || "Reset";
    if (credit.expiresAtUnix === null) return name;
    const expiry = new Date(credit.expiresAtUnix * 1000).toLocaleDateString(undefined, {
      month: "short",
      day: "numeric",
    });
    return `${name} (${expiry})`;
  };

  const errorKey = account.lastError
    ? `${account.lastError.unix_ms}_${account.lastError.status}_${account.lastError.message}`
    : null;

  const handleRefresh = async () => {
    setRefreshing(true);
    if (errorKey) setDismissedErrorKey(errorKey);
    try {
      // The account is passed so the owner can run provider-specific refresh
      // work (Devin model discovery) for the card that was actually clicked.
      await onRefresh(account);
    } finally {
      // Keep spinning briefly so the user clearly sees the feedback
      window.clearTimeout(refreshTimerRef.current);
      refreshTimerRef.current = window.setTimeout(() => setRefreshing(false), 400);
    }
  };

  const cleanDetail = (raw: string): string => {
    let d = raw;
    if (d.startsWith("codex-")) d = d.slice("codex-".length);
    if (d.startsWith("cline-")) d = d.slice("cline-".length);
    if (d.endsWith(".json")) d = d.slice(0, -5);
    if (d.startsWith("generic-cline-oauth-")) return account.email || "Cline OAuth";
    const at = d.lastIndexOf("@");
    if (at > 0) {
      const p = d.slice(0, at).replace(/^[0-9a-fA-F]{8,}-/, "");
      const s = d.slice(at + 1).replace(/-(plus|prolite|pro|team|free|enterprise)(\.json)?$/i, "");
      return `${p}@${s}`;
    }
    return d;
  };

  const isDevin = account.provider === "devin";
  const warmupStatus = account.runtimeId
    ? warmup?.status?.accounts[account.runtimeId]
    : account.id
      ? warmup?.status?.accounts[account.id]
      : undefined;
  const resolvedModels = devinModels ?? (isDevin ? account.models : undefined);
  const resolvedDiscoveryState =
    discoveryState ??
    (isDevin
      ? account.lastError && /model|discover/i.test(account.lastError.message)
        ? ("error" as const)
        : resolvedModels === undefined
          ? ("unknown" as const)
          : resolvedModels.length === 0
            ? ("empty" as const)
            : ("available" as const)
      : undefined);

  // Warm up and Refresh stay in the row because they are the routine actions;
  // everything below is rare or destructive and does not deserve permanent
  // header width.
  const overflowActions: OverflowAction[] = [];
  if (warmup)
    overflowActions.push({
      key: "warmup-settings",
      label: "Warmup settings",
      ariaLabel: `Warmup settings for ${account.label}`,
      icon: <Sparkles size={13} />,
      disabled: false,
      run: () => warmup.onOpen("account", account.id),
    });
  if (onToggleReserve && account.provider === "claude") {
    const reserve = account.quotaReserve;
    const reservePending = pending === pendingKey.reserve(account.id);
    const suspended = reserve?.phase === "suspended";
    const suspendedUntil = reserve?.suspended_until;
    const active = reserve != null && !suspended;
    const held = active && reserve?.held === true;
    const suspendHours =
      typeof suspendedUntil === "number"
        ? Math.max(1, Math.round((suspendedUntil * 1000 - Date.now()) / 3_600_000))
        : null;
    overflowActions.push({
      key: "reserve",
      label: reservePending ? "Saving…" : held ? "Quota reserve (held)" : "Quota reserve",
      ariaLabel: `${active ? "Suspend" : "Enable"} quota reserve for ${account.label}`,
      icon: <Shield size={13} />,
      title: active
        ? held
          ? `Held at ceilings (5h ${reserve?.five_hour_ceiling_percent}%, weekly ${reserve?.weekly_ceiling_percent}%). Turn off to suspend for 24h.`
          : `Active (5h ceiling ${reserve?.five_hour_ceiling_percent}%, weekly ceiling ${reserve?.weekly_ceiling_percent}%). Turn off to suspend for 24h.`
        : suspended
          ? `Suspended${suspendHours !== null ? ` — re-arms in ~${suspendHours}h` : ""}. Turn on to re-arm now.`
          : "No quota reserve configured. Enable to add one (5h/weekly 30% reserve).",
      disabled: isPending || reservePending,
      busy: reservePending,
      checked: active,
      testId: "account-reserve-toggle",
      run: () => void onToggleReserve(account, !active),
    });
  }
  if (account.supportsReset) {
    // The label names the price, not just the outcome: "Reset window" left it
    // ambiguous whether the item reported banked credits or spent one.
    const canSpendReset = account.canReset;
    overflowActions.push({
      key: "reset",
      label: canSpendReset ? "Spend 1 banked reset" : "No banked resets",
      ariaLabel: canSpendReset
        ? `Spend 1 banked reset for ${account.label}`
        : `No banked resets for ${account.label}`,
      icon: <RotateCcw size={13} />,
      title: canSpendReset
        ? `Spends one of ${account.resetCreditsAvailable} banked resets to start a fresh quota window`
        : "No banked resets available",
      disabled: !account.runtimeId || isPending || !canSpendReset,
      // Spending a banked reset costs a finite resource: gate it behind the
      // card's inline confirmation instead of window.confirm, which macOS
      // WKWebView auto-answers false without ever asking.
      run: () => {
        setSelectedResetGrantId(
          selectableResetCredits.length > 1 ? (selectableResetCredits[0]?.id ?? null) : null,
        );
        setConfirmingReset(true);
      },
    });
  }
  if (credits) {
    // The policy is rare enough to live with the other lifecycle actions
    // instead of spending permanent card-bottom width on a switch.
    const creditsControl = credits;
    overflowActions.push({
      key: "credits",
      label: creditsControl.pending ? "Saving…" : "Use credits after limit",
      ariaLabel: `Use credits after limit for ${account.label}`,
      icon: creditsControl.enabled ? <SquareCheck size={13} /> : <Square size={13} />,
      title:
        "Proxy-local routing policy — applies only to this proxy's requests, never your provider account billing.",
      disabled: isPending || creditsControl.pending,
      busy: creditsControl.pending,
      checked: creditsControl.enabled,
      testId: "account-credits-toggle",
      run: () => void creditsControl.onToggle(!creditsControl.enabled),
    });
  }
  if (account.credentialName) {
    overflowActions.push(
      {
        key: "status",
        label:
          pending === `status:${account.id}`
            ? "Saving…"
            : account.disabled
              ? "Enable account"
              : "Disable account",
        ariaLabel: `${account.disabled ? "Enable" : "Disable"} ${account.label}`,
        icon: <Power size={13} />,
        disabled: isPending,
        run: () => void onSetCredentialDisabled(account, !account.disabled),
      },
      {
        key: "auth",
        label:
          account.provider === "devin"
            ? pending === `auth:${account.provider}`
              ? "Starting…"
              : "Re-authenticate / Update token"
            : pending === `auth:${account.provider}`
              ? "Starting…"
              : "Re-authenticate",
        ariaLabel: `Re-authenticate ${account.label}`,
        icon: <KeyRound size={13} />,
        disabled: isPending || blocks(pending, "onboarding"),
        run: () => void onReauthenticate(account),
      },
    );
    if (account.provider === "devin" && onReimportCredential) {
      overflowActions.push({
        key: "reimport-cli",
        label: pending === `reimport:${account.id}` ? "Importing…" : "Re-import from host CLI",
        ariaLabel: `Re-import ${account.label} from host CLI`,
        icon: <RefreshCw size={13} />,
        disabled: isPending,
        run: () => void onReimportCredential(account),
      });
    }
    if (account.provider === "devin" && onRefreshDiscovery) {
      overflowActions.push({
        key: "refresh-discovery",
        label: pending === `discovery:${account.id}` ? "Refreshing…" : "Refresh model discovery",
        ariaLabel: `Refresh model discovery for ${account.label}`,
        icon: <RefreshCw size={13} />,
        disabled: isPending,
        run: () => void onRefreshDiscovery(account),
      });
    }
    overflowActions.push({
      key: "remove",
      label: "Remove account",
      ariaLabel: `Remove ${account.label}`,
      icon: <Trash2 size={13} />,
      danger: true,
      disabled: isPending,
      run: () => onSetConfirmRemove(account.id),
    });
  }

  const rawDetail = account.runtimeId ?? account.credentialName ?? "Credential only";
  const detail = cleanDetail(rawDetail);
  const detailRedundant =
    detail === account.label ||
    detail.toLowerCase().includes(account.label.toLowerCase()) ||
    account.label.toLowerCase().includes(detail.toLowerCase());

  return (
    <Card
      className="account-card"
      data-provider={account.provider}
      data-health={account.health}
      data-disabled={account.disabled ? "true" : undefined}
      draggable={Boolean(account.credentialName) && !isPending && !reorderLocked}
      data-dragging={dragging === account.credentialName ? "true" : undefined}
      onDragStart={(event) => {
        event.dataTransfer.effectAllowed = "move";
        onSetDragging(account.credentialName ?? "");
      }}
      onDragOver={(event) => {
        if (dragging && account.credentialName && !reorderLocked) event.preventDefault();
      }}
      onDrop={(event) => {
        event.preventDefault();
        if (!reorderLocked) void onDropCredential(account);
      }}
      onDragEnd={() => onSetDragging("")}
      onContextMenu={(event) => onContextMenu(event, account)}
    >
      <div className="account-card-head">
        <div className="account-title">
          {account.credentialName && !reorderLocked ? (
            <button
              type="button"
              className="account-drag-handle"
              aria-label={`Reorder ${account.label}`}
              disabled={isPending}
              onKeyDown={(event) => {
                if (event.key === "ArrowUp" || event.key === "ArrowDown") {
                  event.preventDefault();
                  void onMoveCredential(account, event.key === "ArrowUp" ? -1 : 1);
                }
              }}
            >
              <GripVertical size={14} />
            </button>
          ) : null}
          <span className="account-provider-icon">
            <ProviderGlyph provider={account.provider} />
          </span>
          {account.usage?.plan_type ? (
            <span
              className={`plan-badge plan-badge-${getPlanTierColor(
                account.usage.plan_type,
                account.provider,
              )}`}
            >
              {account.usage.plan_type}
            </span>
          ) : null}
          <div className="account-id">
            <div>
              <strong title={account.label}>{account.label}</strong>
              <HealthBadge account={account} />
              <WarmupBadge status={warmupStatus} health={account.health} />
              <AccountResetCredits
                account={account}
                canSpend={Boolean(
                  account.supportsReset && account.canReset && account.runtimeId && !isPending,
                )}
                onSelectCredit={(credit) => {
                  setSelectedResetGrantId(credit.id ?? null);
                  setConfirmingReset(true);
                }}
              />
              <QuotaFreshnessBadge usage={account.usage} />
            </div>
            {detailRedundant ? null : <span title={detail}>{detail}</span>}
          </div>
        </div>
        <div className="account-actions">
          <Button
            size="sm"
            data-warm-account={account.id}
            aria-label={warmup ? `Warm settings for ${account.label}` : undefined}
            disabled={warmup ? false : !account.runtimeId || isPending}
            onClick={() =>
              warmup
                ? warmup.onOpen("account", account.id)
                : void onRunAccountAction("warm", account)
            }
          >
            <Sparkles size={12} />
            {warmup ? "Warm settings" : pending === `warm:${account.id}` ? "Warming…" : "Warm up"}
          </Button>
          <Button
            size="sm"
            aria-label="Refresh quota"
            disabled={(!account.runtimeId && !account.credentialName) || isPending || refreshing}
            onClick={() => void handleRefresh()}
          >
            <RefreshCw size={12} className={refreshing ? "spin" : ""} /> Refresh
          </Button>
          {confirmRemove === account.id ? (
            <>
              <Button
                size="sm"
                variant="danger"
                aria-label={`Confirm removing ${account.label}`}
                disabled={isPending}
                onClick={() => void onRemoveCredential(account)}
              >
                <Trash2 size={12} />
                {pending === `remove:${account.id}` ? "Removing…" : "Confirm"}
              </Button>
              <Button
                size="sm"
                variant="ghost"
                aria-label={`Cancel removing ${account.label}`}
                onClick={() => onSetConfirmRemove("")}
              >
                <X size={12} /> Cancel
              </Button>
            </>
          ) : confirmingReset ? (
            <>
              {selectableResetCredits.length > 1 ? (
                <select
                  className="account-reset-select"
                  aria-label={`Select banked reset for ${account.label}`}
                  data-testid="account-reset-grant-select"
                  value={selectedResetGrantId ?? selectableResetCredits[0]?.id ?? ""}
                  disabled={isPending}
                  onChange={(event) => setSelectedResetGrantId(event.target.value)}
                >
                  {selectableResetCredits.map((credit) => (
                    <option key={credit.id} value={credit.id}>
                      {formatResetGrantOption(credit)}
                    </option>
                  ))}
                </select>
              ) : null}
              <Button
                size="sm"
                variant="danger"
                aria-label={`Confirm spending a banked reset for ${account.label}`}
                disabled={isPending}
                onClick={() => {
                  const chosenGrantId =
                    selectableResetCredits.length > 1
                      ? (selectedResetGrantId ?? selectableResetCredits[0]?.id ?? undefined)
                      : (selectedResetGrantId ?? undefined);
                  setConfirmingReset(false);
                  setSelectedResetGrantId(null);
                  if (chosenGrantId) {
                    void onRunAccountAction("reset", account, { grantId: chosenGrantId });
                  } else {
                    void onRunAccountAction("reset", account);
                  }
                }}
              >
                <RotateCcw size={12} /> Confirm
              </Button>
              <Button
                size="sm"
                variant="ghost"
                aria-label={`Cancel spending a banked reset for ${account.label}`}
                onClick={() => {
                  setConfirmingReset(false);
                  setSelectedResetGrantId(null);
                }}
              >
                <X size={12} /> Cancel
              </Button>
            </>
          ) : pending === `reset:${account.id}` ? (
            <Button size="sm" disabled>
              <RotateCcw size={12} className="spin" /> Resetting…
            </Button>
          ) : (
            <AccountOverflowMenu label={account.label} actions={overflowActions} />
          )}
        </div>
      </div>
      <div className="usage-section">
        {account.usage?.last_refresh_error &&
        account.usage.refresh_status !== "rate_limited" &&
        !isTransientFailure(undefined, account.usage.last_refresh_error) ? (
          <div
            className="quota-refresh-error"
            data-testid="quota-refresh-error"
            style={{
              display: "flex",
              alignItems: "center",
              gap: "6px",
              fontSize: "11px",
              color: "var(--bad, #f87171)",
              marginBottom: "8px",
            }}
          >
            <AlertTriangle size={12} />
            <span>Quota refresh failed: {account.usage.last_refresh_error}</span>
          </div>
        ) : null}
        {account.usage?.totals ? (
          <div className="usage-totals" data-testid="account-usage-totals">
            {account.plan ? (
              <>
                <strong data-testid="account-plan">{relayPlanLabel(account.plan)}</strong>
                <span>·</span>
              </>
            ) : null}
            <strong>{account.usage.totals.requests.toLocaleString("en")}</strong> req
            <span>·</span>
            <strong>{compact.format(account.usage.totals.tokens)}</strong> tok
            {account.usage.totals.total_cost_usd != null ? (
              <>
                <span>·</span>
                <strong>${account.usage.totals.total_cost_usd.toFixed(2)}</strong>
              </>
            ) : null}
          </div>
        ) : null}
        {account.usage?.windows?.length ? (
          <div className="usage-windows" data-testid="account-usage-windows">
            {account.usage.windows.map((window) => (
              <span key={window.label}>
                {window.label}{" "}
                <strong>
                  {window.cost_usd != null
                    ? `$${window.cost_usd.toFixed(2)}`
                    : `${window.tokens.toLocaleString("en")} tok`}
                </strong>
              </span>
            ))}
          </div>
        ) : null}
        {account.authKind === "api_key" ? (
          <CreditBalanceRow usage={account.usage} usd />
        ) : rows.length ? (
          <div
            className={
              hasQuotaRefreshError(account.usage)
                ? "quota-list quota-list-unverified"
                : "quota-list"
            }
            data-testid="account-quota-list"
          >
            {hasQuotaRefreshError(account.usage) ? (
              <div className="quota-unverified-note" data-testid="quota-unverified-note">
                {lastReportedLabel(account.usage)}
              </div>
            ) : null}
            {rows.map((row, index, list) => {
              const percent = quotaDisplay(row.usedPercent, showRemaining);
              const startsGroup = row.group !== null && row.group !== list[index - 1]?.group;
              return (
                <Fragment key={`${row.group ?? ""}-${row.name}-${index}`}>
                  {startsGroup ? (
                    <div
                      className={
                        account.provider === "ai-studio"
                          ? "quota-group quota-group-account"
                          : "quota-group"
                      }
                    >
                      {row.group}
                    </div>
                  ) : null}
                  <div className="quota-row">
                    <span className="quota-name">{row.name}</span>
                    <span
                      className="quota-track"
                      role="meter"
                      aria-label={`${row.name} ${showRemaining ? "remaining" : "used"}`}
                      aria-valuemin={0}
                      aria-valuemax={100}
                      aria-valuenow={percent === null ? 0 : Math.min(100, percent)}
                      aria-valuetext={percent === null ? "unmeasured" : undefined}
                    >
                      <i
                        data-tone={quotaTone(row.usedPercent)}
                        style={{ width: `${percent === null ? 0 : Math.min(100, percent)}%` }}
                      />
                    </span>
                    <span className="quota-meta">
                      <strong data-tone={quotaTone(row.usedPercent)}>
                        {percent === null ? "unmeasured" : `${formatQuotaPercent(percent)}%`}
                      </strong>
                      {row.resetSeconds !== null ? (
                        <small>{formatResetTime(row.resetSeconds)}</small>
                      ) : null}
                    </span>
                  </div>
                </Fragment>
              );
            })}
          </div>
        ) : (
          <div className="quota-empty">Not reported by provider</div>
        )}
        {account.authKind !== "api_key" && <CreditBalanceRow usage={account.usage} />}
      </div>
      {isDevin && resolvedDiscoveryState ? (
        <div className="account-discovery" data-testid="devin-discovery">
          <small className="account-discovery-label">Models:</small>{" "}
          {resolvedDiscoveryState === "error" ? (
            <Badge tone="bad">Discovery error</Badge>
          ) : resolvedDiscoveryState === "stale" ? (
            <Badge tone="warn">Stale models</Badge>
          ) : resolvedDiscoveryState === "never_loaded" ? (
            <Badge tone="neutral">Never loaded</Badge>
          ) : resolvedDiscoveryState === "unknown" ? (
            <Badge tone="neutral">Unknown</Badge>
          ) : resolvedDiscoveryState === "empty" ? (
            <Badge tone="neutral">No models</Badge>
          ) : (
            <span className="account-discovery-list">
              {resolvedModels && resolvedModels.length > 0
                ? resolvedModels.join(", ")
                : "Available"}
            </span>
          )}
        </div>
      ) : null}
      {account.lastError &&
      isActionableAccountError(account.lastError) &&
      dismissedErrorKey !== errorKey ? (
        <div className="account-error">
          <AlertTriangle size={14} />
          <span className="account-error-message">
            {account.lastError.message || `HTTP ${account.lastError.status}`}
          </span>
          <button
            type="button"
            className="account-error-dismiss"
            aria-label="Dismiss error"
            onClick={() => setDismissedErrorKey(errorKey)}
          >
            <X size={12} />
          </button>
        </div>
      ) : null}
      {!account.runtimeId && !account.disabled ? (
        <div className="restart-note">
          Credential saved but the gateway could not load it into the runtime pool.
        </div>
      ) : null}
    </Card>
  );
});
