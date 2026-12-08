import { ext, IS_FIREFOX } from "./api";
import { setBadge } from "./badge";
import { shouldCapture, type DownloadCandidate } from "./capture";
import { videoName } from "./media";
import { playlistAllowed, playlistPatterns } from "./playlists";
import { linksFromText, type HostReply, type MediaRequest } from "./messages";
import { addToHaul, makeAddMessage, reviewInHaul, sendToHost, type AddRequest } from "./native";
import { loadSettings, onSettingsChanged } from "./storage";
import { bestOffer, forget, observed, offers, type Offer } from "./streams";

const BYPASS_MS = 4_000;
let bypassUntil = 0;
const inFlight = new Set<number>();

type FirefoxDownloadItem = chrome.downloads.DownloadItem & { cookieStoreId?: string };

/**
 * Capture protocol (see README "How capture avoids losing downloads"):
 * pause → ask Haul → cancel+erase only after an explicit ok, otherwise resume.
 * The browser download is never cancelled before Haul has acknowledged it.
 */
/** Firefox reports a download before its size is known; give the response headers a moment. */
async function withSize(item: FirefoxDownloadItem): Promise<FirefoxDownloadItem> {
  for (let i = 0; IS_FIREFOX && i < 15 && !(item.totalBytes > 0) && item.state === "in_progress"; i++) {
    await new Promise((r) => setTimeout(r, 150));
    const [now] = await ext.downloads.search({ id: item.id }).catch(() => []);
    if (!now) break;
    item = now as FirefoxDownloadItem;
  }
  return item;
}

async function onCreated(created: FirefoxDownloadItem): Promise<void> {
  const settings = await loadSettings();
  const item = settings.captureEnabled && Date.now() >= bypassUntil ? await withSize(created) : created;
  const candidate: DownloadCandidate = {
    url: item.url,
    finalUrl: item.finalUrl,
    referrer: item.referrer,
    filename: item.filename,
    totalBytes: item.totalBytes || item.fileSize,
    incognito: item.incognito,
    state: item.state,
    startTime: item.startTime,
    byExtensionId: item.byExtensionId,
  };
  const decision = shouldCapture(candidate, settings, { now: Date.now(), bypassUntil });
  if (!decision.capture || inFlight.has(item.id)) return;

  inFlight.add(item.id);
  try {
    // Firefox "pauses" by cancelling, and can't resume a download the server won't range: it
    // would be lost. There the download keeps running while we ask and is cancelled only once
    // Haul has it. A download that already finished (or failed) stays with the browser.
    const paused = !IS_FIREFOX;
    try {
      if (paused) await ext.downloads.pause(item.id);
    } catch {
      return;
    }
    if (!paused) {
      const [now] = await ext.downloads.search({ id: item.id }).catch(() => []);
      if (now?.state !== "in_progress") return;
    }
    const size = item.totalBytes > 0 ? item.totalBytes : item.fileSize;
    const msg = await makeAddMessage({
      url: item.finalUrl || item.url,
      referrer: item.referrer,
      filename: item.filename,
      size: size > 0 ? size : undefined,
      incognito: item.incognito,
      cookieStoreId: item.cookieStoreId,
    });
    const reply = await sendToHost(msg);
    if (reply.ok) {
      await ext.downloads.cancel(item.id).catch(() => undefined);
      await ext.downloads.erase({ id: item.id }).catch(() => undefined);
      await setBadge("ok");
    } else {
      if (paused) await ext.downloads.resume(item.id).catch(() => undefined);
      await setBadge("unreachable");
    }
  } finally {
    inFlight.delete(item.id);
  }
}

const MENU_ONE = "haul-download";
const MENU_ALL = "haul-download-all";
const MENU_PAGE = "haul-download-page";
const MENU_PLAYLIST = "haul-download-playlist";

