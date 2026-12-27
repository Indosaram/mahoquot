#!/usr/bin/env bun
/**
 * Event-driven Claude OAuth automatic re-authentication helper.
 *
 * Invoked by mahoquot-gateway when a Claude OAuth account hits `invalid_grant`
 * (or run standalone for manual testing). Uses a private Xvfb + Chrome CDP
 * session (zero external npm packages) and Gmail API magic-link lookup to
 * complete the Anthropic OAuth login + consent flow and print a single JSON
 * object to stdout:
 *   {"code":"...","state":"..."}
 *
 * All diagnostic logging goes to stderr. Never prints tokens or secrets.
 */

import { mkdtempSync, mkdirSync, rmSync, existsSync, readFileSync } from "node:fs";
import { tmpdir, homedir } from "node:os";
import { join } from "node:path";
import { createHash, randomBytes } from "node:crypto";
import net from "node:net";

const CLAUDE_CLIENT_ID = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CLAUDE_DEFAULT_AUTH_URL = "https://claude.ai/oauth/authorize";
const CLAUDE_DEFAULT_REDIRECT = "http://localhost:54545/callback";
const CLAUDE_SCOPES = "org:create_api_key user:profile user:inference";

function log(msg) {
  const ts = new Date().toISOString();
  process.stderr.write(`[claude-reauth ${ts}] ${msg}\n`);
}

function sanitizeEmailForDir(email) {
  return email.trim().toLowerCase().replace(/[^a-z0-9._-]+/g, "_");
}

function parseArgs(argv) {
  const opts = {
    email: process.env.MAHOQUOT_REAUTH_EMAIL || "",
    authUrl: process.env.MAHOQUOT_REAUTH_AUTH_URL || "",
    state: process.env.MAHOQUOT_REAUTH_STATE || "",
    redirectUri: process.env.MAHOQUOT_REAUTH_REDIRECT_URI || CLAUDE_DEFAULT_REDIRECT,
    gmailCredPath:
      process.env.MAHOQUOT_REAUTH_GMAIL_CRED ||
      join(homedir(), ".mahoquot", "claude-reauth-gmail.json"),
    profileDir: process.env.MAHOQUOT_REAUTH_PROFILE_DIR || "",
    profilesRoot:
      process.env.MAHOQUOT_REAUTH_PROFILES_ROOT ||
      join(homedir(), ".mahoquot", "claude-profiles"),
    ephemeralProfile: process.env.MAHOQUOT_REAUTH_EPHEMERAL === "1",
    chromeBin: process.env.MAHOQUOT_REAUTH_CHROME_BIN || "",
    display: process.env.MAHOQUOT_REAUTH_DISPLAY || "",
    visionUrl: process.env.MAHOQUOT_REAUTH_VISION_URL || "",
    visionKey: process.env.MAHOQUOT_REAUTH_VISION_KEY || "",
    visionModels: (process.env.MAHOQUOT_REAUTH_VISION_MODELS || "gpt-6-luna,gemini-3.8-flash-high,gpt-6-astra")
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean),
    gatewayConfigPath:
      process.env.MAHOQUOT_REAUTH_GATEWAY_CONFIG ||
      join(homedir(), ".mahoquot", "auth", "config.yaml"),
    timeoutMs: Number(process.env.MAHOQUOT_REAUTH_TIMEOUT_MS || "180000"),
    debugDom: process.env.MAHOQUOT_REAUTH_DEBUG === "1",
  };

  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--email") opts.email = argv[++i] || "";
    else if (a === "--auth-url") opts.authUrl = argv[++i] || "";
    else if (a === "--state") opts.state = argv[++i] || "";
    else if (a === "--redirect-uri") opts.redirectUri = argv[++i] || "";
    else if (a === "--gmail-cred") opts.gmailCredPath = argv[++i] || "";
    else if (a === "--profile-dir") opts.profileDir = argv[++i] || "";
    else if (a === "--ephemeral") opts.ephemeralProfile = true;
    else if (a === "--chrome-bin") opts.chromeBin = argv[++i] || "";
    else if (a === "--display") opts.display = argv[++i] || "";
    else if (a === "--timeout-ms") opts.timeoutMs = Number(argv[++i] || "180000");
    else if (a === "--debug") opts.debugDom = true;
  }

  return opts;
}

function generateStandaloneAuthUrl(redirectUri) {
  const verifier = randomBytes(32).toString("base64url");
  const challenge = createHash("sha256").update(verifier).digest("base64url");
  const state = randomBytes(24).toString("hex");
  const params = new URLSearchParams({
    code: "true",
    client_id: CLAUDE_CLIENT_ID,
    response_type: "code",
    redirect_uri: redirectUri,
    scope: CLAUDE_SCOPES,
    code_challenge: challenge,
    code_challenge_method: "S256",
    state,
  });
  return {
    authUrl: `${CLAUDE_DEFAULT_AUTH_URL}?${params.toString()}`,
    state,
    verifier,
  };
}

function findChromeBinary(preferred) {
  const candidates = [
    preferred,
    "/opt/google/chrome/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
  ].filter(Boolean);
  for (const c of candidates) {
    if (existsSync(c)) return c;
  }
  throw new Error(`No Chrome/Chromium binary found (checked: ${candidates.join(", ")})`);
}

async function findFreePort() {
  return await new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      const port = typeof addr === "object" && addr ? addr.port : 0;
      srv.close(() => resolve(port));
    });
  });
}

function pickFreeDisplayNumber() {
  // Choose an unused X display number in [110, 199]
  const start = 110 + Math.floor(Math.random() * 50);
  for (let offset = 0; offset < 90; offset++) {
    const n = 110 + ((start - 110 + offset) % 90);
    if (!existsSync(`/tmp/.X${n}-lock`) && !existsSync(`/tmp/.X11-unix/X${n}`)) {
      return n;
    }
  }
  throw new Error("No free Xvfb display number in :110..:199");
}

async function startPrivateXvfb() {
  const num = pickFreeDisplayNumber();
  const display = `:${num}`;
  const proc = Bun.spawn(
    ["Xvfb", display, "-screen", "0", "1280x900x24", "-nolisten", "tcp", "-ac"],
    { stdout: "ignore", stderr: "pipe" }
  );
  const socketPath = `/tmp/.X11-unix/X${num}`;
  const deadline = Date.now() + 8000;
  while (Date.now() < deadline) {
    if (existsSync(socketPath)) {
      log(`started private Xvfb on ${display}`);
      return { display, proc };
    }
    if (proc.exitCode !== null) {
      const err = await new Response(proc.stderr).text().catch(() => "");
      throw new Error(`Xvfb ${display} exited early (${proc.exitCode}): ${err.trim()}`);
    }
    await Bun.sleep(100);
  }
  proc.kill();
  throw new Error(`Timed out waiting for Xvfb socket ${socketPath}`);
}

// ---------------------------------------------------------------------------
// Gmail API helpers
// ---------------------------------------------------------------------------

