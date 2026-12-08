//! Draws the tray icon on a small RGBA canvas: Haul's hook while nothing is saving, and
//! anti-aliased lanes and digits while something is.

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

use super::{
    settings::IconStyle,
    view::{IDLE, TORRENT},
};

/// Design grid; rendered at `SCALE` for high-DPI trays.
const GRID: f32 = 32.0;
const SCALE: u32 = 2;

/// Mirrors `Theme.lanes`, `Theme.torrent` and `Theme.idle-lane` in the markup, for dark panels and
/// light ones.
struct Inks {
    lanes: [Rgb; 8],
    torrent: Rgb,
    idle: Rgb,
    /// Monochrome glyphs and the empty track.
    plain: Rgb,
}

const ON_DARK: Inks = Inks {
    lanes: [
        [0x3D, 0xD6, 0xF5],
        [0xFF, 0xB5, 0x47],
        [0xA7, 0x8B, 0xFA],
        [0x4A, 0xDE, 0x80],
        [0xF4, 0x72, 0xB6],
        [0x60, 0xA5, 0xFA],
        [0xFB, 0x92, 0x3C],
        [0x2D, 0xD4, 0xBF],
    ],
    torrent: [0xF4, 0x72, 0xB6],
    idle: [0x4A, 0x55, 0x68],
    plain: [0xFF; 3],
};

const ON_LIGHT: Inks = Inks {
    lanes: [
        [0x0A, 0x7C, 0x96],
        [0xB4, 0x53, 0x09],
        [0x7C, 0x3A, 0xED],
        [0x15, 0x80, 0x3D],
        [0xBE, 0x18, 0x5D],
        [0x25, 0x63, 0xEB],
        [0xC2, 0x41, 0x0C],
        [0x0F, 0x76, 0x6E],
    ],
    torrent: [0xBE, 0x18, 0x5D],
    idle: [0xA7, 0xB0, 0xBF],
    plain: [0x1A, 0x21, 0x30],
};

type Rgb = [u8; 3];
/// A point on the design grid.
type Pt = (f32, f32);

/// Everything that changes the pixels; the icon is redrawn only when this does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IconSpec {
    pub style: IconStyle,
    pub colour: bool,
    /// Up to three lanes: filled 0–255, and the markup's lane index.
    pub bars: Vec<(u8, i32)>,
    /// Digits to draw ("61", "0.4"), when the speed belongs in the icon.
    pub digits: Option<String>,
    pub paused: bool,
    /// The panel is light, so the icon draws dark.
    pub light: bool,
}

impl IconSpec {
    pub(super) fn placeholder() -> Self {
        Self {
            style: IconStyle::IconOnly,
            colour: false,
            bars: Vec::new(),
            digits: None,
            paused: false,
            light: false,
        }
    }

    pub(super) fn render(&self) -> Image {
        let mut c = Canvas::new();
        let lanes = matches!(self.style, IconStyle::Lanes | IconStyle::LanesAndSpeed);
        let speed = matches!(self.style, IconStyle::Speed | IconStyle::LanesAndSpeed);
        let digits = self.digits.as_deref().filter(|_| speed && !self.paused);
        match (lanes, digits) {
            (true, Some(d)) => {
                self.lanes(&mut c, [4.0, 9.0, 14.0], 1.75);
                digits_in(&mut c, d, 18.5, 11.5, self.ink());
            }
            (true, None) if !self.bars.is_empty() => self.lanes(&mut c, [9.0, 16.0, 23.0], 2.5),
            (false, Some(d)) => digits_in(&mut c, d, 6.0, 20.0, self.ink()),
            (_, None) if speed && self.paused => pause(&mut c, self.ink()),
            // Nothing to show progress for: the icon is Haul's own mark.
            (_, None) => c.fill(&hook(), self.ink()),
        }
        c.into_image()
    }