async function createMenus(): Promise<void> {
  await ext.contextMenus.removeAll();
  ext.contextMenus.create({ id: MENU_ONE, title: "Download with Haul", contexts: ["link", "image", "video", "audio"] });
  ext.contextMenus.create({ id: MENU_ALL, title: "Review selected links in Haul…", contexts: ["selection"] });
  ext.contextMenus.create({ id: MENU_PAGE, title: "Download this page's video with Haul", contexts: ["page"] });
  // Only where Haul's site policy allows whole playlists.
  ext.contextMenus.create({
    id: MENU_PLAYLIST,
    title: "Download this playlist with Haul…",
    contexts: ["page"],
    documentUrlPatterns: playlistPatterns(),
  });
}

async function selectionLinks(info: chrome.contextMenus.OnClickData, tab?: chrome.tabs.Tab): Promise<AddRequest[]> {
  const found = new Map<string, AddRequest>();
  if (tab?.id !== undefined) {
    try {
      const links: unknown = await ext.tabs.sendMessage(tab.id, { type: "selectionLinks" }, { frameId: info.frameId ?? 0 });
      if (Array.isArray(links)) {
        for (const link of links) {
          // Tabs open during an extension update can still return plain URLs.
          const url = typeof link === "string" ? link : link?.url;
          if (typeof url !== "string" || !/^(https?|ftp|magnet):/i.test(url)) continue;
          const filename = typeof link?.filename === "string" ? link.filename : undefined;
          found.set(url, { url, filename });
        }
        if (found.size) return [...found.values()];
      }
    } catch {
      // Content script not injected (page loaded before install, or a restricted page).
    }
  }
  for (const url of linksFromText(info.selectionText ?? "")) {
    if (!found.has(url)) found.set(url, { url });
  }
  return [...found.values()];
}

async function onMenuClicked(info: chrome.contextMenus.OnClickData, tab?: chrome.tabs.Tab): Promise<void> {
  const base = {
    referrer: info.pageUrl,
    incognito: tab?.incognito,
    cookieStoreId: (tab as { cookieStoreId?: string } | undefined)?.cookieStoreId,
  };
  if (info.menuItemId === MENU_ONE) {
    const url = info.linkUrl ?? info.srcUrl;
    if (!url) return;
    // A streamed <video> plays from a blob: URL; send the manifest the page loaded instead.
    if (!/^https?:/i.test(url) && info.mediaType === "video" && tab?.id !== undefined) {
      const stream = await bestOffer(tab.id);
      if (stream) return void (await sendVideo(stream, tab as TabLike, tab.title));
    }
    const reply = await addToHaul({ ...base, url });
    if (reply.ok) return void setBadge("ok");
    await setBadge("unreachable");
    // Haul unreachable: don't drop the user's request, download it in the browser instead.
    if (/^https?:/i.test(url)) await ext.downloads.download({ url }).catch(() => undefined);
    return;
  }
  if (info.menuItemId === MENU_PAGE) {
    // Haul asks yt-dlp (if installed) what the page offers, with this tab's cookies.
    const url = info.pageUrl ?? tab?.url;
    if (!url || !/^https?:/i.test(url)) return;
    const reply = await addToHaul({ ...base, url, filename: videoName(tab?.title), media: { format: "page" } });
    return void (await setBadge(reply.ok ? "ok" : "unreachable"));
  }
  if (info.menuItemId === MENU_PLAYLIST) {
    // Haul lists it and asks which videos to download; it checks the site policy too.
    const url = info.pageUrl ?? tab?.url;
    if (!playlistAllowed(url)) return;
    const reply = await addToHaul({ ...base, url: url as string, media: { format: "playlist" } });
    return void (await setBadge(reply.ok ? "ok" : "unreachable"));
  }
  if (info.menuItemId === MENU_ALL) {
    const links = await selectionLinks(info, tab);
    if (!links.length) return void setBadge("unreachable", "No download links in the selection.");
    const reply = await reviewInHaul(links.map(link => ({ ...base, ...link })));
    await setBadge(reply.ok ? "ok" : "unreachable", reply.ok ? undefined : reply.error);
  }
}

