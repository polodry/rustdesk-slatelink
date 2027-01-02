#!/usr/bin/env bash
# Exercise the actual installer against a disposable home and failed user manager.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export HOME="$tmp/home" PATH="$tmp/bin:$PATH"
base="$HOME/.local/opt/sba3"
mkdir -p "$tmp"/{bin,app/services} "$base"/{good,older}
ln -s "$base/good" "$base/current"
ln -s "$base/older" "$base/previous"
cp install.sh "$tmp/"
touch "$tmp/app/services/sba3-agent.service"
for name in rustdesk sba3-host; do
    printf '#!/bin/sh\nexit 0\n' > "$tmp/app/$name"
done
printf '#!/bin/sh\nexit 1\n' > "$tmp/bin/systemctl"
chmod +x "$tmp"/app/{rustdesk,sba3-host} "$tmp/bin/systemctl"
if bash "$tmp/install.sh"; then exit 1; fi
[[ $(readlink "$base/current") == "$base/good" ]]
[[ $(readlink "$base/previous") == "$base/older" ]]
[[ -z $(find "$base" -name 'release.*') ]]

# A service that was active before the update fails after the switch.
cat > "$tmp/bin/systemctl" <<'STUB'
#!/bin/sh
case "$*" in
  *is-active*sba3-agent*) exit 0;;
  *is-active*) exit 3;;
  *restart*sba3-agent*)
    current=$(readlink "$HOME/.local/opt/sba3/current")
    case "$current" in */good) touch "$HOME/recovered"; exit 0;; *) exit 1;; esac;;
esac
exit 0
STUB
if bash "$tmp/install.sh"; then exit 1; fi
[[ $(readlink "$base/current") == "$base/good" ]]
[[ -f "$HOME/recovered" ]]

# First install over SlateLink: settings move, its services are replaced and its links go.
legacy="$tmp/legacy"
mkdir -p "$legacy"/.config/{slatelink,systemd/user} "$legacy"/.local/{bin,opt/rustdesk-slatelink/current}
echo '{"output": "SLATELINK-1"}' > "$legacy/.config/slatelink/config.json"
echo '[]' > "$legacy/.config/slatelink/rustlink-devices.json"
echo 'x-scheme-handler/rustdesk=rustlink-url.desktop' > "$legacy/.config/mimeapps.list"
touch "$legacy/.config/systemd/user/slatelink-agent.service"
ln -s "$legacy/.local/opt/rustdesk-slatelink/current/slatelink-agent" "$legacy/.local/bin/slatelink-agent"
ln -s /opt/mine "$legacy/.local/bin/slatelink-gui"
cat > "$tmp/bin/systemctl" <<'STUB'
#!/bin/sh
echo "$*" >> "$HOME/calls"
case "$*" in
  *is-active*slatelink-agent*) exit 0;;
  *is-active*sba3-agent*) exit "$NEW_AGENT";;
  *is-active*) exit 3;;
esac
exit 0
STUB
if NEW_AGENT=1 HOME="$legacy" bash "$tmp/install.sh"; then exit 1; fi
tail -1 "$legacy/calls" | grep -qx -- '--user start slatelink-agent'
[[ -L "$legacy/.local/bin/slatelink-agent" && -f "$legacy/.config/systemd/user/slatelink-agent.service" ]]
[[ ! -e "$legacy/.local/opt/sba3/current" && ! -e "$legacy/.config/sba3" ]]
NEW_AGENT=0 HOME="$legacy" bash "$tmp/install.sh"
grep -qx -- '--user enable sba3-agent' "$legacy/calls"
grep -qx -- '--user disable slatelink-agent' "$legacy/calls"
grep -q SBA3-1 "$legacy/.config/sba3/config.json"
[[ -f "$legacy/.config/sba3/sba3-devices.json" && -f "$legacy/.config/slatelink/rustlink-devices.json" ]]
[[ ! -L "$legacy/.local/bin/slatelink-agent" && -L "$legacy/.local/bin/slatelink-gui" ]]
grep -qx 'x-scheme-handler/rustdesk=sba3-url.desktop' "$legacy/.config/mimeapps.list"
cp "$tmp/app/rustdesk" "$tmp/bin/systemctl"

# Simulate a successful server restart followed by a failed desktop update.
# Keep every privileged operation inside the fixture.
mkdir -p "$tmp"/{system/good,drop,app/data,app/lib,app/files}
ln -s "$tmp/system/good" "$tmp/system/current"
echo old > "$tmp/drop/50-sba3.conf"
sed -e '/^\[\[ \$EUID == 0/d' \
    -e "s|^base=.*|base=$tmp/system|" -e "s|^drop=.*|drop=$tmp/drop|" \
    -e '/^server_ready() {/,/^}/c server_ready() { return 0; }' \
    install-system-ui.sh > "$tmp/system-test.sh"
for tool in systemctl chown restorecon; do
    cp "$tmp/app/rustdesk" "$tmp/bin/$tool"
done
cat > "$tmp/bin/runuser" <<'STUB'
#!/bin/sh
touch "$HOME/user-stage"
exit 1
STUB
chmod +x "$tmp/bin/runuser"
if SUDO_USER=desktop SUDO_UID=1000 bash "$tmp/system-test.sh"; then exit 1; fi
[[ -f "$HOME/user-stage" ]]
[[ $(readlink "$tmp/system/current") == "$tmp/system/good" ]]
[[ $(cat "$tmp/drop/50-sba3.conf") == old ]]
