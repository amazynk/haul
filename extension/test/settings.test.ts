import { describe, expect, it } from "vitest";
import { DEFAULT_SETTINGS, normalizeSettings, normalizeSite, parseFileTypes, parseSites } from "../src/settings";

describe("settings", () => {
  it("has the documented defaults", () => {
    expect(DEFAULT_SETTINGS.captureEnabled).toBe(true);
    expect(DEFAULT_SETTINGS.minSizeMB).toBe(1);
    expect(DEFAULT_SETTINGS.capturePrivate).toBe(false);
    expect(DEFAULT_SETTINGS.neverSites).toEqual([]);
    expect(DEFAULT_SETTINGS.fileTypes).toContain("zip");
    expect(DEFAULT_SETTINGS.fileTypes).not.toContain("pdf");
    expect(Object.isFrozen(DEFAULT_SETTINGS)).toBe(true);
  });
  it("fills defaults for missing or invalid stored values", () => {
    expect(normalizeSettings(undefined)).toEqual(DEFAULT_SETTINGS);
    expect(normalizeSettings({ minSizeMB: -3, captureEnabled: "yes", fileTypes: [1] })).toEqual(DEFAULT_SETTINGS);
    expect(normalizeSettings({ minSizeMB: 0, capturePrivate: true, neverSites: ["a.com"] }))
      .toMatchObject({ minSizeMB: 0, capturePrivate: true, neverSites: ["a.com"] });
  });
  it("returns copies, not the frozen defaults", () => {
    const s = normalizeSettings({});
    s.fileTypes.push("x");
    expect(DEFAULT_SETTINGS.fileTypes).not.toContain("x");
  });
  it("parses file type lists", () => {
    expect(parseFileTypes(".ZIP, *.iso  mp4;mp4 bad/type")).toEqual(["zip", "iso", "mp4"]);
  });
  it("normalises sites", () => {
    expect(normalizeSite("*.Example.com")).toBe("example.com");
    expect(normalizeSite("https://dl.example.com/path?q")).toBe("dl.example.com");
    expect(normalizeSite("  ")).toBeUndefined();
    expect(parseSites("example.com\nhttps://example.com/x\n\nfoo.org")).toEqual(["example.com", "foo.org"]);
  });
});
