// End to end with the snap Chromium: the real haul-native-host (run inside the snap by Chromium)
// reaches a real, isolated `haul --headless` that listens where the snap's host looks
// ($XDG_RUNTIME_DIR/snap.chromium/haul/ipc). A big download and an HLS video (via the page overlay)
// must both end up downloaded by Haul. Needs `cargo build -p haul-app -p haul-native-host` and
// ./build chrome. Files live under .smoke/snap-e2e and that runtime directory (removed after).
import assert from "node:assert/strict";
import { spawn, execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import puppeteer from "puppeteer-core";
import { clickOverlay, startServer, until } from "./smoke-lib.mjs";

const root = new URL("..", import.meta.url).pathname;
const repo = join(root, "..");
const haul = join(repo, "target/debug/haul");
const host = join(repo, "target/debug/haul-native-host");
const work = join(root, ".smoke", "snap-e2e");
const haulHome = `${process.env.XDG_RUNTIME_DIR}/snap.chromium/haul`;
rmSync(work, { recursive: true, force: true });
const profile = join(work, "profile");
const downloads = join(work, "Downloads");
mkdirSync(join(profile, "Default"), { recursive: true });
mkdirSync(join(profile, "NativeMessagingHosts"), { recursive: true });
mkdirSync(downloads, { recursive: true });
writeFileSync(join(profile, "Default", "Preferences"), JSON.stringify({
  download: { default_directory: join(work, "browser-dl"), prompt_for_download: false, directory_upgrade: true },
}));
writeFileSync(join(profile, "NativeMessagingHosts", "com.amazynk.haul.json"), JSON.stringify({
  name: "com.amazynk.haul", description: "Haul", path: host, type: "stdio",
  allowed_origins: ["chrome-extension://bdifmjklihgfokpidagbfpbdjecidmhk/"],
}));

const env = { ...process.env, HAUL_HOME: haulHome, HOME: work };
const app = spawn(haul, ["--headless"], { env, cwd: downloads, stdio: ["ignore", "ignore", "inherit"] });
const list = () => execFileSync(haul, ["list"], { env, encoding: "utf8" });
await until(() => existsSync(`${haulHome}/ipc/haul.sock`), "haul to listen");
const server = await startServer();
let browser;
try {
  browser = await puppeteer.launch({
    executablePath: "/snap/bin/chromium", headless: true, userDataDir: profile,
    enableExtensions: [join(root, "dist", "chrome")], args: ["--no-first-run"],
  });
  const page = await browser.newPage();
  await page.goto(`${server.origin}/`);
  await page.click("#big");
  await until(() => list().includes("big.bin") && /done|Done|100/.test(list()), "haul to finish big.bin", 60_000);
  console.log("big.bin:", list().trim());
  const video = await browser.newPage();
  await video.setViewport({ width: 900, height: 600 });
  await video.goto(`${server.origin}/video.html`);
  await video.waitForSelector("body[data-loaded]");
  await until(async () => {
    await clickOverlay(video);
    return list().includes("master.m3u8") || list().includes("Smoke clip");
  }, "the video task", 30_000);
  await until(() => readdirSync(downloads, { recursive: true }).some((f) => String(f).endsWith("Smoke clip.ts")), "Smoke clip.ts", 60_000);
  console.log("files:", readdirSync(downloads, { recursive: true }).join(", "));
  console.log("list:", list().trim());
  assert.ok(readdirSync(downloads, { recursive: true }).some((f) => String(f).endsWith("big.bin")));
} finally {
  await browser?.close();
  server.close();
  app.kill("SIGTERM");
  await new Promise((r) => app.once("exit", r));
  rmSync(haulHome, { recursive: true, force: true });
}
console.log("snap Chromium end-to-end passed");
