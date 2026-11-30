#!/bin/sh
# Render the UI offscreen (macOS WebKit, same engine as Tauri on macOS) with a
# fake backend and write PNGs: preview/out/ui-<scenario>.png
set -e
cd "$(dirname "$0")"
mkdir -p out
[ snap -nt snap.swift ] || swiftc -O snap.swift -o snap
./snap ../ui/index.html "$PWD/mock.js" "$PWD/out/ui" ${@:-empty ready picker flashing finished} 2>/dev/null | grep wrote
