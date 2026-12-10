"""Reads Rex.app's stable update feed and prints the newest release as JSON.

The feed is the one Rex.app itself checks for updates. Each release's notes name the Rex server
version it bundles, such as "Rex 1.0.1 (`<commit>`)", which is what the API depends on.

Usage: python3 latest_rex.py [FEED_FILE]   (reads the live feed without an argument)
"""

import json
import re
import sys
import urllib.request
import xml.etree.ElementTree as ET

FEED = "https://dl.superlogical.com/public/rex-app/stable/appcast.xml"
SPARKLE = "{http://www.andymatuschak.org/xml-namespaces/sparkle}"


def read_feed(path=None):
    if path:
        with open(path, "rb") as f:
            return f.read()
    req = urllib.request.Request(FEED, headers={"User-Agent": "rex-rs-update-check"})
    with urllib.request.urlopen(req, timeout=30) as resp:
        return resp.read()


def latest(feed_xml):
    root = ET.fromstring(feed_xml)
    items = root.findall("./channel/item")
    if not items:
        raise SystemExit("the feed lists no releases")

    def build(item):
        v = item.findtext(f"{SPARKLE}version") or "0"
        return int(v) if v.isdigit() else 0

    item = max(items, key=build)
    notes = item.findtext("description") or ""
    m = re.search(r"Rex (\d+\.\d+\.\d+[^\s]*) \(`([0-9a-f]+)`\)", notes)
    enclosure = item.find("enclosure")
    return {
        "app_version": item.findtext(f"{SPARKLE}shortVersionString") or item.findtext("title"),
        "build": str(build(item)),
        "server_version": m.group(1) if m else None,
        "server_commit": m.group(2) if m else None,
        "published": item.findtext("pubDate"),
        "dmg_url": enclosure.get("url") if enclosure is not None else None,
        "notes": notes.strip(),
    }


if __name__ == "__main__":
    info = latest(read_feed(sys.argv[1] if len(sys.argv) > 1 else None))
    if not info["server_version"] or not info["dmg_url"]:
        raise SystemExit(f"couldn't read the server version or download from the feed: {info}")
    print(json.dumps(info))