    fn inks(&self) -> &'static Inks {
        if self.light { &ON_LIGHT } else { &ON_DARK }
    }

    fn ink(&self) -> Rgb {
        let inks = self.inks();
        if self.colour { inks.lanes[0] } else { inks.plain }
    }

    fn lanes(&self, c: &mut Canvas, ys: [f32; 3], r: f32) {
        let (x0, x1) = (3.0, 29.0);
        let inks = self.inks();
        for (i, y) in ys.into_iter().enumerate() {
            c.capsule((x0, y), (x1, y), r, inks.plain, 0.28);
            let Some(&(filled, lane)) = self.bars.get(i) else { continue };
            if filled == 0 {
                continue;
            }
            let end = x0 + (x1 - x0) * f32::from(filled) / 255.0;
            let rgb = match (self.colour, lane) {
                (_, IDLE) => inks.idle,
                (false, _) => inks.plain,
                (true, TORRENT) => inks.torrent,
                (true, l) => inks.lanes[usize::try_from(l).unwrap_or_default() % inks.lanes.len()],
            };
            c.capsule((x0, y), (end, y), r, rgb, 1.0);
        }
    }
}

/// Seven-segment digits (plus '.') centred in a band `top..top + band`.
fn digits_in(canvas: &mut Canvas, text: &str, top: f32, band: f32, rgb: Rgb) {
    let advance = |ch: char, glyph: f32| if ch == '.' { glyph * 0.45 } else { glyph * 1.35 };
    let width =
        |height: f32| text.chars().map(|ch| advance(ch, height * 0.55)).sum::<f32>() - height * 0.55 * 0.35;
    let height = if width(band) > GRID - 2.0 { band * (GRID - 2.0) / width(band) } else { band };
    let glyph = Glyph {
        top: top + (band - height) / 2.0,
        width: height * 0.55,
        height,
        stroke: (height * 0.09).max(0.9),
        rgb,
    };
    let mut left = (GRID - width(height)) / 2.0;
    for ch in text.chars() {
        glyph.draw(canvas, ch, left);
        left += advance(ch, glyph.width);
    }
}

struct Glyph {
    top: f32,
    width: f32,
    height: f32,
    stroke: f32,
    rgb: Rgb,
}

impl Glyph {
    fn draw(&self, canvas: &mut Canvas, ch: char, left: f32) {
        // Segments a–g, standard order.
        const ON: [u8; 10] = [0x3F, 0x06, 0x5B, 0x4F, 0x66, 0x6D, 0x7D, 0x07, 0x7F, 0x6F];
        let (right, top) = (left + self.width, self.top);
        let (mid, bottom) = (top + self.height / 2.0, top + self.height);
        let mut line = |from: Pt, to: Pt| canvas.capsule(from, to, self.stroke, self.rgb, 1.0);
        match ch {
            '.' => line((left + self.width * 0.1, bottom), (left + self.width * 0.1, bottom)),
            '1' => line((left + self.width / 2.0, top), (left + self.width / 2.0, bottom)),
            _ => {
                let Some(on) = ch.to_digit(10).and_then(|d| ON.get(usize::try_from(d).ok()?)) else { return };
                let segments = [
                    ((left, top), (right, top)),
                    ((right, top), (right, mid)),
                    ((right, mid), (right, bottom)),
                    ((left, bottom), (right, bottom)),
                    ((left, mid), (left, bottom)),
                    ((left, top), (left, mid)),
                    ((left, mid), (right, mid)),
                ];
                for (bit, (from, to)) in segments.into_iter().enumerate() {
                    if on & (1 << bit) != 0 {
                        line(from, to);
                    }
                }
            }
        }
    }
}

fn pause(c: &mut Canvas, rgb: Rgb) {
    c.capsule((12.0, 9.0), (12.0, 23.0), 2.2, rgb, 1.0);
    c.capsule((20.0, 9.0), (20.0, 23.0), 2.2, rgb, 1.0);
}

/// One step along an outline, in the mark's own 16-unit box.
enum Seg {
    Line(Pt),
    /// Control point, end.
    Quad(Pt, Pt),
    /// Two control points, end.
    Cubic(Pt, Pt, Pt),
}

