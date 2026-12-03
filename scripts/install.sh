#!/bin/sh
# Install etcher-rs on Linux from the latest GitHub Release.
#
#   curl -fsSL https://raw.githubusercontent.com/dickhfchan/etcher-rs/main/scripts/install.sh | sh
#
# Picks the right package for this machine:
#   apt/dpkg systems (Ubuntu, Debian, Mint, Pop!_OS)  -> .deb
#   dnf/yum/zypper systems (Fedora, RHEL, openSUSE)   -> .rpm
#   anything else                                      -> .AppImage in ~/.local/bin
# Every download is checked against the release's SHA256SUMS.
#
# Options (also settable as environment variables):
#   --version vX.Y.Z   install that release instead of the newest   (ETCHER_RS_VERSION)
#   --appimage         use the AppImage even if a package manager is found (ETCHER_RS_FORMAT=appimage)
#   --dry-run          print what would be installed, change nothing
set -eu

REPO="dickhfchan/etcher-rs"
VERSION=${ETCHER_RS_VERSION:-}
FORMAT=${ETCHER_RS_FORMAT:-}
DRY_RUN=0

say() { printf '==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

while [ $# -gt 0 ]; do
    case "$1" in
        --version) [ $# -ge 2 ] || die "--version needs a value"; VERSION=$2; shift 2 ;;
        --version=*) VERSION=${1#*=}; shift ;;
        --appimage) FORMAT=appimage; shift ;;
        --dry-run) DRY_RUN=1; shift ;;
        -h|--help) echo "usage: install.sh [--version vX.Y.Z] [--appimage] [--dry-run]"; exit 0 ;;
        *) die "unknown option: $1 (try --help)" ;;
    esac
done

# --- platform ---------------------------------------------------------------
[ "$(uname -s)" = Linux ] || die "this installer is for Linux; macOS builds are not published yet"
case "$(uname -m)" in
    x86_64|amd64) ;;
    *) die "only x86_64 builds are published (this machine is $(uname -m))" ;;
esac

if command -v curl >/dev/null 2>&1; then
    fetch() { curl -fsSL --retry 3 -o "$2" "$1"; }
    fetch_stdout() { curl -fsSL --retry 3 "$1"; }
elif command -v wget >/dev/null 2>&1; then
    fetch() { wget -q -O "$2" "$1"; }
    fetch_stdout() { wget -q -O - "$1"; }
else
    die "need curl or wget"
fi
command -v sha256sum >/dev/null 2>&1 || die "need sha256sum (coreutils)"

if [ "$(id -u)" -eq 0 ]; then
    SUDO=""
elif command -v sudo >/dev/null 2>&1; then
    SUDO="sudo"
else
    SUDO=""
fi

if [ -z "$FORMAT" ]; then
    if command -v apt-get >/dev/null 2>&1 && command -v dpkg >/dev/null 2>&1; then
        FORMAT=deb
    elif command -v dnf >/dev/null 2>&1 || command -v yum >/dev/null 2>&1 || command -v zypper >/dev/null 2>&1; then
        FORMAT=rpm
    else
        FORMAT=appimage
    fi
fi
case "$FORMAT" in deb|rpm|appimage) ;; *) die "ETCHER_RS_FORMAT must be deb, rpm or appimage" ;; esac
if [ "$FORMAT" != appimage ] && [ "$(id -u)" -ne 0 ] && [ -z "$SUDO" ]; then
    say "sudo not found; falling back to the AppImage"
    FORMAT=appimage
fi

# --- release ----------------------------------------------------------------
# /releases/latest skips pre-releases, and every 0.x release is one, so take
# the newest entry from the full list instead.
if [ -z "$VERSION" ]; then
    VERSION=$(fetch_stdout "https://api.github.com/repos/$REPO/releases?per_page=1" \
        | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1) || true
    [ -n "$VERSION" ] || die "could not find a release of $REPO (GitHub API unreachable or rate-limited?)"
fi
case "$VERSION" in v*) ;; *) VERSION="v$VERSION" ;; esac
BASE="https://github.com/$REPO/releases/download/$VERSION"

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT INT TERM

say "etcher-rs $VERSION ($FORMAT)"
fetch "$BASE/SHA256SUMS" "$TMP/SHA256SUMS" || die "release $VERSION not found (or it has no SHA256SUMS)"

case "$FORMAT" in
    deb) pattern='\.deb$' ;;
    rpm) pattern='\.rpm$' ;;
    appimage) pattern='\.AppImage$' ;;
esac
ASSET=$(awk '{print $2}' "$TMP/SHA256SUMS" | sed 's/^\*//' | grep -E "$pattern" | head -n 1) || true
[ -n "$ASSET" ] || die "release $VERSION has no $FORMAT build"

if [ "$DRY_RUN" -eq 1 ]; then
    say "would download $BASE/$ASSET"
    exit 0
fi

say "downloading $ASSET"
fetch "$BASE/$ASSET" "$TMP/$ASSET" || die "download failed"
(cd "$TMP" && grep -E "[ *]$ASSET\$" SHA256SUMS | sha256sum -c --quiet -) \
    || die "checksum mismatch for $ASSET; not installing"
say "checksum OK"

# --- install ----------------------------------------------------------------
case "$FORMAT" in
    deb)
        say "installing with apt (may ask for your password)"
        $SUDO apt-get install -y "$TMP/$ASSET"
        ;;
    rpm)
        say "installing the rpm (may ask for your password)"
        if command -v dnf >/dev/null 2>&1; then
            $SUDO dnf install -y "$TMP/$ASSET"
        elif command -v zypper >/dev/null 2>&1; then
            $SUDO zypper --non-interactive install --allow-unsigned-rpm "$TMP/$ASSET"
        else
            $SUDO yum install -y "$TMP/$ASSET"
        fi
        ;;
    appimage)
        BIN_DIR=${XDG_BIN_HOME:-$HOME/.local/bin}
        mkdir -p "$BIN_DIR"
        install -m 755 "$TMP/$ASSET" "$BIN_DIR/etcher-rs"
        say "installed $BIN_DIR/etcher-rs"
        case ":$PATH:" in
            *":$BIN_DIR:"*) ;;
            *) say "note: $BIN_DIR is not on your PATH; add it, or run $BIN_DIR/etcher-rs directly" ;;
        esac
        if ! ldconfig -p 2>/dev/null | grep -q 'libfuse\.so\.2'; then
            say "note: AppImages need FUSE 2 (e.g. 'sudo apt install libfuse2'); without it, run with --appimage-extract-and-run"
        fi
        ;;
esac

if ! command -v pkexec >/dev/null 2>&1; then
    say "note: pkexec (polkit) was not found; flashing needs it to ask for your password"
fi
if [ "$FORMAT" = appimage ]; then
    say "done. Run: $BIN_DIR/etcher-rs"
else
    say "done. Launch etcher-rs from your app menu."
fi
