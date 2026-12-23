"""Prints a channel's newest Rex server release, and every build of Rex the channel ships now, as JSON.

Rex reaches people two ways, which this reads from two places:

- Rex's server release list names the newest server, with an archive for each platform and its
  SHA-256. A new API shows up here first.
- Rex.app's update feed names the newest app. Its notes say which server it bundles, such as
  "Rex 1.0.1 (`<commit>`)", often an older one than the list's.

`preview` says whether the newest server is a pre-release, such as 1.1.0-preview.2, whichever
channel listed it. `builds` holds what to test: the server for macOS and Linux, and Rex.app.

Usage: python3 latest_rex.py [--channel stable|preview] [LIST_FILE FEED_FILE]
       (reads the channel's live list and feed without files; the channel defaults to stable)
"""

import json
import re
import sys
import urllib.request
import xml.etree.ElementTree as ET

HOST = "https://blob.superlogical.com/"
LIST = HOST + "api/releases/rex/{}"
FEED = "https://dl.superlogical.com/public/rex-app/{}/appcast.xml"
SPARKLE = "{http://www.andymatuschak.org/xml-namespaces/sparkle}"
CHANNELS = ("stable", "preview")

VERSION = r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.]+)?"
COMMIT = r"[0-9a-f]{40}"
DOWNLOAD = re.escape(HOST) + r"[0-9A-Za-z./_-]+"

# The server archives to test. GitHub's Intel macOS pool reliably has runners, and the macOS
# archive and Rex.app hold universal binaries.
MAC_RUNNER = "macos-15-intel"
SERVERS = (
    ("server-macos", "macOS", "rex-darwin-universal.zip", MAC_RUNNER),
    ("server-linux", "Linux", "rex-linux-amd64.tar.gz", "ubuntu-latest"),
)


def checked(what, value, pattern):
    """The workflow puts these values in shell commands and issues, so anything that doesn't look
    as expected is refused."""
    if not isinstance(value, str) or not re.fullmatch(pattern, value):
        raise SystemExit(f"unexpected {what}: {value!r}")
    return value


def server_release(release_list):
    release = json.loads(release_list)
    version = checked("server version", release.get("version"), VERSION)
    archives = {a.get("filename"): a for a in release.get("artifacts") or []}
    builds = []
    for build_id, platform, filename, runner in SERVERS:
        archive = archives.get(filename)
        if archive is None:
            raise SystemExit(f"Rex {version} has no {filename}")
        builds.append({
            "id": build_id,
            "name": f"Rex server {version} for {platform}",
            "server_version": version,
            "runner": runner,
            "url": checked("archive address", archive.get("downloadUrl"), DOWNLOAD),
            "sha256": checked("archive checksum", archive.get("sha256"), r"[0-9a-f]{64}"),
        })
    return {
        "server_version": version,
        "server_commit": checked("server commit", release.get("commit"), COMMIT),
        "preview": "-" in version,
        "published": checked("publish time", release.get("createdAt"), r"[0-9T:.Z+-]+"),
        "builds": builds,
    }


def app_build(feed):
    def number(item):
        v = item.findtext(f"{SPARKLE}version") or ""
        return int(v) if re.fullmatch(r"[0-9]+", v) else 0

    items = ET.fromstring(feed).findall("./channel/item")
    if not items:
        raise SystemExit("Rex.app's feed lists no releases")
    item = max(items, key=number)
    bundled = re.search(rf"Rex ({VERSION}) \(`{COMMIT}`\)", item.findtext("description") or "")
    if not bundled:
        raise SystemExit(f"Rex.app build {number(item)} doesn't say which server it bundles")
    version = checked("app version", item.findtext(f"{SPARKLE}shortVersionString"), VERSION)
    enclosure = item.find("enclosure")
    return {
        "id": "app-macos",
        "name": f"Rex.app {version} (build {number(item)})",
        "server_version": bundled.group(1),
        "runner": MAC_RUNNER,
        "url": checked("app address", None if enclosure is None else enclosure.get("url"), DOWNLOAD + r"\.dmg"),
        # The feed has no checksum. The signature says the app is Rex's.
        "sha256": None,
    }


def read(url):
    req = urllib.request.Request(url, headers={"User-Agent": "rex-rs-update-check"})
    with urllib.request.urlopen(req, timeout=30) as resp:
        return resp.read()


def main(argv):
    channel = "stable"
    if argv[:1] == ["--channel"]:
        if len(argv) < 2 or argv[1] not in CHANNELS:
            raise SystemExit(f"--channel takes one of: {', '.join(CHANNELS)}")
        channel, argv = argv[1], argv[2:]
    if len(argv) not in (0, 2):
        raise SystemExit(__doc__)
    if argv:
        release_list, feed = (open(path, "rb").read() for path in argv)
    else:
        release_list, feed = read(LIST.format(channel)), read(FEED.format(channel))
    release = server_release(release_list)
    release["builds"].append(app_build(feed))
    release["channel"] = channel
    print(json.dumps(release))


if __name__ == "__main__":
    main(sys.argv[1:])
