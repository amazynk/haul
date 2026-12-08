#!/usr/bin/env -S python3 -I
"""Summarises bench/compare.sh's results.tsv as markdown, or as a self-contained HTML page.

Usage: bench/render.py --markdown results.tsv
       bench/render.py --html results.tsv [--title T] [--machine TEXT] > results.html
"""

import csv
import html
import statistics
import sys
from collections import defaultdict

TOOL_ORDER = ["haul", "haul-tcp", "aria2c", "axel", "wget2", "curl"]

DESCRIPTIONS = {
    "far-rtt80-2MiBps-per-conn": "Local test server, 80 ms round trip, 2 MiB/s per connection: a far or busy mirror.",
    "slow-start-rtt200-loss0.2": "Local, 200 ms round trip, 0.2% packet loss, 400 Mbit/s: TCP slow start and loss recovery.",
    "conn-cap-4-503": "Local, 8 MiB/s per connection, HTTP 503 beyond 4 concurrent connections.",
    "429-burst-6": "Local, 8 MiB/s per connection, the first 6 requests are answered 429 with Retry-After: 1.",
    "resets-every-32MiB": "Local, 8 MiB/s per connection, every response is cut off after 32 MiB.",
    "cdn-kernel-tarball": "cdn.kernel.org (Fastly), 156 MB, one run. haul-tcp is haul with HTTP/3 off.",
    "far-jaist-japan-kernel": "ftp.jaist.ac.jp in Japan, about 250 ms away, 156 MB, one run.",
    "hetzner-nuremberg-1GiB": "nbg1-speed.hetzner.com, 1 GiB, one run; the server answered 429 to parallel connections.",
}


def load(path):
    runs = defaultdict(list)
    scenarios = []
    with open(path, newline="") as f:
        for row in csv.DictReader(f, delimiter="\t"):
            if row["scenario"] not in scenarios:
                scenarios.append(row["scenario"])
            runs[(row["scenario"], row["tool"])].append(row)
    tools = sorted({t for _, t in runs}, key=lambda t: TOOL_ORDER.index(t) if t in TOOL_ORDER else 99)
    return scenarios, tools, runs


def summary(rows):
    """Median over successful runs: (seconds, MB/s, cpu-s, rss-MB, note)."""
    ok = [r for r in rows if r["status"] == "ok"]
    bad = sorted({r["status"] for r in rows if r["status"] != "ok"})
    note = "" if not bad else f"{len(ok)}/{len(rows)} ok; " + ", ".join(bad)
    if not ok:
        return None, None, statistics.median(float(r["cpu_s"]) for r in rows), None, note or "failed"
    secs = statistics.median(float(r["seconds"]) for r in ok)
    size = statistics.median(int(r["bytes"]) for r in ok)
    cpu = statistics.median(float(r["cpu_s"]) for r in ok)
    rss = statistics.median(int(r["rss_kb"]) for r in ok) / 1024
    return secs, size / secs / 1e6, cpu, rss, note


def markdown(path):
    scenarios, tools, runs = load(path)
    print("Median of successful runs: seconds (MB/s); CPU = user + system seconds; RSS = peak MB.\n")
    print("| scenario | " + " | ".join(tools) + " |")
    print("|---|" + "---|" * len(tools))
    for s in scenarios:
        cells = []
        for t in tools:
            if (s, t) not in runs:
                cells.append("–")
                continue
            secs, rate, cpu, rss, note = summary(runs[(s, t)])
            cell = "**" + note + "**" if secs is None else f"{secs:.1f} s ({rate:.0f} MB/s)"
            if secs is not None and note:
                cell += f" *{note}*"
            cells.append(cell)
        print(f"| {s} | " + " | ".join(cells) + " |")
    print("\n| scenario | " + " | ".join(f"{t} CPU s / RSS MB" for t in tools) + " |")
    print("|---|" + "---|" * len(tools))
    for s in scenarios:
        cells = []
        for t in tools:
            if (s, t) not in runs:
                cells.append("–")
                continue
            _, _, cpu, rss, _ = summary(runs[(s, t)])
            cells.append(f"{cpu:.2f} / {rss:.0f}" if rss is not None else f"{cpu:.2f} / –")
        print(f"| {s} | " + " | ".join(cells) + " |")


