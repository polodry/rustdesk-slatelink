#!/usr/bin/env bash
# Optional system integration for hosts already running the RustDesk service.
# Install only a reviewed, trusted release. The user agents remain unprivileged.
set -euo pipefail
cd -- "$(dirname -- "$0")"
[[ $EUID == 0 && -x app/rustdesk && -x /usr/bin/rustdesk ]]
systemctl is-active --quiet rustdesk
base=/usr/local/share/rustlink
drop=/etc/systemd/system/rustdesk.service.d
install -d -m755 "$base" "$drop"
stage=$(mktemp -d "$base/build.XXXXXXXX")
cp -R --no-preserve=ownership app/{rustdesk,data,lib,files} "$stage/"
chown -hR root:root "$stage"
chmod -R u=rwX,go=rX "$stage"
if command -v restorecon >/dev/null; then restorecon -R "$stage"; fi
[[ $("$stage/rustdesk" --version) == $(/usr/bin/rustdesk --version) ]]
previous=$(readlink "$base/current" || true)
ln -s "$stage" "$stage.link"
mv -Tf "$stage.link" "$base/current"
cat > "$drop/50-rustlink.conf" <<UNIT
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
if ! systemctl restart rustdesk || ! server_ready; then
    if [[ -n "$previous" ]]; then
        ln -sfn "$previous" "$base/current"
    else
        rm -f "$drop/50-rustlink.conf"
    fi
    systemctl daemon-reload
    systemctl restart rustdesk
    exit 1
fi
echo 'System UI installed. Run ./install.sh as your desktop user.'
