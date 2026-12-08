<div align="center">

<a href="https://amazynk.com/haul/"><img src=".github/assets/icon.png" alt="Haul" width="128" height="128"></a>

<h1>Haul</h1>

<p>
  A download manager for large files, with a desktop app and a command line.
  <br>
  Free, open source and local, on macOS, Windows and Linux.
</p>

<p>
  <a href="https://amazynk.com/haul/">Website</a>
  ·
  <a href="#about">About</a>
  ·
  <a href="#download">Download</a>
  ·
  <a href="#usage">Usage</a>
  ·
  <a href="#documentation">Documentation</a>
  ·
  <a href="CONTRIBUTING.md">Contributing</a>
  ·
  <a href="HACKING.md">Developing</a>
</p>

<p>
  <a href="https://github.com/amazynk/Haul/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/amazynk/Haul/ci.yml?branch=main&style=flat-square&label=CI" alt="CI status"></a>
  <a href="#license"><img src="https://img.shields.io/badge/license-MIT-4358e0?style=flat-square" alt="License: MIT"></a>
  <a href="#download"><img src="https://img.shields.io/badge/platforms-macOS%20%C2%B7%20Windows%20%C2%B7%20Linux-d9961e?style=flat-square" alt="macOS, Windows and Linux"></a>
  <a href="https://amazynk.com/discord/"><img src="https://img.shields.io/badge/chat-Discord-5865f2?style=flat-square" alt="Chat on Discord"></a>
</p>

</div>

<p align="center">
  <a href="https://amazynk.com/haul/#film"><img src=".github/assets/film.webp" alt="Watch the two-minute Haul film: saving a link, how Haul did in tests, and the library a finished file ends up in" width="880"></a>
  <br>
  <sub>Watch <a href="https://amazynk.com/haul/#film">the two-minute film</a> on amazynk.com/haul. The app windows in it are drawn by Haul with made-up downloads.</sub>
</p>

## About

Haul saves files over parallel connections, picks up an interrupted download where it stopped,
and keeps what you saved in a library you can search. Paste a link and press Return. If a
download is slow or stuck, Haul says why in a sentence, and asks once when it needs a login, a
fresh link or a decision from you.

