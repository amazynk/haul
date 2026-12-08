// Streaming video detection (HLS .m3u8, DASH .mpd): pure helpers, unit tested.

export type StreamFormat = "hls" | "dash";

export interface DetectedStream {
  url: string;
  format: StreamFormat;
  /** ms epoch when first seen. */
  seen: number;
}

export interface Variant {
  url: string;
  /** Peak bits per second, as the master playlist states. */
  bandwidth: number;
  resolution?: string | undefined;
}

export interface PlaylistInfo {
  kind: "master" | "media" | "dash";
  variants: Variant[];
  /** Variant playlists a master refers to (hidden from the list). */
  children: string[];
  /** DRM-protected: Haul refuses these. */
  protected: boolean;
  live: boolean;
}

const HLS_TYPES = ["application/vnd.apple.mpegurl", "application/x-mpegurl", "audio/mpegurl", "audio/x-mpegurl"];
const DASH_TYPES = ["application/dash+xml"];
export const MAX_PER_TAB = 20;

/** Whether a response is a streaming manifest, from its URL and Content-Type. */
export function streamFormat(url: string, contentType?: string | undefined): StreamFormat | undefined {
  const type = contentType?.split(";")[0]?.trim().toLowerCase();
  if (type && HLS_TYPES.includes(type)) return "hls";
  if (type && DASH_TYPES.includes(type)) return "dash";
  let path: string;
  try {
    path = new URL(url).pathname.toLowerCase();
  } catch {
    return undefined;
  }
  if (path.endsWith(".m3u8")) return "hls";
  if (path.endsWith(".mpd")) return "dash";
  return undefined;
}

/** Adds `stream` to a tab's list (newest last, no duplicates, bounded). */
export function remember(list: readonly DetectedStream[], stream: DetectedStream): DetectedStream[] {
  if (!/^https?:/i.test(stream.url) || list.some((s) => s.url === stream.url)) return [...list];
  return [...list, stream].slice(-MAX_PER_TAB);
}

function attributes(text: string): Map<string, string> {
  const out = new Map<string, string>();
  const re = /([A-Z0-9-]+)=("[^"]*"|[^,]*)/g;
  for (let m = re.exec(text); m; m = re.exec(text)) {
    out.set(m[1] ?? "", (m[2] ?? "").replace(/^"|"$/g, ""));
  }
  return out;
}

function keyIsDrm(attrs: Map<string, string>): boolean {
  const method = attrs.get("METHOD") ?? "NONE";
  const format = attrs.get("KEYFORMAT") ?? "identity";
  return !(method === "NONE" || (method === "AES-128" && format === "identity"));
}

/** Reads a fetched manifest: master variants, DRM, live. */
export function inspect(text: string, base: string, format: StreamFormat): PlaylistInfo {
  if (format === "dash" || /<MPD[\s>]/.test(text.slice(0, 4096))) {
    return {
      kind: "dash",
      variants: [],
      children: [],
      protected: /<(\w+:)?ContentProtection\b/.test(text),
      live: /type\s*=\s*"dynamic"/.test(text),
    };
  }
  const lines = text.split(/\r?\n/).map((l) => l.trim()).filter(Boolean);
  const variants: Variant[] = [];
  const children: string[] = [];
  let pending: Map<string, string> | undefined;
  let isProtected = false;
  let ended = false;
  let vod = false;
  const resolve = (u: string) => {
    try {
      return new URL(u, base).href;
    } catch {
      return undefined;
    }
  };
  for (const line of lines) {
    if (line.startsWith("#")) {
      const [tag = "", value = ""] = line.slice(1).split(/:(.*)/s);
      if (tag === "EXT-X-STREAM-INF") pending = attributes(value);
      else if (tag === "EXT-X-KEY" || tag === "EXT-X-SESSION-KEY") isProtected ||= keyIsDrm(attributes(value));
      else if (tag === "EXT-X-MEDIA") {
        const uri = attributes(value).get("URI");
        const url = uri && resolve(uri);
        if (url) children.push(url);
      } else if (tag === "EXT-X-ENDLIST") ended = true;
      else if (tag === "EXT-X-PLAYLIST-TYPE") vod = value.trim() === "VOD";
      continue;
    }
    if (pending) {
      const url = resolve(line);
      if (url) {
        variants.push({ url, bandwidth: Number(pending.get("BANDWIDTH")) || 0, resolution: pending.get("RESOLUTION") });
        children.push(url);
      }
      pending = undefined;
    }
  }
  variants.sort((a, b) => b.bandwidth - a.bandwidth);
  const master = variants.length > 0;
  return { kind: master ? "master" : "media", variants, children, protected: isProtected, live: !master && !ended && !vod };
}

/** Streams worth offering: drop variant playlists that a listed master already covers. */
export function offerable(streams: readonly DetectedStream[], infos: ReadonlyMap<string, PlaylistInfo>): DetectedStream[] {
  const covered = new Set<string>();
  for (const s of streams) for (const c of infos.get(s.url)?.children ?? []) covered.add(c);
  return streams.filter((s) => !covered.has(s.url));
}

/** The stream the overlay button downloads: a master playlist if any, else the newest. */
export function best(streams: readonly DetectedStream[], infos: ReadonlyMap<string, PlaylistInfo>): DetectedStream | undefined {
  const list = offerable(streams, infos).filter((s) => !infos.get(s.url)?.protected);
  return list.find((s) => infos.get(s.url)?.kind === "master") ?? list.at(-1);
}

/** A file name from the page title. */
export function videoName(title: string | undefined): string | undefined {
  const clean = (title ?? "")
    .replace(/[\u0000-\u001f<>:"/\\|?*]+/g, " ")
    .replace(/\s+/g, " ")
    .trim()
    .replace(/[. ]+$/, "")
    .slice(0, 150);
  return clean ? `${clean}.mp4` : undefined;
}

export function describeVariant(v: Variant): string {
  const height = v.resolution?.split("x")[1];
  const quality = height ? `${height}p` : "Auto";
  const rate = v.bandwidth ? ` · ${(v.bandwidth / 1e6).toFixed(1)} Mbit/s` : "";
  return `${quality}${rate}`;
}
