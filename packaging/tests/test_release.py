"""Exercise the package templates and the actual collector with a small six-channel release."""

import hashlib
import json
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile
import unittest
from urllib.parse import urlsplit
import xml.etree.ElementTree as ET
from zipfile import ZipFile

PACKAGING = Path(__file__).resolve().parents[1]
CHANNELS = ("osx-arm64", "osx-x64", "linux-x64", "linux-arm64", "win-x64", "win-arm64")
VERSION = "0.1.0"


class ReleaseTests(unittest.TestCase):
    def test_store_screenshots_match_their_metadata(self):
        linux = PACKAGING / "linux"
        metadata = ET.parse(linux / "com.amazynk.Haul.metainfo.xml")
        shots = metadata.findall("./screenshots/screenshot")
        self.assertEqual(sum(shot.get("type") == "default" for shot in shots), 1)
        for shot in shots:
            image = shot.find("image[@type='source']")
            self.assertIsNotNone(image)
            url = urlsplit(image.text)
            with self.subTest(image=url.path):
                self.assertEqual(url.scheme, "https")
                name = Path(url.path).name
                self.assertTrue(url.path.endswith(f"/packaging/linux/screenshots/{name}"))
                with (linux / "screenshots" / name).open("rb") as source:
                    header = source.read(24)
                self.assertEqual(header[:16], b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR")
                self.assertEqual(struct.unpack(">II", header[16:]), (int(image.get("width")), int(image.get("height"))))

    def test_update_feed_contains_every_file_it_indexes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            release, feed = root / "release", root / "updates"
            for channel in CHANNELS:
                dist = root / channel
                vp = dist / "velopack"
                vp.mkdir(parents=True)
                name = f"Haul-{VERSION}-{channel}-full.nupkg"
                with ZipFile(vp / name, "w") as package:
                    package.writestr("manifest", channel)
                data = (vp / name).read_bytes()
                asset = {"FileName": name, "Version": VERSION, "Type": "Full", "Size": len(data),
                         "SHA256": hashlib.sha256(data).hexdigest().upper()}
                index = vp / f"releases.{channel}.json"
                index.write_text(json.dumps({"Assets": [asset, {**asset, "Version": "0.0.1"}]}))
                subprocess.run([PACKAGING / "release-collect.sh", VERSION, channel, dist, release],
                               check=True, capture_output=True)
            stage = ["python3", PACKAGING / "update-feed.py", VERSION, release, feed]
            subprocess.run(stage, check=True)
            for channel in CHANNELS:
                assets = json.loads((feed / f"releases.{channel}.json").read_text())["Assets"]
                self.assertEqual(len(assets), 1)
                self.assertTrue((feed / assets[0]["FileName"]).is_file())
            (release / assets[0]["FileName"]).write_bytes(b"incomplete")
            self.assertNotEqual(subprocess.run(stage, capture_output=True).returncode, 0)

    def test_package_managers_require_complete_unambiguous_checksums(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            p = root / "packaging"
            for group in ("homebrew", "aur", "winget", "linux"):
                shutil.copytree(PACKAGING / group, p / group, symlinks=True)
            shutil.copy2(PACKAGING / "fill-release.sh", p)
            (p / "linux/cargo-sources.json").write_text("[]")
            names = [f"Haul-{VERSION}-{rid}.zip" for rid in CHANNELS[:2]]
            names += [f"Haul-{VERSION}-{rid}-Setup.exe" for rid in CHANNELS[-2:]]
            names += [f"haul-{VERSION}-linux-{arch}.tar.gz" for arch in ("aarch64", "x86_64")]
            sums = root / "SHA256SUMS"
            fill = [p / "fill-release.sh", f"v{VERSION}", sums, "a" * 40]
            lines = [hashlib.sha256(n.encode()).hexdigest() + "  " + n for n in names]
            for invalid in (lines[:-1], lines + lines[:1], [lines[0][2:]] + lines[1:]):
                sums.write_text("\n".join(invalid) + "\n")
                self.assertNotEqual(subprocess.run(fill, capture_output=True).returncode, 0)
                self.assertFalse((root / "dist").exists())
            sums.write_text("\n".join(lines) + "\n")
            subprocess.run(fill, check=True, capture_output=True)
            out = root / "dist/packaging"
            self.assertEqual((out / "flathub/cargo-sources.json").read_text(), "[]")
            self.assertTrue((out / f"winget/manifests/a/Amazynk/Haul/{VERSION}/Amazynk.Haul.yaml").is_file())
            for f in out.rglob("*"):
                if f.is_file():
                    self.assertNotIn("{{", f.read_text())


if __name__ == "__main__":
    unittest.main()