PAGE = """<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Haul benchmarks</title>
<style>
:root {{ color-scheme: light dark; --bg: #fbfbfa; --fg: #1d1d1f; --muted: #6b6b70; --line: #e2e2e4;
  --bar: #c9c9cf; --haul: #2f6fdf; --bad: #b3261e; --card: #ffffff; }}
@media (prefers-color-scheme: dark) {{ :root {{ --bg: #141416; --fg: #ececee; --muted: #9a9aa2;
  --line: #2c2c31; --bar: #4a4a52; --haul: #6c9cff; --bad: #ff8a80; --card: #1c1c1f; }} }}
* {{ box-sizing: border-box; }}
body {{ margin: 0; background: var(--bg); color: var(--fg);
  font: 15px/1.5 system-ui, -apple-system, "Segoe UI", sans-serif; }}
main {{ max-width: 980px; margin: 0 auto; padding: 32px 16px 64px; }}
h1 {{ font-size: 1.6rem; margin: 0 0 4px; }}
h2 {{ font-size: 1.05rem; margin: 28px 0 8px; }}
p, li {{ color: var(--muted); }}
.card {{ background: var(--card); border: 1px solid var(--line); border-radius: 10px; padding: 14px 16px;
  margin: 10px 0; }}
.row {{ display: grid; grid-template-columns: 70px 1fr 150px; gap: 10px; align-items: center;
  margin: 3px 0; font-variant-numeric: tabular-nums; }}
.track {{ height: 14px; background: transparent; }}
.fill {{ height: 100%; background: var(--bar); border-radius: 3px; min-width: 2px; }}
.haul .fill {{ background: var(--haul); }}
.haul .name {{ font-weight: 600; }}
.val {{ text-align: right; font-size: 0.9rem; }}
.desc {{ margin: -4px 0 10px; font-size: 0.9rem; }}
.card h2 {{ margin-top: 0; }}
.bad {{ color: var(--bad); }}
.wrap {{ overflow-x: auto; }}
table {{ border-collapse: collapse; width: 100%; font-variant-numeric: tabular-nums; font-size: 0.9rem; }}
th, td {{ border-bottom: 1px solid var(--line); padding: 6px 8px; text-align: right; white-space: nowrap; }}
th:first-child, td:first-child {{ text-align: left; }}
@media (max-width: 560px) {{ .row {{ grid-template-columns: 56px 1fr 110px; }} }}
</style>
</head>
<body>
<main>
<h1>{title}</h1>
<p>Throughput per scenario (median of successful runs, higher is better). Every file is checked
against a reference SHA-256; failed, timed-out or corrupt runs are shown in red.</p>
{cards}
<h2>Raw medians</h2>
<div class="wrap"><table>
<tr><th>scenario</th><th>tool</th><th>seconds</th><th>MB/s</th><th>CPU s</th><th>RSS MB</th><th>runs</th></tr>
{rows}
</table></div>
<h2>Machine and method</h2>
<p>{machine}</p>
</main>
</body>
</html>
"""


def page(path, title, machine):
    scenarios, tools, runs = load(path)
    cards, rows = [], []
    for s in scenarios:
        stats = {t: summary(runs[(s, t)]) for t in tools if (s, t) in runs}
        best = max((v[1] for v in stats.values() if v[1]), default=1)
        bars = []
        for t, (secs, rate, cpu, rss, note) in stats.items():
            cls = "row haul" if t.startswith("haul") else "row"
            if secs is None:
                val, width = f'<span class="bad">{html.escape(note)}</span>', 0
            else:
                val = f"{rate:.0f} MB/s" + (f' <span class="bad">({html.escape(note)})</span>' if note else "")
                width = 100 * rate / best
            bars.append(f'<div class="{cls}"><span class="name">{t}</span><div class="track">'
                        f'<div class="fill" style="width:{width:.1f}%"></div></div><span class="val">{val}</span></div>')
            n = len(runs[(s, t)])
            fmt = lambda v, f: "–" if v is None else f.format(v)
            rows.append(f"<tr><td>{html.escape(s)}</td><td>{t}</td><td>{fmt(secs, '{:.1f}')}</td>"
                        f"<td>{fmt(rate, '{:.0f}')}</td><td>{cpu:.2f}</td><td>{fmt(rss, '{:.0f}')}</td>"
                        f"<td>{html.escape(note or f'{n}/{n} ok')}</td></tr>")
        desc = f'<p class="desc">{html.escape(DESCRIPTIONS[s])}</p>' if s in DESCRIPTIONS else ""
        cards.append(f'<div class="card"><h2>{html.escape(s)}</h2>{desc}{"".join(bars)}</div>')
    print(PAGE.format(title=html.escape(title), cards="\n".join(cards), rows="\n".join(rows),
                      machine=html.escape(machine)))


def main(argv):
    if len(argv) >= 2 and argv[0] == "--markdown":
        markdown(argv[1])
    elif len(argv) >= 2 and argv[0] == "--html":
        opts = dict(zip(argv[2::2], argv[3::2]))
        page(argv[1], opts.get("--title", "Haul vs other downloaders"), opts.get("--machine", ""))
    else:
        print(__doc__, file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
