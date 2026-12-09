#!/usr/bin/env bash
set -euo pipefail

MODE=system
PREFIX=
FORCE_BUILD=0
TMP=

usage() {
    cat <<EOF
Usage: ./install.sh [--user|--system|--prefix DIR] [--build]

  --system        Install to /usr/local/bin (default, may use sudo)
  --user          Install to ~/.local/bin
  --prefix DIR    Install to DIR
  --build         Force a local cargo build
  --help          Show this help

The installer installs three programs: niruremote (CLI and host side),
niruremote-viewer (the viewer window) and niruremote-desktop (own desktops
on a host). They must stay in one directory. It changes no firewall and
listens on no port. Run \`niruremote setup\` after.
EOF
}

cleanup() {
    [ -z "$TMP" ] || rm -rf "$TMP"
}
trap cleanup EXIT

while [ "$#" -gt 0 ]; do
    case "$1" in
        --user) MODE=user ;;
        --system) MODE=system ;;
        --prefix)
            [ "$#" -ge 2 ] || { echo "install.sh: --prefix needs a directory" >&2; exit 1; }
            MODE=prefix
            PREFIX=$2
            shift
            ;;
        --build) FORCE_BUILD=1 ;;
        --help|-h) usage; exit 0 ;;
        *) echo "install.sh: unknown option: $1" >&2; usage >&2; exit 1 ;;
    esac
    shift
done

SCRIPT_DIR=$(unset CDPATH; cd -- "$(dirname -- "$0")" && pwd)
cd "$SCRIPT_DIR"

# The version comes from this checkout (or NIRUREMOTE_VERSION), read after the
# cd so the installer works from any directory and never guesses an old one.
VERSION=${NIRUREMOTE_VERSION:-}
if [ -z "$VERSION" ] && [ -f Cargo.toml ]; then
    VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
fi
if [ -z "$VERSION" ]; then
    echo "install.sh: cannot determine the niruremote version (set NIRUREMOTE_VERSION)" >&2
    exit 1
fi

PROGRAMS="niruremote niruremote-viewer niruremote-desktop"

download_binary() {
    local base="https://github.com/nirucon/niruremote/releases/download/v${VERSION}"
    command -v sha256sum >/dev/null 2>&1 || {
        echo "install.sh: sha256sum is required to verify the release binaries" >&2
        exit 1
    }
    TMP=$(mktemp -d "${TMPDIR:-/tmp}/niruremote-install.XXXXXX")
    echo "Downloading prebuilt niruremote $VERSION ..."
    local name
    for name in SHA256SUMS $PROGRAMS; do
        if command -v curl >/dev/null 2>&1; then
            curl -fsSL --retry 3 -o "$TMP/$name" "$base/$name"
        elif command -v wget >/dev/null 2>&1; then
            wget -qO "$TMP/$name" "$base/$name"
        else
            echo "install.sh: curl or wget is required to download the release binaries" >&2
            exit 1
        fi
    done
    local expected actual
    for name in $PROGRAMS; do
        expected=$(awk -v n="$name" '$2 == n || $2 == "*" n { print $1; exit }' "$TMP/SHA256SUMS")
        actual=$(sha256sum "$TMP/$name" | awk '{print $1}')
        if [ -z "$expected" ] || [ "$expected" != "$actual" ]; then
            echo "install.sh: $name failed SHA-256 verification" >&2
            exit 1
        fi
        chmod +x "$TMP/$name"
    done
    SRC=$TMP
}

fresh_build() {
    local dir=$1 name newer
    for name in $PROGRAMS; do
        [ -x "$dir/$name" ] || return 1
        newer=$(find "$SCRIPT_DIR/src" "$SCRIPT_DIR/desktop/src" "$SCRIPT_DIR/Cargo.toml" \
            "$SCRIPT_DIR/Cargo.lock" -newer "$dir/$name" -print -quit 2>/dev/null || true)
        [ -z "$newer" ] || return 1
    done
}

# SRC: the directory that holds all three programs.
SRC=
if [ "$FORCE_BUILD" = 1 ]; then
    command -v cargo >/dev/null 2>&1 || {
        echo "install.sh: cargo is required for --build" >&2
        exit 1
    }
    echo "Building niruremote $VERSION ..."
    cargo build --release --locked --workspace
    SRC=$SCRIPT_DIR/target/release
elif [ -x "$SCRIPT_DIR/niruremote" ] && [ -x "$SCRIPT_DIR/niruremote-viewer" ]; then
    SRC=$SCRIPT_DIR
elif fresh_build "$SCRIPT_DIR/target/release"; then
    SRC=$SCRIPT_DIR/target/release
else
    download_binary
fi

for name in $PROGRAMS; do
    [ -x "$SRC/$name" ] || { echo "install.sh: no runnable $name in $SRC" >&2; exit 1; }
done

as_root() {
    if [ "$(id -u)" -eq 0 ]; then
        "$@"
        return
    fi
    if command -v sudo >/dev/null 2>&1; then
        sudo "$@"
        return
    fi
    if command -v doas >/dev/null 2>&1; then
        doas "$@"
        return
    fi
    echo "install.sh: root, sudo or doas is required to write /usr/local/bin" >&2
    exit 1
}

install_into() {
    local dir=$1 name
    shift
    for name in $PROGRAMS; do
        "$@" install -Dm755 "$SRC/$name" "$dir/$name"
        echo "Installed $dir/$name"
    done
}

install_system() {
    if [ "$(id -u)" -eq 0 ] || [ -w /usr/local/bin ]; then
        install_into /usr/local/bin
    else
        install_into /usr/local/bin as_root
    fi
    # NIRUX extras detect installed extras in ~/.local/bin. Keep user-visible
    # symlinks even when the real programs live in /usr/local/bin.
    mkdir -p "$HOME/.local/bin"
    local name
    for name in $PROGRAMS; do
        ln -sf "/usr/local/bin/$name" "$HOME/.local/bin/$name"
    done
    echo "Symlinked them in $HOME/.local/bin"
}

install_user() {
    install_into "$HOME/.local/bin"
    case ":$PATH:" in
        *":$HOME/.local/bin:"*) ;;
        *) echo "Note: add $HOME/.local/bin to PATH for non-login SSH sessions." ;;
    esac
}

case "$MODE" in
    system) install_system ;;
    user) install_user ;;
    prefix) install_into "$PREFIX" ;;
esac

cat <<EOF

Next steps:
  niruremote setup                     # check this machine (dummy X driver, PipeWire, FreeRDP)
  niruremote probe --json              # inspect the local X11 session
  niruremote peers --refresh           # on the machine you sit at
  niruremote connect HOST              # see HOST's screen over Tailscale + SSH
  niruremote connect HOST --kind desktop   # an own desktop on HOST
EOF
