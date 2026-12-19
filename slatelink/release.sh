#!/usr/bin/env bash
# Run from the fork checkout after reviewing and testing both signed-off builds.
set -euo pipefail
tag=${1:?supply a slatelink- release tag}
[[ "$tag" =~ ^slatelink-[0-9A-Za-z._-]+$ ]]
dir=$(realpath "${2:?directory containing the Linux bundle and signed APK}")
repo=polodry/rustdesk-slatelink
head=$(git rev-parse HEAD)
[[ "$(gh api "repos/$repo/commits/slatelink" --jq .sha)" == "$head" ]]
cd "$dir"
files=(rustdesk-slatelink-linux-x86_64.tar.gz rustdesk-slatelink-android-arm64.apk)
sha256sum "${files[@]}" > SHA256SUMS
gh release create "$tag" --repo "$repo" --target "$head" --draft --title "RustDesk SlateLink ${tag#slatelink-}" \
  --notes "Install the signed APK on Android 13+ (ARM64). On Fedora or CachyOS x86-64, extract the archive and run ./install.sh as your desktop user. See the fork README for pairing, host requirements and limitations." \
  "${files[@]}" SHA256SUMS
gh release edit "$tag" --repo "$repo" --draft=false --latest
