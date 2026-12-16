# Changelog

All notable changes to Haul are recorded here.

## [Unreleased]

- On Linux, More from Amazynk now includes Dozed.
- The community link identifies Haul as the source of a Discord visit.

## [0.1.0] - 2026-12-11

First public release of Haul: a desktop app and a command-line tool in one `haul` binary, for
macOS, Windows and Linux.

### Downloads

- **Protocols:** HTTP/1.1, HTTP/2 and HTTP/3, FTP, FTPS and SFTP, BitTorrent and magnet links,
  Metalink 3 and 4 with mirrors, and HLS and DASH streams that aren't copy-protected,
  including live recording.
- **Adaptive connections:** Haul opens connections while they add speed and backs off when a
  server limits or refuses them. A slow download says why in one sentence.
- **Resume:** progress is checkpointed to disk. After a dropped network, a quit or a crash,
  Haul asks only for the missing pieces where the server supports ranges.
- **Verification:** an MD5, SHA-1, SHA-256 or SHA-512 checksum given with a link or a Metalink
  file is checked, and a finished file's SHA-256 is kept with it in the library when Haul has
  one.
- **Queues, rules and schedules:** several queues with their own limits, per-site connection
  limits and proxies, rules that choose a folder or queue from the link, scheduled starts,
  speed limits, and pausing until the computer is on mains power or an unmetered network.
- **What needs you comes first:** a download that needs a login, a fresh link or a decision
  asks once, at the top of Saving.

### Desktop app

- **Library:** finished files grouped by day, filtered by kind and searched by name or source,
  with thumbnails made locally and the page and link each file came from. **New** lists what
  you haven't opened yet.
- **Adding links:** paste one link and press Return, or paste several to review them first.
  The review flags files already in the library, already queued or already on disk.
- **Queue editing with undo:** reorder, pause, remove and change priority, with up to 64 edits
  that can be undone and redone across restarts.
- **Native behaviour:** a full macOS menu bar, Quick Look, drag and drop of links in and files
  out, copy and paste of files, Dock, taskbar and launcher progress, a tray or menu bar item
  with a mini mode, notifications with actions, and start at login.
- **Appearance and access:** light and dark themes that can follow the system, zoom from 80%
  to 150%, English, German and Spanish, full keyboard navigation with a shortcut reference
  (F1), and support for Reduce Motion, Increase Contrast and screen readers.
- **Updates:** the app checks its release feed and updates itself on macOS, Windows and the
  Linux AppImage.

### Command line

- `haul get <url>` downloads in the terminal without the app. Ctrl-C keeps the progress and
  the same command resumes it.
- `haul add`, `list`, `pause`, `resume`, `move` and `priority` drive the app's queue, and
  `haul --headless` runs the host without a window.
- `haul speedtest` measures the connection, and `haul import` reads lists exported by IDM,
  FDM, aria2 and JDownloader, or a plain list of links.
- An aria2-compatible JSON-RPC interface (HTTP and WebSocket), off by default, lets existing
  front ends and scripts drive Haul.

### Browser and optional tools

- **Browser extension** for Chrome and Firefox (Manifest V3): sends a link, a selection or the
  page you're on to Haul, with that page's cookies and referrer, through a local helper. It
  behaves the same on every site.
- **yt-dlp**, off until you turn it on, for video and audio on web pages. Haul uses your copy
  or installs one from the project's official releases after checking the published checksum.
- **Playlists and follows** on sites whose terms allow bulk downloads; everything else is one
  item at a time.
- **Companions:** [Baler](https://amazynk.com/baler/) opens and unpacks a downloaded archive,
  and [Zynk](https://zynk.it) sends a finished file or makes a share link.

### Privacy

- No account and no telemetry. The library, its history and its thumbnails stay on your
  computer. Browser cookies stay out of the startup queue, and credentials out of the task
  history.

### Packages

- macOS (Apple Silicon and Intel, macOS 11 or later): installer `.pkg` and portable `.zip`,
  signed and notarized.
- Windows (x64 and ARM64): `Setup.exe` and portable `.zip`.
- Linux (x86_64 and ARM64): AppImage, `.deb`, `.tar.gz` and a Flatpak manifest.

### Known limits

- The Windows packages are not code-signed yet, so Windows warns the first time you open them.
- Screen-reader output has been checked through the accessibility API on macOS; a spoken pass
  with VoiceOver, Narrator and Orca is still to do.
- Dragging files out of the window has been verified on macOS only.
