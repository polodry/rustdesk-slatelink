#!/usr/bin/env bash
# Arguments: extracted upstream deb root, matching Flutter AOT bundle, host release directory, output directory.
set -euo pipefail
cd "$(dirname "$0")/.."
src=$1
aot=$2
host=$3
out=$4
name=rustdesk-slatelink-linux-x86_64
mkdir -p "$out"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
bundle=$tmp/$name
app=$bundle/app
mkdir -p "$bundle"
cp -a "$src/usr/share/rustdesk" "$app"
cp "$aot/lib/libapp.so" "$app/lib/"
cp -a "$aot/flutter_assets/." "$app/data/flutter_assets/"
cp -a "$src/usr/lib/rustdesk/." "$app/lib/"
cp "$src/usr/share/icons/hicolor/256x256/apps/rustdesk.png" "$app/"
cp -a slatelink/services "$app/"
cp LICENCE "$app/"
cp slatelink/install.sh slatelink/install-system-ui.sh "$bundle/"
cp "$host"/slatelink-{host,kvm} "$app/"
cp slatelink/slatelink-panel/slatelink_*.py "$app/"
chmod +x "$app"/slatelink_{gui,agent}.py
ln -s slatelink_gui.py "$app/slatelink-gui"
ln -s slatelink_agent.py "$app/slatelink-agent"
tar czf "$out/$name.tar.gz" -C "$tmp" "$name"
