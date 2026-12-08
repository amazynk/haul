import type { Settings } from "./settings";

/** The subset of a browser DownloadItem the decision needs. */
export interface DownloadCandidate {
  url: string;
  finalUrl?: string | undefined;
  referrer?: string | undefined;
  filename?: string | undefined;
  /** Bytes; -1 or 0 when unknown. */
  totalBytes?: number | undefined;
  incognito: boolean;
  state?: string | undefined;
  /** ISO time the download started. */
  startTime?: string | undefined;
  byExtensionId?: string | undefined;
}

export interface CaptureContext {
  now: number;
  /** Alt-click bypass window end (ms epoch). */
  bypassUntil: number;
}

export type Decision = { capture: true; reason: string } | { capture: false; reason: string };

/** Chrome replays old downloads on startup; anything older than this is ignored. */
export const STALE_MS = 30_000;
const CAPTURABLE_SCHEMES = new Set(["http:", "https:", "ftp:"]);

export function fileExtension(nameOrUrl: string): string | undefined {
  let path = nameOrUrl;
  try {
    path = new URL(nameOrUrl).pathname;
  } catch {
    // Not a URL: treat as a file path.
  }
  const base = path.split(/[\\/]/).pop() ?? "";
  const m = /\.([a-z0-9]{1,10})$/i.exec(decodeSafe(base));
  return m?.[1]?.toLowerCase();
}

function decodeSafe(s: string): string {
  try {
    return decodeURIComponent(s);
  } catch {
    return s;
  }
}

export function hostOf(url: string | undefined): string | undefined {
  if (!url) return undefined;
  try {
    return new URL(url).hostname.toLowerCase() || undefined;
  } catch {
    return undefined;
  }
}

export function siteBlocked(host: string | undefined, neverSites: readonly string[]): boolean {
  if (!host) return false;
  return neverSites.some((s) => host === s || host.endsWith(`.${s}`));
}

export function shouldCapture(d: DownloadCandidate, s: Settings, ctx: CaptureContext): Decision {
  const url = d.finalUrl || d.url;
  const skip = (reason: string): Decision => ({ capture: false, reason });

  if (!s.captureEnabled) return skip("capture disabled");
  if (ctx.now < ctx.bypassUntil) return skip("bypassed (Alt)");
  if (d.byExtensionId) return skip("started by an extension");
  if (d.state && d.state !== "in_progress") return skip(`state ${d.state}`);
  if (d.startTime) {
    const t = Date.parse(d.startTime);
    if (Number.isFinite(t) && ctx.now - t > STALE_MS) return skip("stale event");
  }
  let scheme: string;
  try {
    scheme = new URL(url).protocol;
  } catch {
    return skip("invalid URL");
  }
  if (!CAPTURABLE_SCHEMES.has(scheme)) return skip(`scheme ${scheme}`);
  if (d.incognito && !s.capturePrivate) return skip("private window");
  if (siteBlocked(hostOf(url), s.neverSites) || siteBlocked(hostOf(d.referrer), s.neverSites)) {
    return skip("site excluded");
  }

  const ext = fileExtension(d.filename || "") ?? fileExtension(url);
  if (ext && s.fileTypes.includes(ext)) return { capture: true, reason: `type .${ext}` };
  const size = d.totalBytes ?? -1;
  if (size > 0 && size >= s.minSizeMB * 1024 * 1024) return { capture: true, reason: `size ${size}` };
  return skip(size > 0 ? "below size threshold" : "size unknown and type not listed");
}
