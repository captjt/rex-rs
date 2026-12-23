"""Reads one of Rex.app's update feeds and prints the newest release as JSON.

The feeds are the ones Rex.app itself checks for updates: stable, and preview, which ships Rex
servers before they're stable and lists the stable builds too. Each release's notes name the Rex
server version it bundles, such as "Rex 1.0.1 (`<commit>`)", which is what the API depends on.
`preview` says whether that version is a pre-release, such as 1.1.0-preview.2, whichever feed
listed it.

Usage: python3 latest_rex.py [--channel stable|preview] [FEED_FILE]
       (reads the channel's live feed without FEED_FILE; the channel defaults to stable)
"""

import json
import re
import sys
import urllib.request
import xml.etree.ElementTree as ET

FEEDS = {
    "stable": "https://dl.superlogical.com/public/rex-app/stable/appcast.xml",
    "preview": "https://dl.superlogical.com/public/rex-app/preview/appcast.xml",
}
SPARKLE = "{http://www.andymatuschak.org/xml-namespaces/sparkle}"


def read_feed(channel, path=None):
    if path:
        with open(path, "rb") as f:
            return f.read()
    req = urllib.request.Request(FEEDS[channel], headers={"User-Agent": "rex-rs-update-check"})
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
        "preview": bool(m and "-" in m.group(1)),
        "published": item.findtext("pubDate"),
        "dmg_url": enclosure.get("url") if enclosure is not None else None,
        "notes": notes.strip(),
    }


def parse_args(argv):
    channel, path = "stable", None
    args = list(argv)
    while args:
        arg = args.pop(0)
        if arg == "--channel":
            if not args or args[0] not in FEEDS:
                raise SystemExit(f"--channel takes one of: {', '.join(FEEDS)}")
            channel = args.pop(0)
        elif path is None:
            path = arg
        else:
            raise SystemExit(__doc__)
    return channel, path


if __name__ == "__main__":
    channel, path = parse_args(sys.argv[1:])
    info = latest(read_feed(channel, path))
    info["channel"] = channel
    if not info["server_version"] or not info["dmg_url"]:
        raise SystemExit(f"couldn't read the server version or download from the feed: {info}")
    print(json.dumps(info))