use Seg::{Cubic, Line, Quad};

/// Haul's one-colour mark, the Hoist hook: two cables, the pulley block with its square opening,
/// and the hook under it. Each outline is its starting point and the steps back round to it; the
/// app icon (`packaging/linux/com.amazynk.Haul.svg`) is the same shape in colour.
const HOOK: [(Pt, &[Seg]); 2] = [
    (
        (4.75, 1.0),
        &[
            Line((6.15, 1.0)),
            Line((6.15, 3.62)),
            Cubic((6.7, 3.34), (7.32, 3.2), (8.0, 3.2)),
            Cubic((8.68, 3.2), (9.3, 3.34), (9.85, 3.62)),
            Line((9.85, 0.55)),
            Line((11.25, 0.55)),
            Line((11.25, 5.04)),
            Cubic((11.51, 5.48), (11.65, 6.02), (11.65, 6.6)),
            Cubic((11.65, 8.1), (10.5, 9.15), (9.1, 10.2)),
            Line((9.1, 10.5)),
            Quad((9.1, 11.1), (8.35, 11.5)),
            Quad((7.15, 12.05), (7.15, 12.9)),
            Quad((7.15, 14.0), (8.35, 14.0)),
            Cubic((9.5, 14.0), (10.1, 13.0), (10.8, 11.5)),
            Quad((11.05, 11.0), (11.2, 11.65)),
            Cubic((11.65, 13.85), (10.4, 15.6), (8.2, 15.6)),
            Cubic((6.25, 15.6), (4.9, 14.35), (4.9, 12.65)),
            Quad((4.9, 11.0), (6.85, 9.85)),
            Cubic((5.45, 8.85), (4.35, 7.9), (4.35, 6.6)),
            Cubic((4.35, 6.02), (4.49, 5.48), (4.75, 5.04)),
        ],
    ),
    (
        (7.2, 4.8),
        &[
            Line((8.8, 4.8)),
            Quad((9.6, 4.8), (9.6, 5.6)),
            Line((9.6, 7.2)),
            Quad((9.6, 8.0), (8.8, 8.0)),
            Line((7.2, 8.0)),
            Quad((6.4, 8.0), (6.4, 7.2)),
            Line((6.4, 5.6)),
            Quad((6.4, 4.8), (7.2, 4.8)),
        ],
    ),
];

/// Where a point of the mark lands on the design grid: the mark leans 12° about its centre, as in
/// the app icon, and leaves the margin other menu bar icons do.
fn on_grid((x, y): Pt) -> Pt {
    const SIZE: f32 = 1.9;
    let (sin, cos) = 12_f32.to_radians().sin_cos();
    let (dx, dy) = (x - 8.0, y - 8.0);
    (GRID / 2.0 + (dx * cos - dy * sin) * SIZE, GRID / 2.0 + (dx * sin + dy * cos) * SIZE)
}

