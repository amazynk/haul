// Sites where Haul offers whole playlists, from Haul's site policy
// (crates/haul-media/data/bulk-policy.toml, `hosts` of the "allowed" sites). A Rust test keeps
// the two in step. Everywhere else the extension offers single videos only; Haul checks the
// policy again itself.

export const PLAYLIST_HOSTS: readonly string[] = ["archive.org", "commons.wikimedia.org"];

/** Whether "Download this playlist" is offered on `url`'s site (subdomains included). */
export function playlistAllowed(url: string | undefined): boolean {
  let host: string;
  try {
    const u = new URL(url ?? "");
    if (u.protocol !== "https:" && u.protocol !== "http:") return false;
    host = u.hostname.toLowerCase();
  } catch {
    return false;
  }
  return PLAYLIST_HOSTS.some((h) => host === h || host.endsWith(`.${h}`));
}

/** Context-menu `documentUrlPatterns` for those sites. */
export function playlistPatterns(): string[] {
  return PLAYLIST_HOSTS.flatMap((h) => [`*://${h}/*`, `*://*.${h}/*`]);
}
