# Contributing

Thanks for helping. Bug reports, ideas and pull requests are welcome. Chat is on
[Discord](https://amazynk.com/discord/?source=haul), bugs go to
[issues](https://github.com/amazynk/haul/issues/new/choose), and security problems go
privately, as [SECURITY.md](SECURITY.md) describes. For anything large, start with an issue
or a message on Discord so we can agree on the approach first. Everyone taking part is
expected to follow the [code of conduct](CODE_OF_CONDUCT.md).

## What Haul does and doesn't do

Haul is a general download manager. These limits keep it one, and a change that crosses them
won't be merged. If you aren't sure which side a change is on, ask before writing it.

- **Generic transfers only.** Haul downloads the link it is given over HTTP(S), FTP, FTPS,
  SFTP, BitTorrent, Metalink, HLS and DASH. Cookies, headers and the referring page are handled
  the same way for every site.
- **No DRM.** Haul detects a copy-protected stream in order to refuse it, and that detection
  is the only code that may mention such systems.
- **No code aimed at one site.** No extractors, page parsers or host name checks that change
  how something is downloaded, here or in the browser extension. The built-in resolvers are
  for a short list of open hosts and a new one needs the maintainers' agreement first.
- **Nothing that gets around access controls:** logins, paywalls, subscriptions, quotas, rate
  limits, bot checks or region blocks.
- **Media pages go through an external tool.** yt-dlp runs as a separate process, the user
  turns it on, and Haul installs it only from the project's official releases after checking
  the published checksum. Its code is never copied into this repository or into a release.
- **Playlists and follows only where the policy file allows.**
  `crates/haul-media/data/bulk-policy.toml` lists the sites whose terms permit bulk downloads,
  with the page that says so and the date it was read. Everything else is one item at a time.
  New entries are decided by the maintainers.
- **Local by default.** No telemetry, no account, and no Amazynk server that fetches, caches
  or relays other people's content. The library, its history and its thumbnails stay on the
  user's machine. Cookies stay out of the startup queue and credentials out of the task
  history.
- **No copyrighted works or site names in the repository.** Tests, fixtures, doc comments,
  demo data and screenshots use `example.com`, placeholder IDs or openly licensed material
  (NASA, public-domain Internet Archive items, Blender Studio open movies, Wikimedia Commons).
  Interface copy and documentation describe media support as "works with yt-dlp" and never
  name a site as a feature.

`.github/scripts/content-guard.sh` checks the tracked files against these rules, and CI runs
it. Its allowlists change only with the maintainers' agreement.

## Ground rules

- **Safe Rust.** The workspace forbids `unsafe_code`. Only the macOS and Windows modules of
  `haul-native` allow audited unsafe calls for OS integration. No `unwrap` or `expect` in
  production code.
- **Keep saved data compatible.** The host persists downloads and checkpoints, and people
  upgrade with a queue in progress. A change to a stored type or an IPC message needs to read
  what the previous version wrote.
- **Small, focused changes with tests.** A bug fix comes with a test that fails without it.
  Engine changes that affect speed should say what `bench/` showed.
- **Interface changes are checked in both themes.** Run
  `python3 crates/haul-ui-markup/tools/contrast.py` after a palette change, and regenerate the
  translation catalogs when interface or host messages change
  ([translation guide](crates/haul-ui-markup/TRANSLATING.md)).

## Before you open a pull request

[HACKING.md](HACKING.md) covers building, the repository layout and the tests in more detail.
The checkout pins its Rust toolchain, so `cargo` installs the right one on first use. The
tests use [cargo-nextest](https://nexte.st); `cargo test --locked --workspace` with the same
variable works without it.

```sh
cargo fmt --all --check
cargo lint
.github/scripts/content-guard.sh
SLINT_EMIT_DEBUG_INFO=1 cargo nextest run --locked --workspace
python3 crates/haul-ui-markup/tools/extract.py   # after changing interface or host messages
```

For the browser extension, run `npm ci && npm run typecheck && npm test` in `extension/`.

Use a temporary `HAUL_HOME` when you run the app or the demo while developing. It keeps your
own queue and library out of the way and skips registering the browser helper.

## License

Contributions to Haul are licensed under the MIT License, matching [LICENSE](LICENSE).