/// The mark's outlines as polygons on the design grid.
fn hook() -> Vec<Vec<Pt>> {
    const STEPS: u8 = 8;
    let mix = |a: Pt, b: Pt, t: f32| (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
    HOOK.iter()
        .map(|&(start, segs)| {
            let mut points = vec![start];
            let mut at = start;
            for seg in segs {
                let (c1, c2, to) = match *seg {
                    Line(to) => {
                        points.push(to);
                        at = to;
                        continue;
                    }
                    // The same curve as a cubic.
                    Quad(c, to) => (mix(at, c, 2.0 / 3.0), mix(to, c, 2.0 / 3.0), to),
                    Cubic(c1, c2, to) => (c1, c2, to),
                };
                for step in 1..=STEPS {
                    let t = f32::from(step) / f32::from(STEPS);
                    let (a, b, c) = (mix(at, c1, t), mix(c1, c2, t), mix(c2, to, t));
                    points.push(mix(mix(a, b, t), mix(b, c, t), t));
                }
                at = to;
            }
            points.into_iter().map(on_grid).collect()
        })
        .collect()
}

struct Canvas {
    /// Straight-alpha RGBA in 0–1.
    px: Vec<[f32; 4]>,
}

impl Canvas {
    const SIDE: u32 = 32 * SCALE;

    fn new() -> Self {
        Self { px: vec![[0.0; 4]; (Self::SIDE * Self::SIDE) as usize] }
    }

    /// A stroke with round ends, in grid units.
    #[expect(clippy::cast_precision_loss, reason = "pixel coordinates are tiny")]
    fn capsule(&mut self, from: Pt, to: Pt, radius: f32, rgb: Rgb, alpha: f32) {
        let k = SCALE as f32;
        let (ax, ay, radius) = (from.0 * k, from.1 * k, radius * k);
        let (dx, dy) = (to.0 * k - ax, to.1 * k - ay);
        let len2 = (dx * dx + dy * dy).max(f32::EPSILON);
        let colour = rgb.map(|v| f32::from(v) / 255.0);
        for row in 0..Self::SIDE {
            for col in 0..Self::SIDE {
                let (px, py) = (col as f32 + 0.5, row as f32 + 0.5);
                let along = (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0);
                let dist = (px - ax - along * dx).hypot(py - ay - along * dy) - radius;
                let cover = (0.5 - dist).clamp(0.0, 1.0) * alpha;
                if cover > 0.0 {
                    over(&mut self.px[(row * Self::SIDE + col) as usize], colour, cover);
                }
            }
        }
    }

    /// Fills closed outlines, in grid units, by the even-odd rule: an outline inside another
    /// cuts a hole in it.
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "pixel coordinates are tiny and clamped to the canvas"
    )]
    fn fill(&mut self, outlines: &[Vec<Pt>], rgb: Rgb) {
        /// Sample rows and columns per pixel.
        const SUB: u32 = 4;
        let k = (SCALE * SUB) as f32;
        let side = Self::SIDE * SUB;
        let mut cover = vec![0_u8; self.px.len()];
        let mut crossings = Vec::new();
        for row in 0..side {
            let y = row as f32 + 0.5;
            crossings.clear();
            for outline in outlines {
                for (a, b) in outline.iter().zip(outline.iter().cycle().skip(1)) {
                    let (ay, by) = (a.1 * k, b.1 * k);
                    if (ay <= y) != (by <= y) {
                        crossings.push((a.0 + (y - ay) / (by - ay) * (b.0 - a.0)) * k);
                    }
                }
            }
            crossings.sort_by(f32::total_cmp);
            // Inside between each pair of crossings; a sample counts where its centre is.
            let column = |x: f32| ((x - 0.5).ceil().max(0.0) as u32).min(side);
            for &[from, to] in crossings.as_chunks::<2>().0 {
                for col in column(from)..column(to) {
                    cover[(row / SUB * Self::SIDE + col / SUB) as usize] += 1;
                }
            }
        }
        let colour = rgb.map(|v| f32::from(v) / 255.0);
        for (px, samples) in self.px.iter_mut().zip(cover) {
            if samples > 0 {
                over(px, colour, f32::from(samples) / (SUB * SUB) as f32);
            }
        }
    }

    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0–255")]
    fn into_image(self) -> Image {
        let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(Self::SIDE, Self::SIDE);
        let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        for (dst, [r, g, b, a]) in buf.make_mut_slice().iter_mut().zip(self.px) {
            *dst = Rgba8Pixel { r: byte(r), g: byte(g), b: byte(b), a: byte(a) };
        }
        Image::from_rgba8(buf)
    }
}