async function getGmailAccessToken(credPath) {
  if (!existsSync(credPath)) {
    throw new Error(`Gmail credentials file not found: ${credPath}`);
  }
  const cfg = JSON.parse(readFileSync(credPath, "utf8"));
  if (!cfg.client_id || !cfg.client_secret || !cfg.refresh_token) {
    throw new Error(`Gmail credentials file missing required fields: ${credPath}`);
  }
  const res = await fetch("https://oauth2.googleapis.com/token", {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      client_id: cfg.client_id,
      client_secret: cfg.client_secret,
      refresh_token: cfg.refresh_token,
      grant_type: "refresh_token",
    }),
  });
  if (!res.ok) {
    const txt = await res.text().catch(() => "");
    throw new Error(`Gmail token refresh failed (${res.status}): ${txt.slice(0, 200)}`);
  }
  const data = await res.json();
  if (!data.access_token) {
    throw new Error("Gmail token response missing access_token");
  }
  return data.access_token;
}

function decodeBase64Url(str) {
  const padded = str.replace(/-/g, "+").replace(/_/g, "/");
  return Buffer.from(padded, "base64").toString("utf8");
}

function decodeEmailBase64(b64) {
  try {
    let clean = decodeURIComponent(b64).replace(/-/g, "+").replace(/_/g, "/");
    while (clean.length % 4 !== 0) clean += "=";
    return Buffer.from(clean, "base64").toString("utf8").trim();
  } catch {
    return "";
  }
}

function collectMimeBodies(payload, out = []) {
  if (!payload) return out;
  if (payload.body && payload.body.data) {
    out.push(decodeBase64Url(payload.body.data));
  }
  if (Array.isArray(payload.parts)) {
    for (const part of payload.parts) {
      collectMimeBodies(part, out);
    }
  }
  return out;
}

