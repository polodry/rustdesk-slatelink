#!/usr/bin/env bash
# Arguments: extracted upstream deb root, matching Flutter AOT bundle, host release directory, output directory.
set -euo pipefail
cd "$(dirname "$0")/.."
src=$1
aot=$2
host=$3
out=$4
name=sba3-linux-x86_64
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
cp -a sba3/services "$app/"
cp LICENCE "$app/"
cp sba3/install.sh sba3/install-system-ui.sh "$bundle/"
cp "$host"/sba3-{host,kvm} "$app/"
cp sba3/sba3-panel/sba3_*.py "$app/"
chmod +x "$app"/sba3_{gui,agent}.py
ln -s sba3_gui.py "$app/sba3-gui"
ln -s sba3_agent.py "$app/sba3-agent"
tar czf "$out/$name.tar.gz" -C "$tmp" "$name"
