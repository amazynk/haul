// Reports Alt-clicks, collects selected links on request and offers detected streams over playing videos.
import { ext } from "./api";
import { baseName, linksFromText } from "./messages";

function onPointer(e: MouseEvent): void {
  if (!e.altKey || e.button !== 0) return;
  const a = (e.target as Element | null)?.closest?.("a[href]");
  if (a) void ext.runtime.sendMessage({ type: "bypass" }).catch(() => undefined);
}
addEventListener("mousedown", onPointer, true);

function linksInSelection(): { url: string; filename?: string }[] {
  const sel = getSelection();
  const out = new Map<string, { url: string; filename?: string }>();
  for (let i = 0; sel && i < sel.rangeCount; i++) {
    const range = sel.getRangeAt(i);
    if (range.collapsed) continue;
    const root = range.commonAncestorContainer;
    const scope = root instanceof Element ? root : root.parentElement;
    const enclosing = scope?.closest("a[href]");
    const anchors = enclosing ? [enclosing] : [...(scope?.querySelectorAll("a[href]") ?? [])];
    for (const a of anchors) {
      if (!range.intersectsNode(a)) continue;
      const anchor = a as HTMLAnchorElement;
      const url = anchor.href;
      if (!/^(https?|ftp|magnet):/i.test(url) || out.has(url)) continue;
      const hint = anchor.origin === location.origin ? baseName(anchor.download) : undefined;
      const filename = hint && hint !== "." && hint !== ".." && !/[\x00-\x1f\x7f]/u.test(hint) && new TextEncoder().encode(hint).length <= 255 ? hint : undefined;
      out.set(url, filename ? { url, filename } : { url });
    }
    // A URL printed as the label of an anchor can point somewhere else. Only pick up
    // additional plain-text URLs from the unlinked part of the selection.
    if (!enclosing) {
      const selected = range.cloneContents();
      selected.querySelectorAll("a").forEach(a => a.remove());
      for (const url of linksFromText(selected.textContent ?? "")) {
        if (!out.has(url)) out.set(url, { url });
      }
    }
  }
  return [...out.values()];
}

ext.runtime.onMessage.addListener((msg: unknown, _sender, sendResponse) => {
  if ((msg as { type?: string } | null)?.type !== "selectionLinks") return;
  sendResponse(linksInSelection());
});

// "Download video" overlay: shown over a playing <video> once the background has seen a stream
// manifest in this tab. Lives in a closed shadow root so page styles can't reach it.
let overlay: { host: HTMLElement; button: HTMLButtonElement; target?: HTMLVideoElement } | undefined;
let hideTimer: ReturnType<typeof setTimeout> | undefined;

function makeOverlay(): NonNullable<typeof overlay> {
  const host = document.createElement("haul-video-button");
  const root = host.attachShadow({ mode: "closed" });
  const style = document.createElement("style");
  style.textContent = `
    button { all: initial; position: fixed; z-index: 2147483647; display: none; cursor: pointer;
      font: 600 13px/1 system-ui, sans-serif; color: #0b1220; background: #3dd6f5; border-radius: 8px;
      padding: 8px 12px; box-shadow: 0 2px 10px rgba(0,0,0,.35); opacity: .92; }
    button:hover { opacity: 1; }
    button[data-state="sent"] { background: #5ee6a8; }
    button[data-state="error"] { background: #f5a33d; }`;
  const button = document.createElement("button");
  button.type = "button";
  button.textContent = "Download video";
  button.title = "Download this video with Haul";
  root.append(style, button);
  document.documentElement.append(host);
  button.addEventListener("click", (e) => {
    e.stopPropagation();
    e.preventDefault();
    button.textContent = "Sending…";
    ext.runtime
      .sendMessage({ type: "downloadVideo", title: document.title })
      .then((r: { ok?: boolean; error?: string } | undefined) => {
        button.dataset.state = r?.ok ? "sent" : "error";
        button.textContent = r?.ok ? "Sent to Haul" : (r?.error ?? "Haul isn't reachable");
      })
      .catch(() => {
        button.dataset.state = "error";
        button.textContent = "Haul isn't reachable";
      });
  });
  button.addEventListener("mouseenter", () => clearTimeout(hideTimer));
  return { host, button };
}

function videoAt(x: number, y: number): HTMLVideoElement | undefined {
  for (const v of document.querySelectorAll("video")) {
    const r = v.getBoundingClientRect();
    if (r.width >= 200 && r.height >= 120 && x >= r.left && x <= r.right && y >= r.top && y <= r.bottom) return v;
  }
  return undefined;
}

function place(o: NonNullable<typeof overlay>, video: HTMLVideoElement): void {
  const r = video.getBoundingClientRect();
  o.button.style.top = `${Math.max(r.top + 12, 4)}px`;
  o.button.style.left = `${Math.max(Math.min(r.right - 12, innerWidth - 4) - o.button.offsetWidth, 4)}px`;
}

function onMove(e: MouseEvent): void {
  if (!overlay) return;
  const video = videoAt(e.clientX, e.clientY);
  if (!video) {
    clearTimeout(hideTimer);
    hideTimer = setTimeout(() => {
      if (overlay) overlay.button.style.display = "none";
    }, 1500);
    return;
  }
  clearTimeout(hideTimer);
  if (overlay.target !== video) {
    overlay.target = video;
    overlay.button.textContent = "Download video";
    delete overlay.button.dataset.state;
  }
  overlay.button.style.display = "block";
  place(overlay, video);
}

ext.runtime.onMessage.addListener((msg: unknown) => {
  const m = msg as { type?: string; count?: number } | null;
  if (m?.type !== "streams" || !m.count || overlay) return;
  overlay = makeOverlay();
  addEventListener("mousemove", onMove, { passive: true, capture: true });
  addEventListener("scroll", () => overlay?.target && overlay.button.style.display === "block" && place(overlay, overlay.target), { passive: true, capture: true });
});
