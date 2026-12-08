import { describe, expect, it } from "vitest";
import {
  baseName, buildAddMessage, formatCookieHeader, linksFromText, NATIVE_HOST, parsePastedLinks, parseReply,
} from "../src/messages";
import ids from "../ids.json";

describe("formatCookieHeader", () => {
  it("joins name=value pairs, longest path first", () => {
    expect(formatCookieHeader([
      { name: "a", value: "1", path: "/" },
      { name: "b", value: "2", path: "/dl/files" },
      { name: "c", value: "x=y", path: "/dl" },
    ])).toBe("b=2; c=x=y; a=1");
  });
  it("handles nameless cookies, empties and header injection", () => {
    expect(formatCookieHeader([{ name: "", value: "solo" }])).toBe("solo");
    expect(formatCookieHeader([])).toBeUndefined();
    expect(formatCookieHeader([{ name: "", value: "" }])).toBeUndefined();
    expect(formatCookieHeader([{ name: "a", value: "1\r\nX: y" }, { name: "b", value: "2" }])).toBe("b=2");
  });
});

describe("buildAddMessage", () => {
  it("includes only meaningful fields", () => {
    expect(buildAddMessage({ url: "https://x.org/f.zip" })).toEqual({ type: "add", url: "https://x.org/f.zip" });
    expect(buildAddMessage({
      url: "https://x.org/f.zip",
      referrer: "https://x.org/page",
      cookies: "a=b; c=d",
      userAgent: "UA/1",
      filename: "/home/me/Downloads/f.zip",
    })).toEqual({
      type: "add", url: "https://x.org/f.zip", referrer: "https://x.org/page", cookies: "a=b; c=d", userAgent: "UA/1", filename: "f.zip",
    });
  });
  it("drops non-http referrers and empty values", () => {
    const m = buildAddMessage({ url: "https://x.org/f", referrer: "about:blank", cookies: "", userAgent: "", filename: "" });
    expect(m).toEqual({ type: "add", url: "https://x.org/f" });
  });
  it("serialises to the native-messaging contract", () => {
    expect(JSON.parse(JSON.stringify(buildAddMessage({ url: "https://a/b", cookies: "k=v" }))))
      .toEqual({ type: "add", url: "https://a/b", cookies: "k=v" });
  });
  it("uses the host name from ids.json", () => {
    expect(NATIVE_HOST).toBe(ids.native_host);
  });
});

describe("parseReply", () => {
  it("validates host replies", () => {
    expect(parseReply({ ok: true, version: "0.3.0" })).toEqual({ ok: true, version: "0.3.0" });
    expect(parseReply({ ok: true })).toEqual({ ok: true });
    expect(parseReply({ ok: false, error: "bad url" })).toEqual({ ok: false, error: "bad url" });
    expect(parseReply(undefined).ok).toBe(false);
    expect(parseReply({ ok: "yes" }).ok).toBe(false);
  });
});

describe("link parsing", () => {
  it("extracts links from selection text", () => {
    expect(linksFromText("see https://a.org/x.zip, and (http://b.org/y). dup https://a.org/x.zip"))
      .toEqual(["https://a.org/x.zip", "http://b.org/y"]);
  });
  it("parses pasted links", () => {
    expect(parsePastedLinks(" https://a/1\nftp://b/2  junk magnet:?xt=urn:btih:abc https://a/1"))
      .toEqual(["https://a/1", "ftp://b/2", "magnet:?xt=urn:btih:abc"]);
  });
  it("takes base names", () => {
    expect(baseName("C:\\dl\\a b.zip")).toBe("a b.zip");
    expect(baseName(undefined)).toBeUndefined();
  });
});

describe("add message extras", () => {
  it("passes a known size and the stream choice, drops nonsense sizes", () => {
    expect(buildAddMessage({ url: "https://h/a.iso", size: 42 }).size).toBe(42);
    expect(buildAddMessage({ url: "https://h/a.iso", size: -1 }).size).toBeUndefined();
    expect(buildAddMessage({ url: "https://h/a.iso", size: 1.5 }).size).toBeUndefined();
    const media = { format: "hls" as const, variant: 800_000 };
    expect(buildAddMessage({ url: "https://h/m.m3u8", media }).media).toEqual(media);
  });

  it("keeps the queued flag of a spooled reply", () => {
    expect(parseReply({ ok: true, queued: true })).toEqual({ ok: true, queued: true });
    expect(parseReply({ ok: true, queued: "yes" })).toEqual({ ok: true });
  });
});
