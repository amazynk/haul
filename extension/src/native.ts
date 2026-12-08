import { ext, IS_FIREFOX, PRIVATE_COOKIE_STORE } from "./api";
import {
  buildAddMessage, formatCookieHeader, NATIVE_HOST, parseReply,
  type AddMessage, type HostMessage, type HostReply, type MediaRequest,
} from "./messages";

export const HOST_TIMEOUT_MS = 5_000;

/** Sends one message to the native host; never throws. Missing host → `{ok:false}`. */
export async function sendToHost(msg: HostMessage, timeoutMs = HOST_TIMEOUT_MS): Promise<HostReply> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  let expired = false;
  const timeout = new Promise<HostReply>((resolve) => {
    timer = setTimeout(() => {
      expired = true;
      resolve({ ok: false, error: "Haul did not answer in time" });
    }, timeoutMs);
  });
  try {
    const call = ext.runtime.sendNativeMessage(NATIVE_HOST, msg).then(parseReply).then((reply) => {
      if (!expired && msg.type !== "ping" && !reply.ok && reply.retry) {
        return ext.runtime.sendNativeMessage(NATIVE_HOST, { ...msg, waitForApp: true }).then(parseReply);
      }
      return reply;
    });
    return await Promise.race([call, timeout]);
  } catch (e) {
    return { ok: false, error: e instanceof Error ? e.message : String(e) };
  } finally {
    clearTimeout(timer);
  }
}

export const ping = () => sendToHost({ type: "ping" });

/** Cookie header for `url`, from the right store (container / private window). */
export async function cookiesFor(url: string, storeId?: string): Promise<string | undefined> {
  const details: chrome.cookies.GetAllDetails = { url };
  if (storeId) details.storeId = storeId;
  try {
    return formatCookieHeader(await ext.cookies.getAll(details));
  } catch {
    if (!IS_FIREFOX) return undefined;
    // First-party isolation makes getAll throw unless firstPartyDomain is given.
    try {
      const all = await ext.cookies.getAll({ ...details, firstPartyDomain: null } as chrome.cookies.GetAllDetails);
      return formatCookieHeader(all);
    } catch {
      return undefined;
    }
  }
}

export interface AddRequest {
  url: string;
  referrer?: string | undefined;
  filename?: string | undefined;
  size?: number | undefined;
  media?: MediaRequest | undefined;
  incognito?: boolean | undefined;
  cookieStoreId?: string | undefined;
}

export async function makeAddMessage(req: AddRequest): Promise<AddMessage> {
  const store = req.cookieStoreId ?? (req.incognito ? PRIVATE_COOKIE_STORE : undefined);
  return buildAddMessage({
    url: req.url,
    referrer: req.referrer,
    filename: req.filename,
    size: req.size,
    media: req.media,
    cookies: await cookiesFor(req.url, store),
    userAgent: navigator.userAgent,
  });
}

export async function addToHaul(req: AddRequest): Promise<HostReply> {
  return sendToHost(await makeAddMessage(req));
}

/** One selection produces one review. Each link keeps its own browser credentials. */
export async function reviewInHaul(requests: AddRequest[]): Promise<HostReply> {
  if (!requests.length || requests.length > 1000) {
    return { ok: false, error: "Select between 1 and 1,000 links to review." };
  }
  const links: AddMessage[] = [];
  for (let i = 0; i < requests.length; i += 16) {
    links.push(...await Promise.all(requests.slice(i, i + 16).map(makeAddMessage)));
  }
  return sendToHost({ type: "review", links });
}