function decodeHtmlEntities(s) {
  return s
    .replace(/&amp;/gi, "&")
    .replace(/&#x2F;/gi, "/")
    .replace(/&#47;/gi, "/")
    .replace(/&#x3A;/gi, ":")
    .replace(/&#58;/gi, ":")
    .replace(/&#x23;/gi, "#")
    .replace(/&#35;/gi, "#");
}

/**
 * Extracts a canonical `https://claude.ai/magic-link#<token>:<b64email>` URL
 * whose base64-encoded email matches `targetEmail` (case-insensitive).
 * Handles both direct Anthropic links and Resend/SES wrapped links.
 */
export function extractMatchingMagicLink(text, targetEmail) {
  const normalizedTarget = targetEmail.trim().toLowerCase();
  const decoded = decodeHtmlEntities(text);

  // Match either direct `claude.ai/magic-link#token:b64` or percent-encoded inside a wrapper URL
  const patterns = [
    /https?:\/\/claude\.ai\/magic-link#([A-Za-z0-9_-]+):([A-Za-z0-9+/=_-]+)/gi,
    /https?(?::|%3A)(?:\/|%2F){2}claude\.ai(?:\/|%2F)magic-link(?:#|%23)([A-Za-z0-9_-]+)(?::|%3A)([A-Za-z0-9+/=%_-]+)/gi,
  ];

  for (const re of patterns) {
    let match;
    while ((match = re.exec(decoded)) !== null) {
      const token = match[1];
      let rawB64 = match[2];
      // Trim trailing non-base64 URL path segments if wrapped (e.g., `/1/...`)
      rawB64 = rawB64.split("/")[0];
      const email = decodeEmailBase64(rawB64);
      if (email.toLowerCase() === normalizedTarget) {
        const canonicalB64 = Buffer.from(email, "utf8").toString("base64");
        return `https://claude.ai/magic-link#${token}:${canonicalB64}`;
      }
    }
  }
  return null;
}

export function extractVerificationCode(text, headers, targetEmail) {
  const normalizedTarget = targetEmail.trim().toLowerCase();
  const headerMatch = (headers || []).some((h) => {
    const n = (h.name || "").toLowerCase();
    return (
      (n === "to" || n === "delivered-to" || n === "x-original-to") &&
      (h.value || "").toLowerCase().includes(normalizedTarget)
    );
  });
  const bodyHasEmail = text.toLowerCase().includes(normalizedTarget);
  if (!headerMatch && !bodyHasEmail) return null;

  // Match 6-digit login code near "code" / "verification" / "sign in"
  const stripped = text.replace(/<[^>]+>/g, " ").replace(/\s+/g, " ");
  const m =
    stripped.match(/(?:code|verification|sign\s*in)[^0-9]{0,60}\b([0-9]{6})\b/i) ||
    stripped.match(/\b([0-9]{6})\b[^0-9]{0,40}(?:expires|minutes|claude)/i);
  return m ? m[1] : null;
}

async function listRecentClaudeMessageIds(accessToken) {
  const q = 'subject:("Your secure link to Claude" OR "Sign in to Claude" OR "Claude verification") newer_than:1d';
  const url = `https://gmail.googleapis.com/gmail/v1/users/me/messages?maxResults=15&q=${encodeURIComponent(q)}`;
  const res = await fetch(url, {
    headers: { Authorization: `Bearer ${accessToken}` },
  });
  if (!res.ok) {
    const txt = await res.text().catch(() => "");
    throw new Error(`Gmail messages.list failed (${res.status}): ${txt.slice(0, 200)}`);
  }
  const data = await res.json();
  return (data.messages || []).map((m) => m.id);
}

async function waitForClaudeAuthEmail(accessToken, targetEmail, seenIds, notBeforeMs, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  const checked = new Set(seenIds);
  log(`polling Gmail for ${targetEmail} (ignoring ${seenIds.size} prior messages)`);

  while (Date.now() < deadline) {
    const ids = await listRecentClaudeMessageIds(accessToken);
    for (const id of ids) {
      if (checked.has(id)) continue;
      const mRes = await fetch(
        `https://gmail.googleapis.com/gmail/v1/users/me/messages/${id}?format=full`,
        { headers: { Authorization: `Bearer ${accessToken}` } }
      );
      if (!mRes.ok) continue;
      const msg = await mRes.json();
      const internalMs = Number(msg.internalDate || "0");
      if (internalMs > 0 && internalMs < notBeforeMs) {
        checked.add(id);
        continue;
      }
      const headers = msg.payload?.headers || [];
      const bodies = collectMimeBodies(msg.payload);
      const joined = bodies.join("\n");
      const magicLink = extractMatchingMagicLink(joined, targetEmail);
      if (magicLink) {
        log(`found matching magic link in Gmail message ${id}`);
        return { kind: "magic_link", value: magicLink, messageId: id };
      }
      const code = extractVerificationCode(joined, headers, targetEmail);
      if (code) {
        log(`found matching 6-digit code in Gmail message ${id}`);
        return { kind: "code", value: code, messageId: id };
      }
      checked.add(id);
    }
    await Bun.sleep(2500);
  }
  throw new Error(`Timed out waiting for Claude login email for ${targetEmail}`);
}

// ---------------------------------------------------------------------------
// Minimal CDP client over Bun WebSocket
// ---------------------------------------------------------------------------

class CdpClient {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();
    ws.addEventListener("message", (ev) => {
      const msg = JSON.parse(typeof ev.data === "string" ? ev.data : new TextDecoder().decode(ev.data));
      if (msg.id && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) reject(new Error(`CDP ${msg.error.code}: ${msg.error.message}`));
        else resolve(msg.result);
      } else if (msg.method) {
        const list = this.listeners.get(msg.method);
        if (list) {
          for (const fn of list) {
            try {
              fn(msg.params);
            } catch (e) {
              log(`CDP listener error (${msg.method}): ${e.message}`);
            }
          }
        }
      }
    });
  }

  static async connect(wsUrl) {
    const ws = new WebSocket(wsUrl);
    await new Promise((resolve, reject) => {
      const t = setTimeout(() => reject(new Error("CDP WebSocket connect timeout")), 10000);
      ws.onopen = () => {
        clearTimeout(t);
        resolve();
      };
      ws.onerror = (e) => {
        clearTimeout(t);
        reject(new Error(`CDP WebSocket error: ${e?.message || "unknown"}`));
      };
    });
    return new CdpClient(ws);
  }

  send(method, params = {}) {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      const t = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`CDP call timeout: ${method}`));
      }, 20000);
      this.pending.set(id, {
        resolve: (v) => {
          clearTimeout(t);
          resolve(v);
        },
        reject: (e) => {
          clearTimeout(t);
          reject(e);
        },
      });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  on(method, fn) {
    if (!this.listeners.has(method)) this.listeners.set(method, []);
    this.listeners.get(method).push(fn);
  }

  async eval(expression) {
    const res = await this.send("Runtime.evaluate", {
      expression,
      returnByValue: true,
      awaitPromise: true,
    });
    if (res.exceptionDetails) {
      throw new Error(`JS eval exception: ${JSON.stringify(res.exceptionDetails.text)}`);
    }
    return res.result?.value;
  }

  async moveHuman(x, y) {
    const startX = typeof this.lastX === "number" ? this.lastX : x - 80;
    const startY = typeof this.lastY === "number" ? this.lastY : y - 50;
    const steps = 6;
    for (let i = 1; i <= steps; i++) {
      const t = i / steps;
      const ease = t < 0.5 ? 2 * t * t : 1 - Math.pow(-2 * t + 2, 2) / 2;
      const cx = startX + (x - startX) * ease + (i < steps ? (Math.random() - 0.5) * 4 : 0);
      const cy = startY + (y - startY) * ease + (i < steps ? (Math.random() - 0.5) * 4 : 0);
      await this.send("Input.dispatchMouseEvent", { type: "mouseMoved", x: cx, y: cy });
      await Bun.sleep(16 + Math.floor(Math.random() * 14));
    }
    this.lastX = x;
    this.lastY = y;
  }

  async clickCenter(x, y) {
    await this.moveHuman(x, y);
    await Bun.sleep(35 + Math.floor(Math.random() * 25));
    await this.send("Input.dispatchMouseEvent", {
      type: "mousePressed",
      x,
      y,
      button: "left",
      clickCount: 1,
    });
    await Bun.sleep(35 + Math.floor(Math.random() * 30));
    await this.send("Input.dispatchMouseEvent", {
      type: "mouseReleased",
      x,
      y,
      button: "left",
      clickCount: 1,
    });
  }

  close() {
    try {
      this.ws.close();
    } catch {}
  }
}

function resolveVisionConfig(opts) {
  let apiKey = opts.visionKey;
  if (!apiKey && opts.gatewayConfigPath && existsSync(opts.gatewayConfigPath)) {
    try {
      const txt = readFileSync(opts.gatewayConfigPath, "utf8");
      const m = txt.match(/api-keys:[\r\n]+\s*-\s*"?([^"\s]+)"?/);
      if (m) apiKey = m[1];
    } catch {}
  }
  const urls = [];
  if (opts.visionUrl) {
    urls.push(opts.visionUrl.replace(/\/+$/, ""));
  } else {
    const gwBase = (process.env.MAHOQUOT_REAUTH_GATEWAY_URL || "").replace(/\/+$/, "");
    if (gwBase) urls.push(gwBase);
    urls.push("http://100.91.254.71:18801", "http://127.0.0.1:18801");
  }
  return {
    urls: [...new Set(urls)],
    apiKey,
    models: opts.visionModels,
  };
}

async function findVisibleHcaptchaChallenge(cdp) {
  return await cdp.eval(`(() => {
    const iframes = Array.from(document.querySelectorAll('iframe[src*="hcaptcha.com"]'));
    let best = null;
    for (const f of iframes) {
      if (!f.src.includes('frame=challenge')) continue;
      const r = f.getBoundingClientRect();
      if (r.width < 260 || r.height < 260) continue;
      if (r.right <= 0 || r.bottom <= 0 || r.left >= window.innerWidth || r.top >= window.innerHeight) continue;
      let el = f;
      let hidden = false;
      while (el && el.nodeType === 1) {
        const st = getComputedStyle(el);
        if (st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity) < 0.15) {
          hidden = true;
          break;
        }
        el = el.parentElement;
      }
      if (hidden) continue;
      const area = r.width * r.height;
      if (!best || area > best.area) {
        best = {
          left: Math.max(0, r.left),
          top: Math.max(0, r.top),
          width: Math.min(r.width, window.innerWidth - Math.max(0, r.left)),
          height: Math.min(r.height, window.innerHeight - Math.max(0, r.top)),
          area,
        };
      }
    }
    return best;
  })()`).catch(() => null);
}

async function classifyHcaptchaImage(visionCfg, pngBase64) {
  const prompt = [
    "This 400x600 image shows an instruction banner at the top and either:",
    "(A) A 3x3 grid of 9 square photos numbered 1..9 in reading order (row 1: 1,2,3; row 2: 4,5,6; row 3: 7,8,9), OR",
    "(B) A single large scene photo asking to locate specific objects/items.",
    "Read the banner text carefully and visually classify what matches it.",
    'For (A), reply with JSON only: {"kind":"grid3x3","cells":[...]} (1-based cell indices).',
    'For (B), reply with JSON only: {"kind":"points","points":[{"x":int,"y":int}]} (pixel coordinates within 400x600).',
    'If the instruction requires dragging a piece, reply {"kind":"unsupported"}.',
    "Reply with raw JSON only, no markdown fences or explanation.",
  ].join("\n");

  for (const baseUrl of visionCfg.urls) {
    const endpoint = baseUrl.endsWith("/chat/completions")
      ? baseUrl
      : `${baseUrl}/v1/chat/completions`;
    for (const model of visionCfg.models) {
      try {
        const res = await fetch(endpoint, {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            ...(visionCfg.apiKey ? { Authorization: `Bearer ${visionCfg.apiKey}` } : {}),
          },
          body: JSON.stringify({
            model,
            temperature: 0,
            max_tokens: 220,
            messages: [
              {
                role: "user",
                content: [
                  { type: "text", text: prompt },
                  {
                    type: "image_url",
                    image_url: { url: `data:image/png;base64,${pngBase64}` },
                  },
                ],
              },
            ],
          }),
          signal: AbortSignal.timeout(25_000),
        });
        if (!res.ok) {
          log(`vision ${model} at ${baseUrl} returned HTTP ${res.status}`);
          continue;
        }
        const j = await res.json();
        const raw = (j.choices?.[0]?.message?.content || "").trim();
        const jsonMatch = raw.match(/\{[\s\S]*\}/);
        if (!jsonMatch) {
          log(`vision ${model} returned non-JSON: ${raw.slice(0, 120)}`);
          continue;
        }
        const parsed = JSON.parse(jsonMatch[0]);
        if (parsed && typeof parsed.kind === "string") {
          log(`vision (${model}) classified challenge: ${JSON.stringify(parsed)}`);
          return parsed;
        }
      } catch (err) {
        log(`vision ${model} at ${baseUrl} error: ${err?.message || err}`);
      }
    }
  }
  return null;
}

