#!/usr/bin/env bash
set -euo pipefail

PURGE=0
USER_ONLY=0
for argument in "$@"; do
    case "$argument" in
        --purge) PURGE=1 ;;
        --user) USER_ONLY=1 ;;
        --help|-h)
            echo "Usage: ./uninstall.sh [--user] [--purge]"
            echo "  --user   remove the programs from ~/.local/bin"
            echo "  --purge  also remove ~/.local/state/niruremote and ~/.cache/niruremote"
            exit 0
            ;;
        *) echo "uninstall.sh: unknown option: $argument" >&2; exit 1 ;;
    esac
done

remove_path() {
    if [ -e "$1" ] || [ -L "$1" ]; then
        if [ -w "$(dirname "$1")" ]; then
            rm -f "$1"
        elif command -v sudo >/dev/null 2>&1; then
            sudo rm -f "$1"
        elif command -v doas >/dev/null 2>&1; then
            doas rm -f "$1"
        else
            echo "uninstall.sh: root, sudo or doas is required to remove $1" >&2
            exit 1
        fi
        echo "Removed $1"
    fi
}

PROGRAMS="niruremote niruremote-viewer niruremote-desktop"

# Stop own desktops first so nothing keeps running from a removed binary.
for desktop in "$HOME/.local/bin/niruremote-desktop" /usr/local/bin/niruremote-desktop; do
    if [ -x "$desktop" ]; then
        "$desktop" stop all >/dev/null 2>&1 || true
        break
    fi
done

for name in $PROGRAMS; do
    if [ "$USER_ONLY" = 1 ]; then
        remove_path "$HOME/.local/bin/$name"
    else
        remove_path "/usr/local/bin/$name"
        if [ -L "$HOME/.local/bin/$name" ]; then
            rm -f "$HOME/.local/bin/$name"
            echo "Removed $HOME/.local/bin/$name"
        fi
    fi
done

if [ "$PURGE" = 1 ]; then
    rm -rf "$HOME/.local/state/niruremote" "$HOME/.cache/niruremote"
    echo "Removed local state and cache"
else
    echo "Preserved local state in ~/.local/state/niruremote and ~/.cache/niruremote"
    echo "Use --purge to remove them explicitly."
fi
