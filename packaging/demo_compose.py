#!/usr/bin/env python3
"""Composes the demo video from the frames `examples/record.rs` saved, as raw RGB on stdout.

Usage: demo_compose.py <frames-dir> <fonts-dir> [--fps 30] [--info]

The main window sits centred on a dark gradient with a caption above it; the tray popover and
the mini Pill come in as cut-ins while they were open. `--info` prints the size and frame count
instead (for ffmpeg's input arguments). Needs Pillow.
"""

import argparse
import bisect
import csv
import functools
import multiprocessing
import os
import sys

from PIL import Image, ImageDraw, ImageFilter, ImageFont

W, H = 1920, 1080
MAIN_W = 1600
MAIN_Y = 104
RADIUS = 14
CUT_SCALE = {"popover": 1.15, "pill": 1.4}
FADE = 0.35
OUTRO = 3.0

args = None
frames = {}
cues = []
cache = {}


def ease(x):
    x = min(max(x, 0.0), 1.0)
    return x * x * (3 - 2 * x)


def load_index(root):
    out = {"main": [], "popover": [], "pill": []}
    with open(os.path.join(root, "frames.tsv")) as f:
        for row in csv.DictReader(f, delimiter="\t"):
            out[row["window"]].append((int(row["ms"]) / 1000, int(row["frame"])))
    with open(os.path.join(root, "cues.tsv")) as f:
        rows = [(int(r["ms"]) / 1000, r["caption"]) for r in csv.DictReader(f, delimiter="\t")]
    return out, rows


def latest(window, t):
    """The window's newest frame at or before `t`, as (time, frame number)."""
    seq = frames[window]
    i = bisect.bisect_right(seq, (t, float("inf"))) - 1
    return seq[i] if i >= 0 else None


def image(window, n, size):
    key = (window, n, size)
    if key not in cache:
        if len(cache) > 12:
            cache.clear()
        img = Image.open(os.path.join(args.frames, window, f"{n:06d}.png")).convert("RGBA")
        cache[key] = img.resize(size, Image.LANCZOS)
    return cache[key]


@functools.cache
def main_size():
    _, n = frames["main"][0]
    w, h = Image.open(os.path.join(args.frames, "main", f"{n:06d}.png")).size
    return MAIN_W, round(h * MAIN_W / w)


@functools.cache
def backdrop():
    """Gradient, a soft glow and the main window's shadow; the same for every frame."""
    bg = Image.new("RGB", (W, H))
    px = bg.load()
    top, bottom = (14, 18, 34), (30, 18, 52)
    for y in range(H):
        for x in range(0, W, 4):
            k = 0.65 * y / H + 0.35 * x / W
            c = tuple(round(a + (b - a) * k) for a, b in zip(top, bottom))
            for dx in range(4):
                px[x + dx, y] = c
    glow = Image.new("L", (W, H), 0)
    ImageDraw.Draw(glow).ellipse((W * 0.15, H * 0.05, W * 0.85, H * 0.95), fill=70)
    glow = glow.filter(ImageFilter.GaussianBlur(220))
    bg = Image.composite(Image.new("RGB", (W, H), (56, 92, 150)), bg, glow)
    w, h = main_size()
    x, y = (W - w) // 2, MAIN_Y
    shadow = Image.new("L", (W, H), 0)
    ImageDraw.Draw(shadow).rounded_rectangle((x, y + 18, x + w, y + h + 18), RADIUS, fill=150)
    shadow = shadow.filter(ImageFilter.GaussianBlur(28))
    return Image.composite(Image.new("RGB", (W, H), (0, 0, 0)), bg, shadow)


@functools.cache
def corner_mask(size, radius):
    mask = Image.new("L", size, 0)
    ImageDraw.Draw(mask).rounded_rectangle((0, 0, size[0] - 1, size[1] - 1), radius, fill=255)
    return mask


@functools.cache
def font(name, size):
    return ImageFont.truetype(os.path.join(args.fonts, name), size)


def caption_at(t):
    """(text, opacity) of the caption showing at `t`."""
    for i, (start, text) in enumerate(cues):
        end = cues[i + 1][0] if i + 1 < len(cues) else float("inf")
        if start <= t < end:
            alpha = ease((t - start) / FADE) * ease((end - t) / 0.25)
            return text, alpha
    return "", 0.0


