import { Gift } from "lucide-react";
import { useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import type { NormalizedAccount, ResetCreditView } from "../lib/accounts";
import { computeAnchoredPosition } from "../lib/floating";
import { usePollText } from "../lib/poll-live";

const SECONDS_PER_DAY = 86_400;
const EXPIRY_WARN_DAYS = 7;
const EXPIRY_CRITICAL_DAYS = 3;

type Urgency = "ok" | "warn" | "bad" | "unknown";

const daysUntil = (expiresAtUnix: number | null, nowUnix: number): number | null =>
  expiresAtUnix === null
    ? null
    : Math.max(0, Math.ceil((expiresAtUnix - nowUnix) / SECONDS_PER_DAY));

// An unreported expiry stays `unknown` rather than `ok`: a missing date is not
// a promise of time, and painting it safe would invite letting the credit lapse.
const urgencyOf = (days: number | null): Urgency => {
  if (days === null) return "unknown";
  if (days <= EXPIRY_CRITICAL_DAYS) return "bad";
  if (days <= EXPIRY_WARN_DAYS) return "warn";
  return "ok";
};

const formatDaysLeft = (days: number | null): string => {
  if (days === null) return "expiry unknown";
  if (days === 0) return "expires today";
  if (days === 1) return "1 day left";
  return `${days} days left`;
};

const formatDate = (unix: number | null): string =>
  unix === null
    ? "date unknown"
    : new Date(unix * 1000).toLocaleDateString(undefined, {
        year: "numeric",
        month: "short",
        day: "numeric",
      });

export interface AccountResetCreditsProps {
  readonly account: NormalizedAccount;
  readonly canSpend?: boolean;
  readonly onSelectCredit?: (credit: ResetCreditView) => void;
}

export const AccountResetCredits = ({
  account,
  canSpend = false,
  onSelectCredit,
}: AccountResetCreditsProps) => {
  usePollText(() => {
    const now = Math.floor(Date.now() / 1000);
    return account.resetCredits.map((credit) => daysUntil(credit.expiresAtUnix, now)).join("|");
  });
  const [open, setOpen] = useState(false);
  const rootRef = useRef<HTMLSpanElement>(null);
  const popoverRef = useRef<HTMLDivElement>(null);
  const listId = `reset-credits-${account.id}`;

  useLayoutEffect(() => {
    if (!open) return;
    const syncPosition = () => {
      const trigger = rootRef.current;
      const popover = popoverRef.current;
      if (!trigger || !popover) return;
      const popoverRect = popover.getBoundingClientRect();
      const pos = computeAnchoredPosition(
        trigger.getBoundingClientRect(),
        {
          width: popoverRect.width || popover.offsetWidth || 236,
          height: popoverRect.height || popover.offsetHeight || 0,
        },
        { width: window.innerWidth, height: window.innerHeight },
        "start",
      );
      if (!pos.visible) {
        setOpen(false);
        return;
      }
      popover.style.top = `${pos.top}px`;
      popover.style.left = `${pos.left}px`;
    };

    syncPosition();

    const dismiss = () => setOpen(false);
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target;
      if (
        target instanceof Node &&
        (popoverRef.current?.contains(target) || rootRef.current?.contains(target))
      ) {
        return;
      }
      setOpen(false);
    };
    const onScroll = (event: Event) => {
      if (event.target instanceof Node && popoverRef.current?.contains(event.target)) return;
      syncPosition();
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") setOpen(false);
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

  const count = account.resetCreditsAvailable;
  if (count <= 0) return null;

  const nowUnix = Math.floor(Date.now() / 1000);
  // A gateway that predates per-credit detail reports only the count, so the
  // list degrades to dateless rows rather than inventing expiries.
  const credits: readonly ResetCreditView[] = account.resetCredits.length
    ? account.resetCredits
    : Array.from({ length: count }, () => ({
        id: null,
        grantedAtUnix: null,
        expiresAtUnix: null,
        label: null,
      }));
  const soonestDays = daysUntil(credits[0]?.expiresAtUnix ?? null, nowUnix);

  return (
    <span ref={rootRef} className="reset-credits">
      <button
        type="button"
        className="reset-credits-trigger"
        data-urgency={urgencyOf(soonestDays)}
        data-testid="account-reset-credits"
        aria-expanded={open}
        aria-controls={listId}
        aria-label={`${count} banked resets, ${formatDaysLeft(soonestDays)}`}
        title={`${count} banked resets — soonest ${formatDaysLeft(soonestDays)}`}
        onClick={() => setOpen((current) => !current)}
      >
        <Gift size={12} aria-hidden="true" />
        <strong>{count}</strong>
      </button>
      {open
        ? createPortal(
            <div
              ref={popoverRef}
              id={listId}
              className="reset-credits-popover"
              data-testid="account-reset-credits-list"
            >
              <div className="reset-credits-popover-head">
                <Gift size={12} aria-hidden="true" />
                <span>Banked resets</span>
                <strong>{count}</strong>
              </div>
              <ul>
                {credits.map((credit, index) => {
                  const days = daysUntil(credit.expiresAtUnix, nowUnix);
                  const selectable = Boolean(canSpend && onSelectCredit && credit.id);
                  return (
                    <li
                      key={`${credit.id ?? "u"}-${credit.grantedAtUnix ?? "u"}-${credit.expiresAtUnix ?? "u"}-${index}`}
                      data-urgency={urgencyOf(days)}
                    >
                      <i />
                      <span title={credit.label ?? undefined}>
                        {credit.label ?? "Reset"}
                        <em>Expires {formatDate(credit.expiresAtUnix)}</em>
                      </span>
                      <strong>{formatDaysLeft(days)}</strong>
                      {selectable ? (
                        <button
                          type="button"
                          className="reset-credits-use"
                          aria-label={`Use ${credit.label ?? "Reset"} for ${account.label}`}
                          onClick={() => {
                            setOpen(false);
                            onSelectCredit?.(credit);
                          }}
                        >
                          Use
                        </button>
                      ) : null}
                    </li>
                  );
                })}
              </ul>
            </div>,
            document.body,
          )
        : null}
    </span>
  );
};
