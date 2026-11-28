#!/bin/bash
# Rebase the neo-local patches onto the newest upstream claw-server release, build, install
# as version 0.0.999 and restart BrowserOS neo. Usage: neo-local/update.sh [tag]
set -euo pipefail
cd "$(dirname "$0")/.."
git fetch -q upstream --tags
TAG=${1:-$(git tag -l 'claw-server/v*' --sort=-v:refname | head -1)}
echo "rebasing onto $TAG"
git rebase --onto "$TAG" "$(git merge-base HEAD "$TAG")" neo-local
cd packages/browseros-agent
cargo build --release -p claw-server
B=target/release/browseros-claw-server-rs
[ "$($B --version)" = "0.0.999" ] || { echo "binary is not 0.0.999"; exit 1; }
S="$HOME/Library/Application Support/BrowserClaw/.browseros/BrowserClawServer"
osascript -e 'quit app "BrowserOS neo"'
for i in $(seq 1 90); do pgrep -f "BrowserOS neo.app/Contents/MacOS" >/dev/null || break; sleep 1; done
pgrep -f "BrowserOS neo.app/Contents/MacOS" >/dev/null && { echo "neo did not quit"; exit 1; }
mkdir -p "$S/versions/0.0.999/resources/bin"
cp "$B" "$S/versions/0.0.999/resources/bin/browseros-claw-server"
codesign -s - -f "$S/versions/0.0.999/resources/bin/browseros-claw-server"
printf '0.0.999' > "$S/current_version"
open -a "BrowserOS neo"
echo "installed $TAG + neo-local"