def cut_in(window, t):
    """(image, opacity) of a floating window open around `t`, held while it fades out."""
    seq = frames[window]
    if not seq:
        return None
    # Each separate showing is a run of frames without long gaps.
    runs, start = [], seq[0][0]
    for (a, _), (b, _) in zip(seq, seq[1:]):
        if b - a > 1.0:
            runs.append((start, a))
            start = b
    runs.append((start, seq[-1][0]))
    for first, last in runs:
        if first <= t <= last + FADE:
            hit = latest(window, min(t, last))
            alpha = ease((t - first) / FADE) * ease((last + FADE - t) / FADE)
            return hit[1], alpha
    return None


def draw_text_centered(canvas, text, y, fnt, alpha, colour=(236, 240, 250)):
    layer = Image.new("RGBA", canvas.size, (0, 0, 0, 0))
    d = ImageDraw.Draw(layer)
    w = d.textlength(text, font=fnt)
    d.text(((W - w) / 2, y), text, font=fnt, fill=colour + (round(255 * alpha),))
    canvas.alpha_composite(layer)


def compose(i):
    t = i / args.fps
    end = frames["main"][-1][0]
    canvas = backdrop().convert("RGBA")
    shown = latest("main", min(t, end)) or frames["main"][0]
    size = main_size()
    win = image("main", shown[1], size)
    x = (W - size[0]) // 2
    dim = 0.0
    cuts = []
    for name in ("popover", "pill"):
        hit = cut_in(name, t)
        if hit:
            cuts.append((name, *hit))
            dim = max(dim, 0.45 * hit[1])
    canvas.paste(win, (x, MAIN_Y), corner_mask(size, RADIUS))
    if dim:
        shade = Image.new("RGBA", size, (6, 8, 16, round(255 * dim)))
        canvas.paste(Image.alpha_composite(win, shade), (x, MAIN_Y), corner_mask(size, RADIUS))
    for name, n, alpha in cuts:
        src = Image.open(os.path.join(args.frames, name, f"{n:06d}.png")).convert("RGBA")
        k = CUT_SCALE[name]
        img = src.resize((round(src.width * k), round(src.height * k)), Image.LANCZOS)
        if name == "popover":
            cx, cy = x + size[0] - img.width - 70, MAIN_Y + 150
        else:
            cx, cy = x + size[0] - img.width - 60, MAIN_Y + size[1] - img.height - 60
        cy += round(24 * (1 - alpha))
        faded = img.copy()
        faded.putalpha(img.getchannel("A").point(lambda a: round(a * alpha)))
        canvas.alpha_composite(faded, (cx, cy))
    text, alpha = caption_at(t)
    if text and alpha > 0:
        draw_text_centered(canvas, text, 34, font("inter/Inter-SemiBold.ttf", 36), alpha)
    # Fades in once the scripted selection has taken (the first finished file shows its path).
    if t < 1.6:
        canvas.alpha_composite(Image.new("RGBA", (W, H), (10, 12, 24, round(255 * (1 - ease((t - 0.9) / 0.7))))))
    if t > end:
        k = ease((t - end) / 0.8)
        canvas.alpha_composite(Image.new("RGBA", (W, H), (10, 12, 24, round(235 * k))))
        draw_text_centered(canvas, "Haul", 400, font("space-grotesk/SpaceGrotesk-Bold.ttf", 150), k)
        draw_text_centered(
            canvas, "Fast, adaptive downloads · MIT", 600, font("inter/Inter-Medium.ttf", 40), k, (170, 182, 210)
        )
    return canvas.convert("RGB").tobytes()


def init(a):
    global args, frames, cues
    args = a
    frames, cues = load_index(a.frames)
    backdrop()


def main():
    p = argparse.ArgumentParser()
    p.add_argument("frames")
    p.add_argument("fonts")
    p.add_argument("--fps", type=int, default=30)
    p.add_argument("--info", action="store_true")
    a = p.parse_args()
    init(a)
    total = round((frames["main"][-1][0] + OUTRO) * a.fps)
    if a.info:
        print(W, H, total)
        return
    out = sys.stdout.buffer
    with multiprocessing.Pool(os.cpu_count(), initializer=init, initargs=(a,)) as pool:
        for n, data in enumerate(pool.imap(compose, range(total), chunksize=8)):
            out.write(data)
            if n % 150 == 0:
                print(f"composed {n}/{total}", file=sys.stderr)


if __name__ == "__main__":
    main()
