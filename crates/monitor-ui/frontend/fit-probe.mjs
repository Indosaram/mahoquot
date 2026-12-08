
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { resolve } from "node:path";
import { chromium } from "@playwright/test";

const artifact = await readFile(resolve(process.cwd(), "../ui/index.html"), "utf8");
const port = 18894;
const server = createServer((req, res) => {
  const p = new URL(req.url ?? "/", "http://127.0.0.1:" + port).pathname;
  if (p === "/management.html" || p === "/") { res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" }); res.end(artifact); return; }
  res.writeHead(404); res.end("nf");
}).listen(port, "127.0.0.1");

const PROVIDERS = ["codex","claude","antigravity","cline","openrouter","deepseek","kimi","kiro","groq"];
const statsFor = (n) => ({ uptime_secs: 7200, in_flight: 2, served: 840, failed_over: 4, refreshed: 18,
  ttft: { p50_ms: 95, p90_ms: 180, p99_ms: 320, samples: 42 },
  accounts: PROVIDERS.slice(0, n).map((provider, i) => ({
    id: "a-" + provider, provider, health: { status: "available" }, ok: 10, fails: 0,
    usage: { primary: { used_percent: 20 + i, reset_after_seconds: 1800 }, reset_credits_available: 0 } })) });

const browser = await chromium.launch();
for (const n of [3,4,5,6,7,8,9]) {
  const page = await browser.newPage({ viewport: { width: 420, height: 560 }, deviceScaleFactor: 2 });
  await page.addInitScript(() => {
    const handlers = new Map();
    localStorage.setItem("mahoquot.base", "");
    localStorage.setItem("mahoquot.key", "relay-test-key");
    localStorage.setItem("mahoquot.mgmt", "management-test-key");
    window.open = () => null;
    Object.assign(window, {
      __TAURI__: { core: { invoke: async () => undefined },
        event: { listen: async (e, h) => { const s = handlers.get(e) ?? new Set(); s.add(h); handlers.set(e, s); return () => s.delete(h); } } },
      __emitNotchEvent: (e, p) => { for (const h of handlers.get(e) ?? []) h({ payload: p }); },
    });
  });
  await page.route("**/admin/stats*", (r) => r.fulfill({ json: statsFor(n) }));
  await page.route("**/admin/accounts/**", (r) => r.fulfill({ json: { ok: true } }));
  await page.route((u) => u.pathname.startsWith("/v0/management/auth-files"), (r) => r.fulfill({ json: { files: [] } }));
  await page.route((u) => u.pathname.startsWith("/v0/management/logs"), (r) => r.fulfill({ json: { lines: [] } }));
  await page.goto("http://127.0.0.1:" + port + "/management.html?surface=notch", { waitUntil: "networkidle" });
  await page.waitForTimeout(500);
  await page.evaluate(() => window.__emitNotchEvent("notch-hover", true));
  await page.waitForTimeout(800);
  const m = await page.evaluate(() => {
    const q = (s) => document.querySelector(s);
    const b = (el) => { if (!el) return null; const r = el.getBoundingClientRect(); return { x:+r.x.toFixed(1), y:+r.y.toFixed(1), w:+r.width.toFixed(1), h:+r.height.toFixed(1), bottom:+r.bottom.toFixed(1) }; };
    const rings = [...document.querySelectorAll(".notch-ring-item")];
    return {
      count: q(".notch-surface")?.getAttribute("data-count"),
      rings: rings.length,
      surface: b(q(".notch-surface")),
      island: b(q(".notch-island-shape")),
      firstRing: b(rings[0]),
      lastRing: b(rings[rings.length - 1]),
      viewportH: window.innerHeight,
    };
  });
  const overflowTop = m.island && m.firstRing ? +(m.island.y - m.firstRing.y).toFixed(1) : null;
  const overflowBottom = m.island && m.lastRing ? +(m.lastRing.bottom - m.island.bottom).toFixed(1) : null;
  console.log(JSON.stringify({ n, count: m.count, rings: m.rings, island: m.island, first: m.firstRing?.y, lastBottom: m.lastRing?.bottom, overflowTop, overflowBottom }));
  await page.close();
}
await browser.close(); server.close();

