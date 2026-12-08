# Translating Haul

Haul's interface text lives in one gettext catalog per language:

```
crates/haul-ui-markup/translations/
  haul-ui-markup.pot                     template: every string, regenerated from the code
  de/LC_MESSAGES/haul-ui-markup.po       German
  es/LC_MESSAGES/haul-ui-markup.po       Spanish
```

The catalogs are compiled into the binary (Slint's bundled translations), so nothing is
installed next to it and gettext isn't needed at runtime. Strings built in Rust (`tr!`,
`trn!`, `trc!` in `haul-ui`) read the same catalogs.

## Add a language

1. `mkdir -p crates/haul-ui-markup/translations/<code>/LC_MESSAGES` and copy the template
   there as `haul-ui-markup.po` (`<code>` is the language, e.g. `fr`, `pt_BR`).
2. Set `"Language: <code>\n"` and the right `Plural-Forms` in the header.
3. Translate every `msgstr`. Add the code and the language's own name to `LANGUAGES` in
   `crates/haul-ui/src/i18n.rs` and the catalog to `CATALOGS` in `crates/haul-ui-markup/src/lib.rs`.
4. Languages whose plural rule isn't `n != 1` also need `i18n::plural` taught their rule.

## Update after code changes

Run from the repository root with Python 3.11 or later and gettext on PATH. The extractor reads
Slint markup, Rust UI strings, host messages and bulk-policy reasons. With gettext installed it
merges translations and removes obsolete entries. Without `msgmerge` it updates only the template.
CI checks that regeneration reproduces the committed catalogs.

```sh
python3 crates/haul-ui-markup/tools/extract.py
# Translate any new entries, then check completeness and placeholders.
cargo test --locked -p haul-ui --lib i18n
```

## Rules for translators

- Keep placeholders exactly: `{}` (next value), `{0}` `{1}` (a given value, reorder freely),
  `{n}` (the count in plural messages).
- Short labels sit in buttons, chips and table headers; keep them about as long as the English.
- Use `msgctxt` to identify the control being translated. For example, `msgctxt "menu bar"`
  identifies File, Edit and View in the macOS menu.
- **Host messages** (why a download failed; baler's, yt-dlp's and the playlist checks'
  problems) carry a `msgctxt` that is their id (`download-dns`, `unpack-damaged`,
  `ytdlp-geo`) and the English template as the `msgid`; they come from the table in
  `crates/haul-ipc/src/msg.rs`. Their placeholders have names (`{error}`, `{site}`,
  `{code}`): keep every one, in any order.
- **Playlist site reasons** (`msgctxt "policy-<site>"`) summarise a site's terms, from
  `crates/haul-media/data/bulk-policy.toml`; keep section numbers and "(unverified)" notes.
- Capitals in `CAPTIONS` are deliberate small-caps headings; keep them in capitals.
- Use the informal address your language's desktop software uses (German: du, Spanish: tú).
