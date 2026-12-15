import { expect, test } from "@playwright/test";

test("disabled account overflow menu renders above and stays clickable over the next card", async ({
  page,
}, testInfo) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.addInitScript(() => {
    localStorage.setItem("mahoquot.base", "http://127.0.0.1:18847");
    localStorage.setItem("mahoquot.key", "mock-stacking-only");
  });

  await page.route("**/*", async (route) => {
    const url = new URL(route.request().url());
    const path = url.pathname;
    if (url.origin === "http://127.0.0.1:18847" && path === "/management.html") {
      return route.continue();
    }
    if (path === "/healthz") {
      return route.fulfill({ json: { status: "ok", version: "mock", api_schema: 1 } });
    }
    if (path === "/admin/stats") {
      return route.fulfill({
        json: {
          uptime_secs: 60,
          in_flight: 0,
          served: 0,
          failed_over: 0,
          refreshed: 0,
          history: [],
          accounts: [
            {
              id: "claude-first",
              provider: "claude",
              health: { status: "disabled" },
              ok: 0,
              fails: 0,
              can_reset: false,
              reset_credits_available: 0,
              supports_reset: true,
              usage: {
                windows: [{ label: "5h", tokens: 0, cost_usd: null }],
              },
            },
            {
              id: "claude-second",
              provider: "claude",
              health: { status: "disabled" },
              ok: 0,
              fails: 0,
              can_reset: false,
              reset_credits_available: 0,
              supports_reset: true,
            },
          ],
        },
      });
    }
    if (path === "/v0/management/auth-files") {
      return route.fulfill({
        json: {
          files: [
            {
              name: "claude-first.json",
              email: "first@example.test",
              type: "claude",
              size: 100,
              auth_index: "0",
              path: "/fixture/claude-first.json",
              disabled: true,
              unavailable: false,
              runtime_only: false,
            },
            {
              name: "claude-second.json",
              email: "second@example.test",
              type: "claude",
              size: 100,
              auth_index: "1",
              path: "/fixture/claude-second.json",
              disabled: true,
              unavailable: false,
              runtime_only: false,
            },
          ],
        },
      });
    }
    if (path === "/v0/management/warmup/settings") {
      return route.fulfill({ json: { providers: {}, accounts: {} } });
    }
    if (path === "/v0/management/warmup/status") {
      return route.fulfill({ json: { accounts: {} } });
    }
    if (path === "/v0/management/logs") {
      return route.fulfill({ json: { records: [] } });
    }
    return route.fulfill({ json: {} });
  });

  await page.goto("/management.html");
  await page.getByRole("button", { name: "Accounts", exact: true }).click();
  await expect(page.locator('.account-card[data-disabled="true"]')).toHaveCount(2);

  await page.getByRole("button", { name: "More actions for claude-first.json" }).click();
  const menu = page.getByRole("menu");
  const removeItem = page.getByRole("menuitem", { name: "Remove claude-first.json" });
  await expect(menu).toBeVisible();
  await expect(removeItem).toBeVisible();

  const opacity = await menu.evaluate((el) => getComputedStyle(el).opacity);
  expect(opacity).toBe("1");

  const removeBox = await removeItem.boundingBox();
  const secondActionsBox = await page
    .locator('.account-card[data-disabled="true"]')
    .nth(1)
    .locator(".account-actions")
    .boundingBox();
  const menuBox = await menu.boundingBox();
  if (!removeBox || !secondActionsBox || !menuBox) {
    throw new Error("Expected menu, remove item, and second card actions to have layout boxes");
  }

  const overlapX =
    Math.max(removeBox.x, secondActionsBox.x) +
    (Math.min(removeBox.x + removeBox.width, secondActionsBox.x + secondActionsBox.width) -
      Math.max(removeBox.x, secondActionsBox.x)) /
      2;
  const overlapY =
    Math.max(removeBox.y, secondActionsBox.y) +
    (Math.min(removeBox.y + removeBox.height, secondActionsBox.y + secondActionsBox.height) -
      Math.max(removeBox.y, secondActionsBox.y)) /
      2;

  expect(menuBox.y + menuBox.height).toBeGreaterThan(secondActionsBox.y);

  const hitPointX =
    overlapX >= removeBox.x && overlapX <= removeBox.x + removeBox.width
      ? overlapX
      : removeBox.x + removeBox.width / 2;
  const hitPointY =
    overlapY >= removeBox.y && overlapY <= removeBox.y + removeBox.height
      ? overlapY
      : removeBox.y + removeBox.height / 2;

  const hitBelongsToRemove = await removeItem.evaluate(
    (el, pt) => {
      const hit = document.elementFromPoint(pt.x, pt.y);
      return hit !== null && (hit === el || el.contains(hit));
    },
    { x: hitPointX, y: hitPointY },
  );
  expect(hitBelongsToRemove).toBe(true);

  await page.screenshot({ path: testInfo.outputPath("disabled-overflow-menu.png") });

  await removeItem.click();
  await expect(
    page.getByRole("button", { name: "Confirm removing claude-first.json" }),
  ).toBeVisible();
});
