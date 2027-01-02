#!/usr/bin/env bash
# Per-user install. Leave the system RustDesk login service and its policy intact.
set -euo pipefail
cd -- "$(dirname -- "$0")"
[[ $(uname -m) == x86_64 && $EUID != 0 ]] || { echo "Run as a desktop user on Linux x86-64." >&2; exit 1; }
if [[ ${1:-} != --user-stage && -x ./install-system-ui.sh ]] && {
    [[ -L /usr/local/share/sba3/current && -f /etc/systemd/system/rustdesk.service.d/50-sba3.conf ]] ||
    # The names before the rename to Sba3.
    [[ -L /usr/local/share/rustlink/current && -f /etc/systemd/system/rustdesk.service.d/50-rustlink.conf ]]
}; then
    exec sudo ./install-system-ui.sh
fi
prefix="$HOME/.local"
base="$prefix/opt/sba3"
mkdir -p "$base" "$prefix/bin" "$prefix/share/applications" "$HOME/.config/systemd/user"
stage=$(mktemp -d "$base/release.XXXXXXXX")
switched=false
old=
active=()
legacy=()
copied=()
cleanup() {
    if $switched; then
        if [[ -n "$old" ]]; then
            ln -s "$old" "$stage/restore"
            mv -Tf "$stage/restore" "$base/current"
        else
            rm -f "$base/current"
        fi
        if (( ${#legacy[@]} )); then
            systemctl --user disable --now sba3-agent sba3-kvm || true
        elif (( ${#active[@]} )); then
            systemctl --user restart "${active[@]}" || true
        fi
    fi
    # The old version carries on with its own settings; a later try must copy them afresh.
    if (( ${#copied[@]} )); then rm -rf -- "${copied[@]}"; fi
    if (( ${#legacy[@]} )); then systemctl --user start "${legacy[@]}" || true; fi
    if [[ $(readlink "$base/current" || true) != "$stage/app" ]]; then
        rm -rf -- "$stage"
    fi
}
trap cleanup EXIT
cp -a app "$stage/"
"$stage/app/rustdesk" --version
"$stage/app/sba3-host" --help >/dev/null
launcher="$base/current/rustdesk"
if [[ -x /usr/local/share/sba3/current/rustdesk && -f /etc/systemd/system/rustdesk.service.d/50-sba3.conf ]]; then
    launcher=/usr/local/share/sba3/current/rustdesk
fi
ln -sfn "$launcher" "$prefix/bin/sba3"
cat > "$prefix/share/applications/sba3.desktop" <<DESKTOP
[Desktop Entry]
Name=Sba3
StartupWMClass=sba3
Keywords=Sba3;RustDesk;remote;tablet;
Comment=Remote desktop, tablet display and device sharing
Exec="$prefix/bin/sba3"
Icon=$base/current/rustdesk.png
Type=Application
Terminal=false
Categories=Network;RemoteAccess;
DESKTOP
cat > "$prefix/share/applications/sba3-url.desktop" <<DESKTOP
[Desktop Entry]
Name=Sba3
Type=Application
NoDisplay=true
Exec="$prefix/bin/sba3" %u
MimeType=x-scheme-handler/rustdesk;
DESKTOP
# Leave custom installations alone.
for name in host kvm agent gui; do
    path="$prefix/bin/sba3-$name"
    if [[ ! -e "$path" && ! -L "$path" ]]; then ln -s "$base/current/sba3-$name" "$path"; fi
done
for unit in app/services/*.service; do
    dest="$HOME/.config/systemd/user/${unit##*/}"
    if [[ ! -e "$dest" && ! -L "$dest" ]]; then install -m644 "$unit" "$dest"; fi
done
systemctl --user daemon-reload
old=$(readlink "$base/current" || true)
# First install over RustLink/SlateLink: take over its running services, settings and pairings.
# The old files stay in place, so the previous version still works if this one does not.
if [[ -z "$old" ]]; then
    for unit in slatelink-agent slatelink-kvm; do
        if systemctl --user is-active --quiet "$unit"; then
            legacy+=("$unit")
            active+=("sba3-${unit#slatelink-}")
        fi
    done
    if (( ${#legacy[@]} )); then systemctl --user stop "${legacy[@]}"; fi
fi
for parent in "$HOME/.config" "$HOME/.cache"; do
    if [[ -d "$parent/slatelink" && ! -e "$parent/sba3" ]]; then
        copied+=("$parent/sba3")
        cp -a "$parent/slatelink" "$parent/sba3"
        rm -f "$parent/sba3/rustlink-invite"
        if [[ -f "$parent/sba3/rustlink-devices.json" ]]; then
            mv "$parent/sba3/rustlink-devices.json" "$parent/sba3/sba3-devices.json"
        fi
        if [[ -f "$parent/sba3/config.json" ]]; then
            sed -i 's/SLATELINK-1/SBA3-1/g' "$parent/sba3/config.json"
        fi
    fi
done
if [[ -n "$old" ]]; then
    for unit in sba3-agent sba3-kvm; do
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
        echo "New Sba3 processes failed startup checks. Restoring previous release." >&2
        exit 1
    fi
fi
if [[ -n "$old" ]]; then ln -sfn "$old" "$base/previous"; fi
trap - EXIT
if (( ${#legacy[@]} )); then
    systemctl --user enable "${active[@]}"
    systemctl --user disable "${legacy[@]}" || true
fi
# Only what the old installer created. A link that points elsewhere is the user's own.
for path in "$prefix"/bin/{rustdesk-slatelink,slatelink-{host,kvm,agent,gui}}; do
    case "$(readlink "$path" || true)" in
        "$prefix/opt/rustdesk-slatelink/"*|/usr/local/share/rustlink/*) rm -f "$path" ;;
    esac
done
rm -f "$prefix"/share/applications/{rustdesk-slatelink,rustlink-url}.desktop \
    "$HOME"/.config/systemd/user/slatelink-{agent,kvm}.service
if [[ -f "$HOME/.config/mimeapps.list" ]]; then
    sed -i 's/\brustlink-url\.desktop\b/sba3-url.desktop/' "$HOME/.config/mimeapps.list"
fi
systemctl --user daemon-reload
echo "Installed Sba3. Start it from your application menu."
echo "For first-time setup, review the services before enabling them with systemctl --user enable --now sba3-agent sba3-kvm"
