// Headless Chromium smoke test for dist/chrome. Two scenarios:
//   A. no native host  → popup shows "Disconnected", a big download falls back to the browser.
//   B. fake native host → popup shows "Connected", a big download is handed to the host (with cookies,
//      referrer, UA) and erased from the browser; an Alt-click download is left to the browser.
// Env: CHROMIUM=/path/to/chromium (default /snap/bin/chromium), SMOKE_SCREENSHOTS=dir.
import assert from "node:assert/strict";
import { chmodSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import puppeteer from "puppeteer-core";
import { clickOverlay, SIZE, startServer, stepper, until } from "./smoke-lib.mjs";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const extDir = join(root, "dist", "chrome");
const ids = JSON.parse(readFileSync(join(root, "ids.json"), "utf8"));
// Must live under $HOME (not /tmp) so a snap-confined Chromium can read it.
const work = join(root, ".smoke");
const chromium = process.env.CHROMIUM ?? "/snap/bin/chromium";
const shots = process.env.SMOKE_SCREENSHOTS;

if (!existsSync(join(extDir, "manifest.json"))) throw new Error("run ./build chrome first");
rmSync(work, { recursive: true, force: true });
mkdirSync(work, { recursive: true });

const server = await startServer();
const origin = server.origin;

async function launch(name, { fakeHost }) {
  const profile = join(work, name);
  const downloads = join(profile, "Downloads");
  mkdirSync(join(profile, "Default"), { recursive: true });
  mkdirSync(downloads, { recursive: true });
  writeFileSync(join(profile, "Default", "Preferences"), JSON.stringify({
    download: { default_directory: downloads, prompt_for_download: false, directory_upgrade: true },
  }));
  const log = join(profile, "host.log");
  if (fakeHost) {
    const wrapper = join(profile, "fake-host.sh");
    writeFileSync(wrapper, `#!/bin/sh\nexec "${join(root, "test", "fake-host.sh")}" "${log}"\n`);
    chmodSync(wrapper, 0o755);
    mkdirSync(join(profile, "NativeMessagingHosts"), { recursive: true });
    writeFileSync(join(profile, "NativeMessagingHosts", `${ids.native_host}.json`), JSON.stringify({
      name: ids.native_host, description: "fake", path: wrapper, type: "stdio",
      allowed_origins: [`chrome-extension://${ids.chrome_id}/`],
    }));
  }
  const browser = await puppeteer.launch({
    executablePath: chromium,
    headless: true,
    userDataDir: profile,
    enableExtensions: [extDir],
    args: ["--no-first-run", "--no-default-browser-check"],
  });
  const swTarget = await browser.waitForTarget(
    (t) => t.type() === "service_worker" && t.url().startsWith("chrome-extension://"), { timeout: 15_000 });
  const extId = new URL(swTarget.url()).host;
  const worker = await swTarget.worker();
  const hostLog = () => (existsSync(log) ? readFileSync(log, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l)) : []);
  return { browser, worker, extId, hostLog };
}

async function popup(browser, extId, expect, shot) {
  const page = await browser.newPage();
  await page.setViewport({ width: 368, height: 460 });
  await page.goto(`chrome-extension://${extId}/popup.html`);
  await page.waitForSelector(`body[data-connection="${expect}"]`, { timeout: 15_000 });
  const status = await page.$eval("#status-text", (e) => e.textContent);
  const offlineVisible = await page.$eval("#offline", (e) => !e.hidden);
  if (shots) await page.screenshot({ path: join(shots, shot) });
  await page.close();
  return { status, offlineVisible };
}

async function download(browser, linkId, { alt = false } = {}) {
  const page = await browser.newPage();
  await page.goto(`${origin}/`);
  if (alt) await page.keyboard.down("Alt");
  await page.click(`#${linkId}`);
  if (alt) await page.keyboard.up("Alt");
  return page;
}

const searchDownloads = (worker, file) =>
  worker.evaluate((f) => chrome.downloads.search({}).then((all) => all.filter((d) => d.url.endsWith(f))), file);

const { results, step } = stepper();

