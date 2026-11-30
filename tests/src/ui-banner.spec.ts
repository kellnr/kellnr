/**
 * UI tests for the admin banner.
 *
 * Tests:
 * - The banner is shown on the landing page and the crate search page
 * - The startup-config screen lists the banner section
 *
 * Uses the same local Kellnr + Playwright pattern as other ui-*.spec.ts tests.
 */

import type { Page } from "@playwright/test";
import { test, expect, loginAndWait, DEFAULT_ADMIN_USER, DEFAULT_ADMIN_PASSWORD } from "./lib/ui-fixtures";
import {
  restrictToSingleWorkerBecauseFixedPorts,
  assertKellnrBinaryExists,
} from "./testUtils";
import { startLocalKellnr, type StartedLocalKellnr } from "./lib/local";

test.describe("Admin banner UI Tests", () => {
  restrictToSingleWorkerBecauseFixedPorts();

  let started: StartedLocalKellnr;
  let baseUrl: string;

  test.beforeAll(async () => {
    test.setTimeout(60_000);

    assertKellnrBinaryExists();
    console.log("[setup] Kellnr binary is available");

    const suffix = `${Date.now()}`;

    started = await startLocalKellnr({
      name: `kellnr-banner-${suffix}`,
      env: {
        KELLNR_REGISTRY__AUTH_REQUIRED: "true",
        KELLNR_BANNER__ENABLED: "true",
        KELLNR_BANNER__TITLE: "Maintenance window",
        KELLNR_BANNER__MESSAGE: "See the [wiki](https://example.com) and **note**.",
        KELLNR_BANNER__SEVERITY: "warning",
        KELLNR_BANNER__DISMISSIBLE: "false",
      },
    });

    baseUrl = started.baseUrl;
    console.log("[setup] Server ready at", baseUrl);
    console.log("[setup] Done");
  });

  test.afterAll(async () => {
    if (started) {
      console.log("[teardown] Stopping Kellnr process");
      await started.stop();
    }
  });

  test("Banner is visible on the landing and crates pages", async ({ page }) => {
    await loginAndWait(page, baseUrl, DEFAULT_ADMIN_USER, DEFAULT_ADMIN_PASSWORD);

    await page.goto(`${baseUrl}/`);
    const banner = page.getByTestId("admin-banner");
    await expect(banner).toBeVisible();
    await expect(banner).toContainText("Maintenance window");
    await expect(banner.getByRole("link", { name: "wiki" })).toBeVisible();

    await page.goto(`${baseUrl}/crates`);
    await expect(page.getByTestId("admin-banner")).toBeVisible();
  });

  test("Startup config lists the banner section", async ({ page }) => {
    await loginAndWait(page, baseUrl, DEFAULT_ADMIN_USER, DEFAULT_ADMIN_PASSWORD);
    await page.goto(`${baseUrl}/settings`);

    await expect(page.getByTestId("nav-startup-config")).toBeVisible();
    await page.getByTestId("nav-startup-config").click();

    await page.getByRole("button", { name: "Expand all" }).click();

    await expect(page.getByRole("button", { name: /^Banner/ })).toBeVisible();
    await expect(page.locator(".config-row").filter({ hasText: "Maintenance window" })).toBeVisible();
  });
});
