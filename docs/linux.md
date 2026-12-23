# Running Genshin Helper on Linux

> **Experimental, community-maintained (best effort).** The primary maintainer develops and tests
> on Windows only. New Windows features may first arrive on Linux as stubs, until a community
> pull request ports them.

Linux support is a port of the Windows app: same tracking, HUD, web-map sync and hotkeys.
Linux code lives in the `gh-linux` crate and Windows behaviour is unchanged. So far it has been
tested on Hyprland, with the game running through Proton or Wine under XWayland and Firefox
as the browser.

## Requirements

- A Wayland compositor with `wlr-layer-shell` (Hyprland, Sway, KDE Plasma, ...) for the HUD.
- The game running under XWayland. Proton and Wine do this by default; don't use Wine's
  Wayland driver for the game, because capture and hotkeys go through X11.
- A Rust toolchain (stable), plus `python3` for the install script.
- Optional:
  - `pw-play` (PipeWire), `paplay` or `aplay` for sounds.
  - A status bar with a system tray (StatusNotifierItem) for the tray icon.

## Install

```sh
scripts/install_linux.sh
```

The script builds release binaries and installs them to `~/.local/lib/genshin-helper/`.
Set `GH_INSTALL_DIR` to install somewhere else. It also writes the Firefox native-messaging
manifest to `~/.mozilla/native-messaging-hosts/com.genshinhelper.host.json`. When upgrading,
quit Genshin Helper first or restart it afterwards: until it restarts, the browser bridge refuses
the running instance, because its binary file has been replaced. The installer also adds a
Genshin-Helper launcher to the user's desktop applications menu and search. Tagged releases also
publish a generic Linux x86_64 archive and a Fedora 45 RPM. The generic archive needs glibc 2.35
or newer (Ubuntu 22.04+, Debian 12+, Fedora 36+).

On Fedora 45, install the RPM from a tagged release with:

```sh
sudo dnf install ./genshin-helper-*.rpm
```

The RPM installs the binaries under `/usr/bin`, a desktop launcher, and system-wide native
messaging manifests for Firefox, Chrome and Chromium. Other detected browser profiles can be
registered by running `scripts/install_linux.sh` from a source checkout.

The generic Linux archive contains `GenshinHelper`, `GenshinHelperHost`, `LICENSE`,
`THIRD_PARTY_NOTICES.md`, `THIRD_PARTY_LICENSES.md` and the `licenses/` directory.

Start the app with:

```sh
~/.local/lib/genshin-helper/GenshinHelper
```

On first start it downloads map data into `~/.local/share/genshin-helper/data`. Config, cache
and logs also live under `~/.local/share/genshin-helper/`. To refresh the map data by hand,
run `GenshinHelper --sync-data`.

## Browser extension

Install the Mozilla-signed `GenshinHelper-Firefox-v*.xpi` from the project's Releases page
in Firefox, or load the unpacked `extension/` folder in a Chromium-based browser. Check release
files against `SHA256SUMS.txt` first. Run `install_linux.sh` before opening the map: it registers
the Firefox host and detects installed/configured Brave, Chrome, Chromium, Edge, Vivaldi and Opera
profiles for Chromium native messaging. It also registers Firefox-family hosts for detected
LibreWolf, Waterfox, Zen and Floorp installations.

Firefox-family browsers can use separate profile directories; the installer writes their native
host manifests there when it detects the browser. If a browser installed through a custom package
manager still cannot connect, check that browser's native-messaging manifest directory.

Flatpak browsers are not supported. A Flatpak sandbox cannot launch the host binary under
`~/.local/lib/genshin-helper/` without extra filesystem permissions, so `install_linux.sh` does
not register Flatpak browser profiles. Install a native browser package to use the extension.

## Hotkeys

Hotkeys work only while the game window is focused. They use X11 key grabs on XWayland, so
other apps keep their shortcuts.

**Alt+Q (Quick-Switch)** on Hyprland focuses the map browser from the game. Going back from
the browser needs a keybind, because the app cannot see keys pressed in a Wayland window. Add
this to `~/.config/hypr/hyprland.lua` (Hyprland 0.57+):

```lua
hl.bind("ALT + Q", function()
  local w = hl.get_active_window()
  if w and w.xwayland and w.title == "Genshin Impact" then return end
  hl.dispatch(hl.dsp.focus({ window = "title:^Genshin Impact$" }))
end, { non_consuming = true })
```

On other compositors, Alt+Q reports that no browser was found.

## Moving overlays

Press `Alt+F3` in-game to edit the Mini-HUD/Spot Card or Radar position. Hold `Alt` to show the
cursor, then left-drag the overlay; drag a Radar edge to resize it or scroll over the Radar to
zoom (Ctrl+scroll opacity is not available because overlays do not take keyboard focus). Press
`Alt+F3` or `Esc` to finish. Overlays return to click-through mode when editing ends.

### KDE Plasma notes

- **Default shortcut conflicts:** KDE Plasma binds `Alt+F3` (Window Operations Menu), `Alt+F2`
  (KRunner), and ``Alt+` `` (Walk Through Windows of Current Application) in the compositor before
  XWayland sees them, and Linux does not detect desktop shortcut conflicts yet. Rebind those
  actions in the extension popup or in KDE System Settings → Keyboard → Shortcuts.
- **Display scaling:** HUD placement and pointer hit-testing currently assume scale `1` (`100%`).
  On scaled Wayland monitors (`125%`, `150%`, `200%`), overlays may appear oversized or shifted and
  resize edges can be offset.
- **Panels:** Only Hyprland bar reserved zones are subtracted from `work_area`; on KDE, dragging
  the Mini-HUD can place it behind a panel.

## Wish history import

Open the wish history in-game once, then use Wish import in the extension popup. The app finds
the game's web cache through the running game process, so the game must be running.

## Tray icon

The tray icon shows in any bar that supports StatusNotifierItem. For waybar, add `"tray"` to
one of the module lists. Without a tray, use the extension popup or Ctrl+C in the app's
terminal to quit.

## Not supported on Linux

- In-app updates. Pull the repo and run `install_linux.sh` again instead.
- The borderless launcher and the elevated scheduled task.
- Windows OCR.
- Gamepad hotkeys.
- Alt+Q on compositors other than Hyprland.

## Troubleshooting

- **The HUD doesn't show:** the compositor needs `wlr-layer-shell`, and the HUD appears only
  while the game is focused.
- **Hotkeys do nothing:** check that the game runs under XWayland
  (`hyprctl clients` shows `xwayland: 1`).
- **The extension doesn't connect:** open `about:debugging` → This Firefox → Genshin Helper →
  Inspect → Console. Check that the manifest path points to the installed
  `GenshinHelperHost`.
