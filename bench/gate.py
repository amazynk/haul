#!/usr/bin/env python3
"""Benchmark regression gate: fixed localhost scenarios against the testkit server, compared
with a committed baseline. Fails when a metric is more than its tolerance (25% by default) worse.

  bench/gate.py                          # run, compare with bench/baseline.json
  bench/gate.py --write-baseline         # run, then store the medians as the new baseline
  bench/gate.py --compare results.json   # compare saved results without running

Scenarios are throttled by the server, so their times measure Haul's connection logic rather than
the machine. The CPU metric is Haul's CPU divided by curl's for the same unthrottled download, which
cancels most of the difference between machines. Binaries come from
  cargo build --profile bench-gate -p haul-app --no-default-features -p haul-testkit --bin haul --example serve
with the profile given on the command line (see .github/workflows/ci.yml), or --bin/--serve.
"""

import argparse
import json
import os
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BASELINE = ROOT / "bench" / "baseline.json"
DEFAULT_TOLERANCE = 0.25

# name: (MiB, per-connection bytes/s or 0, server connection cap or None)
SCENARIOS = {
    "ramp_128MiB_4MBps_per_conn": (128, 4_000_000, None),
    "capped_64MiB_4MBps_4_conns": (64, 4_000_000, 4),
}
CPU_MIB = 1024


class Server:
    def __init__(self, serve, mib, rate, conns):
        args = [str(serve), str(mib), str(rate)] + ([str(conns)] if conns else [])
        self.proc = subprocess.Popen(args, stdout=subprocess.PIPE, text=True)
        self.url = self.proc.stdout.readline().strip()
        if not self.url.startswith("http"):
            raise RuntimeError(f"serve printed {self.url!r}")

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.proc.terminate()
        self.proc.wait(timeout=10)


def timed(cmd, env=None):
    """Wall seconds and child CPU seconds of one command."""
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.monotonic()
    subprocess.run(cmd, check=True, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    wall = time.monotonic() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    return wall, (after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime)


def haul(binary, url):
    with tempfile.TemporaryDirectory(prefix="haul-gate-") as home:
        # A fresh HAUL_HOME each run: no learned host profile or link capacity.
        env = dict(os.environ, HAUL_HOME=home)
        return timed([str(binary), "get", "--discard", "--proxy", "none", url], env)


def run(args):
    runs = {name: [] for name in SCENARIOS}
    runs["cpu_ratio_vs_curl_1GiB"] = []
    curl = shutil.which("curl")
    if not curl:
        sys.exit("curl is needed for the CPU reference")
    for _ in range(args.runs):
        for name, (mib, rate, conns) in SCENARIOS.items():
            with Server(args.serve, mib, rate, conns) as server:
                runs[name].append(haul(args.bin, server.url)[0])
        with Server(args.serve, CPU_MIB, 0, None) as server:
            _, ours = haul(args.bin, server.url)
            _, theirs = timed([curl, "-s", "--noproxy", "*", "-o", os.devnull, server.url])
            runs["cpu_ratio_vs_curl_1GiB"].append(ours / max(theirs, 0.01))
    for name, values in runs.items():
        print(f"{name:32} " + "  ".join(f"{v:7.3f}" for v in values), file=sys.stderr)
    return {name: round(statistics.median(values), 3) for name, values in runs.items()}


def compare(baseline, results):
    """Lower is better for every metric. Returns the failures."""
    failures = []
    print(f"{'metric':32} {'baseline':>9} {'now':>9} {'change':>8}  limit")
    for name, entry in baseline["metrics"].items():
        if name not in results:
            failures.append(f"{name}: not measured")
            continue
        base, now = entry["value"], results[name]
        tolerance = entry.get("tolerance", DEFAULT_TOLERANCE)
        change = now / base - 1
        bad = change > tolerance
        print(f"{name:32} {base:9.3f} {now:9.3f} {change:+8.1%}  +{tolerance:.0%}{'  REGRESSION' if bad else ''}")
        if bad:
            failures.append(f"{name}: {now:.3f} vs baseline {base:.3f} ({change:+.1%})")
    return failures


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    target = ROOT / "target" / "bench-gate"
    parser.add_argument("--bin", type=Path, default=target / "haul")
    parser.add_argument("--serve", type=Path, default=target / "examples" / "serve")
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--baseline", type=Path, default=BASELINE)
    parser.add_argument("--out", type=Path, help="also write the medians here")
    parser.add_argument("--compare", type=Path, help="saved results instead of running")
    parser.add_argument("--write-baseline", action="store_true")
    args = parser.parse_args()

    if args.compare:
        results = json.loads(args.compare.read_text())
    else:
        results = run(args)
    if args.out:
        args.out.write_text(json.dumps(results, indent=2) + "\n")
    if args.write_baseline:
        old = json.loads(args.baseline.read_text())["metrics"] if args.baseline.exists() else {}
        metrics = {
            name: {"value": value, **({"tolerance": old[name]["tolerance"]} if "tolerance" in old.get(name, {}) else {})}
            for name, value in results.items()
        }
        doc = {"note": "Medians from bench/gate.py; lower is better. Regenerate with --write-baseline.", "metrics": metrics}
        args.baseline.write_text(json.dumps(doc, indent=2) + "\n")
        print(f"wrote {args.baseline}")
        return
    failures = compare(json.loads(args.baseline.read_text()), results)
    if failures:
        print("\nBenchmark regressions:\n  " + "\n  ".join(failures))
        sys.exit(1)
    print("\nNo regressions.")


if __name__ == "__main__":
    main()
