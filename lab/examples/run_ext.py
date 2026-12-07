#!/usr/bin/env python3
"""Control experiment: plain Chromium (no CDP, no automation flags) plus the unpacked extension
clicker in ../extension-clicker, pointed at a running zeta-gate-lab.

    CHROMIUM=/path/to/chromium python3 lab/examples/run_ext.py --port 8090 --trials 10

Each trial mints a fresh lab session, starts Chromium with a fresh temporary profile and the
extension loaded, waits until the gate decides (or --timeout seconds pass), closes the browser,
deletes the profile and prints one JSON line:

    {"trial", "secs", "status", "reason", "flags", "attempts", "challenges"}

CHROMIUM must point at a Chromium build that honours --load-extension (Chromium, Chrome for
Testing or Playwright's bundled Chromium); recent branded Google Chrome releases may no longer
honour it. Standard library only.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request

EXTENSION = os.path.join(os.path.dirname(os.path.abspath(__file__)), os.pardir, "extension-clicker")
# The lab is on 127.0.0.1; never route these calls through a proxy from the environment.
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def chromium_path() -> str:
    path = os.environ.get("CHROMIUM") or shutil.which("chromium") or shutil.which("chromium-browser")
    if not path:
        sys.exit("Set CHROMIUM to a Chromium executable (Chromium, Chrome for Testing or Playwright's Chromium).")
    if not os.path.isfile(path):
        sys.exit(f"CHROMIUM does not point at a file: {path}")
    return path


def call(port: int, path: str, body: dict | None = None) -> dict:
    request = urllib.request.Request(
        f"http://127.0.0.1:{port}{path}",
        data=None if body is None else json.dumps(body).encode(),
        headers={"content-type": "application/json"},
        method="GET" if body is None else "POST",
    )
    with OPENER.open(request, timeout=10) as response:
        return json.load(response)


def stop(browser: subprocess.Popen) -> None:
    if os.name == "nt":
        # Chromium's renderer and GPU children keep the profile open after the parent
        # exits on Windows, so end the whole process tree.
        subprocess.run(
            ["taskkill", "/T", "/F", "/PID", str(browser.pid)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
    else:
        browser.terminate()
    try:
        browser.wait(timeout=10)
    except subprocess.TimeoutExpired:
        browser.kill()
        browser.wait(timeout=10)


def remove_profile(path: str) -> None:
    # Child processes can release file handles a moment after the tree is killed.
    for _ in range(10):
        try:
            shutil.rmtree(path)
            return
        except FileNotFoundError:
            return
        except OSError:
            time.sleep(0.5)
    print(f"warning: could not remove browser profile {path}", file=sys.stderr)


def trial(index: int, args: argparse.Namespace, chromium: str, extension: str) -> dict:
    session = call(args.port, "/lab/session", {"platform": args.platform})
    profile = tempfile.mkdtemp(prefix="zeta-lab-profile-")
    try:
        browser = subprocess.Popen(
            [
                chromium,
                f"--user-data-dir={profile}",
                f"--load-extension={extension}",
                f"--disable-extensions-except={extension}",
                "--no-first-run",
                "--no-default-browser-check",
                "--window-size=420,800",
                session["url"],
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        started = time.monotonic()
        result: dict = {}
        try:
            while time.monotonic() - started < args.timeout:
                time.sleep(1.5)
                result = call(args.port, f"/lab/result?sid={session['sid']}")
                # A decision, or a Cap failure that the page will retry.
                if result["status"] != "pending" or result["attempts"]:
                    break
        finally:
            stop(browser)
    finally:
        remove_profile(profile)
    return {"trial": index, "secs": round(time.monotonic() - started, 1), **result}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--port", type=int, default=8090, help="zeta-gate-lab port (default 8090)")
    parser.add_argument("--trials", type=int, default=1, help="number of trials (default 1)")
    parser.add_argument("--timeout", type=float, default=90, help="seconds to wait per trial (default 90)")
    parser.add_argument("--platform", default="tdesktop", help="tgWebAppPlatform of the launch URL")
    args = parser.parse_args()
    chromium = chromium_path()
    extension = os.path.abspath(EXTENSION)
    for index in range(args.trials):
        print(json.dumps(trial(index, args, chromium, extension), ensure_ascii=False), flush=True)


if __name__ == "__main__":
    main()
