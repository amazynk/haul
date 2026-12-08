import { ext } from "./api";
import { setBadge } from "./badge";
import { $ } from "./dom";
import { describeVariant } from "./media";
import { parsePastedLinks, type HostReply } from "./messages";
import type { Offer } from "./streams";
import { addToHaul, ping, reviewInHaul } from "./native";
import { loadSettings, saveSettings } from "./storage";

const dot = $("status-dot");
const statusText = $("status-text");
const offline = $("offline");
const capture = $<HTMLInputElement>("capture");
const threshold = $<HTMLInputElement>("threshold");
const paste = $<HTMLTextAreaElement>("paste");
const pasteResult = $("paste-result");
const pasteSend = $<HTMLButtonElement>("paste-send");

async function checkConnection(): Promise<boolean> {
  dot.className = "dot";
  statusText.textContent = "Checking…";
  const reply = await ping();
  dot.className = `dot ${reply.ok ? "ok" : "bad"}`;
  statusText.textContent = reply.ok ? `Connected${reply.version ? ` · v${reply.version}` : ""}` : "Disconnected";
  offline.hidden = reply.ok;
  document.body.dataset.connection = reply.ok ? "ok" : "offline";
  if (reply.ok) await setBadge(capture.checked ? "ok" : "off");
  return reply.ok;
}

async function sendPasted(e: Event): Promise<void> {
  e.preventDefault();
  const links = parsePastedLinks(paste.value);
  const show = (text: string, cls: "" | "ok" | "err") => {
    pasteResult.textContent = text;
    pasteResult.className = `hint ${cls}`;
  };
  if (!links.length) return show("No links found.", "err");
  pasteSend.disabled = true;
  const [tab] = await ext.tabs.query({ active: true, currentWindow: true }).catch(() => []);
  const requests = links.map(url => ({ url, incognito: tab?.incognito,
    cookieStoreId: (tab as { cookieStoreId?: string } | undefined)?.cookieStoreId }));
  const reply = requests.length === 1 ? await addToHaul(requests[0]!) : await reviewInHaul(requests);
  pasteSend.disabled = false;
  if (!reply.ok) {
    show(reply.error, "err");
    void checkConnection();
    return;
  }
  paste.value = "";
  show(links.length > 1 ? `Review ${links.length} links in Haul.` : "Sent 1 link to Haul.", "ok");
}

async function showVideos(): Promise<void> {
  const [tab] = await ext.tabs.query({ active: true, currentWindow: true });
  if (tab?.id === undefined) return;
  const tabId = tab.id;
  const offers = ((await ext.runtime.sendMessage({ type: "streams", tabId }).catch(() => [])) ?? []) as Offer[];
  if (!offers.length) return;
  const list = $("video-list");
  const result = $("video-result");
  list.replaceChildren();
  for (const offer of offers) {
    const li = document.createElement("li");
    const what = document.createElement("span");
    what.className = "what";
    what.title = offer.url;
    const host = new URL(offer.url).hostname;
    what.textContent = `${offer.format === "hls" ? "HLS" : "DASH"} · ${host}`;
    li.append(what);
    let select: HTMLSelectElement | undefined;
    const variants = offer.info?.variants ?? [];
    if (variants.length) {
      select = document.createElement("select");
      select.setAttribute("aria-label", "Quality");
      for (const v of variants) select.append(new Option(describeVariant(v), String(v.bandwidth)));
      li.append(select);
    }
    const button = document.createElement("button");
    button.type = "button";
    const liveDash = offer.info?.live && offer.format === "dash";
    const blocked = offer.info?.protected ? "Protected (DRM)" : liveDash ? "Live" : undefined;
    button.textContent = blocked ?? (offer.info?.live ? "Record" : "Download");
    button.disabled = !!blocked;
    button.addEventListener("click", () => {
      button.disabled = true;
      const variant = select ? Number(select.value) || undefined : undefined;
      const msg = { type: "downloadStream", tabId, url: offer.url, variant, title: tab.title };
      void (ext.runtime.sendMessage(msg) as Promise<HostReply>).then((reply) => {
        button.disabled = false;
        result.textContent = reply?.ok ? (reply.queued ? "Sent; Haul is starting." : "Sent to Haul.") : (reply?.error ?? "Failed.");
        result.className = `hint ${reply?.ok ? "ok" : "err"}`;
      });
    });
    li.append(button);
    list.append(li);
  }
  $("videos").hidden = false;
}

async function init(): Promise<void> {
  const s = await loadSettings();
  capture.checked = s.captureEnabled;
  threshold.value = String(s.minSizeMB);
  $("version").textContent = `v${ext.runtime.getManifest().version}`;

  capture.addEventListener("change", () => void saveSettings({ captureEnabled: capture.checked }));
  threshold.addEventListener("change", () => {
    const v = Number(threshold.value);
    if (Number.isFinite(v) && v >= 0) void saveSettings({ minSizeMB: v });
  });
  $("paste-form").addEventListener("submit", (e) => void sendPasted(e));
  $("retry").addEventListener("click", () => void checkConnection());
  $("open-options").addEventListener("click", (e) => {
    e.preventDefault();
    void ext.runtime.openOptionsPage();
    window.close();
  });
  await Promise.all([checkConnection(), showVideos().catch(() => undefined)]);
}

void init();