fn over(dst: &mut [f32; 4], src: [f32; 3], a: f32) {
    let out = a + dst[3] * (1.0 - a);
    for ch in 0..3 {
        dst[ch] = (src[ch] * a + dst[ch] * dst[3] * (1.0 - a)) / out;
    }
    dst[3] = out;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(style: IconStyle) -> IconSpec {
        IconSpec {
            style,
            colour: true,
            bars: vec![(128, 0), (255, 1)],
            digits: Some("61".into()),
            paused: false,
            light: false,
        }
    }

    fn alpha_sum(img: &Image) -> u64 {
        img.to_rgba8().unwrap().as_slice().iter().map(|p| u64::from(p.a)).sum()
    }

    #[test]
    fn every_style_draws_something() {
        for style in [IconStyle::Lanes, IconStyle::Speed, IconStyle::LanesAndSpeed, IconStyle::IconOnly] {
            let img = spec(style).render();
            assert_eq!(img.size().width, 64);
            assert!(alpha_sum(&img) > 0, "{style:?}");
        }
    }

    #[test]
    fn fuller_lanes_cover_more() {
        let mut s = spec(IconStyle::Lanes);
        let half = alpha_sum(&s.render());
        s.bars[0].0 = 255;
        assert!(alpha_sum(&s.render()) > half);
    }

    #[test]
    fn lane_colours_reach_the_pixels() {
        let img = IconSpec { bars: vec![(255, 1)], ..spec(IconStyle::Lanes) }.render();
        let buf = img.to_rgba8().unwrap();
        let mid = buf.as_slice()[(9 * 2 * 64 + 32) as usize];
        assert_eq!((mid.r, mid.g, mid.b, mid.a), (0xFF, 0xB5, 0x47, 0xFF));
    }

    fn alpha_at(img: &Image, on_mark: Pt) -> u8 {
        let (x, y) = on_grid(on_mark);
        let buf = img.to_rgba8().unwrap();
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "inside the canvas")]
        let index = (y * 2.0) as usize * 64 + (x * 2.0) as usize;
        buf.as_slice()[index].a
    }

    #[test]
    fn the_hook_is_the_icon_while_nothing_is_saving() {
        let idle = |style| IconSpec { bars: Vec::new(), digits: None, ..spec(style) }.render();
        let hook = idle(IconStyle::IconOnly).to_rgba8().unwrap();
        for style in [IconStyle::Lanes, IconStyle::Speed, IconStyle::LanesAndSpeed] {
            assert_eq!(idle(style).to_rgba8().unwrap().as_slice(), hook.as_slice(), "{style:?}");
        }
        let busy = IconSpec { digits: None, ..spec(IconStyle::Lanes) }.render();
        assert_ne!(busy.to_rgba8().unwrap().as_slice(), hook.as_slice());
    }

    #[test]
    fn the_hook_keeps_its_opening_and_its_cables() {
        let img = IconSpec::placeholder().render();
        // The pulley block is solid either side of its square opening.
        assert_eq!(alpha_at(&img, (5.4, 6.4)), 0xFF);
        assert_eq!(alpha_at(&img, (8.0, 6.4)), 0);
        assert_eq!(alpha_at(&img, (10.6, 6.4)), 0xFF);
        // Two cables with a gap between them, and the hook's tip below.
        assert_eq!(alpha_at(&img, (5.45, 2.0)), 0xFF);
        assert_eq!(alpha_at(&img, (8.0, 2.0)), 0);
        assert_eq!(alpha_at(&img, (10.55, 2.0)), 0xFF);
        assert_eq!(alpha_at(&img, (6.0, 14.0)), 0xFF);
        // It stays inside the canvas with a margin.
        let buf = img.to_rgba8().unwrap();
        assert!(buf.as_slice().iter().take(64 * 3).all(|p| p.a == 0));
        assert!(buf.as_slice().iter().rev().take(64 * 3).all(|p| p.a == 0));
    }

    #[test]
    fn light_panels_get_dark_ink() {
        let s = IconSpec { colour: false, light: true, ..spec(IconStyle::IconOnly) };
        let buf = s.render().to_rgba8().unwrap();
        let darkest =
            buf.as_slice().iter().filter(|p| p.a == 0xFF).map(|p| u32::from(p.r) + u32::from(p.g)).min();
        assert!(darkest.is_some_and(|v| v < 100), "{darkest:?}");
    }
}
