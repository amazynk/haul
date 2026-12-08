"""Build a self-contained Velopack feed for one release from the packaged channels."""

import argparse
import hashlib
import json
from pathlib import Path
import shutil

CHANNELS = ("linux-x64", "linux-arm64", "osx-x64", "osx-arm64", "win-x64", "win-arm64")


def stage_channel(version, channel, source, output):
    index = f"releases.{channel}.json"
    feed = json.loads((source / index).read_text(encoding="utf-8-sig"))
    assets = [asset for asset in feed["Assets"] if asset["Version"] == version]
    if sum(asset["Type"] == "Full" for asset in assets) != 1:
        raise ValueError(f"{index} needs one full package for {version}")
    for asset in assets:
        name = asset["FileName"]
        if Path(name).name != name or "\\" in name or not name.endswith(".nupkg"):
            raise ValueError(f"Invalid package name in {index}")
        path = source / name
        with path.open("rb") as package:
            digest = hashlib.sha256()
            for chunk in iter(lambda: package.read(1024 * 1024), b""):
                digest.update(chunk)
        if path.stat().st_size != asset["Size"] or digest.hexdigest() != asset["SHA256"].lower():
            raise ValueError(f"{index} has the wrong size or SHA-256 for {name}")
    # Publish the index after every package it references is in place.
    output.mkdir(parents=True, exist_ok=True)
    for asset in assets:
        shutil.copyfile(source / asset["FileName"], output / asset["FileName"])
    (output / index).write_text(json.dumps({**feed, "Assets": assets}, indent=2) + "\n", encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version")
    parser.add_argument("source", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("channel", choices=CHANNELS, nargs="?")
    args = parser.parse_args()
    for channel in (args.channel,) if args.channel else CHANNELS:
        stage_channel(args.version, channel, args.source, args.output)


if __name__ == "__main__":
    main()
