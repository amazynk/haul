## What and why

<!-- What this changes, and the problem it solves. Link the issue if there is one. -->

## How it was tested

<!-- Tests added or run, platforms tried, kinds of download checked. For interface changes, say which screens you looked at in light and dark. -->

- [ ] `cargo fmt --all --check`, `cargo lint` and `SLINT_EMIT_DEBUG_INFO=1 cargo nextest run --locked --workspace` pass
- [ ] `.github/scripts/content-guard.sh` passes, and the change stays inside [what Haul does and doesn't do](https://github.com/amazynk/Haul/blob/main/CONTRIBUTING.md#what-haul-does-and-doesnt-do)
- [ ] Translation catalogs are regenerated if interface or host messages changed
- [ ] Data saved by the previous version still loads