async function solveVisibleHcaptchaIfPresent(cdp, visionCfg, checkDeadline, maxRounds = 6) {
  for (let round = 1; round <= maxRounds; round++) {
    checkDeadline(`solving hCaptcha round ${round}`);
    const rect = await findVisibleHcaptchaChallenge(cdp);
    if (!rect) {
      return round > 1;
    }
    log(
      `detected visible hCaptcha challenge (round ${round}/${maxRounds}, rect=${Math.round(rect.left)},${Math.round(rect.top)} ${Math.round(rect.width)}x${Math.round(rect.height)})`
    );
    // Allow tile images inside the challenge iframe to finish decoding
    await Bun.sleep(900);
    const shot = await cdp.send("Page.captureScreenshot", {
      format: "png",
      clip: {
        x: rect.left,
        y: rect.top,
        width: rect.width,
        height: rect.height,
        scale: 1,
      },
    });
    const plan = await classifyHcaptchaImage(visionCfg, shot.data);
    const sx = rect.width / 400;
    const sy = rect.height / 600;
    const refreshX = rect.left + 65 * sx;
    const refreshY = rect.top + 571 * sy;
    const submitX = rect.left + 347 * sx;
    const submitY = rect.top + 571 * sy;

    if (!plan || plan.kind === "unsupported") {
      log("hCaptcha challenge unsupported or unclassified; clicking refresh for a new grid");
      await cdp.clickCenter(refreshX, refreshY);
      await Bun.sleep(1600);
      continue;
    }

    if (plan.kind === "grid3x3" && Array.isArray(plan.cells)) {
      const cells = [...new Set(plan.cells.map(Number).filter((n) => Number.isInteger(n) && n >= 1 && n <= 9))];
      if (cells.length === 0) {
        log("hCaptcha grid3x3 returned 0 cells; clicking skip/next");
      } else {
        for (const cell of cells) {
          const col = (cell - 1) % 3;
          const row = Math.floor((cell - 1) / 3);
          const jitterX = (Math.random() - 0.5) * 24;
          const jitterY = (Math.random() - 0.5) * 24;
          const tx = rect.left + (70 + col * 130 + jitterX) * sx;
          const ty = rect.top + (190 + row * 130 + jitterY) * sy;
          await cdp.clickCenter(tx, ty);
          await Bun.sleep(140 + Math.floor(Math.random() * 140));
        }
      }
      await Bun.sleep(300 + Math.floor(Math.random() * 200));
      await cdp.clickCenter(submitX, submitY);
      await Bun.sleep(2000);
      continue;
    }

    if (plan.kind === "points" && Array.isArray(plan.points) && plan.points.length > 0) {
      for (const pt of plan.points) {
        const px = Number(pt?.x);
        const py = Number(pt?.y);
        if (!Number.isFinite(px) || !Number.isFinite(py)) continue;
        if (px < 5 || px > 395 || py < 115 || py > 545) continue;
        await cdp.clickCenter(rect.left + px * sx, rect.top + py * sy);
        await Bun.sleep(180 + Math.floor(Math.random() * 140));
      }
      await Bun.sleep(300);
      await cdp.clickCenter(submitX, submitY);
      await Bun.sleep(2000);
      continue;
    }

    log("hCaptcha vision returned empty/unknown plan; refreshing challenge");
    await cdp.clickCenter(refreshX, refreshY);
    await Bun.sleep(1600);
  }
  return true;
}

async function waitForCdpEndpoints(port, timeoutMs = 15000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const [verRes, listRes] = await Promise.all([
        fetch(`http://127.0.0.1:${port}/json/version`),
        fetch(`http://127.0.0.1:${port}/json`),
      ]);
      if (verRes.ok && listRes.ok) {
        const ver = await verRes.json();
        const targets = await listRes.json();
        const page = targets.find((t) => t.type === "page" && t.webSocketDebuggerUrl);
        if (ver.webSocketDebuggerUrl && page) {
          return {
            browserWsUrl: ver.webSocketDebuggerUrl,
            pageWsUrl: page.webSocketDebuggerUrl,
          };
        }
      }
    } catch {}
    await Bun.sleep(250);
  }
  throw new Error(`Chrome CDP on port ${port} did not become ready`);
}

async function readPageState(cdp) {
  return await cdp.eval(`(() => {
    const visible = (el) => {
      if (!el) return false;
      const r = el.getBoundingClientRect();
      const st = getComputedStyle(el);
      return r.width > 0 && r.height > 0 && st.visibility !== 'hidden' && st.display !== 'none';
    };
    const inputs = Array.from(document.querySelectorAll('input')).filter(visible).map(i => {
      const r = i.getBoundingClientRect();
      return {
        type: i.type || '',
        name: i.name || '',
        id: i.id || '',
        placeholder: i.placeholder || '',
        autocomplete: i.autocomplete || '',
        x: r.left + r.width / 2,
        y: r.top + r.height / 2,
      };
    });
    const buttons = Array.from(document.querySelectorAll('button, a[role="button"]')).filter(visible).map(b => {
      const r = b.getBoundingClientRect();
      return {
        text: (b.innerText || b.textContent || '').trim().replace(/\\s+/g, ' '),
        disabled: Boolean(b.disabled),
        type: b.getAttribute('type') || '',
        x: r.left + r.width / 2,
        y: r.top + r.height / 2,
      };
    }).filter(b => b.text.length > 0 && b.text.length < 80);
    return {
      url: location.href,
      title: document.title,
      inputs,
      buttons,
      bodyText: (document.body?.innerText || '').slice(0, 1200),
    };
  })()`);
}

