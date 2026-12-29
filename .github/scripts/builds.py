"""Reports how the released crate did against each build of Rex that the update watcher tested.

RESULTS is a directory holding each build's build.json (from latest_rex.py) and the compat.json
that `cargo xtask compat --json` wrote, if it finished. `actions/download-artifact` places each
artifact in a subdirectory when several match a pattern, and directly in RESULTS when only one
does, so both layouts are accepted.

Usage: python3 builds.py table RESULTS              a Markdown table of every build
       python3 builds.py broken RESULTS VERSION     the builds of a server version that don't work
       python3 builds.py compat-path RESULTS VER    path to one compat.json for VER (prefers macOS)
       python3 builds.py report RESULTS [--dry-run] make sure an issue names each broken build
"""

import json
import os
import subprocess
import sys
from pathlib import Path


# As the workflow's analyze job creates them.
LABELS = (
    ("rex-update", "1D76DB", "A new Rex release"),
    ("breaking", "B60205", "A Rex release breaks rex-rs"),
)


def load(results):
    builds = []
    root = Path(results)
    if root.exists():
        for path in sorted(root.rglob("build.json")):
            build = json.loads(path.read_text())
            compat = path.with_name("compat.json")
            build["compat_path"] = str(compat) if compat.is_file() else None
            try:
                build["compat"] = json.loads(compat.read_text())[0]
            except (OSError, ValueError, IndexError):
                build["compat"] = {}
            builds.append(build)
    builds.sort(key=lambda b: (b.get("id", ""), b.get("name", "")))
    return builds


def verdict(build):
    """Whether the crate works with the build, and a few words on how. `None` means the check
    didn't finish, such as after a failed download. That fails the run, and says nothing about the
    crate."""
    compat = build["compat"]
    live = compat.get("live") or {}
    result = compat.get("result")
    if result == "incompatible":
        return False, "refused the crate's API revision"
    if result not in ("exact", "translated") or not live:
        return None, "the check didn't finish"
    ran = live["passed"] + live["failed"]
    if live["failed"]:
        return False, f"{live['failed']} of {ran} live tests fail"
    how = "same API revision" if result == "exact" else "newer API, translated"
    return True, f"{how}, {live['passed']} of {ran} live tests pass"


def row(build):
    works, how = verdict(build)
    mark = {True: "✅", False: "❌", None: "❔"}[works]
    return f"| {build['name']} | {build['server_version']} | {mark} {how} |"


def table(builds):
    if not builds:
        return "_No build checks uploaded a result in this run._"
    return "\n".join(["| Build | Server | Released crate |", "| --- | --- | --- |", *map(row, builds)])


def compat_path(builds, version):
    """Picks one finished compat.json for `version`, preferring the macOS standalone server."""
    matching = [b for b in builds if b.get("server_version") == version and b.get("compat_path") and b["compat"]]
    matching.sort(key=lambda b: (b.get("id") != "server-macos", b.get("id", "")))
    return matching[0]["compat_path"] if matching else ""


def gh(*args):
    return subprocess.run(["gh", *args], check=True, stdout=subprocess.PIPE, text=True).stdout


def report(builds, dry_run):
    """A server version has one issue. A broken build that it doesn't report yet, such as a Rex.app
    that bundles the server later, is added as a comment. The build's ❌ row is what keeps the
    daily runs from repeating it."""
    broken = [b for b in builds if verdict(b)[0] is False]
    if not broken:
        print("no build that finished its check is broken")
        return
    repo = os.environ["GITHUB_REPOSITORY"]
    listed = gh("issue", "list", "--repo", repo, "--state", "all", "--label", "rex-update", "--limit", "500",
                "--json", "number,title,body,comments")
    issues = json.loads(listed)
    for version in sorted({b["server_version"] for b in broken}):
        # The title says "Rex VERSION released: …" or "Rex VERSION breaks rex-rs".
        issue = next((i for i in issues if i["title"].startswith(f"Rex {version} ")), None)
        said = "" if issue is None else "\n".join([issue["body"], *(c["body"] for c in issue["comments"])])
        reported = [line for line in said.splitlines() if "❌" in line]
        new = [b for b in broken
               if b["server_version"] == version and not any(f"| {b['name']} |" in line for line in reported)]
        if not new:
            print(f"Rex {version}: #{issue['number']} already reports every broken build")
            continue
        body = f"The released crate doesn't work with:\n\n{table(new)}\n"
        for b in new:
            failures = (b["compat"].get("live") or {}).get("failures") or []
            if failures:
                body += f"\nFailing on {b['name']}:\n\n" + "".join(f"- `{f}`\n" for f in failures)
        body += f"\nSee [the run]({os.environ['RUN_URL']}).\n"
        if dry_run:
            where = "a new issue" if issue is None else f"a comment on #{issue['number']}"
            print(f"dry run: this would be {where} for Rex {version}:\n\n{body}")
            continue
        for label, color, description in LABELS:
            gh("label", "create", label, "--repo", repo, "--force", "--color", color, "--description", description)
        if issue is None:
            print(gh("issue", "create", "--repo", repo, "--title", f"Rex {version} breaks rex-rs",
                     "--label", "rex-update,breaking", "--body", body))
        else:
            print(gh("issue", "comment", str(issue["number"]), "--repo", repo, "--body", body))
            gh("issue", "edit", str(issue["number"]), "--repo", repo, "--add-label", "breaking")


def main(argv):
    if len(argv) == 2 and argv[0] == "table":
        print(table(load(argv[1])))
    elif len(argv) == 3 and argv[0] == "broken":
        print("\n".join(b["name"] for b in load(argv[1]) if b["server_version"] == argv[2] and verdict(b)[0] is False))
    elif len(argv) == 3 and argv[0] == "compat-path":
        print(compat_path(load(argv[1]), argv[2]))
    elif len(argv) in (2, 3) and argv[0] == "report" and argv[2:] in ([], ["--dry-run"]):
        builds = load(argv[1])
        if not builds:
            print(f"no builds in {argv[1]}")
            return
        report(builds, dry_run=len(argv) == 3)
    else:
        raise SystemExit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
