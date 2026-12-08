#!/usr/bin/env python3
"""WCAG contrast of every text colour against the backgrounds it is drawn on, in both themes.

Run: python3 crates/haul-ui-markup/tools/contrast.py  (exits 1 if a pair is under its minimum)
"""
import pathlib
import re
import sys

THEME = pathlib.Path(__file__).resolve().parent.parent / "ui" / "theme.slint"

# (text, background, minimum): 4.5 for text, 3.0 for focus rings and icons.
PAIRS = [
    *[("text", bg, 4.5) for bg in ["bg", "surface", "header", "sidebar", "card", "card-selected", "popover",
                                    "chip", "raised", "field", "toast", "menu", "accent-deep", "warn-deep",
                                    "hover-soft"]],
    *[("muted", bg, 4.5) for bg in ["bg", "surface", "header", "sidebar", "card", "card-selected", "popover",
                                     "chip", "field", "toast", "menu", "raised"]],
    *[("soft-text", bg, 4.5) for bg in ["sidebar", "card", "card-selected", "popover", "header", "surface",
                                         "raised", "nav-active"]],
    *[("dim-text", bg, 4.5) for bg in ["header", "menu", "chip", "hover-soft", "popover"]],
    ("faint", "popover", 4.5),
    ("strong", "nav-active", 4.5),
    ("strong", "selected", 4.5),
    ("text", "selected", 4.5),
    ("accent", "header", 4.5),
    ("accent", "toast", 4.5),
    ("accent", "card", 4.5),
    ("accent", "field", 4.5),
    ("accent-soft", "accent-deep", 4.5),
    ("accent-soft", "toast", 4.5),
    ("accent-soft", "popover", 4.5),
    ("accent-soft", "well", 4.5),
    ("chip-text", "accent-deep", 4.5),
    ("on-accent", "accent", 4.5),
    ("on-accent", "accent-soft", 4.5),
    *[(tone, bg, 4.5) for tone in ["warn-soft", "bad-soft", "ok-soft", "torrent-soft", "violet", "accent"]
      for bg in ["card", "card-selected"]],
    ("torrent-soft", "torrent-deep", 4.5),
    ("warn-soft", "warn-deep", 4.5),
    # "5 need you" in the Library heading, on the main pane.
    ("warn-soft", "bg", 4.5),
    ("warn-soft", "header", 4.5),
    ("violet", "violet-deep", 4.5),
    # The add dialog's video and playlist boxes.
    ("text", "violet-deep", 4.5),
    ("muted", "violet-deep", 4.5),
    ("dim-text", "violet-deep", 4.5),
    ("accent", "violet-deep", 3.0),
    # The detail panel's notices (unpacking, safety): captions and notes.
    ("dim-text", "accent-deep", 4.5),
    ("dim-text", "warn-deep", 4.5),
    ("ok-soft", "ok-deep", 4.5),
    ("bad-soft", "warn-deep", 4.5),
    ("soft-text", "warn-deep", 4.5),
    ("ok-soft", "raised", 4.5),
    ("bad-soft", "raised", 4.5),
    ("soft-text", "raised", 4.5),
    ("warn-soft", "popover", 4.5),
    ("desk-ink", "desk-bar", 4.5),
    ("desk-ink", "desk-active", 4.5),
    ("desk-text", "desk-bar", 4.5),
    ("desk-text", "desk", 4.5),
    ("desk-ink", "desk", 4.5),
    ("muted", "nav-active", 4.5),
    ("muted", "warn-deep", 4.5),
    ("text", "glass", 4.5),
    ("muted", "glass", 4.5),
    ("soft-text", "glass", 4.5),
    *[(f"lanes[{i}]", "header", 4.5) for i in range(8)],
    ("focus", "bg", 3.0),
    ("focus", "header", 3.0),
    ("focus", "card", 3.0),
    ("focus", "popover", 3.0),
    ("focus", "sidebar", 3.0),
    ("discord", "chip", 3.0),
    ("bad-soft", "chip", 3.0),
]


def parse(high_contrast=False):
    src = THEME.read_text()
    src = re.sub(r"high-contrast \? \(dark \? (#\w+) : (#\w+)\) : dark \? (#\w+) : (#\w+)",
                 lambda m: "dark ? {} : {}".format(*(m.groups()[:2] if high_contrast else m.groups()[2:])), src)
    dark, light = {}, {}
    for m in re.finditer(r"property <color> ([\w-]+):\s*(?:dark \? (#\w+) : (#\w+)|(#\w+));", src):
        name, d, l, both = m.groups()
        dark[name], light[name] = (d, l) if d else (both, both)
    m = re.search(r"lanes: dark\s*\?\s*\[([^\]]+)\]\s*:\s*\[([^\]]+)\]", src)
    for i, (d, l) in enumerate(zip(m.group(1).split(","), m.group(2).split(","))):
        dark[f"lanes[{i}]"], light[f"lanes[{i}]"] = d.strip(), l.strip()
    return dark, light


def rgb(hex_):
    h = hex_.lstrip("#")
    return [int(h[i:i + 2], 16) / 255 for i in (0, 2, 4)]


def luminance(c):
    lin = [v / 12.92 if v <= 0.04045 else ((v + 0.055) / 1.055) ** 2.4 for v in rgb(c)]
    return 0.2126 * lin[0] + 0.7152 * lin[1] + 0.0722 * lin[2]


def ratio(a, b):
    la, lb = sorted([luminance(a), luminance(b)], reverse=True)
    return (la + 0.05) / (lb + 0.05)


def check(high_contrast):
    dark, light = parse(high_contrast)
    failed = False
    print(f"{'text':<14} {'background':<14} {'min':>4} {'dark':>6} {'light':>6}")
    edges = [("field-edge", "field", 3), ("card-ring", "card-selected", 3), ("border", "header", 3)]
    for fg, bg, minimum in PAIRS + (edges if high_contrast else []):
        rd, rl = ratio(dark[fg], dark[bg]), ratio(light[fg], light[bg])
        bad = rd < minimum or rl < minimum
        failed |= bad
        print(f"{fg:<14} {bg:<14} {minimum:>4} {rd:>6.2f} {rl:>6.2f}{'  FAIL' if bad else ''}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(max(check(False), check(True)))
