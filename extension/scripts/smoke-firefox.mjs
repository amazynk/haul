// Headless Firefox smoke test for dist/firefox, the same scenarios as smoke-chrome.mjs, over
// WebDriver BiDi. Needs a regular (non-snap) Firefox: FIREFOX=/path/to/firefox. The snap can't
// read the temporary profile and runs native hosts through the desktop portal, which a test
// can't answer without touching the user's session.
//   A. no native host  → popup shows "Disconnected", a big download falls back to the browser.
//   B. fake native host → "Connected", a big download is handed over and erased, Alt-click is left
//      to the browser, and an HLS manifest is offered and sent with the page's overlay.
// HOME is pointed at the scratch profile, so the fake host manifest never touches ~/.mozilla.
import assert from "node:assert/strict";
import { chmodSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import puppeteer from "puppeteer-core";
import { clickOverlay, SIZE, startServer, stepper, until } from "./smoke-lib.mjs";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const extDir = join(root, "dist", "firefox");
const ids = JSON.parse(readFileSync(join(root, "ids.json"), "utf8"));
const work = join(root, ".smoke-firefox");
const firefox = process.env.FIREFOX;
const shots = process.env.SMOKE_SCREENSHOTS;
// Fixed internal UUID so extension pages have a known URL.
const UUID = "6f1d2c3b-4a59-4e68-9f70-8a1b2c3d4e5f";
const extOrigin = `moz-extension://${UUID}`;

if (!firefox) throw new Error("set FIREFOX=/path/to/firefox (a tarball build, not the snap)");
if (!existsSync(join(extDir, "manifest.json"))) throw new Error("run ./build firefox first");
rmSync(work, { recursive: true, force: true });
mkdirSync(work, { recursive: true });

const server = await startServer();
const origin = server.origin;

/** BiDi loads extension pages but never reports the navigation as finished; wait for the page. */
async function openExtensionPage(page, path) {
  await page.goto(`${extOrigin}/${path}`, { timeout: 3_000 }).catch(() => undefined);
  await page.waitForFunction((want) => location.href === want && document.readyState === "complete", {}, `${extOrigin}/${path}`);
}

async function launch(name, { fakeHost }) {
  const home = join(work, name);
  const profile = join(home, "profile");
  const downloads = join(home, "Downloads");
  mkdirSync(profile, { recursive: true });
  mkdirSync(downloads, { recursive: true });
  const log = join(home, "host.log");
  if (fakeHost) {
    const wrapper = join(home, "fake-host.sh");
    writeFileSync(wrapper, `#!/bin/sh\nexec "${join(root, "test", "fake-host.sh")}" "${log}"\n`);
    chmodSync(wrapper, 0o755);
    const dir = process.platform === "darwin"
      ? join(home, "Library", "Application Support", "Mozilla", "NativeMessagingHosts")
      : join(home, ".mozilla", "native-messaging-hosts");
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, `${ids.native_host}.json`), JSON.stringify({
      name: ids.native_host, description: "fake", path: wrapper, type: "stdio",
      allowed_extensions: [ids.firefox_id],
    }));
  }
  const browser = await puppeteer.launch({
    browser: "firefox",
    executablePath: firefox,
    headless: true,
    userDataDir: profile,
    env: { ...process.env, HOME: home, CFFIXED_USER_HOME: home, XDG_CONFIG_HOME: join(home, ".config"), MOZ_REMOTE_ALLOW_SYSTEM_ACCESS: "1" },
    extraPrefsFirefox: {
      "extensions.webextensions.uuids": JSON.stringify({ [ids.firefox_id]: UUID }),
      "browser.download.dir": downloads,
      "browser.download.folderList": 2,
      "browser.download.useDownloadDir": true,
      "browser.download.always_ask_before_handling_new_types": false,
      "browser.download.start_downloads_in_tmp_dir": false,
      "browser.helperApps.neverAsk.saveToDisk": "application/octet-stream",
      "browser.download.alwaysOpenPanel": false,
      "ui.key.menuAccessKeyFocuses": false,
      // Firefox ignores Alt+click on links unless this is on (then Alt+click saves the link).
      "browser.altClickSave": true,
    },
  });
  const extId = await browser.installExtension(extDir);
  // An extension page to reach extension APIs from.
  const probe = await browser.newPage();
  await openExtensionPage(probe, "options.html");
  await probe.waitForFunction(() => document.querySelector("#types")?.value);
  const hostLog = () => (existsSync(log) ? readFileSync(log, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l)) : []);
  return { browser, probe, extId, hostLog };
}

