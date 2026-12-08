/**
 * Browser adapter. Firefox exposes promise-based `browser.*`; Chrome MV3's `chrome.*`
 * returns promises too, so one typed handle covers both.
 */
export const ext: typeof chrome =
  (globalThis as { browser?: typeof chrome }).browser ?? globalThis.chrome;

export const IS_FIREFOX = __BROWSER__ === "firefox";

/** Cookie store holding private-window cookies when the download item doesn't say. */
export const PRIVATE_COOKIE_STORE = IS_FIREFOX ? "firefox-private" : "1";
