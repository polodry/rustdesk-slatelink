#!/usr/bin/env bash
# Per-user install. Leave the system RustDesk login service and its policy intact.
set -euo pipefail
cd -- "$(dirname -- "$0")"
[[ $(uname -m) == x86_64 && $EUID != 0 ]] || { echo "Run as a desktop user on Linux x86-64." >&2; exit 1; }
prefix="$HOME/.local"
base="$prefix/opt/rustdesk-slatelink"
mkdir -p "$base" "$prefix/bin" "$prefix/share/applications" "$HOME/.config/systemd/user"
stage=$(mktemp -d "$base/release.XXXXXXXX")
cp -a app "$stage/"
"$stage/app/rustdesk" --version
"$stage/app/slatelink-host" --help >/dev/null
if [[ -L "$base/current" ]]; then
    ln -sfn "$(readlink "$base/current")" "$base/previous"
fi
ln -s "$stage/app" "$stage/current"
mv -Tf "$stage/current" "$base/current"
launcher="$base/current/rustdesk"
if [[ -x /usr/local/share/rustlink/current/rustdesk && -f /etc/systemd/system/rustdesk.service.d/50-rustlink.conf ]]; then
    launcher=/usr/local/share/rustlink/current/rustdesk
fi
ln -sfn "$launcher" "$prefix/bin/rustdesk-slatelink"
cat > "$prefix/share/applications/rustdesk-slatelink.desktop" <<DESKTOP
[Desktop Entry]
Name=RustLink (RustDesk + SlateLink)
StartupWMClass=rustdesk-slatelink
Keywords=RustLink;RustDesk;SlateLink;
Comment=Remote desktop and SlateLink display settings
Exec="$prefix/bin/rustdesk-slatelink"
Icon=$base/current/rustdesk.png
Type=Application
Terminal=false
Categories=Network;RemoteAccess;
DESKTOP
# Upgrade known SlateLink links together. Leave custom installations alone.
for name in host kvm agent gui; do
    path="$prefix/bin/slatelink-$name"
    if [[ -L "$path" ]]; then
        case "$(readlink "$path")" in
            "$prefix/lib/slatelink/slatelink-kvm"|\
            "$prefix/lib/slatelink/slatelink-host"|\
            "$HOME/Projects/slatelink/slatelink-panel/slatelink_agent.py"|\
            "$HOME/Projects/rustdesk-slatelink/slatelink/slatelink-panel/slatelink_agent.py")
                ln -sfn "$base/current/slatelink-$name" "$path" ;;
        esac
    elif [[ ! -e "$path" ]]; then
        ln -s "$base/current/slatelink-$name" "$path"
    fi
done
for unit in app/services/*.service; do
    dest="$HOME/.config/systemd/user/${unit##*/}"
    if [[ ! -e "$dest" && ! -L "$dest" ]]; then install -m644 "$unit" "$dest"; fi
done
systemctl --user daemon-reload
echo "Installed RustDesk SlateLink. Start it from your application menu."
echo "For first-time setup, review the services before enabling them with systemctl --user enable --now slatelink-agent slatelink-kvm"
