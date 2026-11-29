import { test } from "node:test";
import assert from "node:assert/strict";
import { bannerStorageKey, renderBannerMarkdown } from "./banner.ts";
import { README_SANITIZE_CONFIG } from "./sanitize.ts";

test("banner markdown renders links and emphasis", () => {
  const html = renderBannerMarkdown("See the [wiki](https://example.com) and **note**.");
  assert.ok(html.includes('<a href="https://example.com">wiki</a>'), html);
  assert.ok(html.includes("<strong>note</strong>"), html);
});

test("banner sanitizer forbids styling and form elements", () => {
  for (const tag of ["style", "form", "input", "button", "textarea", "select"]) {
    assert.ok(README_SANITIZE_CONFIG.FORBID_TAGS.includes(tag), tag);
  }
  assert.deepEqual(README_SANITIZE_CONFIG.FORBID_ATTR, ["style"]);
});

test("banner dismissal key is stable for the same content", () => {
  assert.equal(
    bannerStorageKey("Maintenance", "Down at 02:00", "info"),
    bannerStorageKey("Maintenance", "Down at 02:00", "info"),
  );
});

test("banner dismissal key changes with the message", () => {
  assert.notEqual(
    bannerStorageKey("Maintenance", "Down at 02:00", "info"),
    bannerStorageKey("Maintenance", "Down at 03:00", "info"),
  );
});

test("banner dismissal key changes with the title", () => {
  assert.notEqual(
    bannerStorageKey("Maintenance", "Down at 02:00", "info"),
    bannerStorageKey("Outage", "Down at 02:00", "info"),
  );
});

test("banner dismissal key changes with the severity", () => {
  assert.notEqual(
    bannerStorageKey("Maintenance", "Down at 02:00", "info"),
    bannerStorageKey("Maintenance", "Down at 02:00", "error"),
  );
});

test("banner dismissal key changes when severity becomes unset", () => {
  assert.notEqual(
    bannerStorageKey("Maintenance", "Down at 02:00", "info"),
    bannerStorageKey("Maintenance", "Down at 02:00", null),
  );
});
