#!/bin/sh
# Build release installers for the current platform (or $TARGET):
#   macOS: etcher-rs.app + .dmg    Linux: .deb, .rpm, .AppImage
# Output: target/<triple>/release/bundle/
#
# etcher-helper is bundled as a Tauri "sidecar" (bundle.externalBin), which
# Tauri expects at crates/etcher-gui/binaries/etcher-helper-<triple>. That
# config lives in tauri.bundle.conf.json so plain `cargo build` doesn't need it.
set -eu
cd "$(dirname "$0")/.."

TRIPLE=${TARGET:-$(rustc -vV | sed -n 's/^host: //p')}
EXT=""
case "$TRIPLE" in *windows*) EXT=".exe" ;; esac

echo "==> building etcher-helper for $TRIPLE"
cargo build --release --locked -p etcher-helper --target "$TRIPLE"
mkdir -p crates/etcher-gui/binaries
cp "target/$TRIPLE/release/etcher-helper$EXT" "crates/etcher-gui/binaries/etcher-helper-$TRIPLE$EXT"

echo "==> bundling the app"
cd crates/etcher-gui
# CI=true keeps the dmg step from scripting Finder (needs Automation permission).
CI=${CI:-true} cargo tauri build --target "$TRIPLE" --config tauri.bundle.conf.json "$@"

echo "==> done: target/$TRIPLE/release/bundle/"
