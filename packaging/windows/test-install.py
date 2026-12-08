"""Exercise a release installer and a newer test feed in a disposable Windows account."""

from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import xml.etree.ElementTree as ET
from zipfile import ZipFile


def installed_version(app):
    return ET.parse(app / "current" / "sq.version").findtext(".//{*}version")


def apply_upgrade(app, feed, upgrade, env):
    handler = partial(SimpleHTTPRequestHandler, directory=feed)
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        env = dict(env, HAUL_UPDATE_FEED=f"http://127.0.0.1:{server.server_port}/")
        cli = app / "current" / "haul.com"
        try:
            result = subprocess.check_output([cli, "update", "--check"], text=True, timeout=60, env=env)
            assert f"Haul {upgrade} is available" in result, result
            subprocess.run([cli, "update"], check=True, timeout=120, env=env)
            deadline = time.monotonic() + 90
            while time.monotonic() < deadline:
                try:
                    if installed_version(app) == upgrade:
                        # Velopack replaces the manifest before its hooks and shortcuts finish.
                        # It holds this file with exclusive Windows sharing until then.
                        with (app / "packages" / ".velopack_lock").open("rb"):
                            return
                except (FileNotFoundError, PermissionError):
                    pass
                time.sleep(0.25)
            raise RuntimeError(f"Velopack did not finish applying {upgrade}")
        finally:
            server.shutdown()
            worker.join()


def check_portable(archive, feed, upgrade):
    with tempfile.TemporaryDirectory(prefix="haul-portable-") as temp:
        root = Path(temp)
        app = root / "portable"
        with ZipFile(archive) as package:
            package.extractall(app)
        assert (app / ".portable").is_file()
        fixture = root / "fixture"
        fixture.mkdir()
        data = bytes(range(256)) * 8192
        (fixture / "sample.bin").write_bytes(data)
        other_profile = root / "other-profile"
        env = dict(os.environ, HAUL_HOME=str(other_profile))
        handler = partial(SimpleHTTPRequestHandler, directory=fixture)
        with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                url = f"http://127.0.0.1:{server.server_port}/sample.bin"
                saved = app / "downloads" / "sample.bin"
                saved.parent.mkdir()
                subprocess.run([app / "current" / "haul.com", "get", url, "-o", saved],
                               env=env, check=True, timeout=60)
                assert saved.read_bytes() == data
                db = app / "data" / "state.redb"
                saved_state = db.read_bytes()
                assert not (other_profile / "state.redb").exists()
            finally:
                server.shutdown()
                thread.join()
        apply_upgrade(app, feed, upgrade, env)
        assert saved.read_bytes() == data
        assert db.read_bytes() == saved_state
    print("The portable ZIP saved the file and preserved its database through the update.")


def check_installer(setup, feed, release, upgrade):
    scratch = tempfile.TemporaryDirectory(prefix="haul-install-")
    with scratch as temp:
        app = Path(temp) / "Haul"
        env = dict(os.environ, HAUL_HOME=str(Path(temp) / "state"))
        subprocess.run([setup, "--silent", "--installto", app], check=True, timeout=120, env=env)
        try:
            assert installed_version(app) == release
            metadata = ET.parse(app / "current" / "sq.version")
            assert metadata.findtext(".//{*}shortcutAumid") == "com.amazynk.Haul"
            assert (app / "current" / "haul-native-host.exe").is_file()
            cli = app / "current" / "haul.com"
            version = subprocess.check_output([cli, "--version"], text=True, timeout=30, env=env)
            assert version.strip() == f"haul {release}", version

            apply_upgrade(app, feed, upgrade, env)
        finally:
            subprocess.run([app / "Update.exe", "--silent", "uninstall"], check=True, timeout=120, env=env)
        assert not (app / "current" / "haul.exe").exists()
        # The uninstaller's last helper can briefly hold the parent directory open on Windows.
        deadline = time.monotonic() + 30
        while True:
            try:
                scratch.cleanup()
                break
            except PermissionError:
                if time.monotonic() >= deadline:
                    raise
                time.sleep(0.25)
    print(f"Installed {release}, updated to the private {upgrade} fixture and uninstalled.")


if __name__ == "__main__":
    setup, feed, release, upgrade, portable = sys.argv[1:]
    check_installer(Path(setup).resolve(), Path(feed).resolve(), release, upgrade)
    check_portable(Path(portable).resolve(), Path(feed).resolve(), upgrade)
