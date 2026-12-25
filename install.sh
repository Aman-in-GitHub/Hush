#!/bin/sh
set -eu

main() {
    if [ "$(uname -sm)" != "Linux x86_64" ]; then
        echo "Hush needs Linux on a 64-bit Intel or AMD computer." >&2
        exit 1
    fi

    repo="Aman-in-GitHub/Hush"
    assets="https://raw.githubusercontent.com/$repo/HEAD/assets"
    data="${XDG_DATA_HOME:-$HOME/.local/share}"
    app="$HOME/AppImages/Hush.AppImage"
    icon="$data/icons/hicolor/scalable/apps/hush.svg"
    entry="$data/applications/hush.desktop"

    command="\"$app\""
    if ! command -v fusermount3 >/dev/null && ! command -v fusermount >/dev/null; then
        command="env APPIMAGE_EXTRACT_AND_RUN=1 $command"
    fi

    echo "Installing Hush..."
    mkdir -p "$(dirname "$app")" "$(dirname "$icon")" "$(dirname "$entry")"
    curl -fL --progress-bar -o "$app.part" "https://github.com/$repo/releases/latest/download/Hush-x86_64.AppImage"
    curl -fsSL -o "$icon" "$assets/hush.svg"
    curl -fsSL -o "$entry" "$assets/hush.desktop"
    sed -i "s|^Exec=.*|Exec=$command|; s|^Icon=.*|Icon=$icon|" "$entry"
    chmod +x "$app.part"
    mv "$app.part" "$app"
    echo "Done. Open Hush from your app menu."
}

main
