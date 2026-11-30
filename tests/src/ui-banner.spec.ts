/**
 * UI tests for the admin banner.
 *
 * Tests:
 * - The banner appears right after login when auth is required
 * - A dismissed banner stays hidden and comes back when its content changes
 *
 * Uses the same local Kellnr + Playwright pattern as other ui-*.spec.ts tests.
 */

import { test, expect, loginAndWait, DEFAULT_ADMIN_USER, DEFAULT_ADMIN_PASSWORD } from "./lib/ui-fixtures";
import {
  restrictToSingleWorkerBecauseFixedPorts,
  assertKellnrBinaryExists,
} from "./testUtils";
import { startLocalKellnr, type StartedLocalKellnr } from "./lib/local";

function startWithBanner(message: string): Promise<StartedLocalKellnr> {
  return startLocalKellnr({
    name: `kellnr-banner-${Date.now()}`,
    env: {
      KELLNR_REGISTRY__AUTH_REQUIRED: "true",
      KELLNR_BANNER__ENABLED: "true",
      KELLNR_BANNER__TITLE: "Maintenance window",
      KELLNR_BANNER__MESSAGE: message,
      KELLNR_BANNER__SEVERITY: "warning",
      KELLNR_BANNER__DISMISSIBLE: "true",
    },
  });
}

test.describe("Admin banner UI Tests", () => {
  restrictToSingleWorkerBecauseFixedPorts();

  let started: StartedLocalKellnr;

  test.beforeAll(async () => {
    test.setTimeout(60_000);
    assertKellnrBinaryExists();
    started = await startWithBanner("See the [wiki](https://example.com) and **note**.");
    console.log("[setup] Server ready at", started.baseUrl);
  });

  test.afterAll(async () => {
    if (started) {
      console.log("[teardown] Stopping Kellnr process");
      await started.stop();
    }
  });

  test("Banner appears right after login", async ({ page }) => {
    await loginAndWait(page, started.baseUrl, DEFAULT_ADMIN_USER, DEFAULT_ADMIN_PASSWORD);

    const banner = page.getByTestId("admin-banner");
    await expect(banner).toBeVisible();
    await expect(banner).toContainText("Maintenance window");
    // A persistent notice, not announced as an alert on every page load
    await expect(banner).toHaveAttribute("role", "status");
    await expect(banner.getByRole("link", { name: "wiki" })).toBeVisible();
  });

  test("Dismissed banner stays hidden until its content changes", async ({ page }) => {
    test.setTimeout(90_000);
    await loginAndWait(page, started.baseUrl, DEFAULT_ADMIN_USER, DEFAULT_ADMIN_PASSWORD);
    const banner = page.getByTestId("admin-banner");
    await expect(banner).toBeVisible();

    await banner.getByRole("button", { name: "Close" }).click();
    await expect(banner).toBeHidden();
    const bannerLoaded = page.waitForResponse((r) => r.url().endsWith("/api/v1/ui/banner") && r.ok());
    await page.reload();
    await bannerLoaded;
    await expect(banner).toBeHidden();

    await started.stop();
    started = await startWithBanner("Extended until 04:00.");
    await loginAndWait(page, started.baseUrl, DEFAULT_ADMIN_USER, DEFAULT_ADMIN_PASSWORD);
    await expect(banner).toContainText("Extended until 04:00.");
  });
});
