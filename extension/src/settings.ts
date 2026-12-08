export interface Settings {
  captureEnabled: boolean;
  /** Capture downloads at least this large (MB) when the size is known. 0 = any known size. */
  minSizeMB: number;
  /** Extensions (no dot, lowercase) that are always captured regardless of size. */
  fileTypes: string[];
  /** Hosts never captured; matches subdomains too. */
  neverSites: string[];
  capturePrivate: boolean;
}

export const DEFAULT_SETTINGS: Readonly<Settings> = Object.freeze({
  captureEnabled: true,
  minSizeMB: 1,
  fileTypes: [
    "zip", "7z", "rar", "tar", "gz", "bz2", "xz", "zst",
    "iso", "img", "dmg", "pkg", "exe", "msi", "deb", "rpm", "appimage", "apk",
    "mp4", "mkv", "avi", "mov", "webm", "mp3", "flac", "m4a",
  ],
  neverSites: [],
  capturePrivate: false,
});

/** Splits user text on whitespace/commas into unique lowercase entries. */
export function parseList(text: string): string[] {
  const out = text.split(/[\s,;]+/).map((s) => s.trim().toLowerCase()).filter(Boolean);
  return [...new Set(out)];
}

export function parseFileTypes(text: string): string[] {
  return parseList(text).map((t) => t.replace(/^\*?\./, "")).filter((t) => /^[a-z0-9][a-z0-9_-]*$/.test(t));
}

/** Accepts "example.com", "*.example.com" or a full URL and returns the bare host. */
export function normalizeSite(entry: string): string | undefined {
  let s = entry.trim().toLowerCase().replace(/^\*\./, "");
  if (!s) return undefined;
  if (!/^[a-z][a-z0-9+.-]*:\/\//.test(s)) s = `http://${s}`;
  try {
    return new URL(s).hostname.replace(/\.$/, "") || undefined;
  } catch {
    return undefined;
  }
}

export function parseSites(text: string): string[] {
  return [...new Set(parseList(text).map(normalizeSite).filter((s): s is string => !!s))];
}

/** Coerces whatever is in storage into valid settings, filling defaults. */
export function normalizeSettings(raw: unknown): Settings {
  const r = (raw && typeof raw === "object" ? raw : {}) as Record<string, unknown>;
  const bool = (v: unknown, d: boolean) => (typeof v === "boolean" ? v : d);
  const list = (v: unknown, d: readonly string[]) =>
    Array.isArray(v) && v.every((x) => typeof x === "string") ? [...(v as string[])] : [...d];
  const size = typeof r.minSizeMB === "number" && Number.isFinite(r.minSizeMB) && r.minSizeMB >= 0
    ? r.minSizeMB
    : DEFAULT_SETTINGS.minSizeMB;
  return {
    captureEnabled: bool(r.captureEnabled, DEFAULT_SETTINGS.captureEnabled),
    minSizeMB: size,
    fileTypes: list(r.fileTypes, DEFAULT_SETTINGS.fileTypes),
    neverSites: list(r.neverSites, DEFAULT_SETTINGS.neverSites),
    capturePrivate: bool(r.capturePrivate, DEFAULT_SETTINGS.capturePrivate),
  };
}
