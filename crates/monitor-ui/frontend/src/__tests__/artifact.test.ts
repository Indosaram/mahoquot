import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";

describe("single-file operations artifact", () => {
  it("contains the app marker and no external runtime assets", async () => {
    const html = await readFile(resolve(process.cwd(), "../ui/index.html"), "utf8");
    expect(html).toContain('data-mahoquot-app="operations-console"');
    expect(html).toContain("Overview");
    expect(html).toContain("Accounts");
    expect(html).toContain("Settings");
    expect(html).not.toMatch(/<script[^>]+src=/i);
    expect(html).not.toMatch(/<link[^>]+href=["']https?:/i);
  });

  it("ships the notch and tray without console surfaces or external runtime assets", async () => {
    const html = await readFile(resolve(process.cwd(), "../ui/surface.html"), "utf8");
    expect(html).toContain('data-mahoquot-app="compact-surface"');
    // The stylesheet is shared with the console, so only the script is checked.
    const script = html.slice(html.indexOf("<script"), html.indexOf("</script>"));
    expect(script).toContain("notch-trigger-strip");
    expect(script).toContain("tray-empty");
    for (const consoleMarker of ["operations-console", "schema-banner", "gateway-failure-banner"]) {
      expect(script).not.toContain(consoleMarker);
    }
    expect(html).not.toMatch(/<script[^>]+src=/i);
    expect(html).not.toMatch(/<link[^>]+href=["']https?:/i);
  });
});