async function popup(browser, expect, shot) {
  const page = await browser.newPage();
  await page.setViewport({ width: 368, height: 460 });
  await openExtensionPage(page, "popup.html");
  await page.waitForSelector(`body[data-connection="${expect}"]`, { timeout: 20_000 });
  const status = await page.$eval("#status-text", (e) => e.textContent);
  const offlineVisible = await page.$eval("#offline", (e) => !e.hidden);
  if (shots) await page.screenshot({ path: join(shots, `firefox-${shot}`) });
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

const searchDownloads = (probe, file) =>
  probe.evaluate((f) => browser.downloads.search({}).then((all) => all.filter((d) => d.url.endsWith(f))), file);

const { results, step } = stepper();

try {
  {
    const { browser, probe, extId } = await launch("no-host", { fakeHost: false });
    try {
      await step("extension installs with ID haul@amazynk.com", async () => {
        assert.equal(extId, ids.firefox_id);
        assert.equal(await probe.evaluate(() => browser.runtime.id), ids.firefox_id);
      });
      await step("popup shows 'Disconnected' with connection help", async () => {
        const p = await popup(browser, "offline", "popup-offline.png");
        assert.equal(p.status, "Disconnected");
        assert.ok(p.offlineVisible);
      });
      await step("options page renders stored defaults", async () => {
        assert.equal(await probe.$eval("#threshold", (e) => e.value), "1");
        assert.match(await probe.$eval("#types", (e) => e.value), /\bzip\b/);
        assert.equal(await probe.$eval("#private", (e) => e.checked), false);
      });
      await step("download falls back to the browser when Haul is unreachable", async () => {
        await download(browser, "big");
        const d = await until(async () => {
          const all = await searchDownloads(probe, "/big.bin");
          return all.find((x) => x.state === "complete");
        }, "browser download to complete", 40_000);
        assert.equal(d.totalBytes, SIZE);
        assert.equal(await probe.evaluate(() => browser.action.getBadgeText({})), "!");
      });
    } finally {
      await browser.close();
    }
  }
  {
    const { browser, probe, hostLog } = await launch("fake-host", { fakeHost: true });
    try {
      await step("popup shows connected state via native ping", async () => {
        const p = await popup(browser, "ok", "popup-connected.png");
        assert.equal(p.status, "Connected · v0.0.0-fake");
        assert.ok(!p.offlineVisible);
      });
      await step("the selection contains just its links and the popup sends one batch for review", async () => {
        const page = await browser.newPage();
        await page.goto(origin);
        await page.evaluate(() => {
          const group = document.createElement("p");
          const anchor = document.createElement("a");
          anchor.href = "/handout";
          anchor.download = "handout.pdf";
          anchor.textContent = location.origin + "/label-only";
          group.append(anchor, " ", location.origin + "/notes.pdf");
          document.body.append(group);
          const range = document.createRange();
          range.selectNodeContents(group);
          getSelection().removeAllRanges();
          getSelection().addRange(range);
        });
        const links = await probe.evaluate(async (url) => {
          const tab = (await browser.tabs.query({})).find(t => t.url === url + "/");
          return browser.tabs.sendMessage(tab.id, { type: "selectionLinks" });
        }, origin);
        assert.deepEqual(links, [{ url: origin + "/handout", filename: "handout.pdf" }, { url: origin + "/notes.pdf" }]);
        const popupPage = await browser.newPage();
        await openExtensionPage(popupPage, "popup.html");
        await popupPage.type("#paste", links.map(link => link.url).join("\n"));
        await popupPage.click("#paste-send");
        await until(() => hostLog().find(m => m.type === "review"), "one batch to reach the helper");
        const reviews = hostLog().filter(m => m.type === "review");
        assert.equal(reviews.length, 1);
        assert.deepEqual(reviews[0].links.map(link => link.url), links.map(link => link.url));
        assert.ok(!hostLog().some(m => m.type === "add"));
        await popupPage.close();
        await page.close();
      });
      await step("download is handed to Haul with cookies/referrer/UA/size and erased from the browser", async () => {
        await download(browser, "big");
        const add = await until(() => hostLog().find((m) => m.type === "add"), "host to receive add");
        assert.equal(add.url, `${origin}/big.bin`);
        assert.equal(add.cookies, "sid=smoke123");
        assert.equal(add.referrer, `${origin}/`);
        assert.match(add.userAgent, /Firefox/);
        assert.equal(add.filename, "big.bin");
        await until(async () => (await searchDownloads(probe, "/big.bin")).length === 0, "browser download to be erased");
      });
      await step("Alt-click bypasses capture", async () => {
        await download(browser, "alt", { alt: true });
        await until(async () => {
          const all = await searchDownloads(probe, "");
          return all.find((x) => x.url.endsWith("/alt.bin") && x.state === "complete");
        }, "alt download to complete", 40_000);
        assert.ok(!hostLog().some((m) => m.type === "add" && m.url.endsWith("/alt.bin")));
      });
      await step("HLS manifest is detected; the overlay sends the master playlist to Haul", async () => {
        const page = await browser.newPage();
        await page.setViewport({ width: 900, height: 600 });
        await page.goto(`${origin}/video.html`);
        await page.waitForSelector("body[data-loaded]");
        const tabId = await probe.evaluate(async (o) => (await browser.tabs.query({})).find((t) => t.url === `${o}/video.html`)?.id, origin);
        const offers = await until(async () => {
          const got = await probe.evaluate((id) => browser.runtime.sendMessage({ type: "streams", tabId: id }), tabId);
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
        assert.equal(add.filename, "Smoke clip.mp4");
        assert.equal(add.referrer, `${origin}/video.html`);
        await page.close();
      });
    } finally {
      await browser.close();
    }
  }
  console.log(`\n${results.length} Firefox smoke checks passed`);
} finally {
  server.close();
}
