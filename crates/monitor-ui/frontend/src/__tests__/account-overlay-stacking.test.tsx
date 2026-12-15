import { cleanup, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { AccountCard, type AccountCardProps } from "../components/AccountCard";
import type { NormalizedAccount } from "../lib/accounts";
import { computeAnchoredPosition } from "../lib/floating";

afterEach(cleanup);

const makeAccount = (overrides: Partial<NormalizedAccount> = {}): NormalizedAccount => ({
  id: "codex-1",
  runtimeId: "codex-1",
  credentialName: "codex-1.json",
  disabled: true,
  authIndex: "codex-1.json",
  provider: "codex",
  plan: null,
  email: "first@example.com",
  label: "first@example.com",
  health: "disabled",
  healthRaw: "disabled",
  cooldownUntilUnixMs: null,
  cooldownRemainingSecs: null,
  ok: 0,
  fails: 0,
  inputTokens: 0,
  outputTokens: 0,
  totalTokens: 0,
  failureRate: 0,
  p50Ms: 0,
  lastError: null,
  usage: null,
  quotaCapability: "supported",
  isCredentialOnly: false,
  canReset: false,
  resetCreditsAvailable: 0,
  supportsReset: false,
  resetCredits: [],
  ...overrides,
});

const cardProps = (overrides: Partial<AccountCardProps> = {}): AccountCardProps => ({
  account: makeAccount(),
  pending: "",
  onRunAccountAction: vi.fn(),
  onRefresh: vi.fn(),
  onSetCredentialDisabled: vi.fn(),
  onReauthenticate: vi.fn(),
  onRemoveCredential: vi.fn(),
  onSetConfirmRemove: vi.fn(),
  onMoveCredential: vi.fn(),
  onDropCredential: vi.fn(),
  onSetDragging: vi.fn(),
  onContextMenu: vi.fn(),
  ...overrides,
});

describe("computeAnchoredPosition", () => {
  it("aligns to the trigger right edge below the trigger when space permits", () => {
    const pos = computeAnchoredPosition(
      { top: 100, bottom: 124, left: 900, right: 930, width: 30, height: 24 },
      { width: 200, height: 160 },
      { width: 1200, height: 800 },
      "end",
    );
    expect(pos).toEqual({ top: 130, left: 730, visible: true });
  });

  it("flips above the trigger when opening below would clip the viewport bottom", () => {
    const pos = computeAnchoredPosition(
      { top: 680, bottom: 704, left: 900, right: 930, width: 30, height: 24 },
      { width: 200, height: 180 },
      { width: 1200, height: 800 },
      "end",
    );
    expect(pos).toEqual({ top: 494, left: 730, visible: true });
  });

  it("clamps horizontally within the viewport edges on narrow screens", () => {
    const pos = computeAnchoredPosition(
      { top: 120, bottom: 144, left: 10, right: 40, width: 30, height: 24 },
      { width: 220, height: 140 },
      { width: 390, height: 844 },
      "end",
    );
    expect(pos.left).toBe(8);
    expect(pos.left + 220).toBeLessThanOrEqual(390 - 8);
  });

  it("marks offscreen triggers as not visible", () => {
    const pos = computeAnchoredPosition(
      { top: -40, bottom: -10, left: 100, right: 130, width: 30, height: 30 },
      { width: 200, height: 140 },
      { width: 1200, height: 800 },
      "end",
    );
    expect(pos.visible).toBe(false);
  });
});

describe("AccountCard overlays escape card stacking contexts", () => {
  it("portals the overflow menu to document.body outside a disabled account card", async () => {
    const user = userEvent.setup();
    const onSetConfirmRemove = vi.fn();
    const first = makeAccount({ id: "acc-1", label: "first@example.com", disabled: true });
    const second = makeAccount({ id: "acc-2", label: "second@example.com", disabled: true });

    const { container } = render(
      <div>
        <AccountCard {...cardProps({ account: first, onSetConfirmRemove })} />
        <AccountCard {...cardProps({ account: second })} />
      </div>,
    );

    const firstCard = container.querySelectorAll(".account-card")[0];
    expect(firstCard).toHaveAttribute("data-disabled", "true");

    await user.click(screen.getByRole("button", { name: "More actions for first@example.com" }));
    const menu = screen.getByRole("menu");
    expect(menu.parentElement).toBe(document.body);
    expect(firstCard?.contains(menu)).toBe(false);

    await user.click(screen.getByRole("menuitem", { name: "Remove first@example.com" }));
    expect(onSetConfirmRemove).toHaveBeenCalledWith("acc-1");
    expect(screen.queryByRole("menu")).toBeNull();
  });

  it("closes the first card overflow menu when another card overflow menu opens", async () => {
    const user = userEvent.setup();
    const first = makeAccount({ id: "acc-1", label: "first@example.com", disabled: true });
    const second = makeAccount({ id: "acc-2", label: "second@example.com", disabled: true });

    render(
      <div>
        <AccountCard {...cardProps({ account: first })} />
        <AccountCard {...cardProps({ account: second })} />
      </div>,
    );

    await user.click(screen.getByRole("button", { name: "More actions for first@example.com" }));
    expect(screen.getByRole("menuitem", { name: "Remove first@example.com" })).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "More actions for second@example.com" }));
    expect(screen.queryByRole("menuitem", { name: "Remove first@example.com" })).toBeNull();
    expect(screen.getByRole("menuitem", { name: "Remove second@example.com" })).toBeInTheDocument();
  });

  it("portals the reset credits popover to document.body outside a disabled account card", async () => {
    const user = userEvent.setup();
    const account = makeAccount({
      disabled: true,
      supportsReset: true,
      canReset: true,
      resetCreditsAvailable: 1,
      resetCredits: [
        { grantedAtUnix: 1_700_000_000, expiresAtUnix: 1_900_000_000, label: "Grant" },
      ],
    });

    const { container } = render(<AccountCard {...cardProps({ account })} />);
    const card = container.querySelector(".account-card");

    await user.click(screen.getByTestId("account-reset-credits"));
    const popover = screen.getByTestId("account-reset-credits-list");
    expect(popover.parentElement).toBe(document.body);
    expect(card?.contains(popover)).toBe(false);
  });
});