type TabLike = { id?: number; url?: string; incognito?: boolean; cookieStoreId?: string } | undefined;

/** Hands a detected stream to Haul. Protected streams and live DASH are refused here already;
 * live HLS is recorded until stopped in Haul. */
async function sendVideo(stream: Offer, tab: TabLike, title?: string, variant?: number): Promise<HostReply> {
  if (stream.info?.protected) {
    return { ok: false, error: "This video is DRM-protected. Haul doesn't download protected streams." };
  }
  if (stream.info?.live && stream.format === "dash") return { ok: false, error: "Live DASH streams aren't supported yet." };
  const media: MediaRequest = { format: stream.format };
  if (variant) media.variant = variant;
  const reply = await addToHaul({
    url: stream.url,
    referrer: tab?.url,
    filename: videoName(title),
    media,
    incognito: tab?.incognito,
    cookieStoreId: tab?.cookieStoreId,
  });
  await setBadge(reply.ok ? "ok" : "unreachable");
  return reply;
}

type Request =
  | { type: "bypass" }
  | { type: "downloadVideo"; title?: string }
  | { type: "streams"; tabId: number }
  | { type: "downloadStream"; tabId: number; url: string; variant?: number; title?: string };

async function onRequest(msg: Request, sender: chrome.runtime.MessageSender): Promise<unknown> {
  switch (msg.type) {
    case "downloadVideo": {
      const tab = sender.tab as TabLike;
      if (tab?.id === undefined) return { ok: false, error: "no tab" };
      const stream = await bestOffer(tab.id);
      if (!stream) return { ok: false, error: "No video stream found on this page." };
      return sendVideo(stream, tab, msg.title);
    }
    case "streams":
      return offers(msg.tabId);
    case "downloadStream": {
      const stream = (await offers(msg.tabId)).find((o) => o.url === msg.url);
      if (!stream) return { ok: false, error: "That stream is gone; reload the page." };
      const tab = (await ext.tabs.get(msg.tabId).catch(() => undefined)) as TabLike;
      return sendVideo(stream, tab, msg.title, msg.variant);
    }
    default:
      return undefined;
  }
}

async function refreshBadge(): Promise<void> {
  const s = await loadSettings();
  await setBadge(s.captureEnabled ? "ok" : "off");
}

// Listeners are registered synchronously at top level so the MV3 worker/event page wakes for them.
ext.runtime.onInstalled.addListener(() => {
  void createMenus();
  void refreshBadge();
});
ext.runtime.onStartup.addListener(() => void refreshBadge());
ext.downloads.onCreated.addListener((item) => void onCreated(item));
ext.contextMenus.onClicked.addListener((info, tab) => void onMenuClicked(info, tab));
ext.runtime.onMessage.addListener((msg: unknown, sender, sendResponse) => {
  if (sender.id !== ext.runtime.id) return;
  const type = (msg as { type?: string } | null)?.type;
  if (type === "bypass") bypassUntil = Date.now() + BYPASS_MS;
  if (type !== "downloadVideo" && type !== "streams" && type !== "downloadStream") return;
  onRequest(msg as Request, sender).then(sendResponse, (e: unknown) => sendResponse({ ok: false, error: String(e) }));
  return true;
});
// Observing only (never blocking): notes .m3u8/.mpd manifests the page loads, for "Download video".
ext.webRequest.onHeadersReceived.addListener(
  (details) => void observed(details),
  { urls: ["http://*/*", "https://*/*"], types: ["xmlhttprequest", "media", "other"] },
  ["responseHeaders"],
);
ext.tabs.onRemoved.addListener((tabId) => void forget(tabId));
ext.tabs.onUpdated.addListener((tabId, change) => {
  if (change.status === "loading" && change.url) void forget(tabId);
});
onSettingsChanged((s) => void setBadge(s.captureEnabled ? "ok" : "off"));
