//! DASH manifests (ISO/IEC 23009-1): representations and their segments from `SegmentTemplate`
//! (`$Number$` or `$Time$`, with or without a `SegmentTimeline`), `SegmentList`, `SegmentBase`
//! (indexed by a `sidx` box) or a single file. Static (on-demand) and dynamic (live) manifests
//! both parse; a live one lists the segments available at the time given. `ContentProtection`
//! (DRM) is refused.

use std::{
    fmt::Write as _,
    time::{Duration, SystemTime},
};

use haul_types::ByteRange;
use quick_xml::{Reader, XmlVersion, events::Event};
use url::Url;

use crate::{
    Error,
    hls::{Key, Media, Segment},
};

/// Most segments a live template lists when the manifest doesn't bound its window.
const LIVE_WINDOW: u64 = 64;

/// A whole MPD's playable choices, from its first period (live, the one playing now), and
/// every period's when there are several.
#[derive(Debug, Clone, PartialEq)]
pub struct Mpd {
    pub video: Vec<Representation>,
    pub audio: Vec<Representation>,
    /// `type="dynamic"`: live, and the manifest is fetched again for new segments.
    pub dynamic: bool,
    /// `minimumUpdatePeriod`: how often a live manifest changes.
    pub update: Option<Duration>,
    /// The period these came from (`Period@id`, else its start), to notice a live stream move on.
    pub period: String,
    /// Every period with media, in order (including the one above).
    pub periods: Vec<Period>,
    /// `UTCTiming`: where the server's clock can be read, in the order to try them.
    pub utc: Vec<UtcTiming>,
    /// `mediaPresentationDuration`, seconds.
    pub duration: Option<f64>,
}

/// One period's representations.
#[derive(Debug, Clone, PartialEq)]
pub struct Period {
    /// `Period@id`, else its start.
    pub id: String,
    /// Seconds into the presentation it starts at.
    pub start: f64,
    /// Live: it has started by the time given to [`parse_at`].
    pub started: bool,
    pub video: Vec<Representation>,
    pub audio: Vec<Representation>,
}

/// A `UTCTiming` element (ISO/IEC 23009-1 §5.8.4.11) Haul can use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UtcTiming {
    /// `http-iso` or `http-xsdate`: GET this URL for an `xs:dateTime`.
    Http(Url),
    /// `direct`: the time, as of when the manifest was served.
    Direct(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Representation {
    pub id: String,
    pub bandwidth: u64,
    pub resolution: Option<(u32, u32)>,
    pub mime: String,
    pub codecs: Option<String>,
    pub addressing: Addressing,
}

/// One segment of a representation.
#[derive(Debug, Clone, PartialEq)]
pub struct DashSegment {
    pub url: Url,
    pub range: Option<ByteRange>,
    /// Orders segments across reloads of a live manifest: `$Time$` with a timeline, else the
    /// segment number.
    pub key: u64,
    /// Presentation time it starts at, in seconds.
    pub start: f64,
    /// Seconds; 0 when unknown.
    pub duration: f64,
}

/// An initialisation section: its URL, and its bytes there if not the whole resource.
pub type Init = Option<(Url, Option<ByteRange>)>;

/// Where a representation's bytes are.
#[derive(Debug, Clone, PartialEq)]
pub enum Addressing {
    /// Listed segments, with an initialisation section if any. `clock`: a live template with
    /// no timeline, whose segments come from the wall clock rather than the manifest.
    Segments { init: Init, segments: Vec<DashSegment>, clock: bool },
    /// One file indexed by a `sidx` box at `index`.
    Indexed { url: Url, init: Option<ByteRange>, index: ByteRange },
    /// One file, fetched whole.
    Whole(Url),
}

impl Representation {
    /// `webm` or `mp4`, from the MIME type.
    pub fn ext(&self) -> &'static str {
        if self.mime.contains("webm") { "webm" } else { "mp4" }
    }
}

impl Period {
    /// The video with `bandwidth`, else the best.
    pub fn pick_video(&self, bandwidth: Option<u64>) -> Option<&Representation> {
        pick(&self.video, bandwidth)
    }

    pub fn pick_audio(&self) -> Option<&Representation> {
        pick(&self.audio, None)
    }
}

impl Mpd {
    /// The video with `bandwidth`, else the best.
    pub fn pick_video(&self, bandwidth: Option<u64>) -> Option<&Representation> {
        pick(&self.video, bandwidth)
    }

    pub fn pick_audio(&self) -> Option<&Representation> {
        pick(&self.audio, None)
    }

    /// A live stream that won't grow any more: it turned static, or it says it isn't updated
    /// and lists every segment it has.
    pub fn complete(&self) -> bool {
        let clocked = self
            .video
            .iter()
            .chain(&self.audio)
            .any(|r| matches!(r.addressing, Addressing::Segments { clock: true, .. }));
        !self.dynamic || (self.update.is_none() && !clocked)
    }
}

fn pick(reps: &[Representation], bandwidth: Option<u64>) -> Option<&Representation> {
    let best = || reps.iter().max_by_key(|r| (r.resolution.map_or(0, |(w, h)| w * h), r.bandwidth));
    bandwidth.and_then(|b| reps.iter().find(|r| r.bandwidth == b)).or_else(best)
}

/// A minimal element tree; MPDs are small.
#[derive(Debug, Default, Clone)]
struct Node {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<Node>,
    text: String,
}

