import { Marked } from "marked";
import type { Banner } from "../types/settings";

const marked = new Marked();

/** Markdown source as raw HTML, not sanitized. Sanitize before inserting. */
export function renderBannerMarkdown(markdown: string): string {
  return marked.parse(markdown, { async: false });
}

/**
 * Holds the content of the banner the user dismissed last. Any change of a
 * visible field shows the banner again.
 */
const DISMISSED_KEY = "kellnr.banner.dismissed";

function bannerContent(banner: Banner): string {
  return `${banner.title ?? ""}\u0000${banner.message}\u0000${banner.severity ?? ""}`;
}

export function isBannerDismissed(banner: Banner): boolean {
  return localStorage.getItem(DISMISSED_KEY) === bannerContent(banner);
}

export function rememberBannerDismissed(banner: Banner): void {
  localStorage.setItem(DISMISSED_KEY, bannerContent(banner));
}
