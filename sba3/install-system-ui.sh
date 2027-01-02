#!/usr/bin/env bash
# Optional system integration for hosts already running the RustDesk service.
# Install only a reviewed, trusted release. The user agents remain unprivileged.
set -euo pipefail
cd -- "$(dirname -- "$0")"
[[ $EUID == 0 && -x app/rustdesk && -x /usr/bin/rustdesk ]]
[[ -n ${SUDO_USER:-} && $SUDO_USER != root && ${SUDO_UID:-} =~ ^[0-9]+$ ]] || {
    echo "Run sudo ./install-system-ui.sh from the desktop account." >&2
    exit 1
}
# A service its owner stopped is updated but stays stopped.
running=false
if systemctl is-active --quiet rustdesk; then running=true; fi
base=/usr/local/share/sba3
drop=/etc/systemd/system/rustdesk.service.d
install -d -m755 "$base" "$drop"
stage=$(mktemp -d "$base/build.XXXXXXXX")
cp -R --no-preserve=ownership app/{rustdesk,data,lib,files} "$stage/"
chown -hR root:root "$stage"
chmod -R u=rwX,go=rX "$stage"
if command -v restorecon >/dev/null; then restorecon -R "$stage"; fi
"$stage/rustdesk" --version
if [[ ! -L "$base/current" ]]; then
    [[ $("$stage/rustdesk" --version) == $(/usr/bin/rustdesk --version) ]]
fi
previous=$(readlink "$base/current" || true)
override="$drop/50-sba3.conf"
if [[ -f "$override" ]]; then cp -p "$override" "$stage/prior.conf"; fi
rollback() {
    if [[ -n "$previous" ]]; then
        ln -s "$previous" "$stage.restore"
        mv -Tf "$stage.restore" "$base/current"
    else
        rm -f "$base/current"
    fi
    if [[ -f "$stage/prior.conf" ]]; then
        cp -p "$stage/prior.conf" "$override"
    else
        rm -f "$override"
    fi
    systemctl daemon-reload
    if $running; then systemctl restart rustdesk; fi
}
trap rollback EXIT
ln -s "$stage" "$stage.link"
mv -Tf "$stage.link" "$base/current"
cat > "$drop/50-sba3.conf" <<UNIT
[Service]
ExecStart=
ExecStart=$base/current/rustdesk --service
UNIT
systemctl daemon-reload
server_ready() {
    for attempt in {1..15}; do
        if systemctl is-active --quiet rustdesk; then
            for pid in $(pgrep -x rustdesk || true); do
                if [[ $(readlink "/proc/$pid/exe" || true) == "$stage/rustdesk" ]] &&
                    grep -azqx -- '--server' "/proc/$pid/cmdline"; then
                    return 0
                fi
            done
        fi
        sleep 1
    done
    return 1
}
if $running; then
    systemctl restart rustdesk
    server_ready
fi
runtime="/run/user/$SUDO_UID"
runuser -u "$SUDO_USER" -- env XDG_RUNTIME_DIR="$runtime" \
    DBUS_SESSION_BUS_ADDRESS="unix:path=$runtime/bus" ./install.sh --user-stage
trap - EXIT
rm -f "$stage/prior.conf"
# The names before the rename to Sba3. 50-sba3.conf already overrides the old unit file.
if [[ -f "$drop/50-rustlink.conf" ]]; then
    rm -f "$drop/50-rustlink.conf"
    systemctl daemon-reload
fi
if [[ $(readlink /usr/local/bin/rustlink || true) == /usr/local/share/rustlink/* ]]; then
    rm -f /usr/local/bin/rustlink
    ln -sfn "$base/current/rustdesk" /usr/local/bin/sba3
fi
echo "Sba3 system and user components updated together."
