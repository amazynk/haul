// Builds dist/<target>/ and its store ZIP. Chrome also gets an unpacked ZIP with the native host's extension ID.
import { execFileSync } from "node:child_process";
import { cpSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const target = process.argv[2];
if (target !== "chrome" && target !== "firefox") {
  console.error("usage: build chrome|firefox");
  process.exit(2);
}

const pkg = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
const ids = JSON.parse(readFileSync(join(root, "ids.json"), "utf8"));
const out = join(root, "dist", target);
rmSync(out, { recursive: true, force: true });
mkdirSync(out, { recursive: true });

await build({
  entryPoints: ["background", "content", "popup", "options"].map((n) => join(root, "src", `${n}.ts`)),
  outdir: out,
  bundle: true,
  format: "iife",
  // Keep the submitted bundles readable for store review.
  minify: false,
  legalComments: "none",
  target: target === "chrome" ? "chrome120" : "firefox140",
  define: { __BROWSER__: JSON.stringify(target) },
  logLevel: "warning",
});

// static/icons holds the app icon at each size; packaging/icons.sh renders it from the app's SVG.
cpSync(join(root, "static"), out, { recursive: true });

const icons = Object.fromEntries([16, 32, 48, 128].map((s) => [String(s), `icons/icon-${s}.png`]));
const manifest = {
  manifest_version: 3,
  name: "Haul",
  short_name: "Haul",
  version: pkg.version,
  description: "Send downloads and selected links to the Haul desktop app.",
  homepage_url: "https://amazynk.com",
  icons,
  action: { default_title: "Haul", default_popup: "popup.html", default_icon: icons },
  options_ui: { page: "options.html", open_in_tab: true },
  permissions: ["downloads", "cookies", "contextMenus", "nativeMessaging", "storage", "webRequest"],
  host_permissions: ["http://*/*", "https://*/*"],
  content_scripts: [
    { matches: ["http://*/*", "https://*/*"], js: ["content.js"], all_frames: true, run_at: "document_start" },
  ],
  ...(target === "chrome"
    ? {
        key: ids.chrome_key,
        minimum_chrome_version: "120",
        background: { service_worker: "background.js" },
      }
    : {
        background: { scripts: ["background.js"] },
        browser_specific_settings: {
          gecko: {
            id: ids.firefox_id,
            strict_min_version: "140.0",
            data_collection_permissions: { required: ["none"] },
          },
          // Android lacks downloads + native messaging; this only silences the AMO min-version lint.
          gecko_android: { strict_min_version: "142.0" },
        },
      }),
};
writeFileSync(join(out, "manifest.json"), JSON.stringify(manifest, null, 2) + "\n");

// Store package. The Chrome Web Store rejects a manifest "key", so the zip carries a copy without it.
if (target === "chrome") {
  // Load unpacked must keep the public key to match the ID registered with the native host.
  const unpacked = join(root, "dist", `haul-chrome-unpacked-${pkg.version}.zip`);
  rmSync(unpacked, { force: true });
  execFileSync("zip", ["-qrX", unpacked, "."], { cwd: out });
}
const zip = join(root, "dist", `haul-${target}-${pkg.version}.zip`);
const stage = join(root, "dist", `.stage-${target}`);
rmSync(zip, { force: true });
rmSync(stage, { recursive: true, force: true });
cpSync(out, stage, { recursive: true });
const { key: _key, ...storeManifest } = manifest;
writeFileSync(join(stage, "manifest.json"), JSON.stringify(storeManifest, null, 2) + "\n");
execFileSync("zip", ["-qrX", zip, "."], { cwd: stage });
rmSync(stage, { recursive: true, force: true });
console.log(`built ${target} → dist/${target}/ and dist/haul-${target}-${pkg.version}.zip`);
