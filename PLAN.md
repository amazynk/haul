# Haul release plan

## Release readiness

The desktop checklist below records the Apple Silicon pass on 2026-12-07. The package and browser checks in this table include earlier runs.

| Area | Verified | Remaining work |
|---|---|---|
| Public release | On 2026-12-08 every check in the contributor guide passed with warnings denied, along with `cargo deny`, the packaging tests and the extension's tests. The Apple Silicon release build downloaded a 100 MB public file byte-for-byte, resumed it after an interrupt and refused a wrong checksum. A headless host took a download from the command line and verified its checksum. The assembled `Haul.app` passed the property-list and ad-hoc signature checks. The changelog, security policy, contributing guide, licence notices and issue templates are in place. The repository is public, and 0.1.0 was published on 2026-12-13 from the release workflow, with the landing page's download section turned on the same day. | Retake the AppStream screenshots on Linux. Some timing-based host tests fail now and then on the Windows x64 runner (a different one each time); make them independent of runner speed. |
| Distribution | macOS, the Linux ARM64 AppImage and the Windows x64 packages applied a test update from 0.1.0 to 0.1.1. The Windows portable ZIP kept its database and downloaded file. In the published 0.1.0 both Mac apps and installers are signed with a Developer ID, notarized and stapled: checked on Apple Silicon with `codesign`, `spctl` and `stapler` on the downloaded files, and each `haul --version` ran. The update feed for all six channels is at `https://amazynk.com/haul/updates/`. | Sign the Windows packages; until then Windows warns on first open. Apply a public update from 0.1.0 once a later version exists. [Release packaging](HACKING.md#releases) |
| Browser handoff | Chromium and Firefox reached Haul through the native helper on macOS. Snap Chromium reached the host socket on Linux. | Check Snap Firefox through its portal and capture from Flatpak browsers on a Linux desktop. [Browser setup](extension/README.md#browser-status) |
| Credential storage | GNOME Secret Service passed migration, save, reopen and removal checks. | Repeat these checks with macOS Keychain and Windows Credential Manager. |
| Idle detection and antivirus | System idle detection was verified on Apple Silicon. | Check the Windows idle timer and implement and verify AMSI scanning with a registered antivirus provider. |
| Archive handling | On macOS, Haul opened a ZIP in Baler and extracted its contents byte-for-byte. | Check Windows discovery, installer-managed paths and native Trash integration. |
| Linux packages | The AppImage, Debian package and tarball downloaded a file byte-for-byte on Ubuntu 22.04. The ARM64 Flatpak passed Flathub lint on 2026-12-03. | Review the runtime upgrade from Freedesktop 25.08 to 26.08. Sleep after download requires a user logind override. |
| Mac startup | On 2026-12-03 the packaged app on an M3 Max built its window in 67 ms and drew its first frame in 225 ms (medians of five fresh profiles). | Reach the 150 ms first-frame target. [Startup benchmark](bench/README.md#startupsh) |

## Desktop interaction checklist

The most recent hands-on pass used the macOS debug build. Platform-specific entries identify which behavior was exercised on a desktop and which still needs verification.

### Windows, commands and appearance

| Behavior | Status | How it works |
|---|---|---|
| Enlarge, shrink and reset the interface | Yes | Use the zoom controls in Settings → Appearance. On Mac, ⌘+ or ⌘=, ⌘− and ⌘0 change or reset the zoom. Use Ctrl on Windows and Linux. Zoom ranges from 80% to 150% and survives a restart. Mac keys were tested. Trackpad pinch has automated coverage and still needs a physical gesture check. |
| Standard app and window commands | Yes on Mac | The menu bar supports Add Download, Find, Settings, Close, Minimize, Hide, Full Screen and Quit. Closing keeps downloads running. The Dock icon reopens the window. |
| Follow system appearance | Yes | Settings → Appearance offers System, Light and Dark. The native title bar follows the choice on Mac and Windows. Linux receives a window theme hint. |
| Restore the workspace | Yes on Mac | A relaunch restored the library view, selected files, zoom, window size and position on a second display. Position restoration depends on the window system. |
| Discover commands | Yes | Open Settings → Keyboard Shortcuts, or press F1. On Mac, Help → Keyboard Shortcuts and ⌘/ open the same reference. The menu item and ⌘/ were checked in the packaged app; the sidebar button that used to open it is gone, and the route through Settings has automated coverage only. |
| Follow the user's language | Yes | Settings can follow the system language or select English, German or Spanish. |

### Keyboard, selection and accessibility

| Behavior | Status | How it works |
|---|---|---|
| Edit text | Yes | Cut, copy, paste, select all, undo and redo act on the focused field. |
| Navigate controls and dialogs | Yes | Tab and Shift+Tab move the focus ring. Return and Space activate controls. Settings and Add download keep focus inside and close on Escape. |
| Navigate the library and queue | Yes | Arrows follow grid columns or list rows. Home and End select the first and last visible items. Selection scrolls into view. |
| Select multiple downloads | Yes | Shift extends a range. ⌘/Ctrl-click toggles individual files. ⌘/Ctrl+A selects the view. Copy, drag, remove and queue actions use the selection. |
| Undo and redo queue edits | Yes | Up to 64 edits survive restart. Undo restores the original IDs, checkpoints, options and queue positions. A batch counts as one edit. |
| Use a screen reader | Needs spoken verification | The Mac accessibility API exposes file names, selection, toolbar actions and keyboard help. Complete an add, monitor and open flow with VoiceOver. Narrator and Orca need platform checks. |
| Follow Reduce Motion | Yes | Changes take effect in open windows. Activity dots stay still and switches move immediately. |
| Follow Increase Contrast | Yes | Text and border contrast increase, and the focus ring thickens in both themes. |

### Files, transfers and desktop integration

| Behavior | Status | How it works |
|---|---|---|
| Open, preview and reveal a file | Yes | Return or double-click opens a finished file. Its context menu reveals it in the system file manager. On Mac, Space opens Quick Look in the library and pauses or resumes in Saving. |
| Receive files and links | Yes | Haul can handle registered torrent files and magnet links. The Mac service accepts selected text. The browser extension can send a selection for review. |
| Drag links in and files out | Yes on Mac | A native Mac app received three finished files in one drag. A link dragged back into Haul downloaded a byte-identical copy. Windows, X11 and Wayland have file-drag implementations awaiting desktop checks. Web links on those platforms use paste. |
| Copy finished files | Yes | ⌘/Ctrl+C copies selected files. Finder pasted all three files with matching contents. Inside a text field the shortcut copies text. |
| Continue in the background and recover downloads | Yes | Closing the window leaves the host running. Resumable transfers use persisted checkpoints after interruption. |
| Show progress outside the window | Yes | The menu bar or tray shows activity. Haul also updates the Mac Dock, Windows taskbar and compatible Linux launchers. |
| Act on a notification | Implemented | The Mac app bundle supports Open, Show in Finder and opening the item in Haul. The native request and actions have automated coverage. Click a real completion banner with notifications enabled. Windows offers file and folder actions. Linux uses actions supported by its service. |
| Start at login | Yes | Background startup is opt-in under Settings. |
| Update from the app | Partial | Test updates passed. The public feed serves 0.1.0; a public update waits for the next version. |

[Keyboard and pointer tests](crates/haul-ui/tests/accessibility.rs) · [Queue recovery tests](crates/haul-host/tests/queues.rs) · [Interrupted-download tests](crates/haul-app/tests/crash.rs)

## Performance targets

| Measure | Target |
|---|---|
| Single-file throughput | At least 95% of a local 10 GbE link. Compare with aria2c at 16 connections and IDM on the same rig. [Benchmark commands](bench/README.md) |
| CPU at 1 Gbit/s | Under 5% of one core. [Recorded measurements](bench/RESULTS.md#engine-cpu-per-gib-1-gbits) |
| Cold start | First frame in under 150 ms. |
| Idle window and tray | Zero idle redraws, near-zero CPU and under 40 MB RSS with the window open. Under 15 MB with only the tray. |
| Resume after interruption | Every byte claimed by the checkpoint is durable. The crash test verifies the finished file. |
| Start a direct download | One action from a pasted link or browser capture. |

## Planned product work

1. Add built-in link resolution for the approved open sources. Zynk share links already resolve. GitHub Releases, Hugging Face, Internet Archive and Wikimedia Commons remain.
2. Extend follows to publisher feeds with file attachments, approved APIs and user-owned storage. Keep every bulk download and follow under the existing site policy. [Bulk policy](crates/haul-media/data/bulk-policy.toml)
3. Offer gallery-dl and Deno through Tools and refresh browser credentials after a 401 or 403.

The library still needs hashes for older files and completions interrupted by quitting, and thumbnails beyond the newest 160 items per view.
