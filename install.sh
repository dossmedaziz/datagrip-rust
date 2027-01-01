#!/usr/bin/env bash
# Build Burrow and install it for the current user (no root needed).
#   ./install.sh            install
#   ./install.sh --remove   uninstall (saved connections are kept)
set -euo pipefail
cd "$(dirname "$0")"
bin="$HOME/.local/bin/burrow"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
entry="$data/applications/burrow.desktop"
icon="$data/icons/hicolor/scalable/apps/burrow.svg"
# Desktops trust an existing icon cache, so a new icon stays invisible until it is rebuilt.
refresh_icons() {
  local theme="$data/icons/hicolor"
  [ -d "$theme" ] || return 0
  touch "$theme" # a cache older than its folder is ignored
  if [ -f "$theme/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null; then
    gtk-update-icon-cache -qft "$theme" || true
  fi
}
if [ "${1:-}" = "--remove" ]; then
  rm -f "$bin" "$entry" "$icon"
  refresh_icons
  echo "Removed. Your connections are still in ~/.config/burrow"
  exit 0
fi
cargo build --release
install -Dm755 target/release/burrow "$bin"
install -Dm644 assets/burrow.svg "$icon"
mkdir -p "$(dirname "$entry")"
cat > "$entry" <<D
[Desktop Entry]
Type=Application
Name=Burrow
Comment=PostgreSQL, MySQL and SQLite client
Exec=$bin
Icon=burrow
Categories=Development;Database;
StartupWMClass=burrow
D
refresh_icons
echo "Installed $bin. Find Burrow in your applications menu."
