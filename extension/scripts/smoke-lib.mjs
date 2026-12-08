// Shared by the Chromium and Firefox smoke tests: a slow local file server with a page that loads
// an HLS manifest, and small polling helpers.
import { createServer } from "node:http";

export const SIZE = 3 * 1024 * 1024;

const MASTER = `#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360
lo.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720
hi.m3u8
`;
const MEDIA = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ns0.ts\n#EXT-X-ENDLIST\n";

/** Starts the server; resolves to its origin and a close function. */
export async function startServer() {
  const server = createServer((req, res) => {
    const path = req.url?.split("?")[0];
    if (path === "/") {
      res.writeHead(200, { "content-type": "text/html", "set-cookie": "sid=smoke123; Path=/" });
      res.end('<a id="big" href="/big.bin">big</a> <a id="alt" href="/alt.bin">alt</a>');
      return;
    }
    if (path === "/video.html") {
      res.writeHead(200, { "content-type": "text/html" });
      res.end(`<!doctype html><title>Smoke clip</title>
        <video id="v" width="640" height="360" style="background:#000;display:block;margin:40px"></video>
        <script>fetch("/v/master.m3u8?token=1").then((r) => r.text()).then(() => { document.body.dataset.loaded = "1"; });</script>`);
      return;
    }
    if (path === "/v/master.m3u8" || path === "/v/lo.m3u8" || path === "/v/hi.m3u8") {
      res.writeHead(200, { "content-type": "application/vnd.apple.mpegurl" });
      res.end(path === "/v/master.m3u8" ? MASTER : MEDIA);
      return;
    }
    if (path === "/v/s0.ts") {
      res.writeHead(200, { "content-type": "video/mp2t" });
      res.end(Buffer.alloc(188 * 50, 0x47));
      return;
    }
    if (path === "/big.bin" || path === "/alt.bin") {
      res.writeHead(200, {
        "content-type": "application/octet-stream",
        "content-length": SIZE,
        "content-disposition": `attachment; filename="${path.slice(1)}"`,
      });
      let sent = 0;
      const tick = setInterval(() => {
        const n = Math.min(256 * 1024, SIZE - sent);
        if (res.destroyed) return clearInterval(tick);
        res.write(Buffer.alloc(n, 7));
        sent += n;
        if (sent >= SIZE) {
          clearInterval(tick);
          res.end();
        }
      }, 100);
      return;
    }
    res.writeHead(404).end();
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  return { origin: `http://127.0.0.1:${server.address().port}`, close: () => server.close() };
}

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export async function until(fn, what, ms = 20_000) {
  const end = Date.now() + ms;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await sleep(200);
  }
}

export function stepper() {
  const results = [];
  const step = async (name, fn) => {
    await fn();
    results.push(name);
    console.log(`ok - ${name}`);
  };
  return { results, step };
}

/** Clicks the page's "Download video" overlay: hover the video, then click where it appears. */
export async function clickOverlay(page) {
  const box = await page.$eval("#v", (v) => {
    const r = v.getBoundingClientRect();
    return { left: r.left, top: r.top, right: r.right, bottom: r.bottom };
  });
  await page.mouse.move((box.left + box.right) / 2, (box.top + box.bottom) / 2);
  await sleep(300);
  await page.mouse.move(box.right - 40, box.top + 26);
  await sleep(200);
  await page.mouse.click(box.right - 40, box.top + 26);
}
