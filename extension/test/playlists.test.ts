import { describe, expect, it } from "vitest";
import { playlistAllowed, playlistPatterns } from "../src/playlists";

describe("playlistAllowed", () => {
  it("offers playlists only on sites the policy allows", () => {
    expect(playlistAllowed("https://archive.org/details/nasa")).toBe(true);
    expect(playlistAllowed("https://www.archive.org/details/x")).toBe(true);
    expect(playlistAllowed("https://commons.wikimedia.org/wiki/Category:X")).toBe(true);
    expect(playlistAllowed("https://www.youtube.com/@someone")).toBe(false);
    expect(playlistAllowed("https://notarchive.org/x")).toBe(false);
    expect(playlistAllowed("https://archive.org.evil.example/x")).toBe(false);
    expect(playlistAllowed("file:///archive.org")).toBe(false);
    expect(playlistAllowed(undefined)).toBe(false);
  });
  it("limits the menu to those sites", () => {
    expect(playlistPatterns()).toContain("*://archive.org/*");
    expect(playlistPatterns()).toContain("*://*.archive.org/*");
    expect(playlistPatterns().some((p) => p.includes("youtube"))).toBe(false);
  });
});