function tryExtractCallbackFromUrl(urlStr, redirectUri) {
  if (!urlStr) return null;
  try {
    const u = new URL(urlStr);
    const target = new URL(redirectUri);
    if (u.origin === target.origin && u.pathname === target.pathname) {
      const code = u.searchParams.get("code");
      const state = u.searchParams.get("state");
      const error = u.searchParams.get("error");
      if (error) {
        return { error, errorDescription: u.searchParams.get("error_description") || "" };
      }
      if (code && state) {
        return { code, state };
      }
    }
  } catch {}
  return null;
}

const AUTHORIZE_BTN_RE = /^(authorize|allow|approve|grant access|승인|허용)$/i;

function consentPageMismatchedEmail(bodyText, targetEmail) {
  const m = bodyText.match(/(?:로그인 계정|signed in as|logged in as)\s*:\s*([a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,})/i);
  if (!m) return null;
  const shown = m[1].trim().toLowerCase();
  if (shown !== targetEmail.trim().toLowerCase()) {
    return shown;
  }
  return null;
}

async function runReauth(opts) {
  if (!opts.email) {
    throw new Error("Missing target email (--email or MAHOQUOT_REAUTH_EMAIL)");
  }
  let authUrl = opts.authUrl;
  let expectedState = opts.state;
  if (!authUrl) {
    const gen = generateStandaloneAuthUrl(opts.redirectUri);
    authUrl = gen.authUrl;
    expectedState = gen.state;
    log("no MAHOQUOT_REAUTH_AUTH_URL provided; generated standalone PKCE auth URL");
  }
  if (!expectedState) {
    const u = new URL(authUrl);
    expectedState = u.searchParams.get("state") || "";
  }
  if (!expectedState) {
    throw new Error("Missing expected OAuth state");
  }

  // 1. Resolve vision config (for hCaptcha fallback if triggered).
  // Gmail access is initialized lazily right before submitting the email form
  // so persistent-session re-auth succeeds with zero Gmail API calls.
  const visionCfg = resolveVisionConfig(opts);
  let gmailAccessToken = null;
  let priorIds = null;

  // 2. Prepare private Xvfb (if MAHOQUOT_REAUTH_DISPLAY not set) + per-account Chrome profile
  const chromeBin = findChromeBinary(opts.chromeBin);
  const cdpPort = await findFreePort();
  let profileDir;
  let shouldDeleteProfile = false;
  if (opts.ephemeralProfile) {
    profileDir = mkdtempSync(join(tmpdir(), "mahoquot-claude-reauth-"));
    shouldDeleteProfile = true;
  } else {
    profileDir = opts.profileDir || join(opts.profilesRoot, sanitizeEmailForDir(opts.email));
    mkdirSync(profileDir, { recursive: true, mode: 0o700 });
    // Clear stale crash lockfiles from any prior abrupt shutdown
    for (const lockName of ["SingletonLock", "SingletonSocket", "SingletonCookie"]) {
      try {
        rmSync(join(profileDir, lockName), { force: true });
      } catch {}
    }
  }
  let xvfb = null;
  let chrome = null;
  let browserCdp = null;
  let cdp = null;

  const cleanupChildren = () => {
    try {
      if (cdp) cdp.close();
    } catch {}
    try {
      if (browserCdp) browserCdp.close();
    } catch {}
    try {
      if (chrome && chrome.exitCode === null) chrome.kill("SIGTERM");
    } catch {}
    try {
      if (xvfb && xvfb.proc.exitCode === null) xvfb.proc.kill("SIGTERM");
    } catch {}
  };
  const onSignal = (sig) => {
    log(`received ${sig}; cleaning up Chrome and Xvfb`);
    cleanupChildren();
    process.exit(143);
  };
  process.once("SIGTERM", onSignal);
  process.once("SIGINT", onSignal);

  const totalDeadline = Date.now() + opts.timeoutMs;
  const checkDeadline = (stage) => {
    if (Date.now() > totalDeadline) {
      throw new Error(`Overall timeout (${opts.timeoutMs}ms) exceeded during ${stage}`);
    }
  };

  try {
    let display = opts.display;
    if (!display) {
      xvfb = await startPrivateXvfb();
      display = xvfb.display;
    }

    const env = { ...process.env, DISPLAY: display };
    delete env.WAYLAND_DISPLAY;

    chrome = Bun.spawn(
      [
        chromeBin,
        "--ozone-platform=x11",
        `--remote-debugging-port=${cdpPort}`,
        `--user-data-dir=${profileDir}`,
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-blink-features=AutomationControlled",
        "--disable-dev-shm-usage",
        "--window-size=1280,900",
        "--no-sandbox",
        "about:blank",
      ],
      { env, stdout: "ignore", stderr: "ignore" }
    );

    const { browserWsUrl, pageWsUrl } = await waitForCdpEndpoints(cdpPort);
    browserCdp = await CdpClient.connect(browserWsUrl);
    cdp = await CdpClient.connect(pageWsUrl);
    await cdp.send("Page.enable");
    await cdp.send("Network.enable");
    await cdp.send("Runtime.enable");

    let callbackResult = null;
    const captureUrl = (url) => {
      const parsed = tryExtractCallbackFromUrl(url, opts.redirectUri);
      if (parsed && !callbackResult) {
        callbackResult = parsed;
        log(`captured OAuth callback redirect (${parsed.error ? `error=${parsed.error}` : "code+state present"})`);
      }
    };

    const redirectBase = `${new URL(opts.redirectUri).origin}${new URL(opts.redirectUri).pathname}*`;
    await cdp.send("Fetch.enable", {
      patterns: [{ urlPattern: redirectBase }],
    });
    cdp.on("Fetch.requestPaused", async (params) => {
      captureUrl(params.request?.url);
      try {
        await cdp.send("Fetch.fulfillRequest", {
          requestId: params.requestId,
          responseCode: 200,
          responseHeaders: [{ name: "Content-Type", value: "text/plain" }],
          body: Buffer.from("captured").toString("base64"),
        });
      } catch {}
    });
    let authApiError = null;
    let magicLinkSentOk = false;

    cdp.on("Network.requestWillBeSent", (params) => {
      captureUrl(params.request?.url);
      captureUrl(params.redirectResponse?.headers?.location);
      if (opts.debugDom) {
        const u = params.request?.url || "";
        if (
          !u.includes("assets-proxy.anthropic.com") &&
          (u.includes("claude.ai/api") ||
            u.includes("claude.ai/v1/") ||
            u.includes("claude.ai/oauth") ||
            u.includes("localhost") ||
            u.includes("hcaptcha") ||
            u.includes("verify"))
        ) {
          log(`REQ ${params.request.method} ${u.split("?")[0]}`);
        }
      }
    });
    cdp.on("Network.responseReceived", async (params) => {
      const u = params.response?.url || "";
      const status = params.response?.status || 0;
      if (u.includes("claude.ai/api/auth/")) {
        const path = u.split("?")[0];
        log(`AUTH_API ${status} ${path}`);
        if (path.endsWith("/send_magic_link") && status >= 200 && status < 300) {
          magicLinkSentOk = true;
        }
        if (status >= 400 && (path.endsWith("/send_magic_link") || path.includes("verify"))) {
          let detail = "";
          try {
            const b = await cdp.send("Network.getResponseBody", { requestId: params.requestId });
            const j = JSON.parse(b?.body || "{}");
            const code = j?.error?.details?.error_code || j?.error?.type || "";
            const msg = j?.error?.message || "";
            detail = [code, msg].filter(Boolean).join(": ");
          } catch {}
          if (status === 429) {
            authApiError = new Error(`RATE_LIMITED: ${path} returned HTTP 429 (${detail || "too many attempts"})`);
          } else {
            authApiError = new Error(`AUTH_API_ERROR: ${path} returned HTTP ${status} (${detail || "rejected"})`);
          }
        }
      }
    });
    if (opts.debugDom) {
      cdp.on("Runtime.consoleAPICalled", (params) => {
        if (params.type === "error" || params.type === "warning") {
          log(`CONSOLE ${params.type}: ${(params.args || []).map((a) => a.value || a.description || "").join(" ").slice(0, 220)}`);
        }
      });
    }
    cdp.on("Page.frameNavigated", (params) => {
      captureUrl(params.frame?.url);
    });

    // 3. Navigate to Anthropic OAuth authorize URL
    log(`navigating to claude.ai OAuth authorize URL for ${opts.email}`);
    await cdp.send("Page.navigate", { url: authUrl });

    // Wait for email input (or direct Authorize if persistent session is still active)
    let emailSubmitted = false;
    let alreadyAuthorized = false;
    let notBeforeMs = Date.now() - 15_000;

    while (!callbackResult && !emailSubmitted && !alreadyAuthorized) {
      checkDeadline("waiting for login page");
      await Bun.sleep(1000);
      await solveVisibleHcaptchaIfPresent(cdp, visionCfg, checkDeadline, 6);
      const st = await readPageState(cdp).catch(() => null);
      if (!st) continue;
      if (opts.debugDom) {
        log(`STATE url=${st.url} title=${JSON.stringify(st.title)} inputs=${st.inputs.length} buttons=${JSON.stringify(st.buttons.map((b) => b.text))}`);
      }

      // Dismiss cookie banner if present so it doesn't obscure buttons
      const cookieBtn = st.buttons.find((b) =>
        /^(reject all cookies|accept all cookies)$/i.test(b.text)
      );
      if (cookieBtn) {
        await cdp.clickCenter(cookieBtn.x, cookieBtn.y);
        await Bun.sleep(400);
      }

      // Check if we're already on consent screen (persistent claude.ai session reused!)
      const authBtn = st.buttons.find(
        (b) => AUTHORIZE_BTN_RE.test(b.text) && !b.disabled
      );
      if (authBtn && st.url.includes("/oauth/authorize")) {
        const wrongEmail = consentPageMismatchedEmail(st.bodyText, opts.email);
        if (wrongEmail) {
          log(`persistent profile logged in as ${wrongEmail}, expected ${opts.email}; switching account`);
          const switchBtn = st.buttons.find((b) => /^(switch account|계정 전환|use a different account)$/i.test(b.text));
          if (switchBtn) {
            await cdp.clickCenter(switchBtn.x, switchBtn.y);
            await Bun.sleep(1500);
            continue;
          }
          await cdp.send("Network.clearBrowserCookies");
          await cdp.send("Page.navigate", { url: authUrl });
          await Bun.sleep(1500);
          continue;
        }
        log(`already authenticated on OAuth consent page; clicking "${authBtn.text}"`);
        await cdp.clickCenter(authBtn.x, authBtn.y);
        alreadyAuthorized = true;
        break;
      }

      const emailInput = st.inputs.find(
        (i) => i.type === "email" || i.id === "email" || /email/i.test(i.placeholder)
      );
      if (emailInput) {
        // Initialize Gmail baseline right before requesting a magic link
        if (!gmailAccessToken) {
          gmailAccessToken = await getGmailAccessToken(opts.gmailCredPath);
          priorIds = new Set(await listRecentClaudeMessageIds(gmailAccessToken));
          log(`Gmail API ready (${priorIds.size} prior Claude emails indexed)`);
        }
        log(`entering email ${opts.email} on ${st.url.split("?")[0]}`);
        await cdp.clickCenter(emailInput.x, emailInput.y);
        await Bun.sleep(150);
        await cdp.eval(`(() => {
          const el = document.querySelector('input[type="email"], input#email');
          if (el) { el.focus(); el.select?.(); }
        })()`);
        await cdp.send("Input.insertText", { text: opts.email });
        await Bun.sleep(300);

        const afterFill = await readPageState(cdp);
        const submitBtn =
          afterFill.buttons.find((b) => /^continue with email$/i.test(b.text) && !b.disabled) ||
          afterFill.buttons.find((b) => /^continue$/i.test(b.text) && !b.disabled) ||
          afterFill.buttons.find((b) => b.type === "submit" && !b.disabled);
        if (!submitBtn) {
          throw new Error(
            `Could not find email submit button; visible buttons: ${JSON.stringify(afterFill.buttons.map((b) => b.text))}`
          );
        }
        notBeforeMs = Date.now() - 15_000;
        log(`clicking "${submitBtn.text}"`);
        await cdp.clickCenter(submitBtn.x, submitBtn.y);
        await Bun.sleep(1500);
        await solveVisibleHcaptchaIfPresent(cdp, visionCfg, checkDeadline, 6);
        emailSubmitted = true;
        break;
      }
    }

    // If persistent session already clicked Authorize, wait for callback redirect (handling hCaptcha or delayed hydration re-click)
    if (alreadyAuthorized && !callbackResult) {
      const waitCbUntil = Date.now() + 25_000;
      let reclicked = false;
      while (!callbackResult && Date.now() < waitCbUntil) {
        checkDeadline("waiting for OAuth callback after Authorize");
        await Bun.sleep(1000);
        await solveVisibleHcaptchaIfPresent(cdp, visionCfg, checkDeadline, 6);
        if (callbackResult) break;
        const st = await readPageState(cdp).catch(() => null);
        if (st && opts.debugDom) {
          log(`POST-AUTH url=${st.url.split("?")[0]} buttons=${JSON.stringify(st.buttons.map((b) => ({ t: b.text, d: b.disabled })))} body=${JSON.stringify(st.bodyText.slice(0, 220))}`);
        }
        // If button is still sitting there after 3s (early click before React hydration), click once more
        if (st && !reclicked && Date.now() > waitCbUntil - 22_000) {
          const btn = st.buttons.find((b) => AUTHORIZE_BTN_RE.test(b.text) && !b.disabled);
          if (btn) {
            log(`re-clicking "${btn.text}" after hydration`);
            await cdp.clickCenter(btn.x, btn.y);
            reclicked = true;
          }
        }
      }
      if (!callbackResult) {
        throw new Error("OAuth consent page did not redirect to callback after clicking Authorize");
      }
    }

    // 4. Wait for email delivery (unless callback already arrived)
    if (!callbackResult && !alreadyAuthorized) {
      // Wait briefly for send_magic_link API response (and fail fast on 429/4xx)
      const sendWaitUntil = Date.now() + 8000;
      while (!magicLinkSentOk && !authApiError && !callbackResult && Date.now() < sendWaitUntil) {
        await Bun.sleep(400);
        await solveVisibleHcaptchaIfPresent(cdp, visionCfg, checkDeadline, 6);
      }
      if (authApiError) {
        throw authApiError;
      }
      const postSubmit = await readPageState(cdp).catch(() => null);
      if (postSubmit) {
        if (/too many sign-in attempts|try again later/i.test(postSubmit.bodyText)) {
          throw new Error("RATE_LIMITED: claude.ai reported too many sign-in attempts");
        }
        if (opts.debugDom) {
          log(`post-submit url=${postSubmit.url.split("?")[0]} title=${JSON.stringify(postSubmit.title)} snippet=${JSON.stringify(postSubmit.bodyText.slice(0, 220))}`);
        }
      }

      const remainingForEmail = Math.min(95_000, Math.max(15_000, totalDeadline - Date.now() - 25_000));
      const mailAuth = await waitForClaudeAuthEmail(
        gmailAccessToken,
        opts.email,
        priorIds,
        notBeforeMs,
        remainingForEmail
      );

      if (mailAuth.kind === "magic_link") {
        log("opening magic link in an isolated incognito BrowserContext to obtain 6-digit verification code");
        // Using a separate BrowserContext guarantees claude.ai/magic-link takes
        // the cross-session `exchange_nonce_for_code` path and renders the 6-digit
        // verification code immediately, while TAB1 preserves the OAuth login session.
        const { browserContextId } = await browserCdp.send("Target.createBrowserContext", {
          disposeOnDetach: true,
        });
        let magicTargetId = null;
        let magicCdp = null;
        let extractedSixDigitCode = null;
        try {
          const created = await browserCdp.send("Target.createTarget", {
            url: mailAuth.value,
            browserContextId,
          });
          magicTargetId = created.targetId;

          const magicWsDeadline = Date.now() + 10_000;
          let magicWsUrl = null;
          while (Date.now() < magicWsDeadline) {
            const listRes = await fetch(`http://127.0.0.1:${cdpPort}/json`);
            if (listRes.ok) {
              const targets = await listRes.json();
              const found = targets.find((t) => t.id === magicTargetId && t.webSocketDebuggerUrl);
              if (found) {
                magicWsUrl = found.webSocketDebuggerUrl;
                break;
              }
            }
            await Bun.sleep(200);
          }

          if (!magicWsUrl) {
            throw new Error("Magic-link tab did not expose a CDP WebSocket target");
          }

          magicCdp = await CdpClient.connect(magicWsUrl);
          await magicCdp.send("Page.enable");
          await magicCdp.send("Runtime.enable");
          await magicCdp.send("Page.bringToFront");

          const magicWatchDeadline = Date.now() + 25_000;
          while (Date.now() < magicWatchDeadline) {
            checkDeadline("reading 6-digit code from magic-link tab");
            await Bun.sleep(600);
            const st2 = await readPageState(magicCdp).catch(() => null);
            if (!st2) continue;
            if (opts.debugDom) {
              log(`TAB2 url=${st2.url} snippet=${JSON.stringify(st2.bodyText.slice(0, 260))}`);
            }
            const codeMatch =
              st2.bodyText.match(/(?:verification code|tried to sign in)[\s\S]{0,160}?\b([0-9]{6})\b/i) ||
              st2.bodyText.match(/\b([0-9]{6})\b[\s\S]{0,40}copy code/i);
            if (codeMatch) {
              extractedSixDigitCode = codeMatch[1];
              log("extracted 6-digit verification code from isolated magic-link tab");
              break;
            }
          }

          if (!extractedSixDigitCode) {
            throw new Error("Magic-link tab did not yield a 6-digit verification code within 25s");
          }
        } finally {
          if (magicCdp) magicCdp.close();
          if (magicTargetId) {
            try {
              await browserCdp.send("Target.closeTarget", { targetId: magicTargetId });
            } catch {}
          }
          try {
            await browserCdp.send("Target.disposeBrowserContext", { browserContextId });
          } catch {}
        }

        if (extractedSixDigitCode && !callbackResult) {
          // TAB2 is now closed; bring TAB1 to front and enter the 6-digit code
          await cdp.send("Page.bringToFront");
          await Bun.sleep(300);
          let st1 = await readPageState(cdp);
          if (opts.debugDom) {
            log(`TAB1_PRE_CODE inputs=${JSON.stringify(st1.inputs)} buttons=${JSON.stringify(st1.buttons.map((b) => ({ text: b.text, disabled: b.disabled, x: Math.round(b.x), y: Math.round(b.y) })))}`);
          }
          const enterCodeBtn = st1.buttons.find((b) => /enter verification code/i.test(b.text));
          if (enterCodeBtn && st1.inputs.length === 0) {
            log(`clicking "${enterCodeBtn.text}" on login tab`);
            await cdp.clickCenter(enterCodeBtn.x, enterCodeBtn.y);
            await Bun.sleep(600);
            st1 = await readPageState(cdp);
          }
          const codeInput = st1.inputs.find(
            (i) =>
              i.type === "text" ||
              i.type === "tel" ||
              i.type === "number" ||
              /code|otp|digit/i.test(i.name + i.id + i.placeholder + i.autocomplete)
          );
          if (!codeInput) {
            throw new Error(
              `Verification code input not found on login tab (inputs=${JSON.stringify(st1.inputs)}, buttons=${JSON.stringify(st1.buttons.map((b) => b.text))})`
            );
          }
          log("entering 6-digit verification code on login tab");
          await cdp.eval(`(() => {
            const el = document.querySelector('input#code, input[autocomplete="one-time-code"]');
            if (el) { el.scrollIntoView({ block: 'center' }); el.focus(); el.select?.(); }
          })()`);
          await Bun.sleep(150);
          st1 = await readPageState(cdp);
          const refreshedInput = st1.inputs.find(
            (i) =>
              i.type === "text" ||
              i.type === "tel" ||
              i.type === "number" ||
              /code|otp|digit/i.test(i.name + i.id + i.placeholder + i.autocomplete)
          ) || codeInput;
          await cdp.clickCenter(refreshedInput.x, refreshedInput.y);
          await Bun.sleep(150);
          // Type digits key-by-key so React controlled OTP/code inputs fire keydown/input/keyup cleanly
          for (const ch of extractedSixDigitCode) {
            await cdp.send("Input.dispatchKeyEvent", {
              type: "keyDown",
              text: ch,
              unmodifiedText: ch,
              key: ch,
            });
            await cdp.send("Input.dispatchKeyEvent", {
              type: "keyUp",
              key: ch,
            });
            await Bun.sleep(30);
          }
          await Bun.sleep(400);
          const currentVal = await cdp.eval(`document.querySelector('input#code, input[autocomplete="one-time-code"]')?.value || ''`).catch(() => "");
          if (currentVal !== extractedSixDigitCode) {
            await cdp.send("Input.insertText", { text: extractedSixDigitCode });
            await Bun.sleep(400);
          }
          if (opts.debugDom) {
            const val = await cdp.eval(`document.querySelector('input#code, input[autocomplete="one-time-code"]')?.value || ''`).catch(() => "");
            log(`CODE_INPUT_VALUE_LEN=${val.length}`);
          }
          const st1After = await readPageState(cdp);
          const verifyBtn = st1After.buttons.find(
            (b) => /^(verify email address|verify|continue|submit)$/i.test(b.text) && !b.disabled
          );
          if (verifyBtn) {
            log(`clicking "${verifyBtn.text}" at (${Math.round(verifyBtn.x)},${Math.round(verifyBtn.y)})`);
            await cdp.clickCenter(verifyBtn.x, verifyBtn.y);
            await Bun.sleep(2200);
            await solveVisibleHcaptchaIfPresent(cdp, visionCfg, checkDeadline, 6);
          }
        }
      } else if (mailAuth.kind === "code") {
        log("entering 6-digit verification code in Chrome");
        const st = await readPageState(cdp);
        const codeInput = st.inputs.find(
          (i) => i.type === "text" || i.type === "tel" || i.type === "number" || /code/i.test(i.name + i.id + i.placeholder)
        );
        if (!codeInput) {
          throw new Error("Received 6-digit code email but no verification input found on page");
        }
        await cdp.clickCenter(codeInput.x, codeInput.y);
        await Bun.sleep(150);
        await cdp.send("Input.insertText", { text: mailAuth.value });
        await Bun.sleep(400);
        const st2 = await readPageState(cdp);
        const verifyBtn = st2.buttons.find((b) => /verify|continue|submit/i.test(b.text) && !b.disabled);
        if (verifyBtn) await cdp.clickCenter(verifyBtn.x, verifyBtn.y);
      }

      // 5. Wait for magic-link completion -> OAuth consent -> Authorize click -> callback capture
      let navigatedToAuthorize = false;
      let clickedAuthorizeAt = 0;
      let magicLinkOpenedAt = Date.now();

      while (!callbackResult) {
        checkDeadline("completing OAuth consent");
        if (authApiError) {
          throw authApiError;
        }
        await Bun.sleep(1200);
        await solveVisibleHcaptchaIfPresent(cdp, visionCfg, checkDeadline, 6);
        if (callbackResult) break;
        if (authApiError) {
          throw authApiError;
        }
        const st = await readPageState(cdp).catch(() => null);
        if (!st) continue;
        if (opts.debugDom) {
          log(`POST-MAGIC url=${st.url.split("?")[0]} title=${JSON.stringify(st.title)} buttons=${JSON.stringify(st.buttons.map((b) => b.text))} body=${JSON.stringify(st.bodyText.slice(0, 260))}`);
        }

        // Check if magic link landed on a verification confirm button (e.g., "Continue" / "Sign in")
        const confirmSignInBtn = st.buttons.find((b) =>
          /^(sign in|verify|continue to claude)$/i.test(b.text) && !b.disabled
        );
        if (confirmSignInBtn && st.url.includes("magic-link")) {
          log(`clicking magic-link confirm button "${confirmSignInBtn.text}"`);
          await cdp.clickCenter(confirmSignInBtn.x, confirmSignInBtn.y);
          continue;
        }

        // Check if we're on the OAuth Authorize screen (allow re-click once after 4s if hydration swallowed first click)
        const authorizeBtn = st.buttons.find(
          (b) => AUTHORIZE_BTN_RE.test(b.text) && !b.disabled
        );
        if (authorizeBtn && (clickedAuthorizeAt === 0 || Date.now() - clickedAuthorizeAt > 4000)) {
          const wrongEmail = consentPageMismatchedEmail(st.bodyText, opts.email);
          if (wrongEmail) {
            throw new Error(`OAuth consent page signed in as ${wrongEmail}, expected ${opts.email}`);
          }
          log(`clicking OAuth consent button "${authorizeBtn.text}" on ${st.url.split("?")[0]}`);
          await cdp.clickCenter(authorizeBtn.x, authorizeBtn.y);
          clickedAuthorizeAt = Date.now();
          continue;
        }

        // If magic link redirected to /new or /chats or / (logged in) instead of /oauth/authorize, navigate to authUrl
        const onAppHome =
          /^https:\/\/claude\.ai\/($|new|chats|recents|projects)/i.test(st.url) ||
          (Date.now() - magicLinkOpenedAt > 10_000 &&
            st.url.startsWith("https://claude.ai/") &&
            !st.url.includes("/login") &&
            !st.url.includes("/magic-link") &&
            !st.url.includes("/oauth/authorize"));
        if (onAppHome && !navigatedToAuthorize) {
          log(`logged in at ${st.url}; navigating to OAuth authorize URL`);
          navigatedToAuthorize = true;
          await cdp.send("Page.navigate", { url: authUrl });
          continue;
        }
      }
    }

    if (!callbackResult) {
      throw new Error("OAuth re-authentication finished without capturing callback result");
    }
    if (callbackResult.error) {
      throw new Error(
        `OAuth callback error: ${callbackResult.error} ${callbackResult.errorDescription || ""}`.trim()
      );
    }
    if (callbackResult.state !== expectedState) {
      throw new Error(
        `OAuth state mismatch (expected=${expectedState.slice(0, 8)}..., got=${String(callbackResult.state).slice(0, 8)}...)`
      );
    }
    // Give Chrome a brief moment to flush session cookies to persistent profile
    await Bun.sleep(300);
    return { code: callbackResult.code, state: callbackResult.state };
  } finally {
    process.off("SIGTERM", onSignal);
    process.off("SIGINT", onSignal);
    if (cdp) cdp.close();
    if (browserCdp) browserCdp.close();
    if (chrome) {
      try {
        chrome.kill("SIGTERM");
      } catch {}
      await Promise.race([chrome.exited.catch(() => {}), Bun.sleep(2500)]);
      if (chrome.exitCode === null) {
        try {
          chrome.kill("SIGKILL");
        } catch {}
        await chrome.exited.catch(() => {});
      }
    }
    if (xvfb) {
      try {
        xvfb.proc.kill();
      } catch {}
      await xvfb.proc.exited.catch(() => {});
    }
    if (shouldDeleteProfile) {
      try {
        rmSync(profileDir, { recursive: true, force: true });
      } catch {}
    }
  }
}

if (import.meta.main) {
  const opts = parseArgs(process.argv.slice(2));
  try {
    const result = await runReauth(opts);
    process.stdout.write(JSON.stringify(result) + "\n");
    process.exit(0);
  } catch (err) {
    log(`FAILED: ${err?.stack || err?.message || String(err)}`);
    process.exit(1);
  }
}
