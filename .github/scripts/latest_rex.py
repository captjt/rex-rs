"""Reads one of Rex's server release lists and prints its newest release as JSON.

Each channel's list names the newest Rex server on it, the commit it was built from, and an archive
for each platform with its SHA-256. Rex.app bundles a server some time after it's listed here, so
the lists are the first place a new API shows up. `preview` says whether the version is a
pre-release, such as 1.1.0-preview.2, whichever channel listed it.

Usage: python3 latest_rex.py [--channel stable|preview] [LIST_FILE]
       (reads the channel's live list without LIST_FILE; the channel defaults to stable)
"""

import json
import re
import sys
import urllib.request

HOST = "https://blob.superlogical.com/"
CHANNELS = ("stable", "preview")
# The archive to test: macOS, with both architectures in each program.
ARCHIVE = "rex-darwin-universal.zip"


def read_list(channel, path=None):
    if path:
        with open(path, "rb") as f:
            return f.read()
    url = f"{HOST}api/releases/rex/{channel}"
    req = urllib.request.Request(url, headers={"User-Agent": "rex-rs-update-check"})
    with urllib.request.urlopen(req, timeout=30) as resp:
        return resp.read()


def latest(release_list):
    """The newest release. The workflow puts these values in shell commands and an issue, so
    anything that doesn't look as expected is refused."""
    release = json.loads(release_list)

    def field(source, name, pattern):
        value = source.get(name)
        if not isinstance(value, str) or not re.fullmatch(pattern, value):
            raise SystemExit(f"the release list has an unexpected {name}: {value!r}")
        return value

    version = field(release, "version", r"\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?")
    archive = next((a for a in release.get("artifacts") or [] if a.get("filename") == ARCHIVE), None)
    if archive is None:
        raise SystemExit(f"Rex {version} has no {ARCHIVE}")
    return {
        "server_version": version,
        "server_commit": field(release, "commit", r"[0-9a-f]{40}"),
        "preview": "-" in version,
        "published": field(release, "createdAt", r"[0-9T:.Z+-]+"),
        "archive_url": field(archive, "downloadUrl", re.escape(HOST) + r"[0-9A-Za-z./_-]+"),
        "archive_sha256": field(archive, "sha256", r"[0-9a-f]{64}"),
    }


def parse_args(argv):
    channel, path = "stable", None
    args = list(argv)
    while args:
        arg = args.pop(0)
        if arg == "--channel":
            if not args or args[0] not in CHANNELS:
                raise SystemExit(f"--channel takes one of: {', '.join(CHANNELS)}")
            channel = args.pop(0)
        elif path is None:
            path = arg
        else:
            raise SystemExit(__doc__)
    return channel, path


if __name__ == "__main__":
    channel, path = parse_args(sys.argv[1:])
    print(json.dumps({**latest(read_list(channel, path)), "channel": channel}))
