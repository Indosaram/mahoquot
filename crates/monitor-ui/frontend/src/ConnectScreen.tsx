import { useState } from "react";
import { AppShell } from "./components/layout";
import { Button, Field, Input } from "./components/ui";
import { SecretStoreError, writeDesktopSecret } from "./lib/native";
import {
  getGatewayBaseUrl,
  isRemoteOnlyShell,
  setGatewayBaseUrl,
  validateGatewayBaseUrl,
} from "./lib/storage";

export const needsGatewayConnection = (): boolean =>
  isRemoteOnlyShell() && getGatewayBaseUrl() === "";

const PROBE_TIMEOUT_MS = 15_000;

const probeGateway = async (endpoint: string, key: string): Promise<string | null> => {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), PROBE_TIMEOUT_MS);
  try {
    const response = await fetch(`${endpoint}/admin/stats?history_minutes=0`, {
      headers: key ? { Authorization: `Bearer ${key}` } : {},
      signal: controller.signal,
    });
    if (response.ok) return null;
    if (response.status === 401 || response.status === 403)
      return "The gateway rejected this management key.";
    if (response.status === 404)
      return "This address answered, but it is not a Mahoquot gateway (404 on /admin/stats).";
    return `The gateway answered with HTTP ${response.status}.`;
  } catch {
    return controller.signal.aborted
      ? "The gateway did not answer within 15 seconds. Check the address and that the device can reach it."
      : "Could not reach the gateway. Check the address and that the device can reach it.";
  } finally {
    clearTimeout(timer);
  }
};

export function ConnectScreen({ onConnected }: { readonly onConnected: () => void }) {
  const [baseUrl, setBaseUrl] = useState("");
  const [managementKey, setManagementKey] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const urlError = validateGatewayBaseUrl(baseUrl);

  const connect = async () => {
    const endpoint = baseUrl.trim().replace(/\/+$/, "");
    const key = managementKey.trim();
    setError(null);
    setBusy(true);
    const probeError = await probeGateway(endpoint, key);
    if (probeError) {
      setBusy(false);
      setError(probeError);
      return;
    }
    try {
      await writeDesktopSecret(endpoint, "default", "management_key", key);
      setGatewayBaseUrl(endpoint);
      onConnected();
    } catch (reason: unknown) {
      setBusy(false);
      setError(
        reason instanceof SecretStoreError
          ? reason.message
          : "Action failed: could not store the management key",
      );
    }
  };

  return (
    <AppShell className="mobile-connect" data-mahoquot-app="mobile-connect">
      <form
        className="mobile-connect-body"
        onSubmit={(event) => {
          event.preventDefault();
          if (baseUrl.trim() !== "" && urlError === null && !busy) void connect();
        }}
      >
        <div className="mobile-connect-brand">
          <span className="brand-mark">Q</span>
          <div>
            <strong>Mahoquot</strong>
            <small>Operations console</small>
          </div>
        </div>
        <h1>Connect to your gateway</h1>
        <p>
          This app reads usage from a gateway you already run elsewhere. Enter its address and
          management key to start.
        </p>
        <Field label="Gateway URL" hint="For example http://100.78.73.127:18801">
          <Input
            aria-label="Gateway URL"
            type="url"
            inputMode="url"
            autoCapitalize="off"
            autoCorrect="off"
            autoComplete="url"
            spellCheck={false}
            enterKeyHint="next"
            value={baseUrl}
            placeholder="http://100.78.73.127:18801"
            onChange={(event) => setBaseUrl(event.target.value)}
          />
        </Field>
        {urlError ? <small className="field-error">{urlError}</small> : null}
        <Field label="Management key" hint="The gateway rejects usage queries without it.">
          <Input
            aria-label="Management key"
            type="password"
            autoCapitalize="off"
            autoCorrect="off"
            autoComplete="off"
            spellCheck={false}
            enterKeyHint="go"
            value={managementKey}
            placeholder="Paste the management key"
            onChange={(event) => setManagementKey(event.target.value)}
          />
        </Field>
        {error ? (
          <div role="alert" className="field-error">
            {error}
          </div>
        ) : null}
        <Button type="submit" disabled={baseUrl.trim() === "" || urlError !== null || busy}>
          {busy ? "Checking connection…" : "Connect"}
        </Button>
      </form>
    </AppShell>
  );
}
