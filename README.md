<div align="center">
  <img src="extension/icons/icon128.png" alt="Genshin-Helper Icon" width="92" height="92" />
  <h1>Genshin-Helper</h1>
  <p><strong>100% Passive Computer Vision Map Sync, 60 fps Live Radar &amp; 360° Navigation Overlay for HoYoLAB, AppSample &amp; Kongying Tavern</strong></p>
  <p>
    <strong>English</strong> | <a href="README.vi.md">Tiếng Việt</a>
  </p>
  <p>
    <a href="https://github.com/tuanminh26596/Genshin-helper/releases"><img src="https://img.shields.io/badge/release-v5.9.1-38bdf8?style=flat-square" alt="Release v5.9.1"></a>
    <a href="https://github.com/tuanminh26596/Genshin-helper/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/tuanminh26596/Genshin-helper/ci.yml?branch=main&label=CI&style=flat-square" alt="CI"></a>
    <img src="https://img.shields.io/badge/platform-Windows%2010%2F11%20x64%20%7C%20Linux%20(Wayland%2FX11)-0ea5e9?style=flat-square" alt="Windows 10/11 x64 | Linux (Wayland/X11)">
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-22c55e?style=flat-square" alt="MIT License"></a>
    <a href="https://discord.gg/DdA4qyvqH3"><img src="https://img.shields.io/badge/Discord-Join%20Community-5865F2?style=flat-square&logo=discord&logoColor=white" alt="Discord Community"></a>
    <a href="https://ko-fi.com/minmories"><img src="https://img.shields.io/badge/Ko--fi-minmories-FF5E5B?style=flat-square&logo=kofi&logoColor=white" alt="Ko-fi"></a>
  </p>
  <p>
    <img src="docs/media/demo-v57-en.gif" alt="Genshin-Helper v5.9.1 demo: 60 Hz Web Map Sync, M-Map Route Overlay, Live Radar + Guide Card, Mobile LAN Companion, and 100% Passive CV proof" width="800" />
    <br/>
    <sub><em>60 Hz Web Map Sync · M-Map Route Overlay · Live Radar &amp; Guide Card · Mobile LAN Companion · ~2% CPU 100% Passive CV</em></sub>
  </p>
  <p>
    <a href="https://github.com/tuanminh26596/Genshin-helper/releases/latest"><strong>⬇ Download Setup v5.9.1 (~8.6 MB)</strong></a>
    &nbsp;·&nbsp;
    <a href="https://tuanminh26596.github.io/Genshin-helper/?lang=en"><strong>📖 Illustrated Encyclopedia</strong></a>
    &nbsp;·&nbsp;
    <a href="#supported-interactive-maps">Supported Maps</a>
    &nbsp;·&nbsp;
    <a href="#quick-start">Quick Start</a>
    &nbsp;·&nbsp;
    <a href="#hotkeys">Hotkeys</a>
    &nbsp;·&nbsp;
    <a href="#quick-troubleshooting">Troubleshooting</a>
    &nbsp;·&nbsp;
    <a href="https://discord.gg/DdA4qyvqH3">Discord Support</a>
    &nbsp;·&nbsp;
    <a href="#support-the-project">☕ Support / Donate</a>
  </p>
</div>

---

## Supported Interactive Maps

**Genshin-Helper** works natively across **all three major community interactive maps** — and includes a built-in **6-Direction Cross-Map Progress Importer** (`HoYoLAB ↔ AppSample ↔ Kongying`) with **1-click Undo Rollback** inside **Extension Popup → Tab 2 (Tools)**:

