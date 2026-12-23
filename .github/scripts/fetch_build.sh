#!/usr/bin/env bash
# Downloads one of the builds latest_rex.py lists, refuses it unless it's really Rex's, and adds its
# server to GITHUB_ENV as REX_BIN.
#
# Usage: fetch_build.sh BUILD_JSON   (needs REX_TEAM_ID and RUNNER_TEMP)
set -euo pipefail

url="$(jq -r .url <<<"$1")"
sha256="$(jq -r '.sha256 // empty' <<<"$1")"
file="$RUNNER_TEMP/${url##*/}"
dir="$RUNNER_TEMP/rex-build"
mkdir -p "$dir"

curl -fsSL --retry 3 -A rex-rs-update-check -o "$file" "$url"
if [ -n "$sha256" ]; then
  echo "$sha256  $file" | shasum -a 256 -c -
fi

signed_by_rex() {
  codesign --verify --deep --strict "$1"
  local team
  team="$(codesign -dv "$1" 2>&1 | sed -n 's/^TeamIdentifier=//p')"
  if [ "$team" != "$REX_TEAM_ID" ]; then
    echo "::error::$1 is signed by team '$team', not $REX_TEAM_ID"
    exit 1
  fi
}

case "$file" in
  *.zip)
    unzip -q "$file" -d "$dir"
    case "$(jq -r .server_version <<<"$1")" in
      # Rex signs this archive's programs from 1.1 on. Before that, as on Linux, only the checksum
      # vouches for them.
      1.0.*) [ -n "$sha256" ] || { echo "::error::no checksum for $url"; exit 1; } ;;
      # The server starts the network helpers beside it, so they're checked too.
      *) for program in "$dir"/*; do signed_by_rex "$program"; done ;;
    esac
    bin="$dir/rex"
    ;;
  *.tar.gz)
    # Linux programs aren't signed; the checksum is what vouches for them.
    [ -n "$sha256" ] || { echo "::error::no checksum for $url"; exit 1; }
    tar -xzf "$file" -C "$dir"
    bin="$(find "$dir" -type f -name rex | head -1)"
    ;;
  *.dmg)
    mnt="$RUNNER_TEMP/rex-dmg"
    hdiutil attach -nobrowse -readonly -mountpoint "$mnt" "$file" >/dev/null
    cp -R "$(find "$mnt" -maxdepth 1 -name '*.app' | head -1)" "$dir/Rex.app"
    hdiutil detach "$mnt" >/dev/null
    bin="$dir/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex"
    signed_by_rex "$dir/Rex.app"
    signed_by_rex "$bin"
    ;;
  *) echo "::error::don't know how to unpack $url"; exit 1 ;;
esac

"$bin" version
echo "REX_BIN=$bin" >>"$GITHUB_ENV"
