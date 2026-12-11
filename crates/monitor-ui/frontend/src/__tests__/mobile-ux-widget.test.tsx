import { render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { SettingsSurface, type SettingsSurfaceProps } from "../components/SettingsSurface";
import type { NormalizedAccount } from "../lib/accounts";
import { CLINE_QUOTA_DISPLAY_DEFAULT } from "../lib/storage";
import { buildWidgetSnapshot } from "../lib/widget-snapshot";

const account = (overrides: Partial<NormalizedAccount>): NormalizedAccount => ({
  id: "acc-1",
  runtimeId: "acc-1",
  credentialName: "acc-1.json",
  disabled: false,
  authIndex: "0",
  provider: "claude",
  plan: "pro",
  email: "a@example.com",
  label: "work",
  health: "healthy",
  healthRaw: "available",
  cooldownUntilUnixMs: null,
  cooldownRemainingSecs: null,
  ok: 10,
  fails: 0,
  inputTokens: 0,
  outputTokens: 0,
  totalTokens: 0,
  failureRate: 0,
  p50Ms: 120,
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

describe("buildWidgetSnapshot", () => {
  it("picks each account's tightest measured window, skips disabled/unmeasured, and sorts lowest remaining first", () => {
    const accounts = [
      account({
        id: "ok",
        provider: "codex",
        label: "main",
        usage: {
          primary: { used_percent: 25, window_minutes: 300, reset_after_seconds: 3600 },
          secondary: { used_percent: 40, window_minutes: 10080, reset_after_seconds: 86400 },
        },
      }),
      account({
        id: "tight",
        provider: "claude",
        label: "work",
        usage: {
          primary: { used_percent: 88, window_minutes: 300, reset_after_seconds: 1800 },
        },
      }),
      account({
        id: "disabled",
        label: "off",
        disabled: true,
        usage: { primary: { used_percent: 99, window_minutes: 300 } },
      }),
      account({
        id: "unmeasured",
        label: "none",
        usage: { primary: { window_minutes: 300 } },
      }),
    ];

    const snap = buildWidgetSnapshot(
      accounts,
      CLINE_QUOTA_DISPLAY_DEFAULT,
      true,
      1_700_000_000_000,
    );
    expect(snap.online).toBe(true);
    expect(snap.updatedAtMs).toBe(1_700_000_000_000);
    expect(snap.accounts).toHaveLength(2);
    expect(snap.accounts[0]).toMatchObject({
      provider: "Claude",
      label: "work",
      remainingPercent: 12,
      resetSeconds: 1800,
    });
    expect(snap.accounts[1]).toMatchObject({
      provider: "Codex",
      label: "main",
      remainingPercent: 60,
      resetSeconds: 86400,
    });
  });

  it("caps the snapshot at 6 accounts", () => {
    const accounts = Array.from({ length: 9 }, (_, i) =>
      account({
        id: `acc-${i}`,
        label: `acc-${i}`,
        usage: { primary: { used_percent: (i + 1) * 10, window_minutes: 300 } },
      }),
    );
    const snap = buildWidgetSnapshot(accounts, CLINE_QUOTA_DISPLAY_DEFAULT, false, 1234);
    expect(snap.accounts).toHaveLength(6);
    expect(snap.accounts[0]?.remainingPercent).toBe(10);
    expect(snap.accounts[5]?.remainingPercent).toBe(60);
  });
});

const settingsProps = (): SettingsSurfaceProps => ({
  gatewayLifecycle: "running",
  pending: "",
  loadState: "online",
  baseUrl: "http://100.78.73.127:18801",
  relayKey: "secret",
  secretStoreError: null,
  routingStrategy: "fill-first",
  requestRetry: "1",
  proxyUrl: "",
  loggingToFile: false,
  codexFastMode: false,
  theme: "dark",
  showRemaining: true,
  onShowRemainingChange: vi.fn(),
  onToggleGateway: vi.fn(),
  onBaseUrlChange: vi.fn(),
  onRelayKeyChange: vi.fn(),
  onRelayKeyBlur: vi.fn(),
  onRetrySecretStore: vi.fn(),
  onCopyRelayKey: vi.fn(),
  onSaveConnection: vi.fn(),
  onRoutingStrategyChange: vi.fn(),
  onRequestRetryChange: vi.fn(),
  onProxyUrlChange: vi.fn(),
  onLoggingToFileChange: vi.fn(),
  onCodexFastModeChange: vi.fn(),
  onSaveProxySettings: vi.fn(),
  onThemeChange: vi.fn(),
  onOpenConfigEditor: vi.fn(),
  historyHealth: null,
  historyStats: null,
  onSaveModelPrice: vi.fn(),
  tunnelStatus: { enabled: false, running: false, public_url: null, has_binary: false },
  tunnelBusy: false,
  onDownloadCloudflared: vi.fn(),
  onEnableTunnel: vi.fn(),
  onDisableTunnel: vi.fn(),
  onCopyTunnelUrl: vi.fn(),
});

describe("SettingsSurface remoteOnly", () => {
  it("hides desktop-only controls and uses a remote gateway example", () => {
    render(<SettingsSurface {...settingsProps()} remoteOnly />);
    expect(screen.queryByRole("heading", { name: "Gateway process" })).toBeNull();
    expect(screen.queryByRole("heading", { name: "Desktop integration" })).toBeNull();
    expect(screen.queryByRole("heading", { name: "Native notifications" })).toBeNull();
    expect(screen.queryByRole("heading", { name: "Signed updates" })).toBeNull();
    expect(screen.queryByRole("heading", { name: /Tunnel/i })).toBeNull();
    expect(screen.getByLabelText("Gateway URL")).toHaveAttribute(
      "placeholder",
      "http://100.78.73.127:18801",
    );
  });
});
