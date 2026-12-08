# Developing Haul

This is the guide to building Haul, finding your way around the code, testing it and cutting a
release. [CONTRIBUTING.md](CONTRIBUTING.md) has the ground rules for a change and says what Haul
does and doesn't do.

## Quick start

Only [Rust](https://rustup.rs) is needed. The checkout pins a nightly toolchain in
`rust-toolchain.toml`, and `cargo` installs it on first use.

```sh
cargo build --locked -p haul-app -p haul-native-host   # app, command line, browser helper
HAUL_HOME=$(mktemp -d) ./target/debug/haul --gui       # run it with a throwaway queue
cargo run --locked -p haul-ui --example demo           # the window, with made-up downloads
```

A temporary `HAUL_HOME` keeps your own queue and library out of the way and skips registering
the browser helper. For quicker rebuilds, run
`rustup component add rustc-codegen-cranelift-preview` once and build with
`cargo build --profile fast-dev`.

The demo takes its state from environment variables (`HAUL_DEMO_VIEW`, `HAUL_DEMO_THEME`,
`HAUL_DEMO_LANG` and more, listed at the top of
[`demo.rs`](crates/haul-ui/examples/demo.rs)). With `HAUL_DEMO_SNAPSHOT=<prefix>` it draws
offscreen and writes the frame to a file, which is how the screenshots are made.

## Repository layout

The app, the command line and the engine host are one binary, `haul`. The window, the remote
commands and the browser helper all talk to the host through `haul-ipc`, so each of them sees
the same queue.

| Crate | What it holds |
|---|---|
| `haul-app` | The `haul` binary: engine host, main window and tray in one process, plus the command line |
| `haul-cli` | The subcommands. `get` and `speedtest` run the engine themselves; the rest drive the app |
| `haul-engine` | The download engine: splitting a file across connections, sizing the pool, writing to disk |
| `haul-http`, `haul-ftp`, `haul-torrent` | Sources: HTTP/1.1, HTTP/2 and HTTP/3; FTP, FTPS and SFTP; BitTorrent and magnet links |
| `haul-metalink`, `haul-media` | Metalink mirrors and checksums; HLS and DASH, ffmpeg remuxing and the optional yt-dlp integration |
| `haul-host` | The engine host: owns every download, runs the queues and serves the clients |
| `haul-ipc`, `haul-types` | The messages between the host and its clients, and the types every crate shares |
| `haul-store` | Durable state: checkpoints, the task list and the measured link capacity |
| `haul-rules`, `haul-import` | Rules, batch patterns and duplicate keys; reading lists exported by other download managers |
| `haul-ui`, `haul-ui-markup` | The Slint interface: Rust controllers, and the `.slint` components with their translations |
| `haul-native`, `haul-platform` | Desktop integration (menu bar, Dock, taskbar, launcher) and the OS state Haul reacts to (power, metered networks, sleep, autostart) |
| `haul-native-host` | The bridge between the browser extension and the app |
| `haul-rpc` | The aria2-compatible JSON-RPC interface |
| `haul-unpack`, `haul-zynk` | The optional companions: unpacking with Baler, sending with Zynk |
| `haul-lan` | Sharing between paired computers on the same network; switched off in 0.1 |
| `haul-testkit` | A deterministic, misbehaving HTTP server for tests and benchmarks |

Outside `crates/`: [`extension/`](extension/README.md) is the browser extension,
[`bench/`](bench/README.md) the benchmarks and their results, `packaging/` the installers and
store metadata, and [`third_party/`](third_party/README.md) the two patched crates.

## Testing

```sh
cargo fmt --all --check
cargo lint
.github/scripts/content-guard.sh
SLINT_EMIT_DEBUG_INFO=1 cargo nextest run --locked --workspace
python3 crates/haul-ui-markup/tools/contrast.py
```

`SLINT_EMIT_DEBUG_INFO=1` turns on the accessibility queries the interface tests use. Without
[cargo-nextest](https://nexte.st), `cargo test --locked --workspace` with the same variable
works too. The contrast check covers both themes; run it after a palette change. When interface
or host messages change, regenerate the catalogs with
`python3 crates/haul-ui-markup/tools/extract.py`
([translation guide](crates/haul-ui-markup/TRANSLATING.md)).

For the browser extension, run `npm ci && npm run typecheck && npm test` in `extension/`. The
packaging scripts have their own tests: `python3 -m unittest discover -s packaging/tests`.

## Releases

1. Set the workspace and extension versions, add the version and date to the AppStream release
   list, and date the release's section in the changelog. A tag triggers the
   [release workflow](.github/workflows/release.yml), which checks all three versions and
   prepares a draft release.
2. Supply the signing credentials for a public build. The macOS job signs after Velopack adds
   the updater, notarizes the app and verifies the copy extracted from the ZIP. Without
   credentials, builds get an ad-hoc app signature and an unsigned installer.
3. Publish the `desktop-update-feed` artifact to `https://amazynk.com/haul/updates/`, packages
   before the channel JSON files. The workflow verifies the full package, its size and its
   SHA-256 for all six desktop channels. Set `HAUL_RELEASE_FEED` to use another HTTPS directory
   at build time, or `HAUL_UPDATE_FEED` to try a local directory or server at runtime.
4. Set `HAUL_CHROME_STORE_URL` and `HAUL_FIREFOX_STORE_URL` once the store listings are public.
   Until then Haul links to the extension ZIPs in the version's release.

When the interface changes, run `packaging/screenshots.sh` to retake the two 1600 × 1000
[AppStream](packaging/linux/com.amazynk.Haul.metainfo.xml) screenshots and the README's
pictures. When dependencies change, run `packaging/third-party.py` to refresh the crate licence
list.
