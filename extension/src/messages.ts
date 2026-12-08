export const NATIVE_HOST = "com.amazynk.haul";

export interface PingMessage { type: "ping" }
export interface MediaRequest {
  /** "page": a web page Haul resolves with yt-dlp; "playlist": a playlist page Haul lists for
   * the user to pick from (only offered where Haul's site policy allows). */
  format: "hls" | "dash" | "page" | "playlist";
  /** Peak bandwidth of the chosen variant; Haul takes the best when absent. */
  variant?: number;
}
export interface AddMessage {
  type: "add";
  url: string;
  referrer?: string;
  cookies?: string;
  userAgent?: string;
  filename?: string;
  /** Bytes, when the browser knows; lets Haul match a failed task whose link expired. */
  size?: number;
  media?: MediaRequest;
  /** A previous native call asked the Flatpak launcher to start Haul. */
  waitForApp?: true;
}
export interface ReviewMessage { type: "review"; links: AddMessage[]; waitForApp?: true }
export type HostMessage = PingMessage | AddMessage | ReviewMessage;
export type HostReply = { ok: true; version?: string; queued?: boolean } | { ok: false; error: string; retry?: true };

export interface CookieLike {
  name: string;
  value: string;
  path?: string;
}

/** Formats cookies as a Cookie request header, longest path first (RFC 6265 §5.4). */
export function formatCookieHeader(cookies: readonly CookieLike[]): string | undefined {
  const parts = [...cookies]
    .sort((a, b) => (b.path?.length ?? 0) - (a.path?.length ?? 0))
    .filter((c) => c.name || c.value)
    .map((c) => (c.name ? `${c.name}=${c.value}` : c.value))
    .filter((p) => !/[\r\n\0]/.test(p));
  return parts.length ? parts.join("; ") : undefined;
}

const isHttp = (u: string) => /^https?:\/\//i.test(u);

/** Base name of a browser-reported path (which may be absolute, either slash style). */
export function baseName(path: string | undefined): string | undefined {
  const b = path?.split(/[\\/]/).pop()?.trim();
  return b || undefined;
}

export function buildAddMessage(input: {
  url: string;
  referrer?: string | undefined;
  cookies?: string | undefined;
  userAgent?: string | undefined;
  filename?: string | undefined;
  size?: number | undefined;
  media?: MediaRequest | undefined;
}): AddMessage {
  const msg: AddMessage = { type: "add", url: input.url };
  if (input.referrer && isHttp(input.referrer)) msg.referrer = input.referrer;
  if (input.cookies) msg.cookies = input.cookies;
  if (input.userAgent) msg.userAgent = input.userAgent;
  const name = baseName(input.filename);
  if (name) msg.filename = name;
  if (input.size && Number.isSafeInteger(input.size) && input.size > 0) msg.size = input.size;
  if (input.media) msg.media = input.media;
  return msg;
}

/** Validates an untrusted reply from the native host. */
export function parseReply(raw: unknown): HostReply {
  if (!raw || typeof raw !== "object") return { ok: false, error: "empty reply from Haul" };
  const r = raw as Record<string, unknown>;
  if (r.ok === true) {
    const reply: HostReply = { ok: true };
    if (typeof r.version === "string") reply.version = r.version;
    if (r.queued === true) reply.queued = true;
    return reply;
  }
  const error = typeof r.error === "string" ? r.error : "Haul rejected the request";
  return r.retry === true ? { ok: false, error, retry: true } : { ok: false, error };
}

/** Pulls http(s) URLs out of free text (fallback when the page script is unavailable). */
export function linksFromText(text: string): string[] {
  const found = text.match(/\bhttps?:\/\/[^\s<>"'`]+/gi) ?? [];
  return [...new Set(found.map((u) => u.replace(/[),.;:!?\]]+$/, "")))];
}

/** Splits pasted text into candidate download URLs. */
export function parsePastedLinks(text: string): string[] {
  return [...new Set(text.split(/\s+/).filter((t) => /^(https?|ftp|magnet):/i.test(t)))];
}
