import { describe, expect, it } from "vitest";
import { best, describeVariant, inspect, MAX_PER_TAB, offerable, remember, streamFormat, videoName, type DetectedStream, type PlaylistInfo } from "../src/media";

const master = `#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="en",DEFAULT=YES,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS="avc1.4d401e,mp4a.40.2",AUDIO="a"
low/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,AUDIO="a"
hi/index.m3u8
`;

describe("streamFormat", () => {
  it("knows manifests by type or extension", () => {
    expect(streamFormat("https://h/v/master.m3u8?t=1")).toBe("hls");
    expect(streamFormat("https://h/x", "application/vnd.apple.mpegurl; charset=utf-8")).toBe("hls");
    expect(streamFormat("https://h/x", "application/x-mpegURL")).toBe("hls");
    expect(streamFormat("https://h/manifest.MPD")).toBe("dash");
    expect(streamFormat("https://h/x", "application/dash+xml")).toBe("dash");
    expect(streamFormat("https://h/seg1.ts", "video/mp2t")).toBeUndefined();
    expect(streamFormat("not a url")).toBeUndefined();
  });
});

describe("inspect", () => {
  it("lists master variants best first and the playlists they cover", () => {
    const info = inspect(master, "https://cdn.example.com/v/master.m3u8", "hls");
    expect(info.kind).toBe("master");
    expect(info.variants.map((v) => v.bandwidth)).toEqual([2_500_000, 800_000]);
    expect(info.variants[0]?.url).toBe("https://cdn.example.com/v/hi/index.m3u8");
    expect(info.children).toContain("https://cdn.example.com/v/audio/en.m3u8");
    expect(info.protected).toBe(false);
    expect(describeVariant(info.variants[0]!)).toBe("720p · 2.5 Mbit/s");
  });

  it("flags DRM, allows clear-key AES-128, spots live playlists", () => {
    const fairplay = '#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://k",KEYFORMAT="com.apple.streamingkeydelivery"\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST';
    expect(inspect(fairplay, "https://h/", "hls").protected).toBe(true);
    const clear = '#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI="k.bin"\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST';
    expect(inspect(clear, "https://h/", "hls")).toMatchObject({ kind: "media", protected: false, live: false });
    expect(inspect("#EXTM3U\n#EXTINF:4,\na.ts\n", "https://h/", "hls").live).toBe(true);
    const mpd = '<?xml version="1.0"?><MPD type="static"><Period><AdaptationSet><ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011"/></AdaptationSet></Period></MPD>';
    expect(inspect(mpd, "https://h/", "dash")).toMatchObject({ kind: "dash", protected: true, live: false });
  });
});

describe("stream lists", () => {
  const s = (url: string): DetectedStream => ({ url, format: "hls", seen: 0 });

  it("remembers each manifest once, bounded", () => {
    let list: DetectedStream[] = [];
    list = remember(list, s("https://h/a.m3u8"));
    list = remember(list, s("https://h/a.m3u8"));
    list = remember(list, s("blob:https://h/x"));
    expect(list).toHaveLength(1);
    for (let i = 0; i < 30; i++) list = remember(list, s(`https://h/${i}.m3u8`));
    expect(list).toHaveLength(MAX_PER_TAB);
    expect(list.at(-1)?.url).toBe("https://h/29.m3u8");
  });

  it("offers the master, not its variants, and skips protected streams", () => {
    const info = inspect(master, "https://cdn.example.com/v/master.m3u8", "hls");
    const infos = new Map<string, PlaylistInfo>([["https://cdn.example.com/v/master.m3u8", info]]);
    const list = [s("https://cdn.example.com/v/master.m3u8"), s("https://cdn.example.com/v/hi/index.m3u8"), s("https://other/x.m3u8")];
    expect(offerable(list, infos).map((x) => x.url)).toEqual(["https://cdn.example.com/v/master.m3u8", "https://other/x.m3u8"]);
    expect(best(list, infos)?.url).toBe("https://cdn.example.com/v/master.m3u8");
    infos.set("https://cdn.example.com/v/master.m3u8", { ...info, protected: true });
    expect(best(list, infos)?.url).toBe("https://other/x.m3u8");
  });

  it("names the file after the page", () => {
    expect(videoName('Talk: "Rust" / part 1 | Site')).toBe("Talk Rust part 1 Site.mp4");
    expect(videoName("  ...  ")).toBeUndefined();
    expect(videoName(undefined)).toBeUndefined();
  });
});
