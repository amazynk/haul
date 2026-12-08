# Haul browser extension

The Chrome and Firefox builds send downloads and selected links to the local Haul app through the native messaging helper `com.amazynk.haul`.

## Build

Run from `extension/` with Node.js and `zip` on PATH. The build installs the locked dependencies if they're missing.

```sh
./build all       # or ./build chrome, ./build firefox
```

## Load unpacked

- **Chrome and Chromium browsers.** Extract `haul-chrome-unpacked-<version>.zip`, or use the local `dist/chrome` folder. In `chrome://extensions`, enable **Developer mode**, click **Load unpacked** and select the folder.
- **Firefox.** Extract `haul-firefox-<version>.zip`, or use `dist/firefox`. In `about:debugging#/runtime/this-firefox`, click **Load Temporary Add-on** and select `manifest.json`. Reload it after a browser restart.

## Browser status

Start Haul and open **Settings → Browser**. **Ready** means the native helper is registered. Open the extension popup. **Connected** means the helper answered, and Haul shows **Last browser contact** for this session. Opening the popup alone leaves a closed Haul app closed.

If the popup says **Disconnected**, open the installed Haul app and retry. If the browser was installed recently, open it once and click **Check again** in Haul. Settings offers **Retry setup** after a registration failure. For manual registration, run `haul native-host install` from the installed copy. Portable and isolated `HAUL_HOME` profiles skip automatic registration.

### Linux browser packages

| Browser package | How to connect |
|---|---|
| Regular Chromium or Firefox | The registered helper can start Haul on demand. |
| Snap Chromium or Flatpak Chromium browsers | Start Haul first. The helper runs inside the browser sandbox and connects to Haul's socket. |
| Snap Firefox or Flatpak Firefox browsers | Accept the WebExtensions portal prompt. Without the portal, the helper uses the browser sandbox. Start Haul first in that case. |

A refused portal permission can be reset with `flatpak permission-remove webextensions com.amazynk.haul`. The AppImage refreshes its helper in `~/.local/share/haul/bin/`. The Haul Flatpak uses a launcher for regular browsers. When both apps are sandboxed, a browser that cannot invoke the launcher keeps the download. [Outstanding Linux desktop checks](../PLAN.md#release-readiness)

## Capture and privacy

- **Automatic capture.** The extension checks the file type or minimum known size, excluded sites and the private-window setting. Hold Option (Alt) while clicking to leave that download in the browser. Firefox's native Alt-click save gesture depends on `browser.altClickSave`.
- **Handoff.** The browser cancels a transfer only after Haul acknowledges it. Chrome pauses the transfer while it waits. Firefox keeps it running. On a timeout or failure the browser keeps the download. A late acknowledgment can produce a second copy.
- **Several links.** Highlight links and choose **Review selected links in Haul…**, or paste several into the popup. Choose files and a folder, then confirm in Haul. The selection stays in memory until handoff.
- **Media.** Detected HLS and DASH manifests appear under **Videos on this page**. The extension can select a quality or record live HLS. Use the desktop app for a clear live DASH manifest. Protected streams are refused.
- **Cold starts.** The helper may queue a single download on disk while Haul starts. Requests carrying cookies and selections for review wait for a live connection to Haul. Task history omits cookies and authorization headers.

### Expired links

Click the file again in the browser. When the filename, site and size (if known) match a failed download, the helper sends Haul the fresh URL and headers. Haul can resume if the server's size and validators still match.

## Permissions

| Permission | Use |
|---|---|
| `downloads` | Observe new downloads and transfer them to Haul after acknowledgment. |
| `cookies` and host access | Read cookies for the URL being sent. Host access also lets the content script read selected links and display the video overlay. |
| `nativeMessaging` | Send links and session information to the local helper. |
| `contextMenus` | Offer link, selection and permitted playlist actions. |
| `webRequest` | Detect media manifests. The extension fetches a manifest from its origin to inspect formats, qualities and protection. |
| `storage` | Keep settings locally and detected streams in per-tab session storage. |

## Test

```sh
npm test
npm run typecheck
npm run smoke            # set CHROMIUM to a Chromium executable
npm run smoke:firefox    # set FIREFOX to a regular Firefox executable
npm run lint:firefox
```

Build the matching browser target before its smoke test. The tests use temporary profiles, a local server and a fake native helper to exercise capture, fallback, Option/Alt-click and stream detection. Set `SMOKE_SCREENSHOTS` to keep screenshots. [Real Snap Chromium handoff test](scripts/e2e-snap-chromium.mjs)

## Store packaging

Upload `dist/haul-chrome-<version>.zip` to the Chrome Web Store. The separate unpacked ZIP contains the public manifest key that gives local builds a fixed ID. Before enabling the store listing in Haul, verify its ID matches the native helper's allowed origin. Keep the registered IDs in sync with the helper. [Extension IDs](ids.json)

For Firefox, run `npm run lint:firefox` and submit `dist/haul-firefox-<version>.zip` to AMO. The manifest sets the ID `haul@amazynk.com` and declares `data_collection_permissions`. [Build script](scripts/build.mjs)
