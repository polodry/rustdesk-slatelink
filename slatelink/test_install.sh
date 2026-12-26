#!/usr/bin/env bash
# Exercise the actual installer against a disposable home and failed user manager.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export HOME="$tmp/home" PATH="$tmp/bin:$PATH"
base="$HOME/.local/opt/rustdesk-slatelink"
mkdir -p "$tmp"/{bin,app/services} "$base"/{good,older}
ln -s "$base/good" "$base/current"
ln -s "$base/older" "$base/previous"
cp install.sh "$tmp/"
touch "$tmp/app/services/slatelink-agent.service"
for name in rustdesk slatelink-host; do
    printf '#!/bin/sh\nexit 0\n' > "$tmp/app/$name"
done
printf '#!/bin/sh\nexit 1\n' > "$tmp/bin/systemctl"
chmod +x "$tmp"/app/{rustdesk,slatelink-host} "$tmp/bin/systemctl"
if bash "$tmp/install.sh"; then exit 1; fi
[[ $(readlink "$base/current") == "$base/good" ]]
[[ $(readlink "$base/previous") == "$base/older" ]]
[[ -z $(find "$base" -name 'release.*') ]]

# A service that was active before the update fails after the switch.
cat > "$tmp/bin/systemctl" <<'STUB'
#!/bin/sh
case "$*" in
  *is-active*slatelink-agent*) exit 0;;
  *is-active*) exit 3;;
  *restart*slatelink-agent*)
    current=$(readlink "$HOME/.local/opt/rustdesk-slatelink/current")
    case "$current" in */good) touch "$HOME/recovered"; exit 0;; *) exit 1;; esac;;
esac
exit 0
STUB
if bash "$tmp/install.sh"; then exit 1; fi
[[ $(readlink "$base/current") == "$base/good" ]]
[[ -f "$HOME/recovered" ]]

# Simulate a successful server restart followed by a failed desktop update.
# Keep every privileged operation inside the fixture.
mkdir -p "$tmp"/{system/good,drop,app/data,app/lib,app/files}
ln -s "$tmp/system/good" "$tmp/system/current"
echo old > "$tmp/drop/50-rustlink.conf"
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
[[ $(cat "$tmp/drop/50-rustlink.conf") == old ]]
