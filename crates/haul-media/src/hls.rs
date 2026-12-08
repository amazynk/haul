//! HLS playlists (RFC 8216): just what downloading a VOD stream, or recording a live one, needs.

use haul_types::ByteRange;
use url::Url;

use crate::Error;

/// A master playlist entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Variant {
    pub uri: Url,
    /// Peak bits per second.
    pub bandwidth: u64,
    pub resolution: Option<(u32, u32)>,
    /// `GROUP-ID` of its separate audio renditions.
    pub audio: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendition {
    pub group: String,
    pub uri: Url,
    pub default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Master {
    pub variants: Vec<Variant>,
    pub audio: Vec<Rendition>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    None,
    Aes128 { uri: Url, iv: Option<[u8; 16]> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub uri: Url,
    pub range: Option<ByteRange>,
    pub key: Key,
    pub sequence: u64,
    /// Seconds.
    pub duration: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Media {
    pub segments: Vec<Segment>,
    /// fMP4 initialisation section (`EXT-X-MAP`).
    pub init: Option<(Url, Option<ByteRange>)>,
    /// Still growing: no `EXT-X-ENDLIST` and not VOD.
    pub live: bool,
    /// `EXT-X-TARGETDURATION`, seconds.
    pub target_duration: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Playlist {
    Master(Master),
    Media(Media),
}

impl Master {
    /// The variant with `bandwidth`, else the best one.
    pub fn pick(&self, bandwidth: Option<u64>) -> Option<&Variant> {
        let best =
            || self.variants.iter().max_by_key(|v| (v.bandwidth, v.resolution.map_or(0, |(w, h)| w * h)));
        bandwidth.and_then(|b| self.variants.iter().find(|v| v.bandwidth == b)).or_else(best)
    }

    /// The audio rendition `variant` plays with, if it's separate.
    pub fn audio_for(&self, variant: &Variant) -> Option<&Rendition> {
        let group = variant.audio.as_deref()?;
        let in_group = || self.audio.iter().filter(move |r| r.group == group);
        in_group().find(|r| r.default).or_else(|| in_group().next())
    }
}

/// `EXT-X-STREAM-INF` attributes waiting for the URI line: bandwidth, resolution, audio group.
type PendingVariant = (u64, Option<(u32, u32)>, Option<String>);

/// Parses `text` fetched from `base`. DRM-protected streams are refused here.
pub fn parse(text: &str, base: &Url) -> Result<Playlist, Error> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next().map(|l| l.trim_start_matches('\u{feff}')) != Some("#EXTM3U") {
        return Err(Error::Unsupported("not an HLS playlist".into()));
    }
    let join = |uri: &str| base.join(uri).map_err(|e| Error::Unsupported(format!("bad URI {uri}: {e}")));

    let mut variants = Vec::new();
    let mut audio = Vec::new();
    let mut pending_variant: Option<PendingVariant> = None;

    let mut segments = Vec::new();
    let mut init = None;
    let mut key = Key::None;
    let mut sequence = 0;
    let mut range: Option<(u64, Option<u64>)> = None;
    let mut next_offset = 0;
    let mut in_segment: Option<f64> = None;
    let mut target_duration = 0.0;
    let mut ended = false;
    let mut vod = false;

    for line in lines {
        if let Some(tag) = line.strip_prefix('#') {
            let (name, value) = tag.split_once(':').unwrap_or((tag, ""));
            match name {
                "EXT-X-STREAM-INF" => {
                    let attrs = attributes(value);
                    let bandwidth = get(&attrs, "BANDWIDTH").and_then(|b| b.parse().ok()).unwrap_or(0);
                    let resolution = get(&attrs, "RESOLUTION").and_then(|r| {
                        let (w, h) = r.split_once(['x', 'X'])?;
                        Some((w.parse().ok()?, h.parse().ok()?))
                    });
                    pending_variant = Some((bandwidth, resolution, get(&attrs, "AUDIO").map(str::to_owned)));
                }
                "EXT-X-MEDIA" => {
                    let attrs = attributes(value);
                    if get(&attrs, "TYPE") == Some("AUDIO")
                        && let (Some(group), Some(uri)) = (get(&attrs, "GROUP-ID"), get(&attrs, "URI"))
                    {
                        let default = get(&attrs, "DEFAULT") == Some("YES");
                        audio.push(Rendition { group: group.to_owned(), uri: join(uri)?, default });
                    }
                }
                "EXT-X-KEY" | "EXT-X-SESSION-KEY" => {
                    key = parse_key(&attributes(value), base)?;
                    if name == "EXT-X-SESSION-KEY" {
                        key = Key::None;
                    }
                }
                "EXT-X-MAP" => {
                    let attrs = attributes(value);
                    let uri = get(&attrs, "URI")
                        .ok_or_else(|| Error::Unsupported("EXT-X-MAP without URI".into()))?;
                    let map_range = get(&attrs, "BYTERANGE").and_then(|r| byte_range(r, 0));
                    init = Some((join(uri)?, map_range));
                }
                "EXT-X-MEDIA-SEQUENCE" => sequence = value.parse().unwrap_or(0),
                "EXTINF" => {
                    let secs = value.split(',').next().and_then(|d| d.trim().parse().ok());
                    in_segment = Some(secs.unwrap_or(0.0));
                }
                "EXT-X-TARGETDURATION" => target_duration = value.trim().parse().unwrap_or(0.0),
                "EXT-X-BYTERANGE" => {
                    let (len, offset) = value.split_once('@').map_or((value, None), |(l, o)| (l, Some(o)));
                    range = Some((
                        len.parse().map_err(|_| Error::Unsupported("bad EXT-X-BYTERANGE".into()))?,
                        offset.and_then(|o| o.parse().ok()),
                    ));
                }
                "EXT-X-ENDLIST" => ended = true,
                "EXT-X-PLAYLIST-TYPE" => vod = value == "VOD",
                _ => {}
            }
            continue;
        }
        let uri = join(line)?;
        if let Some((bandwidth, resolution, audio)) = pending_variant.take() {
            variants.push(Variant { uri, bandwidth, resolution, audio });
        } else if let Some(duration) = in_segment.take() {
            let range = range.take().map(|(len, offset)| {
                let start = offset.unwrap_or(next_offset);
                next_offset = start + len;
                ByteRange::new(start, start + len)
            });
            segments.push(Segment { uri, range: range.flatten(), key: key.clone(), sequence, duration });
            sequence += 1;
        }
    }

    if !variants.is_empty() {
        return Ok(Playlist::Master(Master { variants, audio }));
    }
    let live = !ended && !vod;
    if segments.is_empty() && !live {
        return Err(Error::Unsupported("the playlist has no segments".into()));
    }
    Ok(Playlist::Media(Media { segments, init, live, target_duration }))
}

/// Only clear-key AES-128 is downloadable; anything else is DRM and is refused.
fn parse_key(attrs: &[(String, String)], base: &Url) -> Result<Key, Error> {
    let method = get(attrs, "METHOD").unwrap_or("NONE");
    let format = get(attrs, "KEYFORMAT").unwrap_or("identity");
    match method {
        "NONE" => Ok(Key::None),
        "AES-128" if format == "identity" => {
            let uri =
                get(attrs, "URI").ok_or_else(|| Error::Unsupported("AES-128 key without URI".into()))?;
            let uri = base.join(uri).map_err(|e| Error::Unsupported(format!("bad key URI: {e}")))?;
            let iv = get(attrs, "IV").map(parse_iv).transpose()?;
            Ok(Key::Aes128 { uri, iv })
        }
        _ => Err(Error::Drm(format!("{method} ({format})"))),
    }
}

fn parse_iv(text: &str) -> Result<[u8; 16], Error> {
    let hex = text.trim_start_matches("0x").trim_start_matches("0X");
    let value = u128::from_str_radix(hex, 16).map_err(|_| Error::Unsupported(format!("bad IV {text}")))?;
    Ok(value.to_be_bytes())
}

fn byte_range(text: &str, default_offset: u64) -> Option<ByteRange> {
    let (len, offset) = text.split_once('@').map_or((text, None), |(l, o)| (l, Some(o)));
    let len: u64 = len.parse().ok()?;
    let start = offset.map_or(Some(default_offset), |o| o.parse().ok())?;
    ByteRange::new(start, start + len)
}

/// `A=1,B="x,y"` → pairs; quotes removed.
fn attributes(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let Some((name, after)) = rest.split_once('=') else { break };
        let (value, next) = if let Some(quoted) = after.strip_prefix('"') {
            let end = quoted.find('"').unwrap_or(quoted.len());
            let tail = quoted.get(end + 1..).unwrap_or("");
            (&quoted[..end], tail.strip_prefix(',').unwrap_or(tail))
        } else {
            after.split_once(',').unwrap_or((after, ""))
        };
        out.push((name.trim().to_owned(), value.to_owned()));
        rest = next;
    }
    out
}

fn get<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://cdn.example.com/v/master.m3u8?token=1").unwrap()
    }

    #[test]
    fn master_with_audio() {
        let text = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=YES,URI=\"audio/en.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\",AUDIO=\"aud\"\n\
            low/index.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720,AUDIO=\"aud\"\n\
            https://other.example.com/high.m3u8\n";
        let Playlist::Master(master) = parse(text, &base()).unwrap() else { panic!("not master") };
        assert_eq!(master.variants.len(), 2);
        assert_eq!(master.variants[0].uri.as_str(), "https://cdn.example.com/v/low/index.m3u8");
        assert_eq!(master.variants[0].resolution, Some((640, 360)));
        let best = master.pick(None).unwrap();
        assert_eq!(best.bandwidth, 2_400_000);
        assert_eq!(master.pick(Some(800_000)).unwrap().bandwidth, 800_000);
        assert_eq!(master.pick(Some(1)).unwrap().bandwidth, 2_400_000);
        let audio = master.audio_for(best).unwrap();
        assert_eq!(audio.uri.as_str(), "https://cdn.example.com/v/audio/en.m3u8");
    }

    #[test]
    fn media_with_key_map_and_ranges() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n\
            #EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n\
            #EXTINF:4.0,\n#EXT-X-BYTERANGE:1000@720\nall.mp4\n\
            #EXTINF:4.0,\n#EXT-X-BYTERANGE:500\nall.mp4\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"key2.bin\",IV=0x000102030405060708090a0b0c0d0e0f\n\
            #EXTINF:2.5,\nseg3.m4s\n\
            #EXT-X-KEY:METHOD=NONE\n#EXTINF:1,\nseg4.m4s\n#EXT-X-ENDLIST\n";
        let Playlist::Media(media) = parse(text, &base()).unwrap() else { panic!("not media") };
        assert_eq!(
            media.init.as_ref().map(|(u, r)| (u.as_str(), *r)),
            Some(("https://cdn.example.com/v/init.mp4", ByteRange::new(0, 720)))
        );
        let s = &media.segments;
        assert_eq!(s.len(), 4);
        assert_eq!((s[0].sequence, s[0].range), (7, ByteRange::new(720, 1720)));
        assert_eq!(s[1].range, ByteRange::new(1720, 2220));
        assert!(matches!(&s[1].key, Key::Aes128 { iv: None, .. }));
        let Key::Aes128 { iv: Some(iv), uri } = &s[2].key else { panic!("no IV") };
        assert_eq!((iv[1], iv[15], uri.path()), (1, 15, "/v/key2.bin"));
        assert_eq!(s[3].key, Key::None);
    }

    #[test]
    fn refuses_drm_and_live() {
        for key in [
            "METHOD=SAMPLE-AES,URI=\"skd://x\",KEYFORMAT=\"com.apple.streamingkeydelivery\"",
            "METHOD=SAMPLE-AES-CTR,URI=\"data:x\",KEYFORMAT=\"urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed\"",
            "METHOD=AES-128,URI=\"k\",KEYFORMAT=\"com.widevine\"",
        ] {
            let text = format!("#EXTM3U\n#EXT-X-KEY:{key}\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n");
            assert!(matches!(parse(&text, &base()), Err(Error::Drm(_))), "{key}");
        }
        let session = "#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI=\"skd://k\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\na.m3u8\n";
        assert!(matches!(parse(session, &base()), Err(Error::Drm(_))));
        let live = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:5.5,\na.ts\n";
        let Ok(Playlist::Media(live)) = parse(live, &base()) else { panic!("not media") };
        assert!(live.live);
        assert_eq!((live.target_duration, live.segments[0].duration), (6.0, 5.5));
        assert!(parse("<MPD/>", &base()).is_err());
    }
}