try {
  // A: Haul not installed
  {
    const { browser, worker, extId } = await launch("no-host", { fakeHost: false });
    try {
      await step("service worker starts; extension ID matches ids.json chrome_id", () => assert.equal(extId, ids.chrome_id));
      await step("popup shows 'Disconnected' with connection help", async () => {
        const p = await popup(browser, extId, "offline", "popup-offline.png");
        assert.equal(p.status, "Disconnected");
        assert.ok(p.offlineVisible);
      });
      await step("options page renders stored defaults", async () => {
        const page = await browser.newPage();
        await page.setViewport({ width: 760, height: 900 });
        await page.goto(`chrome-extension://${extId}/options.html`);
        await page.waitForFunction(() => document.querySelector("#types")?.value);
        assert.equal(await page.$eval("#threshold", (e) => e.value), "1");
        assert.match(await page.$eval("#types", (e) => e.value), /\bzip\b/);
        assert.equal(await page.$eval("#private", (e) => e.checked), false);
        if (shots) await page.screenshot({ path: join(shots, "options.png"), fullPage: true });
        await page.close();
      });
      await step("download falls back to the browser when Haul is unreachable", async () => {
        await download(browser, "big");
        const d = await until(async () => (await searchDownloads(worker, "/big.bin")).find((x) => x.state === "complete"), "browser download to complete");
        assert.equal(d.totalBytes, SIZE);
        assert.equal(await worker.evaluate(() => chrome.action.getBadgeText({})), "!");
      });
    } finally {
      await browser.close();
    }
  }
  // B: fake Haul host
  {
    const { browser, worker, extId, hostLog } = await launch("fake-host", { fakeHost: true });
    const probe = await browser.newPage();
    await probe.goto(`chrome-extension://${extId}/options.html`);
    try {
      await step("popup shows connected state via native ping", async () => {
        const p = await popup(browser, extId, "ok", "popup-connected.png");
        assert.equal(p.status, "Connected · v0.0.0-fake");
        assert.ok(!p.offlineVisible);
      });
      await step("download is handed to Haul with cookies/referrer/UA and erased from the browser", async () => {
        await download(browser, "big");
        const add = await until(() => hostLog().find((m) => m.type === "add"), "host to receive add");
        assert.equal(add.url, `${origin}/big.bin`);
        assert.equal(add.cookies, "sid=smoke123");
        assert.equal(add.referrer, `${origin}/`);
        assert.match(add.userAgent, /Chrom/);
        assert.equal(add.size, SIZE);
        // Chrome names the file only after onCreated; Haul takes the server's name then.
        await until(async () => (await searchDownloads(worker, "/big.bin")).length === 0, "browser download to be erased");
      });
      await step("Alt-click bypasses capture", async () => {
        await download(browser, "alt", { alt: true });
        await until(async () => (await searchDownloads(worker, "/alt.bin")).find((x) => x.state === "complete"), "alt download to complete");
        assert.ok(!hostLog().some((m) => m.type === "add" && m.url.endsWith("/alt.bin")));
      });
      await step("HLS manifest is detected; the overlay sends the master playlist to Haul", async () => {
        const page = await browser.newPage();
        await page.setViewport({ width: 900, height: 600 });
        await page.goto(`${origin}/video.html`);
        await page.waitForSelector("body[data-loaded]");
        const tabId = await worker.evaluate(async (o) => (await chrome.tabs.query({ url: `${o}/video.html` }))[0]?.id, origin);
        const offers = await until(async () => {
          const got = await probe.evaluate((id) => chrome.runtime.sendMessage({ type: "streams", tabId: id }), tabId);
          return got?.length ? got : undefined;
        }, "the stream to be detected");
        assert.equal(offers.length, 1);
        assert.equal(offers[0].url, `${origin}/v/master.m3u8?token=1`);
        assert.deepEqual(offers[0].info.variants.map((v) => v.bandwidth), [2_500_000, 800_000]);
        await until(async () => {
          await clickOverlay(page);
          return hostLog().find((m) => m.type === "add" && m.media);
        }, "the overlay to send the video", 15_000);
        const add = hostLog().find((m) => m.type === "add" && m.media);
        assert.deepEqual(add.media, { format: "hls" });
        assert.equal(add.url, `${origin}/v/master.m3u8?token=1`);
        assert.equal(add.filename, "Smoke clip.mp4");
        assert.equal(add.referrer, `${origin}/video.html`);
        const reply = await probe.evaluate((id, url) => chrome.runtime.sendMessage({ type: "downloadStream", tabId: id, url, variant: 800000, title: "Pick" }), tabId, add.url);
        assert.equal(reply.ok, true);
        const picked = await until(() => hostLog().find((m) => m.media?.variant === 800000), "the chosen quality");
        assert.equal(picked.filename, "Pick.mp4");
        await page.close();
      });
    } finally {
      await browser.close();
    }
  }
  console.log(`\n${results.length} smoke checks passed`);
} finally {
  server.close();
}
