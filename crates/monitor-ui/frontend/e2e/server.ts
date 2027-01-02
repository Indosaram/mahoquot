import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { resolve } from "node:path";

const artifact = await readFile(resolve(process.cwd(), "../ui/index.html"), "utf8");
const port = Number(process.env.MAHOQUOT_E2E_PORT ?? 18847);

createServer(async (request, response) => {
  const path = new URL(request.url ?? "/", `http://127.0.0.1:${port}`).pathname;
  if (path === "/management.html" || path === "/") {
    response.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
    response.end(artifact);
    return;
  }
  if (path === "/surface.html") {
    const surface = await readFile(resolve(process.cwd(), "../ui/surface.html"));
    response.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
    response.end(surface);
    return;
  }
  const logo = /^\/provider-logos\/([\w-]+\.svg)$/.exec(path)?.[1];
  if (logo) {
    const svg = await readFile(resolve(process.cwd(), "../ui/provider-logos", logo));
    response.writeHead(200, { "Content-Type": "image/svg+xml" });
    response.end(svg);
    return;
  }
  response.writeHead(404);
  response.end("not found");
}).on("error", (error: NodeJS.ErrnoException) => {
  console.error(error);
  process.exit(error.code === "EADDRINUSE" ? 98 : 1);
}).listen(port, "127.0.0.1", () => {
  console.log("mahoquot-e2e-ready");
});
