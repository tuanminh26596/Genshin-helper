#!/usr/bin/env bash
# Build Genshin Helper for Linux and install it for the current user:
#   binaries  -> ~/.local/lib/genshin-helper/ (GenshinHelper, GenshinHelperHost)
#   Firefox   -> ~/.mozilla/native-messaging-hosts/com.genshinhelper.host.json
#   Chromium  -> NativeMessagingHosts/ under detected browser config directories
# Assets are compiled into the binaries; map data is fetched on first start into
# ~/.local/share/genshin-helper/data (or run `GenshinHelper --sync-data`).
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
lib_dir="${GH_INSTALL_DIR:-$HOME/.local/lib/genshin-helper}"
data_home="${XDG_DATA_HOME:-$HOME/.local/share}"
config_home="${XDG_CONFIG_HOME:-$HOME/.config}"
firefox_nm_dir="$HOME/.mozilla/native-messaging-hosts"
host_name="com.genshinhelper.host"
gecko_nm_dirs=("$firefox_nm_dir")
chromium_nm_dirs=()

browser_command_exists() {
    local browser
    for browser in "$@"; do
        if command -v "$browser" >/dev/null 2>&1; then
            return 0
        fi
    done
    return 1
}

add_browser_manifest_dir() {
    local target="$1"
    local -n dirs="$2"
    local dir
    for dir in "${dirs[@]}"; do
        if [[ "$dir" == "$target" ]]; then
            return
        fi
    done
    dirs+=("$target")
}

register_chromium_browser() {
    local config_dir="$1"
    shift
    if [[ -d "$config_dir" ]] || browser_command_exists "$@"; then
        add_browser_manifest_dir "$config_dir/NativeMessagingHosts" chromium_nm_dirs
    fi
}

register_gecko_browser() {
    local profile_dir="$1"
    shift
    if [[ -d "$profile_dir" ]] || browser_command_exists "$@"; then
        add_browser_manifest_dir "$profile_dir/native-messaging-hosts" gecko_nm_dirs
    fi
}

register_chromium_browser "$config_home/BraveSoftware/Brave-Origin" brave brave-browser
register_chromium_browser "$config_home/BraveSoftware/Brave-Browser" brave brave-browser
register_chromium_browser "$config_home/google-chrome" google-chrome google-chrome-stable
register_chromium_browser "$config_home/google-chrome-beta" google-chrome-beta
register_chromium_browser "$config_home/google-chrome-unstable" google-chrome-unstable
register_chromium_browser "$config_home/chromium" chromium chromium-browser
register_chromium_browser "$config_home/microsoft-edge" microsoft-edge microsoft-edge-stable
register_chromium_browser "$config_home/microsoft-edge-beta" microsoft-edge-beta
register_chromium_browser "$config_home/microsoft-edge-dev" microsoft-edge-dev
register_chromium_browser "$config_home/vivaldi" vivaldi vivaldi-stable
register_chromium_browser "$config_home/opera" opera

register_gecko_browser "$HOME/.librewolf" librewolf
register_gecko_browser "$HOME/.waterfox" waterfox
register_gecko_browser "$HOME/.zen" zen-browser zen
register_gecko_browser "$HOME/.floorp" floorp

cargo build --release --manifest-path "$repo/rust/Cargo.toml" -p gh-app -p gh-host
target_dir="$(cargo metadata --format-version 1 --no-deps --manifest-path "$repo/rust/Cargo.toml" |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"

mkdir -p "$lib_dir" "$firefox_nm_dir"
for bin in GenshinHelper GenshinHelperHost; do
    # Copy then rename, so a running instance keeps its old file instead of crashing.
    install -m 755 "$target_dir/release/$bin" "$lib_dir/.$bin.new"
    mv -f "$lib_dir/.$bin.new" "$lib_dir/$bin"
done

icon_path="$lib_dir/genshin-helper.png"
desktop_file="$data_home/applications/genshin-helper.desktop"
install -m 644 "$repo/assets/icons/app_compass_origin.png" "$icon_path"
mkdir -p "$(dirname "$desktop_file")"
python3 - "$lib_dir/GenshinHelper" "$icon_path" "$desktop_file" <<'EOF'
from pathlib import Path
import sys

executable, icon, desktop_file = sys.argv[1:]

def quote_exec_arg(value):
    value = value.replace("%", "%%")
    escaped = "".join("\\" + char if char in '\\\"`$' else char for char in value)
    return f'"{escaped}"'

Path(desktop_file).write_text(
    "[Desktop Entry]\n"
    "Type=Application\n"
    "Name=Genshin-Helper\n"
    "GenericName=Genshin Impact Helper\n"
    "Comment=Map sync and navigation overlay for Genshin Impact\n"
    f"Exec={quote_exec_arg(executable)}\n"
    f"Icon={icon}\n"
    "Terminal=false\n"
    "StartupNotify=false\n"
    "Categories=Game;\n"
    "Keywords=Genshin;HoYoLAB;map;overlay;\n",
    encoding="utf-8",
)
EOF

write_native_host_manifest() {
    local source_manifest="$1"
    local destination="$2"
    python3 - "$source_manifest" "$lib_dir/GenshinHelperHost" "$destination" <<'EOF'
import json, sys
src, host_path, dest = sys.argv[1:]
with open(src, encoding="utf-8") as f:
    manifest = json.load(f)
manifest["path"] = host_path
with open(dest, "w", encoding="utf-8") as f:
    json.dump(manifest, f, indent=2)
    f.write("\n")
EOF
}

write_native_host_manifest \
    "$repo/installer/native_host_manifest.firefox.json" \
    "$firefox_nm_dir/$host_name.json"

for nm_dir in "${gecko_nm_dirs[@]:1}"; do
    mkdir -p "$nm_dir"
    write_native_host_manifest \
        "$repo/installer/native_host_manifest.firefox.json" \
        "$nm_dir/$host_name.json"
done

if (("${#chromium_nm_dirs[@]}" > 0)); then
    for nm_dir in "${chromium_nm_dirs[@]}"; do
        mkdir -p "$nm_dir"
        write_native_host_manifest \
            "$repo/installer/native_host_manifest.json" \
            "$nm_dir/$host_name.json"
    done
fi

echo "Installed to $lib_dir"
echo "Desktop menu entry: $desktop_file"
echo "Firefox native host: $firefox_nm_dir/$host_name.json"
for nm_dir in "${gecko_nm_dirs[@]:1}"; do
    echo "Firefox-family native host: $nm_dir/$host_name.json"
done
if (("${#chromium_nm_dirs[@]}" > 0)); then
    for nm_dir in "${chromium_nm_dirs[@]}"; do
        echo "Chromium-family native host: $nm_dir/$host_name.json"
    done
else
    echo "No Chromium-family browser detected; skipped Chromium native host registration."
fi
if [[ -d "$HOME/.var/app" ]]; then
    echo "Flatpak browsers are not supported by this installer; use a native browser package."
fi
echo "Start the app with: $lib_dir/GenshinHelper"
if pgrep -x GenshinHelper >/dev/null 2>&1; then
    # The host checks /proc/<pid>/exe, which now reads "(deleted)" for the old instance.
    echo "GenshinHelper is running: restart it so the browser bridge accepts the new build."
fi