impl Node {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }

    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }

    fn any(&self, name: &str) -> bool {
        self.name == name || self.children.iter().any(|c| c.any(name))
    }
}

fn tree(text: &str) -> Result<Node, Error> {
    let bad = |e: &dyn std::fmt::Display| Error::Unsupported(format!("bad MPD: {e}"));
    let mut reader = Reader::from_str(text);
    reader.config_mut().trim_text(true);
    let mut stack = vec![Node::default()];
    let node = |e: &quick_xml::events::BytesStart<'_>| Node {
        name: e.local_name().as_ref().to_owned(),
        attrs: e
            .attributes()
            .filter_map(Result::ok)
            .map(|a| {
                let value =
                    a.normalized_value(XmlVersion::default()).map_or_default(std::borrow::Cow::into_owned);
                (a.key.local_name().as_ref().to_owned(), value)
            })
            .collect(),
        ..Node::default()
    };
    loop {
        match reader.read_event().map_err(|e| bad(&e))? {
            Event::Start(e) => stack.push(node(&e)),
            Event::Empty(e) => {
                let n = node(&e);
                stack.last_mut().ok_or_else(|| bad(&"nesting"))?.children.push(n);
            }
            Event::End(_) => {
                let n = stack.pop().ok_or_else(|| bad(&"nesting"))?;
                stack.last_mut().ok_or_else(|| bad(&"nesting"))?.children.push(n);
            }
            Event::Text(t) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&t.xml_content(XmlVersion::default()));
                }
            }
            Event::CData(t) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&t.xml_content(XmlVersion::default()));
                }
            }
            Event::GeneralRef(r) => {
                if let Some(top) = stack.last_mut() {
                    let entity = r.xml_content(XmlVersion::default());
                    top.text
                        .push_str(quick_xml::escape::resolve_predefined_entity(&entity).unwrap_or_default());
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let root = stack.into_iter().next().unwrap_or_default();
    root.children
        .into_iter()
        .find(|c| c.name == "MPD")
        .ok_or_else(|| Error::Unsupported("not a DASH manifest".into()))
}

/// Segment addressing inherited down `MPD` → `Period` → `AdaptationSet` → `Representation`; inner
/// levels override attributes of outer ones.
#[derive(Debug, Default, Clone)]
struct Inherited {
    template: Vec<(String, String)>,
    timeline: Option<Node>,
    list: Option<Node>,
    base: Option<Node>,
}

impl Inherited {
    fn with(&self, level: &Node) -> Self {
        let mut next = self.clone();
        if let Some(t) = level.child("SegmentTemplate") {
            for (k, v) in &t.attrs {
                next.template.retain(|(n, _)| n != k);
                next.template.push((k.clone(), v.clone()));
            }
            if let Some(tl) = t.child("SegmentTimeline") {
                next.timeline = Some(tl.clone());
            }
        }
        if let Some(l) = level.child("SegmentList") {
            next.list = Some(l.clone());
        }
        if let Some(b) = level.child("SegmentBase") {
            next.base = Some(b.clone());
        }
        next
    }

    fn template(&self, name: &str) -> Option<&str> {
        self.template.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// When a period's segments play.
#[derive(Debug, Clone, Copy)]
struct Timing {
    /// Seconds into the presentation the period starts.
    start: f64,
    /// The period's length, if known.
    duration: Option<f64>,
    /// Live: seconds into the period it is now, and how far back segments stay available.
    live: Option<(f64, Option<f64>)>,
}

/// Parses `text` fetched from `base`, a live manifest as of now.
pub fn parse(text: &str, base: &Url) -> Result<Mpd, Error> {
    parse_at(text, base, SystemTime::now())
}

/// Parses `text` fetched from `base`; a live manifest lists the segments available at `now`.
pub fn parse_at(text: &str, base: &Url, now: SystemTime) -> Result<Mpd, Error> {
    let mpd = tree(text)?;
    if mpd.any("ContentProtection") {
        return Err(Error::Drm("DASH ContentProtection".into()));
    }
    let dynamic = mpd.attr("type") == Some("dynamic");
    let now = now.duration_since(SystemTime::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let available = mpd.attr("availabilityStartTime").and_then(datetime);
    let depth = mpd.attr("timeShiftBufferDepth").and_then(iso_duration);
    let total = mpd.attr("mediaPresentationDuration").and_then(iso_duration);
    let base = join_base(base, &mpd)?;
    let inherited = Inherited::default().with(&mpd);

    // Each period starts where it says, else where the one before ends (§5.3.2.1), and lasts
    // until the next one starts, else to the end of the presentation.
    let nodes: Vec<&Node> = mpd.all("Period").collect();
    let mut starts: Vec<Option<f64>> = Vec::new();
    for (i, p) in nodes.iter().enumerate() {
        let start = p.attr("start").and_then(iso_duration).or_else(|| {
            if i == 0 {
                return Some(0.0);
            }
            let before = nodes[i - 1].attr("duration").and_then(iso_duration);
            starts[i - 1].zip(before).map(|(s, d)| s + d)
        });
        starts.push(start);
    }
    let mut periods = Vec::new();
    for (i, node) in nodes.iter().enumerate() {
        if node.child("AdaptationSet").is_none() {
            continue;
        }
        let start = starts[i].unwrap_or(0.0);
        let duration = node
            .attr("duration")
            .and_then(iso_duration)
            .or_else(|| starts.get(i + 1).copied().flatten().map(|next| (next - start).max(0.0)))
            .or_else(|| total.map(|d| (d - start).max(0.0)));
        let live = if dynamic { available.map(|at| (now - at - start, depth)) } else { None };
        let timing = Timing { start, duration, live };
        let id = node.attr("id").or_else(|| node.attr("start")).unwrap_or_default().to_owned();
        let (video, audio) = period_media(node, &base, &inherited, timing)?;
        let started = live.is_none_or(|(into, _)| into >= 0.0);
        periods.push(Period { id, start, started, video, audio });
    }
    // Live, the current period is the last one that has started.
    let current = if dynamic {
        periods.iter().rposition(|p| p.started).or(periods.len().checked_sub(1))
    } else {
        (!periods.is_empty()).then_some(0)
    }
    .ok_or_else(|| Error::Unsupported("the manifest has no media".into()))?;
    let chosen = &periods[current];
    if chosen.video.is_empty() && chosen.audio.is_empty() {
        return Err(Error::Unsupported("the manifest has no audio or video".into()));
    }
    let utc = mpd
        .all("UTCTiming")
        .filter_map(|u| {
            let scheme = u.attr("schemeIdUri")?;
            let value = u.attr("value")?.trim();
            let kind = scheme.strip_prefix("urn:mpeg:dash:utc:")?.rsplit_once(':')?.0;
            match kind {
                "http-iso" | "http-xsdate" => {
                    // A value may list several URLs, separated by spaces.
                    let first = value.split_whitespace().next()?;
                    base.join(first).ok().map(UtcTiming::Http)
                }
                "direct" => Some(UtcTiming::Direct(value.to_owned())),
                _ => None,
            }
        })
        .collect();
    Ok(Mpd {
        video: chosen.video.clone(),
        audio: chosen.audio.clone(),
        dynamic,
        update: mpd
            .attr("minimumUpdatePeriod")
            .and_then(iso_duration)
            .and_then(|s| Duration::try_from_secs_f64(s).ok()),
        period: chosen.id.clone(),
        periods,
        utc,
        duration: total,
    })
}

/// A period's video and audio representations.
fn period_media(
    period: &Node,
    base: &Url,
    inherited: &Inherited,
    timing: Timing,
) -> Result<(Vec<Representation>, Vec<Representation>), Error> {
    let base = join_base(base, period)?;
    let inherited = inherited.with(period);
    let (mut video, mut audio) = (Vec::new(), Vec::new());
    for set in period.all("AdaptationSet") {
        let set_base = join_base(&base, set)?;
        let set_inherited = inherited.with(set);
        for rep in set.all("Representation") {
            let mime = rep.attr("mimeType").or_else(|| set.attr("mimeType")).unwrap_or_default().to_owned();
            let kind = set
                .attr("contentType")
                .filter(|k| !k.is_empty())
                .unwrap_or_else(|| mime.split('/').next().unwrap_or_default())
                .to_owned();
            let id = rep.attr("id").unwrap_or_default().to_owned();
            let bandwidth = rep.attr("bandwidth").and_then(|b| b.parse().ok()).unwrap_or(0);
            let num = |name: &str| rep.attr(name).or_else(|| set.attr(name)).and_then(|v| v.parse().ok());
            let resolution = num("width").zip(num("height"));
            let codecs = rep.attr("codecs").or_else(|| set.attr("codecs")).map(str::to_owned);
            let rep_base = join_base(&set_base, rep)?;
            let addressing = addressing(&set_inherited.with(rep), &rep_base, &id, bandwidth, timing)?;
            let r = Representation { id, bandwidth, resolution, mime, codecs, addressing };
            match kind.as_str() {
                "video" => video.push(r),
                "audio" => audio.push(r),
                _ => {}
            }
        }
    }
    Ok((video, audio))
}

/// Seconds the server's clock is ahead of this one, from the manifest's `UTCTiming`; 0 when it
/// has none that answers. `fetched` is when the manifest arrived (for `direct`).
pub(crate) async fn clock_offset(mpd: &Mpd, pool: &haul_http::HttpPool, fetched: SystemTime) -> f64 {
    let secs = |t: SystemTime| t.duration_since(SystemTime::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    for timing in &mpd.utc {
        let offset = match timing {
            UtcTiming::Direct(value) => datetime(value).map(|server| server - secs(fetched)),
            UtcTiming::Http(url) => {
                let asked = SystemTime::now();
                match crate::fetch::get(pool, url, None, 256).await {
                    Ok(body) => {
                        // The answer was true about halfway through the round trip.
                        let answered = SystemTime::now();
                        let mid = f64::midpoint(secs(asked), secs(answered));
                        datetime(String::from_utf8_lossy(&body).trim()).map(|server| server - mid)
                    }
                    Err(e) => {
                        tracing::debug!(error = %e, %url, "UTCTiming source didn't answer");
                        None
                    }
                }
            }
        };
        if let Some(offset) = offset.filter(|o| o.is_finite()) {
            if offset.abs() >= 1.0 {
                tracing::info!(offset, "correcting for the live stream server's clock");
            }
            return offset;
        }
    }
    0.0
}

/// `now` moved by `offset` seconds.
pub(crate) fn shifted(now: SystemTime, offset: f64) -> SystemTime {
    let by = Duration::try_from_secs_f64(offset.abs()).unwrap_or_default();
    if offset >= 0.0 { now + by } else { now.checked_sub(by).unwrap_or(now) }
}

fn join_base(base: &Url, level: &Node) -> Result<Url, Error> {
    match level.child("BaseURL").map(|b| b.text.trim()).filter(|t| !t.is_empty()) {
        Some(text) => base.join(text).map_err(|e| Error::Unsupported(format!("bad BaseURL {text}: {e}"))),
        None => Ok(base.clone()),
    }
}

/// A `SegmentTemplate`'s segments, with `media` as their URL pattern.
#[expect(clippy::cast_precision_loss, reason = "media time")]
fn template(
    inh: &Inherited,
    media: &str,
    base: &Url,
    id: &str,
    bandwidth: u64,
    timing: Timing,
) -> Result<Addressing, Error> {
    let join = |uri: &str| join_uri(base, uri);
    let fill = |pattern: &str, number: u64, time: u64| expand(pattern, id, bandwidth, number, time);
    let init = inh.template("initialization").map(|i| join(&fill(i, 0, 0))).transpose()?;
    let start: u64 = inh.template("startNumber").and_then(|n| n.parse().ok()).unwrap_or(1);
    let timescale: u64 = inh.template("timescale").and_then(|n| n.parse().ok()).unwrap_or(1).max(1);
    let offset: u64 = inh.template("presentationTimeOffset").and_then(|n| n.parse().ok()).unwrap_or(0);
    let secs = |ticks: u64| ticks as f64 / timescale as f64;
    let mut segments = Vec::new();
    let mut clock = false;
    if let Some(timeline) = &inh.timeline {
        let mut time = 0u64;
        let mut number = start;
        let entries: Vec<&Node> = timeline.all("S").collect();
        // Where a final open-ended repeat stops: now, live; else the end of the period.
        let end = match timing.live {
            Some((now, _)) => Some(seconds_to_ticks(now, timescale) + offset),
            None => timing.duration.map(|d| seconds_to_ticks(d, timescale) + offset),
        };
        for (i, s) in entries.iter().enumerate() {
            let d: u64 = s.attr("d").and_then(|d| d.parse().ok()).unwrap_or(0);
            if let Some(t) = s.attr("t").and_then(|t| t.parse().ok()) {
                time = t;
            }
            let r: i64 = s.attr("r").and_then(|r| r.parse().ok()).unwrap_or(0);
            let repeats = if r >= 0 {
                u64::try_from(r).unwrap_or(0)
            } else {
                // Repeat until the next entry's start, or the end.
                let until = entries
                    .get(i + 1)
                    .and_then(|n| n.attr("t"))
                    .and_then(|t| t.parse::<u64>().ok())
                    .or(end)
                    .unwrap_or(time + d);
                let n = until.saturating_sub(time) / d.max(1);
                // Live, only whole segments that have happened; else a final partial one too.
                let partial = timing.live.is_none() && !until.saturating_sub(time).is_multiple_of(d.max(1));
                (n + u64::from(partial)).saturating_sub(1)
            };
            for _ in 0..=repeats {
                segments.push(DashSegment {
                    url: join(&fill(media, number, time))?,
                    range: None,
                    key: time,
                    start: timing.start + secs(time.saturating_sub(offset)),
                    duration: secs(d),
                });
                time += d;
                number += 1;
            }
        }
    } else {
        let seg: u64 = inh
            .template("duration")
            .and_then(|d| d.parse().ok())
            .filter(|&d| d > 0)
            .ok_or_else(|| Error::Unsupported("SegmentTemplate without duration or timeline".into()))?;
        let length = secs(seg);
        let count = timing.duration.map(|d| seconds_to_ticks(d, timescale).div_ceil(seg).max(1));
        let numbers = match timing.live {
            Some((now, depth)) => {
                clock = true;
                // Segment k is available once it has ended.
                let done = floor_ticks(now / length);
                let done = count.map_or(done, |c| done.min(c));
                let back = depth.map_or(LIVE_WINDOW, |d| floor_ticks(d / length).max(1)).min(LIVE_WINDOW);
                done.saturating_sub(back)..done
            }
            None => 0..count.ok_or_else(|| Error::Unsupported("the manifest has no duration".into()))?,
        };
        for k in numbers {
            segments.push(DashSegment {
                url: join(&fill(media, start + k, k * seg + offset))?,
                range: None,
                key: start + k,
                start: timing.start + k as f64 * length,
                duration: length,
            });
        }
    }
    Ok(Addressing::Segments { init: init.map(|u| (u, None)), segments, clock })
}

fn join_uri(base: &Url, uri: &str) -> Result<Url, Error> {
    base.join(uri).map_err(|e| Error::Unsupported(format!("bad URI {uri}: {e}")))
}

#[expect(clippy::cast_precision_loss, reason = "media time")]
fn addressing(
    inh: &Inherited,
    base: &Url,
    id: &str,
    bandwidth: u64,
    timing: Timing,
) -> Result<Addressing, Error> {
    let join = |uri: &str| join_uri(base, uri);
    if let Some(media) = inh.template("media") {
        return template(inh, media, base, id, bandwidth, timing);
    }
    if let Some(list) = &inh.list {
        let init = list
            .child("Initialization")
            .map(|i| {
                let url = i.attr("sourceURL").map_or_else(|| Ok(base.clone()), join)?;
                Ok::<_, Error>((url, i.attr("range").and_then(range)))
            })
            .transpose()?;
        let start: u64 = list.attr("startNumber").and_then(|n| n.parse().ok()).unwrap_or(1);
        let timescale: u64 = list.attr("timescale").and_then(|n| n.parse().ok()).unwrap_or(1).max(1);
        let length = list
            .attr("duration")
            .and_then(|d| d.parse::<u64>().ok())
            .map_or(0.0, |d| d as f64 / timescale as f64);
        let segments = list
            .all("SegmentURL")
            .zip(0u64..)
            .map(|(s, k)| {
                let url = s.attr("media").map_or_else(|| Ok(base.clone()), join)?;
                Ok(DashSegment {
                    url,
                    range: s.attr("mediaRange").and_then(range),
                    key: start + k,
                    start: timing.start + k as f64 * length,
                    duration: length,
                })
            })
            .collect::<Result<_, Error>>()?;
        return Ok(Addressing::Segments { init, segments, clock: false });
    }
    if let Some(b) = &inh.base
        && let Some(index) = b.attr("indexRange").and_then(range)
    {
        let init = b.child("Initialization").and_then(|i| i.attr("range")).and_then(range);
        return Ok(Addressing::Indexed { url: base.clone(), init, index });
    }
    Ok(Addressing::Whole(base.clone()))
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "media time"
)]
fn seconds_to_ticks(secs: f64, timescale: u64) -> u64 {
    (secs * timescale as f64).round().max(0.0) as u64
}

#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a segment count")]
fn floor_ticks(x: f64) -> u64 {
    x.floor().max(0.0) as u64
}

/// An `xs:dateTime` (`2026-11-12T10:00:00.5Z`, or with an offset) in seconds since 1970.
#[expect(clippy::cast_precision_loss, reason = "seconds since 1970")]
fn datetime(text: &str) -> Option<f64> {
    let (date, time) = text.trim().split_once('T')?;
    let mut ymd = date.splitn(3, '-');
    let (year, month, day): (i64, i64, i64) =
        (ymd.next()?.parse().ok()?, ymd.next()?.parse().ok()?, ymd.next()?.parse().ok()?);
    let (clock, offset) = if let Some(c) = time.strip_suffix(['Z', 'z']) {
        (c, 0.0)
    } else if let Some(i) = time.rfind(['+', '-']) {
        let (hours, minutes) = time[i + 1..].split_once(':')?;
        let secs = hours.parse::<f64>().ok()? * 3600.0 + minutes.parse::<f64>().ok()? * 60.0;
        (&time[..i], if time[i..].starts_with('-') { -secs } else { secs })
    } else {
        (time, 0.0)
    };
    let mut hms = clock.splitn(3, ':');
    let (hour, minute, second): (f64, f64, f64) =
        (hms.next()?.parse().ok()?, hms.next()?.parse().ok()?, hms.next().unwrap_or("0").parse().ok()?);
    // Days from the civil date (Howard Hinnant's algorithm).
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some(days as f64 * 86_400.0 + hour * 3600.0 + minute * 60.0 + second - offset)
}

/// Fills `$RepresentationID$`, `$Number$`, `$Time$`, `$Bandwidth$` (with optional `%0Nd`) and `$$`.
fn expand(pattern: &str, id: &str, bandwidth: u64, number: u64, time: u64) -> String {
    let mut out = String::new();
    let mut parts = pattern.split('$');
    if let Some(first) = parts.next() {
        out.push_str(first);
    }
    let rest: Vec<&str> = parts.collect();
    let mut i = 0;
    while i < rest.len() {
        let ident = rest[i];
        let after = rest.get(i + 1).copied();
        let (name, width) = ident
            .split_once("%0")
            .map_or((ident, None), |(n, f)| (n, f.trim_end_matches(['d', 'x', 'X']).parse::<usize>().ok()));
        let value = match name {
            "" => Some("$".to_owned()),
            "RepresentationID" => Some(id.to_owned()),
            "Number" => Some(number.to_string()),
            "Time" => Some(time.to_string()),
            "Bandwidth" => Some(bandwidth.to_string()),
            _ => None,
        };
        if let (Some(v), Some(after)) = (value, after) {
            let w = width.unwrap_or(0);
            let _ = write!(out, "{v:0>w$}");
            out.push_str(after);
            i += 2;
        } else {
            out.push('$');
            out.push_str(ident);
            i += 1;
        }
    }
    out
}

/// `a-b` (inclusive) to a byte range.
fn range(text: &str) -> Option<ByteRange> {
    let (a, b) = text.split_once('-')?;
    let (a, b): (u64, u64) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    ByteRange::new(a, b.checked_add(1)?)
}

/// `PT1H2M3.5S` (also with days) in seconds.
fn iso_duration(text: &str) -> Option<f64> {
    let rest = text.trim().strip_prefix('P')?;
    let (days, time) = rest.split_once('T').unwrap_or((rest, ""));
    let mut secs = 0.0;
    if let Some(d) = days.strip_suffix('D') {
        secs += d.parse::<f64>().ok()? * 86_400.0;
    }
    let mut number = String::new();
    for c in time.chars() {
        match c {
            'H' | 'M' | 'S' => {
                let v: f64 = number.parse().ok()?;
                secs += v * match c {
                    'H' => 3600.0,
                    'M' => 60.0,
                    _ => 1.0,
                };
                number.clear();
            }
            _ => number.push(c),
        }
    }
    Some(secs)
}

/// The subsegments a `sidx` box lists, as byte ranges of the file with their durations in
/// seconds. `index` holds the bytes fetched from `at`.
pub fn sidx(index: &[u8], at: u64) -> Result<Vec<(ByteRange, f64)>, Error> {
    let bad = || Error::Unsupported("bad sidx box".into());
    let mut pos = 0usize;
    loop {
        let header = index.get(pos..pos + 8).ok_or_else(bad)?;
        let size = u32::from_be_bytes(header[..4].try_into().map_err(|_| bad())?) as usize;
        if &header[4..8] != b"sidx" {
            if size < 8 {
                return Err(bad());
            }
            pos += size;
            continue;
        }
        let body = index.get(pos + 8..pos + size).ok_or_else(bad)?;
        let read = |at: usize, n: usize| -> Result<u64, Error> {
            let bytes = body.get(at..at + n).ok_or_else(bad)?;
            Ok(bytes.iter().fold(0u64, |acc, &b| acc << 8 | u64::from(b)))
        };
        let version = body.first().copied().ok_or_else(bad)?;
        let timescale = read(8, 4)?.max(1);
        // version/flags, reference_ID, timescale; then earliest time and first offset.
        let (first_offset, mut p) = if version == 0 { (read(16, 4)?, 20) } else { (read(20, 8)?, 28) };
        let count = read(p + 2, 2)?;
        p += 4;
        let mut start = at + (pos + size) as u64 + first_offset;
        let mut out = Vec::new();
        for _ in 0..count {
            let reference = read(p, 4)?;
            if reference >> 31 == 1 {
                return Err(Error::Unsupported("hierarchical sidx isn't supported".into()));
            }
            let len = reference & 0x7fff_ffff;
            #[expect(clippy::cast_precision_loss, reason = "media time")]
            let duration = read(p + 4, 4)? as f64 / timescale as f64;
            out.push((ByteRange::new(start, start + len).ok_or_else(bad)?, duration));
            start += len;
            p += 12;
        }
        return Ok(out);
    }
}

/// HLS-shaped segments (the download code's), numbered from 0.
fn to_media(init: Option<(Url, Option<ByteRange>)>, segments: Vec<(Url, Option<ByteRange>, f64)>) -> Media {
    Media {
        init,
        segments: segments
            .into_iter()
            .zip(0u64..)
            .map(|((uri, range, duration), sequence)| Segment {
                uri,
                range,
                key: Key::None,
                sequence,
                duration,
            })
            .collect(),
        live: false,
        target_duration: 0.0,
    }
}

/// The representation as a list of segments, reading its index if it has one.
pub(crate) async fn media(rep: &Representation, pool: &haul_http::HttpPool) -> Result<Media, Error> {
    Ok(match &rep.addressing {
        Addressing::Segments { init, segments, .. } => {
            to_media(init.clone(), segments.iter().map(|s| (s.url.clone(), s.range, s.duration)).collect())
        }
        Addressing::Whole(url) => to_media(None, vec![(url.clone(), None, 0.0)]),
        Addressing::Indexed { url, init, index } => {
            let bytes = crate::fetch::get(pool, url, Some(*index), crate::MANIFEST_LIMIT).await?;
            let ranges = sidx(&bytes, index.start())?;
            let init = ByteRange::new(init.map_or(0, ByteRange::start), index.end());
            to_media(
                init.map(|r| (url.clone(), Some(r))),
                ranges.into_iter().map(|(r, d)| (url.clone(), Some(r), d)).collect(),
            )
        }
    })
}

/// A live representation's initialisation section and the segments available now, keyed for
/// telling new ones from those already recorded.
pub(crate) fn live_media(rep: &Representation) -> Result<(Init, &[DashSegment]), Error> {
    match &rep.addressing {
        Addressing::Segments { init, segments, .. } => Ok((init.clone(), segments)),
        _ => Err(Error::Unsupported("live DASH needs SegmentTemplate or SegmentList".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://cdn.example.com/v/manifest.mpd").unwrap()
    }

    fn names(segments: &[DashSegment]) -> Vec<&str> {
        segments.iter().map(|s| s.url.path().rsplit('/').next().unwrap()).collect()
    }

    #[test]
    fn templates_lists_and_bases() {
        let text = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT9.5S">
  <BaseURL>media/</BaseURL>
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="4000" startNumber="1"
        initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/seg-$Number%03d$.m4s"/>
      <Representation id="v1" bandwidth="500000" width="640" height="360"/>
      <Representation id="v2" bandwidth="1500000" width="1280" height="720"/>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4">
      <Representation id="a1" bandwidth="128000">
        <SegmentTemplate timescale="48000" initialization="a/init.mp4" media="a/$Time$.m4s">
          <SegmentTimeline><S t="0" d="96000" r="1"/><S d="48000"/></SegmentTimeline>
        </SegmentTemplate>
      </Representation>
      <Representation id="a2" bandwidth="64000">
        <BaseURL>low.mp4</BaseURL>
        <SegmentList timescale="10" duration="20"><Initialization range="0-99"/><SegmentURL mediaRange="100-199"/><SegmentURL mediaRange="200-299"/></SegmentList>
      </Representation>
      <Representation id="a3" bandwidth="32000">
        <BaseURL>tiny.mp4</BaseURL>
        <SegmentBase indexRange="800-899"><Initialization range="0-799"/></SegmentBase>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let mpd = parse(text, &base()).unwrap();
        assert!(!mpd.dynamic && mpd.complete());
        let v = mpd.pick_video(None).unwrap();
        assert_eq!((v.id.as_str(), v.resolution), ("v2", Some((1280, 720))));
        let Addressing::Segments { init, segments, .. } = &v.addressing else { panic!() };
        assert_eq!(init.as_ref().unwrap().0.as_str(), "https://cdn.example.com/v/media/v2/init.mp4");
        assert_eq!(names(segments), ["seg-001.m4s", "seg-002.m4s", "seg-003.m4s"]);
        assert_eq!((segments[1].start, segments[1].duration, segments[1].key), (4.0, 4.0, 2));
        assert_eq!(mpd.pick_video(Some(500_000)).unwrap().id, "v1");

        let a = mpd.pick_audio().unwrap();
        let Addressing::Segments { segments, .. } = &a.addressing else { panic!() };
        assert_eq!(names(segments), ["0.m4s", "96000.m4s", "192000.m4s"]);
        assert_eq!((segments[2].start, segments[2].duration, segments[2].key), (4.0, 1.0, 192_000));
        let Addressing::Segments { init, segments, .. } = &mpd.audio[1].addressing else { panic!() };
        assert_eq!(init.as_ref().unwrap().1, ByteRange::new(0, 100));
        assert_eq!(segments[1].url.as_str(), "https://cdn.example.com/v/media/low.mp4");
        assert_eq!((segments[1].range, segments[1].duration), (ByteRange::new(200, 300), 2.0));
        assert_eq!(
            mpd.audio[2].addressing,
            Addressing::Indexed {
                url: Url::parse("https://cdn.example.com/v/media/tiny.mp4").unwrap(),
                init: ByteRange::new(0, 800),
                index: ByteRange::new(800, 900).unwrap(),
            }
        );
    }

    #[test]
    fn live_templates_follow_the_clock_or_the_timeline() {
        let text = r#"<MPD type="dynamic" availabilityStartTime="2026-11-12T10:00:00Z" minimumUpdatePeriod="PT2S" timeShiftBufferDepth="PT10S">
  <Period id="p0" start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="5" media="v-$Number$.m4s" initialization="v-init.mp4"/>
      <Representation id="v" bandwidth="1"/>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4">
      <SegmentTemplate timescale="10" media="a-$Time$.m4s" presentationTimeOffset="100">
        <SegmentTimeline><S t="100" d="20" r="-1"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="a" bandwidth="1"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let at = |secs: f64| {
            SystemTime::UNIX_EPOCH + Duration::from_secs_f64(datetime("2026-11-12T10:00:00Z").unwrap() + secs)
        };
        let mpd = parse_at(text, &base(), at(101.0)).unwrap();
        assert!(mpd.dynamic && !mpd.complete());
        assert_eq!((mpd.update, mpd.period.as_str()), (Some(Duration::from_secs(2)), "p0"));
        let (init, segments) = live_media(&mpd.video[0]).unwrap();
        assert!(init.unwrap().0.as_str().ends_with("/v-init.mp4"));
        // 50 whole segments by 101 s; the last 5 (10 s) of them are still available.
        assert_eq!(names(segments), ["v-50.m4s", "v-51.m4s", "v-52.m4s", "v-53.m4s", "v-54.m4s"]);
        assert_eq!((segments[4].key, segments[4].start), (54, 98.0));
        // The timeline repeats until now (in tenths, after the offset): whole segments only.
        let (_, segments) = live_media(&mpd.audio[0]).unwrap();
        assert_eq!((segments[0].key, segments[0].start), (100, 0.0));
        assert_eq!(segments.last().unwrap().url.path(), "/v/a-1080.m4s");
        assert_eq!((segments.last().unwrap().start, segments.len()), (98.0, 50));

        let ended = text.replace("dynamic", "static").replace("r=\"-1\"", "r=\"2\"");
        let ended = ended.replace("<MPD ", "<MPD mediaPresentationDuration=\"PT6S\" ");
        assert!(parse_at(&ended, &base(), at(0.0)).unwrap().complete());
    }

    #[test]
    fn live_periods_and_utc_timing() {
        // The first period has no start (it's 0) and a duration; the second starts after it;
        // the third is announced but hasn't started.
        let text = r#"<MPD type="dynamic" availabilityStartTime="2026-11-12T10:00:00Z" minimumUpdatePeriod="PT2S">
  <UTCTiming schemeIdUri="urn:mpeg:dash:utc:ntp:2014" value="ntp.example.com"/>
  <UTCTiming schemeIdUri="urn:mpeg:dash:utc:http-xsdate:2014" value="/time https://other.example.com/t"/>
  <UTCTiming schemeIdUri="urn:mpeg:dash:utc:direct:2014" value="2026-11-12T10:01:00Z"/>
  <Period id="show" duration="PT60S">
    <AdaptationSet contentType="video" mimeType="video/mp4" codecs="avc1.4d401f">
      <SegmentTemplate timescale="1" duration="2" media="show-$Number$.m4s" initialization="show-init.mp4"/>
      <Representation id="v" bandwidth="1"/>
    </AdaptationSet>
  </Period>
  <Period id="ad">
    <AdaptationSet contentType="video" mimeType="video/mp4" codecs="avc1.64001f">
      <SegmentTemplate timescale="1" duration="2" media="ad-$Number$.m4s" initialization="ad-init.mp4"/>
      <Representation id="v" bandwidth="1"/>
    </AdaptationSet>
  </Period>
  <Period id="later" start="PT3600S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="2" media="l-$Number$.m4s"/>
      <Representation id="v" bandwidth="1"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let at = |secs: f64| {
            SystemTime::UNIX_EPOCH + Duration::from_secs_f64(datetime("2026-11-12T10:00:00Z").unwrap() + secs)
        };
        let mpd = parse_at(text, &base(), at(70.0)).unwrap();
        let ids: Vec<_> = mpd.periods.iter().map(|p| (p.id.as_str(), p.start, p.started)).collect();
        assert_eq!(ids, [("show", 0.0, true), ("ad", 60.0, true), ("later", 3600.0, false)]);
        // The one playing now is the last that has started.
        assert_eq!(mpd.period, "ad");
        assert_eq!(mpd.video[0].codecs.as_deref(), Some("avc1.64001f"));
        let (_, segments) = live_media(&mpd.periods[1].video[0]).unwrap();
        assert_eq!(names(segments), ["ad-1.m4s", "ad-2.m4s", "ad-3.m4s", "ad-4.m4s", "ad-5.m4s"]);
        assert_eq!(segments[0].start, 60.0);
        // The first period lists all 30 of its segments, and no more: it has ended.
        let (_, segments) = live_media(&mpd.periods[0].video[0]).unwrap();
        assert_eq!((segments.len(), names(segments)[29]), (30, "show-30.m4s"));
        assert_eq!(live_media(&mpd.periods[2].video[0]).unwrap().1, &[] as &[DashSegment]);
        // Schemes Haul can't use are left out; the first of several URLs is taken.
        assert_eq!(
            mpd.utc,
            [
                UtcTiming::Http(Url::parse("https://cdn.example.com/time").unwrap()),
                UtcTiming::Direct("2026-11-12T10:01:00Z".into())
            ]
        );
    }

    #[tokio::test]
    async fn a_direct_utc_timing_gives_the_offset() {
        let text = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z">
  <UTCTiming schemeIdUri="urn:mpeg:dash:utc:direct:2014" value="2026-11-12T10:01:00Z"/>
  <Period id="p"><AdaptationSet contentType="video"><SegmentTemplate duration="2" media="$Number$.m4s"/><Representation id="v"/></AdaptationSet></Period>
</MPD>"#;
        let mpd = parse(text, &base()).unwrap();
        let pool = haul_http::HttpPool::new(haul_http::HttpConfig::default());
        let fetched =
            SystemTime::UNIX_EPOCH + Duration::from_secs_f64(datetime("2026-11-12T10:00:00Z").unwrap());
        let offset = clock_offset(&mpd, &pool, fetched).await;
        assert!((offset - 60.0).abs() < 1e-6, "{offset}");
        assert_eq!(shifted(fetched, -60.0), fetched - Duration::from_secs(60));
    }

    #[test]
    fn refuses_drm() {
        let drm = r#"<MPD><Period><AdaptationSet><ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"/><Representation id="1"/></AdaptationSet></Period></MPD>"#;
        assert!(matches!(parse(drm, &base()), Err(Error::Drm(_))));
    }

    #[test]
    fn helpers() {
        assert_eq!(expand("$RepresentationID$-$Number%05d$-$$-$Time$.m4s", "v", 9, 42, 7), "v-00042-$-7.m4s");
        assert_eq!(iso_duration("PT1H2M3.5S"), Some(3723.5));
        assert_eq!(iso_duration("P1DT1S"), Some(86_401.0));
        assert_eq!(datetime("1970-01-02T00:00:01Z"), Some(86_401.0));
        assert_eq!(datetime("2000-03-01T01:30:00+01:30"), Some(951_868_800.0));
        // A version-0 sidx with two references, after a 20-byte box of something else.
        let mut index = vec![0, 0, 0, 20];
        index.extend_from_slice(b"free");
        index.extend_from_slice(&[0; 12]);
        let mut sidx_box = Vec::new();
        sidx_box.extend_from_slice(&[0, 0, 0, 0]); // version, flags
        sidx_box.extend_from_slice(&1u32.to_be_bytes()); // reference_ID
        sidx_box.extend_from_slice(&1000u32.to_be_bytes()); // timescale
        sidx_box.extend_from_slice(&0u32.to_be_bytes()); // earliest time
        sidx_box.extend_from_slice(&10u32.to_be_bytes()); // first offset
        sidx_box.extend_from_slice(&[0, 0, 0, 2]); // reserved, count
        for len in [500u32, 700] {
            sidx_box.extend_from_slice(&len.to_be_bytes());
            sidx_box.extend_from_slice(&1500u32.to_be_bytes()); // duration
            sidx_box.extend_from_slice(&[0; 4]);
        }
        let size = u32::try_from(sidx_box.len() + 8).unwrap();
        index.extend_from_slice(&size.to_be_bytes());
        index.extend_from_slice(b"sidx");
        index.extend_from_slice(&sidx_box);
        let end = 1000 + index.len() as u64;
        assert_eq!(
            sidx(&index, 1000).unwrap(),
            [
                (ByteRange::new(end + 10, end + 510).unwrap(), 1.5),
                (ByteRange::new(end + 510, end + 1210).unwrap(), 1.5)
            ]
        );
    }
}
