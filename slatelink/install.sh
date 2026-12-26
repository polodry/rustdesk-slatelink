#!/usr/bin/env bash
# Per-user install. Leave the system RustDesk login service and its policy intact.
set -euo pipefail
cd -- "$(dirname -- "$0")"
[[ $(uname -m) == x86_64 && $EUID != 0 ]] || { echo "Run as a desktop user on Linux x86-64." >&2; exit 1; }
if [[ ${1:-} != --user-stage && -L /usr/local/share/rustlink/current &&
      -f /etc/systemd/system/rustdesk.service.d/50-rustlink.conf && -x ./install-system-ui.sh ]]; then
    exec sudo ./install-system-ui.sh
fi
prefix="$HOME/.local"
base="$prefix/opt/rustdesk-slatelink"
mkdir -p "$base" "$prefix/bin" "$prefix/share/applications" "$HOME/.config/systemd/user"
stage=$(mktemp -d "$base/release.XXXXXXXX")
switched=false
cleanup() {
    if $switched; then
        if [[ -n "$old" ]]; then
            ln -s "$old" "$stage/restore"
            mv -Tf "$stage/restore" "$base/current"
        else
            rm -f "$base/current"
        fi
        if (( ${#active[@]} )); then systemctl --user restart "${active[@]}" || true; fi
    fi
    if [[ $(readlink "$base/current" || true) != "$stage/app" ]]; then
        rm -rf -- "$stage"
    fi
}
trap cleanup EXIT
cp -a app "$stage/"
"$stage/app/rustdesk" --version
"$stage/app/slatelink-host" --help >/dev/null
launcher="$base/current/rustdesk"
if [[ -x /usr/local/share/rustlink/current/rustdesk && -f /etc/systemd/system/rustdesk.service.d/50-rustlink.conf ]]; then
    launcher=/usr/local/share/rustlink/current/rustdesk
fi
ln -sfn "$launcher" "$prefix/bin/rustdesk-slatelink"
cat > "$prefix/share/applications/rustdesk-slatelink.desktop" <<DESKTOP
[Desktop Entry]
Name=RustLink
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
old=$(readlink "$base/current" || true)
active=()
if [[ -n "$old" ]]; then
    for unit in slatelink-agent slatelink-kvm; do
        if systemctl --user is-active --quiet "$unit"; then active+=("$unit"); fi
    done
fi
ln -s "$stage/app" "$stage/current"
mv -Tf "$stage/current" "$base/current"
switched=true
if (( ${#active[@]} )); then
    healthy() {
        systemctl --user restart "${active[@]}" || return 1
        sleep 2
        for unit in "${active[@]}"; do
            systemctl --user is-active --quiet "$unit" || return 1
        done
    }
    if ! healthy; then
        echo "New SlateLink processes failed startup checks. Restoring previous release." >&2
        exit 1
    fi
fi
if [[ -n "$old" ]]; then ln -sfn "$old" "$base/previous"; fi
trap - EXIT
echo "Installed RustDesk SlateLink. Start it from your application menu."
echo "For first-time setup, review the services before enabling them with systemctl --user enable --now slatelink-agent slatelink-kvm"