| Interactive Map | Live 60 Hz Sync & Radar | Built-in Farming Routes | Mark & Guide Tips (`Alt+F` / `Alt+H` / `Alt+N`) | 6-Way Progress Sync |
| --- | :---: | :---: | :---: | :---: |
| [**HoYoLAB Interactive Map**](https://act.hoyolab.com/ys/app/interactive-map/index.html#/map/2) | ✅ Full | ✅ Full | ✅ Official + Community | ✅ Source & Target |
| [**AppSample Genshin Map**](https://genshin-impact-map.appsample.com/#/) | ✅ Full | ✅ Native Routes | ✅ Auto-synced + Comments | ✅ Source & Target |
| [**Kongying Tavern v3**](https://v3.yuanshen.site/#/) *(yuanshen.site)* | ✅ Full | ➖ Via Web Map | ✅ Auto-synced + Images | ✅ Source & Target |

---

## Key Features (`v5.9.1`)

**Genshin-Helper** is a local-only, **100% passive Computer Vision** companion for **Genshin Impact (Windows 10/11 x64)** — pure Rust (`0` external DLLs, `~2%` CPU, `0%` in Standby) that tracks your real-time position & 360° camera without reading game memory, injecting DLLs, or sending fake inputs.

- **Multi-Map Live Sync, 4-Corner Target Reticle & Manual Floor Lock:** Instant 60 Hz sync across HoYoLAB, AppSample & Kongying Tavern with a crisp 4-corner target reticle on the locked pin and **`Shift + Right-Click`** (or *Set location* button) to snap position / lock underground floors manually.
- **Floating Live Radar (60 fps, ``Alt + ` ``) & M-Map Route Overlay:** Radar is default OFF (`0%` CPU/RAM) with official pin icons, 360° camera cone, filter sync, and colored route polylines; M-Map projects active farming routes directly onto fullscreen in-game Map (`M`).
- **Capture-Ready Mini-HUD & Multi-Tip Guide Card (`Alt + H` / `Alt + N`):** 360° click-through Mini-HUD and proximity Guide Card (press `Alt + N` to cycle multiple community tips & screenshots on every map) with OBS / Screenshot / NVIDIA `Alt + F9` visibility toggle.
- **Controller / Gamepad Support (Xbox, PlayStation & Switch):** Read-only `XInput 1.4` + Overlapped HID (`DualSense`, `DualShock 4`, `Switch Pro` & `SDL_GameControllerDB`) with auto-detected shrunk controller HUD (`~0.835×`), M-Map controller parity, and live combo recording in **Popup → Tab 3 → Controller**.
- **Automatic Windows HDR Capture & 60 Hz Multi-Floor Tracking:** Auto-detects HDR displays (`IDXGIOutput6` + 16-bit WGC tonemapping, GDI `SRCCOPY` fallback on SDR), hybrid SIFT + Wiener phase correlation + 0.5× structural Surface ↔ Underground detection, and offline RootSIFT full-Teyvat relocation.
- **Mobile LAN Companion (`:8766`), Signed Firefox `.xpi` & Verified Updater:** Scan Wi-Fi QR for 1:1 mobile map + quick mark; Mozilla-signed `.xpi` for Firefox 140+; FIPS 180-4 `SHA256SUMS.txt` + GitHub build-provenance attestation and zero-UAC Scheduled Task (`GenshinHelper_Elevated`).

| In-Game Mini-HUD, Guide Card & Live Radar Route | 100% Passive CV Proof (~2% CPU · 181 MB RAM) |
| :---: | :---: |
| <img src="docs/media/v57-radar-guide-en.jpg" alt="In-game Mini-HUD, Guide Card, and Floating Live Radar with Route Overlay" width="100%" /><br/><sub>360° Mini-HUD, Guide Card (<code>Alt + H</code>) &amp; colored Route Path on Live Radar</sub> | <img src="docs/media/v57-cv-proof-en.jpg" alt="Task Manager proving ~2% CPU, 181 MB RAM, and passive CV working even on video playback" width="100%" /><br/><sub>Tracks even on recorded video playback with zero game process / memory access</sub> |

<details>
<summary><strong>📸 More screenshots: M-Map Route Overlay, Mobile LAN Companion &amp; Extension Control Center</strong></summary>
<br/>

| Route Overlay Drawn Directly on Map (`M`) | Mobile LAN Companion (Route + Pin Guides) |
| :---: | :---: |
| <img src="docs/media/v57-mmap-route-en.jpg" alt="HoYoLAB farming route overlaid directly onto fullscreen in-game Map M" width="100%" /><br/><sub>Active farming route &amp; nearest teleport highlighted right on Map (<code>M</code>)</sub> | <img src="docs/media/v57-lan-mobile-en.jpg" alt="Mobile LAN Companion showing synced route map and interactive pin guide sheet" width="100%" /><br/><sub>Scan local Wi-Fi QR on phone/tablet for 1:1 live map, pin guides &amp; quick mark</sub> |

<p align="center">
  <img src="docs/media/extension-popup.jpg" alt="Clean HoYoLAB Interactive Map with Extension Control Center Popup" width="88%" />
  <br/>
  <sub><em>MV3 Extension Control Center Popup over a clutter-free Interactive Map</em></sub>
</p>
</details>

---

## Quick Start

> 📖 **New here or migrating from another map?** Open the **[Illustrated Web Encyclopedia](https://tuanminh26596.github.io/Genshin-helper/?lang=en)** for visual step-by-step screenshots of every feature (Control Deck, Live Radar, M-Map Routes, Underground Auto-Track, Cross-Map 6-Way Sync, Controller Combos & LAN Companion).

1. **Install the Desktop App:** Download **`GenshinHelper-Setup-v5.9.1.exe`** (`~8.6 MB`, `0` external DLLs) from [**GitHub Releases**](https://github.com/tuanminh26596/Genshin-helper/releases/latest) and run it as **Administrator** *(required by Windows UIPI so hotkeys & HUD overlays work over Genshin)*. `GenshinHelper.exe` has **no main window** — it runs quietly in the **Windows System Tray** (`^` near clock) and auto-downloads public HoYoLAB map metadata (~15 MB) once on first launch (~10–20s).
2. **Install the Browser Extension (1-Time Setup):** Setup automatically opens the **Extension Setup Guide** (`install_extension.html`) when finished *(reopen anytime via **Start Menu → Genshin Helper → Browser Extension Setup Guide**)*.
   - **Chrome / Microsoft Edge / Brave:** Open `chrome://extensions` (or `edge://extensions` / `brave://extensions`) → enable **Developer mode** → click **Load unpacked** → select the **`extension` folder** inside your install directory (default `C:\Program Files\Genshin Helper\extension` — select the folder itself, **not** `manifest.json` inside it) → pin the compass icon to your toolbar.
   - **Firefox (140+):** Download the Mozilla-signed **`GenshinHelper-Firefox-v5.9.1.xpi`** from [**GitHub Releases**](https://github.com/tuanminh26596/Genshin-helper/releases/latest) → drag & drop it into Firefox (or `about:addons` → gear icon → *Install Add-on From File...*). Setup pre-registers Native Messaging so the Power button works automatically.
3. **Open Any Supported Map & Check `ON`:** Open [**HoYoLAB**](https://act.hoyolab.com/ys/app/interactive-map/index.html#/map/2), [**AppSample**](https://genshin-impact-map.appsample.com/#/), or [**Kongying Tavern v3**](https://v3.yuanshen.site/#/) *(press `F5` if already open)* and confirm the pinned extension badge shows green **`ON`**.
4. **Set Borderless Windowed & Press `M`:** Set Genshin Impact to **Borderless Windowed** *(or click **Launch Borderless** inside the Extension Popup)*, press **`M`** once (~1 second) until you hear a soft chime, then close `M` and explore!

> **Updating from an older version?** Just run the new Setup EXE over your existing install, then open `chrome://extensions` / `edge://extensions` and click **Reload (↻)** once on Genshin Helper (all hotkeys and settings stay intact). On Firefox, install the new `.xpi`.

<details>
<summary><strong>🛠️ Build from Source (Rust 1.92+ / Edition 2024), CLI Flags &amp; Config</strong></summary>
<br/>

Prerequisites: [Rustup (`msvc` stable)](https://rustup.rs/) and Visual Studio Build Tools (C++ workload).

```powershell
git clone https://github.com/tuanminh26596/Genshin-helper.git
cd Genshin-helper

Copy-Item config.example.json config.json
cargo build --manifest-path rust/Cargo.toml --release -p gh-app -p gh-host
# Optional pre-hydration (also runs automatically on first launch):
cargo run --manifest-path rust/Cargo.toml --release -p gh-app -- --sync-data
# Register dev Native Messaging host for unpacked extension/:
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/register_dev_native_host.ps1
```

Launch `GenshinHelper.exe` directly (auto-prompts UAC; pass `--no-elevate` or `GH_NO_ELEVATE=1` to skip; run `installer/build_release.ps1` with Inno Setup 6 to build `dist/installer/GenshinHelper-Setup-v5.9.1.exe`).

**Linux (Wayland / X11 + Proton):**

Required system build dependencies (Debian/Ubuntu; install distro equivalents on Arch/Fedora):

```bash
sudo apt-get update && sudo apt-get install -y pkg-config libasound2-dev libdbus-1-dev libwayland-dev
```

```bash
cargo build --manifest-path rust/Cargo.toml --release -p gh-app -p gh-host
./rust/target/release/GenshinHelper --sync-data
# Optional: add user to 'input' group for global evdev hotkeys across native Wayland windows
sudo usermod -aG input "$USER"
./rust/target/release/GenshinHelper
```

Load `extension/` as an unpacked extension in Chrome/Chromium (`chrome://extensions`). For auto-wake via Native Messaging, point `~/.config/google-chrome/NativeMessagingHosts/com.genshinhelper.host.json` (or `chromium`) at `GenshinHelperHost` with allowed origin `chrome-extension://nfkijdoblmphmdljfogooajhbldkeojh/`.

- **CLI Flags:** `--sync-data`, `--no-tray`, `--standby`, `--minimized`, `--record-minimap <SECONDS>`, `--port <PORT>`, `--lan-port <LAN_PORT>`, `--config <PATH>`, `--no-mutex`, `--no-elevate`.
- **`hoyolab_sync` (`config.json`):** Auto-checks HoYoLAB `map_version` on startup (`"auto_check_on_startup": true`, `"auto_update_mode": "notify_only"` | `"auto_download"` | `"off"`).

</details>

---

<a id="hotkeys"></a>

## Default Hotkeys (`v5.9.1`)

Shift/Ctrl-free left-hand `Alt` combos — fully customizable (plus **Controller / Gamepad** combos) in **Extension Popup → Tab 3 (Hotkeys)**:

| Action | Default | Purpose |
| --- | --- | --- |
| **Mark / Undo HUD Target** | `Alt + F` / `Alt + T` | Marks active target on Desktop & Web Map (>25 m asks double-tap) / reverts last mark. |
| **Guide Card / Cycle Tips** | `Alt + H` / `Alt + N` | Toggles community tips & screenshot card / cycles to next tip or photo on any map. |
| **Lock Target / Cancel Lock** | `Alt + E` / `Alt + F2` | Locks navigation on the pin shown, like the web map's Navigate; held until you mark it. Press again to move the lock: pins in front of the camera first (near to far), then the pins around. Turn the camera between presses to aim; each pin comes up once per round / clears the lock and returns to the nearest pin. |
| **Prev / Next Route Section** | `Alt + [` / `Alt + ]` | Switches to the previous or next section in the active farming route (wraps around). |
| **Live Radar / Mini-HUD** | ``Alt + ` `` / `Alt + X` | Toggles 60 fps Floating Live Radar (default OFF) / shows or hides Mini-HUD. |
| **Edit Layout / Switch Window** | `Alt + F3` / `Alt + Q` | Drag/resize Mini-HUD & Radar layout (works even before first sync) / switches focus Game ↔ Map tab. |
| **Sync Map (`M`) / Bug Report** | `Alt + F11` / `Alt + F12` | Sync Map (`M`) & mark nearest (<60 m) / creates UID-blurred diagnostic `.zip`. |

- **Game keys stay safe:** `Alt + F2` / `Alt + F3` share F2 (Co-op) and F3 (Wish) with Genshin, but while the game is in front the app swallows the key, so no menu opens, even while you hold `Shift` to sprint. If another program (NVIDIA / AMD overlay, Discord, Steam, or any app with a global shortcut) uses one of your hotkeys, the Hotkeys tab warns you and suggests a free one. Updating keeps the hotkeys you set yourself.
- **Manual Position & Floor Lock:** **`Shift + Right-Click`** anywhere on the web map (or use the **Set location** toolbar button) to manually snap your character position and optionally lock an underground floor.
- **Recording Tip:** Enable **Show HUD in screenshots & video** in Popup Control tab for OBS / `Win+Shift+S` / Share Screen. For NVIDIA `Alt + F9`, also enable **Desktop Capture** in NVIDIA Overlay (`Alt + Z`) → Settings → Privacy Control.

---

## Quick Troubleshooting

<details id="quick-troubleshooting">
<summary><strong>❓ Common Setup Questions &amp; Fixes (Extension Folder, Missing HUD, Underground Floors, Cloud Gaming)</strong></summary>
<br/>

1. **"Which extension do I upload / load in Chrome?"**
   You do **not** download anything separately from the Chrome Web Store. Setup already copied the extension into `C:\Program Files\Genshin Helper\extension`. On `chrome://extensions`, enable **Developer mode** → **Load unpacked** → select that **`extension` folder itself** (not a file inside it). Need the path again? Open **Start Menu → Genshin Helper → Browser Extension Setup Guide**.
2. **"Nothing opens when I launch GenshinHelper.exe!"**
   By design, `GenshinHelper.exe` has **no main window** — look for its compass icon in the **Windows System Tray** (`^` arrow next to the clock) and control everything from the pinned **Browser Extension Popup**.
3. **"Mini-HUD or Live Radar does not appear over Genshin"**
   - Make sure Genshin Impact is set to **Borderless Windowed** (Exclusive Fullscreen blocks Windows layered overlays; use **Launch Borderless** in the Popup).
   - Remember **Live Radar** is **OFF by default** — press ``Alt + ` `` (or toggle it in Popup), and verify Mini-HUD isn't hidden via `Alt + X`.
   - Ensure `GenshinHelper.exe` runs as **Administrator** (UIPI requirement).
4. **"Underground / multi-floor position got out of sync"**
   Press **`M`** briefly to re-anchor, or **`Shift + Right-Click`** on the web map to set your exact location and lock the active floor.
5. **"Does it work with GeForce NOW / recorded video?" & Reporting Bugs**
   Yes — because CV only reads screen pixels, it tracks on **GeForce NOW** / stream / video playback as long as the minimap is clear and unobstructed. If anything misbehaves, press **`Alt + F12`** (or click **Report Bug** in Popup) to generate a UID-blurred `.zip` and post it in Discord `#support-and-bugs`.

</details>

---

## Anti-Cheat Safety, Privacy & Transparency

- **100% Passive Design — Honest Risk Notice:** Built and used daily by the author with **zero game memory reads/writes**, **zero DLL injection**, **zero DirectX hooks**, and **zero `SendInput`** sent to the game. Still, this is an **unofficial third-party tool** not affiliated with HoYoverse — nobody can guarantee 0% ban risk; **use at your own discretion and responsibility.**
- **Zero Login / Zero Telemetry:** Never reads HoYoLAB/AppSample/Kongying passwords or browser cookies outside explicit user-triggered map actions; binds locally to `127.0.0.1:8765`; diagnostic bundles (`Alt + F12`) auto-blur the UID corner.
- **Open Build & SmartScreen:** Unsigned open-source binaries with global hotkeys (`WH_KEYBOARD_LL`) may trigger Windows SmartScreen. Official releases include `SHA256SUMS.txt` + GitHub build provenance attestations and can be audited or built cleanly from source.

<details>
<summary><strong>📋 Full Compatibility Matrix, Disclaimer Details &amp; System Architecture</strong></summary>
<br/>

| Setting / Environment | Status | Behavior & Recommended Setup |
| --- | --- | --- |
| **Borderless Windowed / Windowed** | Full support | Recommended for Mini-HUD, Live Radar, M-Map Route Overlay & single-monitor play. |
| **Exclusive Fullscreen** *(OS Limit)* | No overlay | Windows DWM blocks layered HUDs. Use the built-in **Launch Borderless** button (`-popupwindow -screen-fullscreen 0`). |
| **Admin / UIPI** *(Windows Limit)* | Matching Admin | Setup creates `GenshinHelper_Elevated` Scheduled Task for UAC-free wakes (cleanly removed on uninstall). |
| **Windows HDR / Auto-HDR** | Full support *(Auto WGC)* | Auto-detects HDR via DXGI (`IDXGIOutput6`), captures 16-bit float WGC with tonemapping, falls back to GDI `SRCCOPY` on SDR. |
| **Aspect Ratios / DPI / Input / Rotation** | Full support | Supports `16:9`, `16:10`, `21:9`, `4:3`, `100%–200%` DPI, KB+M & Gamepad (XInput + HID), Lock & Follow-View minimap. |
| **Linux (Wayland / X11 + Proton)** | Experimental *(Source build)* | Hyprland/wlroots `zwlr_screencopy_manager_v1` + `zwlr_layer_shell_v1` overlays & X11 fallback; `evdev` hotkeys (`input` group) or X11/XWayland fallback; D-Bus tray. |

- **NVIDIA Overlay Remap:** Opt-in only after explicit confirmation in Popup, with automatic backup and 1-click restore.
- **Scope & License:** Windows 10/11 64-bit & Linux (Wayland/X11 + Proton); released under the [MIT License](LICENSE) **AS IS**.

```text
+----------------------------------+          localhost:8765 (HTTP)         +-----------------------------------------+
| Genshin-Helper Pure-Rust (Win64) | <====================================> | Chrome / Edge / Brave / Firefox (140+)  |
|  GenshinHelper.exe (0 ext DLLs)  |   Lossless /poll?since=<seq> ring buf  |  Extension (MV3 + Signed Firefox .xpi)  |
|  - Passive WGC HDR / GDI SRCCOPY |                                        |  - HoYoLAB, AppSample & Kongying Bridge |
|  - Pure-Rust Map M + Minimap CV  |        Native Messaging (stdio)        |  - 6-Way Cross-Map Sync & Undo Rollback |
|  - Mini-HUD, Live Radar & M-Map  | <------------------------------------> |  - Zero-Throttle Sync & Pin Exporter    |
|  - Local Cache (%LOCALAPPDATA%)  |    GenshinHelperHost.exe (pinned ID)   +-----------------------------------------+
+----------------------------------+
```

- **Community (Discord):** [Join Discord Server](https://discord.gg/DdA4qyvqH3)
- **Docs:** [extension/README.md](extension/README.md) · [CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md) · [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)

</details>

---

## Support the Project

Genshin-Helper is **100% free, open-source, and ad-free** — every feature stays unlocked forever. Updating map datasets, cave layers, and CV tracking for every new Genshin region (Nod-Krai, upcoming Snezhnaya) takes dedicated time. If it saves you hours exploring Teyvat, a voluntary coffee helps keep updates fast and sustainable:

| International Supporters | Supporters in Vietnam (MoMo / VietQR) |
| :---: | :---: |
| <a href="https://ko-fi.com/minmories"><img src="https://img.shields.io/badge/Support%20on%20Ko--fi-minmories-FF5E5B?style=for-the-badge&logo=kofi&logoColor=white" alt="Support on Ko-fi" /></a><br/><br/><strong>Ko-fi:</strong> <https://ko-fi.com/minmories><br/><strong>GitHub Sponsors:</strong> <code>@tuanminh26596</code> <em>(pending review)</em><br/><strong>Discord:</strong> <https://discord.gg/DdA4qyvqH3><br/><br/><sub>100% voluntary tip — thank you for keeping this project alive!</sub> | <img src="assets/donate/momo_qr.jpg" alt="MoMo VietQR Support" width="180" /><br/><sub>Scan with MoMo or any VN banking app</sub> |
