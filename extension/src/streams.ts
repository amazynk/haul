// Background side of video capture: remembers the manifests each tab loads (in session storage,
// since the MV3 worker comes and goes) and inspects them on demand.
import { ext } from "./api";
import { best, inspect, offerable, remember, streamFormat, type DetectedStream, type PlaylistInfo } from "./media";

const key = (tabId: number) => `streams:${tabId}`;
const infos = new Map<string, PlaylistInfo>();
const MANIFEST_LIMIT = 4 << 20;

export async function streamsOf(tabId: number): Promise<DetectedStream[]> {
  const got = await ext.storage.session.get(key(tabId)).catch(() => ({}) as Record<string, unknown>);
  const list = (got as Record<string, unknown>)[key(tabId)];
  return Array.isArray(list) ? (list as DetectedStream[]) : [];
}

export async function forget(tabId: number): Promise<void> {
  await ext.storage.session.remove(key(tabId)).catch(() => undefined);
}

/** webRequest observer: notes manifests, then tells the tab so it can offer its overlay. */
export async function observed(details: chrome.webRequest.OnHeadersReceivedDetails): Promise<void> {
  if (details.tabId < 0 || details.statusCode >= 400) return;
  const type = details.responseHeaders?.find((h) => h.name.toLowerCase() === "content-type")?.value;
  const format = streamFormat(details.url, type);
  if (!format) return;
  const before = await streamsOf(details.tabId);
  const after = remember(before, { url: details.url, format, seen: Date.now() });
  if (after.length === before.length) return;
  await ext.storage.session.set({ [key(details.tabId)]: after });
  await ext.tabs.sendMessage(details.tabId, { type: "streams", count: after.length }).catch(() => undefined);
}

/** Fetches and reads a manifest (cached); `undefined` if it can't be fetched. */
export async function info(stream: DetectedStream): Promise<PlaylistInfo | undefined> {
  const cached = infos.get(stream.url);
  if (cached) return cached;
  try {
    const res = await fetch(stream.url, { credentials: "include", cache: "force-cache" });
    if (!res.ok) return undefined;
    const text = await res.text();
    if (text.length > MANIFEST_LIMIT) return undefined;
    const got = inspect(text, res.url || stream.url, stream.format);
    infos.set(stream.url, got);
    return got;
  } catch {
    return undefined;
  }
}

export interface Offer extends DetectedStream {
  info?: PlaylistInfo | undefined;
}

/** What the popup lists for a tab: masters with their qualities, no duplicate variants. */
export async function offers(tabId: number): Promise<Offer[]> {
  const list = await streamsOf(tabId);
  const known = new Map<string, PlaylistInfo>();
  await Promise.all(list.map(async (s) => {
    const i = await info(s);
    if (i) known.set(s.url, i);
  }));
  return offerable(list, known).map((s) => ({ ...s, info: known.get(s.url) }));
}

/** The stream the page overlay downloads. */
export async function bestOffer(tabId: number): Promise<Offer | undefined> {
  const list = await offers(tabId);
  const known = new Map(list.flatMap((o) => (o.info ? [[o.url, o.info] as const] : [])));
  const pick = best(list, known);
  return pick && list.find((o) => o.url === pick.url);
}
