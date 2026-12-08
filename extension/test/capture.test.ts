import { describe, expect, it } from "vitest";
import { fileExtension, shouldCapture, siteBlocked, STALE_MS, type DownloadCandidate } from "../src/capture";
import { DEFAULT_SETTINGS, type Settings } from "../src/settings";

const MB = 1024 * 1024;
const now = Date.parse("2026-11-11T12:00:00Z");
const ctx = { now, bypassUntil: 0 };
const s = (p: Partial<Settings> = {}): Settings => ({ ...DEFAULT_SETTINGS, fileTypes: [...DEFAULT_SETTINGS.fileTypes], ...p });
const dl = (p: Partial<DownloadCandidate> = {}): DownloadCandidate => ({
  url: "https://example.com/file.bin",
  totalBytes: 5 * MB,
  incognito: false,
  state: "in_progress",
  startTime: new Date(now - 1000).toISOString(),
  ...p,
});

describe("shouldCapture", () => {
  it("captures large downloads of unknown type", () => {
    expect(shouldCapture(dl(), s(), ctx).capture).toBe(true);
  });
  it("respects the size threshold", () => {
    expect(shouldCapture(dl({ totalBytes: MB - 1 }), s(), ctx)).toEqual({ capture: false, reason: "below size threshold" });
    expect(shouldCapture(dl({ totalBytes: MB }), s(), ctx).capture).toBe(true);
    expect(shouldCapture(dl({ totalBytes: 3 * MB }), s({ minSizeMB: 4 }), ctx).capture).toBe(false);
    expect(shouldCapture(dl({ totalBytes: 10 }), s({ minSizeMB: 0 }), ctx).capture).toBe(true);
  });
  it("does not capture unknown size unless the type is listed", () => {
    expect(shouldCapture(dl({ totalBytes: -1 }), s(), ctx).capture).toBe(false);
    expect(shouldCapture(dl({ totalBytes: 0 }), s(), ctx).capture).toBe(false);
    expect(shouldCapture(dl({ totalBytes: -1, url: "https://x.org/a/b.ISO?x=1" }), s(), ctx).capture).toBe(true);
  });
  it("captures listed file types regardless of size, using filename first", () => {
    expect(shouldCapture(dl({ totalBytes: 10, url: "https://x.org/dl?id=3", filename: "/home/u/Downloads/setup.exe" }), s(), ctx))
      .toEqual({ capture: true, reason: "type .exe" });
    expect(shouldCapture(dl({ totalBytes: 10, url: "https://x.org/a.zip" }), s({ fileTypes: [] }), ctx).capture).toBe(false);
  });
  it("prefers finalUrl over url", () => {
    const d = dl({ totalBytes: -1, url: "https://x.org/go", finalUrl: "https://cdn.x.org/f.mkv" });
    expect(shouldCapture(d, s(), ctx).capture).toBe(true);
  });
  it("skips blob:, data: and file: URLs", () => {
    for (const url of ["blob:https://x.org/uuid", "data:application/zip;base64,AAAA", "file:///tmp/a.zip"]) {
      expect(shouldCapture(dl({ url }), s(), ctx).capture).toBe(false);
    }
  });
  it("skips private windows unless enabled", () => {
    expect(shouldCapture(dl({ incognito: true }), s(), ctx)).toEqual({ capture: false, reason: "private window" });
    expect(shouldCapture(dl({ incognito: true }), s({ capturePrivate: true }), ctx).capture).toBe(true);
  });
  it("honours the master switch and the Alt bypass window", () => {
    expect(shouldCapture(dl(), s({ captureEnabled: false }), ctx).capture).toBe(false);
    expect(shouldCapture(dl(), s(), { now, bypassUntil: now + 1 }).capture).toBe(false);
    expect(shouldCapture(dl(), s(), { now, bypassUntil: now }).capture).toBe(true);
  });
  it("skips stale, finished and extension-initiated downloads", () => {
    expect(shouldCapture(dl({ startTime: new Date(now - STALE_MS - 1).toISOString() }), s(), ctx).reason).toBe("stale event");
    expect(shouldCapture(dl({ state: "complete" }), s(), ctx).capture).toBe(false);
    expect(shouldCapture(dl({ byExtensionId: "abc" }), s(), ctx).capture).toBe(false);
  });
  it("skips excluded sites by file host or referrer host", () => {
    const set = s({ neverSites: ["example.com"] });
    expect(shouldCapture(dl({ url: "https://dl.example.com/x.zip" }), set, ctx).reason).toBe("site excluded");
    expect(shouldCapture(dl({ url: "https://cdn.net/x.zip", referrer: "https://example.com/page" }), set, ctx).capture).toBe(false);
    expect(shouldCapture(dl({ url: "https://notexample.com/x.zip" }), set, ctx).capture).toBe(true);
  });
});

describe("helpers", () => {
  it("extracts extensions from URLs and paths", () => {
    expect(fileExtension("https://x.org/a/b.tar.gz?q=1#f")).toBe("gz");
    expect(fileExtension("C:\\Users\\me\\Setup.EXE")).toBe("exe");
    expect(fileExtension("https://x.org/my%20file.mp4")).toBe("mp4");
    expect(fileExtension("https://x.org/download")).toBeUndefined();
    expect(fileExtension("")).toBeUndefined();
  });
  it("matches sites including subdomains only", () => {
    expect(siteBlocked("a.b.example.com", ["example.com"])).toBe(true);
    expect(siteBlocked("badexample.com", ["example.com"])).toBe(false);
    expect(siteBlocked(undefined, ["example.com"])).toBe(false);
  });
});
