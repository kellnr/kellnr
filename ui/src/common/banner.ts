import { Marked } from "marked";

const marked = new Marked();

/** Markdown source as raw HTML, not sanitized. Sanitize before inserting. */
export function renderBannerMarkdown(markdown: string): string {
  return marked.parse(markdown, { async: false });
}

const BANNER_STORAGE_PREFIX = "kellnr.banner.dismissed";

/**
 * Deterministic, lossy hash of the banner content. Used in the dismissal key
 * so changing any visible field re-shows the banner in browsers that
 * dismissed the previous text.
 */
function hashContent(content: string): string {
  let hash = 0;
  for (let i = 0; i < content.length; i++) {
    hash = (hash * 31 + content.charCodeAt(i)) | 0;
  }
  return (hash >>> 0).toString(36);
}

/** `localStorage` key used to remember a dismissed banner in a browser. */
export function bannerStorageKey(
  title: string | null,
  message: string,
  severity: string | null,
): string {
  const content = `${title ?? ""}\u0000${message}\u0000${severity ?? ""}`;
  return `${BANNER_STORAGE_PREFIX}.${hashContent(content)}`;
}