The desktop app and the `haul` command are one binary and share one queue. There is no
account, no ads and no telemetry, and the library, its history and its thumbnails stay on
your computer. See [amazynk.com/haul](https://amazynk.com/haul/) for downloads, the film and
the test results.

## Features

<table>
<tr>
<td width="50%" valign="top">
<img src=".github/assets/screenshots/link.webp" alt="A direct link to terrain-map.zip pasted into Haul, showing the file name, the destination folder and the Save button">
<h3>Paste a link, press Return</h3>
The box at the top takes a link or a search. A pasted link shows the file and where it will go
before anything is saved. <b>Options…</b> sets a queue, mirrors, a checksum or a login. Paste
several links to review them first: Haul flags the ones already in the library, in the queue or
on disk.
</td>
<td width="50%" valign="top">
<img src=".github/assets/screenshots/saving.webp" alt="Haul's Saving view with five downloads that need an answer, eight in progress, and the connections and speed of a disc image in the details">
<h3>See what is saving, and why</h3>
<b>Saving</b> lists what needs you first, then every transfer. Select one to see its
connections, its speed over the last minute and the reason it runs at that speed. Reorder,
pause or remove downloads, and undo any of it, even after a restart.
</td>
</tr>
<tr>
<td width="50%" valign="top">
<img src=".github/assets/screenshots/library.webp" alt="Haul's Library in light mode with file-type filters, downloads grouped by day and details for a selected font archive">
<h3>Find it again</h3>
<b>Library</b> groups finished files by day, with filters by kind and a search by name or
source. The details show the page and the link a file came from, when it was saved and its
SHA-256 when Haul has one. <b>New</b> lists what you haven't opened yet.
</td>
<td width="50%" valign="top">
<img src=".github/assets/screenshots/course.webp" alt="A followed systems course in Haul's dark theme, with scheduled checks, saved lectures and one lecture downloading">
<h3>Follow a playlist</h3>
On sites whose terms allow bulk downloads, Haul can follow a playlist and save new entries as
they appear, checking as often as you choose. Everywhere else it saves one item at a time.
Media on web pages goes through yt-dlp, which stays off until you turn it on.
</td>
</tr>
</table>

Also inside:

- **Most kinds of link:** HTTP/1.1, HTTP/2 and HTTP/3, FTP, FTPS and SFTP, BitTorrent and
  magnet links, Metalink mirrors, and HLS or DASH streams that aren't copy-protected.
- **Resume you can rely on:** progress is written to disk as it goes. After a dropped network,
  a quit or a crash, Haul asks only for the missing pieces where the server allows it.
- **Verification:** give an MD5, SHA-1, SHA-256 or SHA-512 checksum with the link and the
  download fails if the file differs.
- **Queues, rules and schedules:** separate queues with their own limits, per-site connection
  limits and proxies, rules that pick a folder or a queue from the link, scheduled starts, and
  pausing until the computer is on mains power or an unmetered network.
- **A browser extension** for Chrome and Firefox that sends a link, a selection or the page
  you're on to Haul. It behaves the same on every site.
- **Native on each desktop:** a full macOS menu bar and Quick Look, a tray or menu bar item
  with a mini mode, Dock, taskbar and launcher progress, drag and drop, notifications with
  actions, light and dark themes, zoom, and English, German and Spanish.
- **For scripts:** `haul get` downloads without the app, `haul add` and `haul list` drive the
  app's queue, and an aria2-compatible JSON-RPC interface (off by default) lets existing front
  ends connect.
- **Optional companions:** [Baler](https://amazynk.com/baler/) opens and unpacks a downloaded
  archive, and [Zynk](https://zynk.it) sends a finished file or makes a share link.

## Speed

<table>
<tr>
<td align="center" width="33%"><h3>11.2 s</h3>to save 256 MiB from a server 80 ms away that gives each connection 2 MiB/s. Four other tools took 14.9 s to 174.7 s</td>
<td align="center" width="33%"><h3>9.6 s</h3>from a server whose first six answers were "too many requests, try again in a second". The other four stopped at the first refusal</td>
<td align="center" width="33%"><h3>225 ms</h3>from launch to the first frame of the window, in the packaged app</td>
</tr>
</table>

<sub>Download tests: Linux on an AMD Ryzen AI 7 PRO 350, a test server on the same machine behind
a simulated link, 256 MiB per run, the median of three runs, against aria2, Axel, GNU Wget2 and
curl with their usual parallel settings, every file's SHA-256 checked. Start-up: an M3 Max
MacBook Pro, the median of five launches.</sub>

Haul gains the most from a server that limits each connection or turns requests down. Public
servers were a different story in our single runs: on a fast one a plain connection did as well
or better, and on a distant mirror two of the tools finished sooner. The method, the tool
versions and every raw row are in [bench/RESULTS.md](bench/RESULTS.md), and
[bench/README.md](bench/README.md) has the commands to run them yourself.

## Download

Get the latest release from [Releases](https://github.com/amazynk/Haul/releases/latest) or
[amazynk.com/haul](https://amazynk.com/haul/). One download holds the desktop app, the `haul`
command and the helper the browser extension talks to.

| Platform | Packages | Runs on |
|---|---|---|
| **macOS** | Installer `.pkg`, portable `.zip` | Apple Silicon and Intel, macOS 11+ |
| **Windows** | `Setup.exe`, portable `.zip` | Windows 10 and 11, x64 and ARM64 |
| **Linux** | AppImage, `.deb`, `.tar.gz`, Flatpak manifest | x86_64 and ARM64, glibc 2.35+, Wayland or X11 |

> [!NOTE]
> 0.1 builds are not code-signed yet, so macOS and Windows warn the first time you open them.
> **macOS:** open once, then System Settings → Privacy & Security → **Open Anyway**.
> **Windows:** on the SmartScreen prompt, choose **More info** → **Run anyway**.

The app updates itself on macOS, Windows and the Linux AppImage. Flatpak and package-manager
installs are updated by their own tools.

### Build from source

Only [Rust](https://rustup.rs) is needed: the pinned toolchain installs itself on first use. This
builds the app, the command line and the browser helper.

```sh
git clone https://github.com/amazynk/Haul.git && cd Haul
cargo build --release --locked -p haul-app -p haul-native-host
./target/release/haul --gui
```

[HACKING.md](HACKING.md) has the quicker development build, the tests and the packaging steps.

## Usage

```sh
haul --gui                              # open the window, or bring it to the front
haul get https://example.com/big.iso    # download here and now, without the app
haul add https://example.com/big.iso    # add to the app's queue, starting it if needed
haul list                               # downloads, their progress and their IDs
haul pause all                          # or one ID; `haul resume` carries on
haul import downloads.txt               # a list exported by another download manager
haul speedtest                          # measure the connection for later downloads
haul --headless                         # run the queue with no window, on a server

# Choose the file name, and fail the download if the checksum differs
haul get -o disc.iso --checksum sha256:<hex> <url>

# Spread the connections across two servers that hold the same file
haul add --mirror <url> <url>

# Add a numbered batch in one go
haul add --pattern 'https://example.com/scan[001-120].jpg'
```

Ctrl-C during `haul get` keeps the progress, and the same command resumes it. `haul --help`
lists every command, and `haul get --help` the connection, proxy and HTTP options.

<details>
<summary><b>In the app</b></summary>
<br>

- **Save a link.** Paste a direct link into the box at the top and press <kbd>Return</kbd>.
  **Options…** sets a queue, mirrors or a checksum. For a web page, <kbd>Return</kbd> chooses
  **Find video**. Typing a name searches the library.
- **Several links.** Paste them together to **Review links**, choose the files and the folder,
  then **Download**. The review flags the ones already in the library, in the queue or on disk.
- **Library, New and Saving.** **Library** groups finished files by day. **New** lists what you
  haven't opened yet. **Saving** lists what needs an answer from you, then every transfer.
- **Details.** **Show details** has the page and the link a file came from, and its SHA-256 when
  Haul has one. Thumbnails are made from the files on your disk; video and audio ones need
  ffmpeg.

</details>

<details>
<summary><b>Keyboard</b></summary>
<br>

| Key (macOS) | Action |
|---|---|
| <kbd>⌘</kbd><kbd>K</kbd> | Go to the link and search box |
| <kbd>←</kbd> <kbd>→</kbd> <kbd>↑</kbd> <kbd>↓</kbd> | Move through the grid or the list |
| <kbd>Shift</kbd> + arrows, <kbd>⌘</kbd>-click, <kbd>⌘</kbd><kbd>A</kbd> | Extend, toggle or select everything in the view |
| <kbd>Return</kbd> | Open the finished file |
| <kbd>Space</kbd> | Quick Look in the Library; pause or resume in Saving |
| <kbd>⌘</kbd><kbd>C</kbd> | Copy the selected files, to paste in Finder |
| <kbd>⌘</kbd><kbd>Delete</kbd> | Remove the entries and keep the files |
| <kbd>⌘</kbd><kbd>Z</kbd> <kbd>⇧</kbd><kbd>⌘</kbd><kbd>Z</kbd> | Undo and redo queue edits, also after a restart |
| <kbd>⌘</kbd><kbd>+</kbd> <kbd>⌘</kbd><kbd>−</kbd> <kbd>⌘</kbd><kbd>0</kbd> | Zoom in, out and back to 100% |
| <kbd>F1</kbd> or <kbd>⌘</kbd><kbd>/</kbd> | The full shortcut list |

Windows and Linux use <kbd>Ctrl</kbd> where the Mac uses <kbd>⌘</kbd>. Drag a web link or a
`.torrent` file into the window to add it, and drag finished files out to another app.

</details>

<details>
<summary><b>Browser extension and optional tools</b></summary>
<br>

**Settings → Browser** sets up the extension for Chrome and Firefox. **Ready** means the helper
is registered, and the extension's popup shows whether it reaches Haul. Browser cookies stay out
of the start-up queue and the history, so if a download needs fresh credentials after a restart,
click its link again in the browser.
[Installing and troubleshooting the extension](extension/README.md#load-unpacked)

**Tools** can use a yt-dlp you already have, or install a copy from its official releases after
checking the published checksum. It stays off until you turn it on.
[Baler](https://amazynk.com/baler/) and [Zynk](https://zynk.it) are optional companions, found
the same way.

</details>

## Documentation

| Document | What's in it |
|---|---|
| [Changelog](CHANGELOG.md) | What each release contains |
| [Benchmark results](bench/RESULTS.md) · [commands](bench/README.md) | Method, machine and every measured row, including the runs where Haul was behind |
| [Browser extension](extension/README.md) | Building and loading it, what it captures, its permissions and store packaging |
| [Translation guide](crates/haul-ui-markup/TRANSLATING.md) | Adding a language and updating the catalogs after interface changes |
| [Release readiness and roadmap](PLAN.md) | What has been verified, the desktop checklist and planned work |
| [Developing](HACKING.md) | Building, the repository layout, tests and release packaging |
| [Third-party notices](THIRD-PARTY-NOTICES.md) · [Vendored patches](third_party/README.md) | Slint, the bundled fonts, the two patched crates and the tools Haul can run |

## Status

Haul 0.1 is the first public release.

| | Status |
|---|---|
| ✅ macOS, Apple Silicon | The desktop checklist was run by hand on the packaged app: menus, shortcuts, drag and drop, Quick Look, updates |
| ✅ Linux, x86_64 and ARM64 | The AppImage, `.deb` and tarball were run on Ubuntu 22.04, and the Flatpak manifest passes Flathub's linter |
| 🚧 Packages | Built for every platform; not signed yet |
| 🚧 Screen readers | Names, selection and actions are exposed through the accessibility API; a spoken pass is still to do |
| 🚧 Browser extension | Works with Chrome and Firefox through the local helper; until the store listings are public it is loaded from the release's ZIP |

A download that stalls, resumes wrongly or reports the wrong reason makes the most useful
[report](https://github.com/amazynk/Haul/issues/new/choose).

## Contributing and developing

Chat is on [Discord](https://amazynk.com/discord/), and bugs and requests go to
[issues](https://github.com/amazynk/Haul/issues/new/choose). Before sending a change, read
[CONTRIBUTING.md](CONTRIBUTING.md), which also says what Haul does and doesn't do; for building,
testing and finding your way around the code, read [HACKING.md](HACKING.md). Please report
security problems privately, as described in [SECURITY.md](SECURITY.md).

## License

Haul is licensed under the [MIT License](LICENSE). Unless you explicitly state otherwise, any
contribution you submit for inclusion in Haul is licensed the same way, without any additional
terms or conditions.

The interface is built with [Slint](https://slint.dev) under its royalty-free licence, and
Settings › About carries Slint's attribution. Slint, the bundled fonts, the two patched crates
in `third_party/` and the tools Haul can run keep their own licences, listed in
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md); the licence of every linked crate is in
[THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md).

<br>

<div align="center">
<sub>Made by the team behind <a href="https://zynk.it">Zynk</a> · <a href="https://amazynk.com">amazynk</a></sub>
</div>
