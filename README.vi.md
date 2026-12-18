<div align="center">
  <img src="extension/icons/icon128.png" alt="Biểu tượng Genshin-Helper" width="92" height="92" />
  <h1>Genshin-Helper</h1>
  <p><strong>Trợ lý Định vị Thị giác Máy tính Thụ động 100%, Bản đồ Radar 60 fps &amp; Mini-HUD Điều hướng 360° cho HoYoLAB, AppSample &amp; Kongying Tavern</strong></p>
  <p>
    <a href="README.md">English</a> | <strong>Tiếng Việt</strong> | <a href="README.ja.md">日本語</a> | <a href="README.ru.md">Русский</a>
  </p>
  <p>
    <a href="https://github.com/tuanminh26596/Genshin-helper/releases"><img src="https://img.shields.io/badge/release-v5.11.0-38bdf8?style=flat-square" alt="Phiên bản v5.11.0"></a>
    <a href="https://github.com/tuanminh26596/Genshin-helper/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/tuanminh26596/Genshin-helper/ci.yml?branch=main&label=CI&style=flat-square" alt="CI"></a>
    <img src="https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0ea5e9?style=flat-square" alt="Windows 10/11 x64">
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-22c55e?style=flat-square" alt="Giấy phép MIT"></a>
    <a href="https://ko-fi.com/minmories"><img src="https://img.shields.io/badge/Ko--fi-minmories-FF5E5B?style=flat-square&logo=kofi&logoColor=white" alt="Ko-fi"></a>
  </p>
  <p>
    <a href="https://github.com/tuanminh26596/Genshin-helper/releases/latest"><img src="https://img.shields.io/badge/T%E1%BA%A3i%20App-B%E1%BB%99%20c%C3%A0i%20(%E2%89%889%20MB)-0284c7?style=for-the-badge&logo=github&logoColor=white" alt="Tải Bộ cài v5.11.0 (~8.9 MB)" /></a>
    &nbsp;
    <a href="https://tuanminh26596.github.io/Genshin-helper/?lang=vi"><img src="https://img.shields.io/badge/B%C3%A1ch%20Khoa%20To%C3%A0n%20Th%C6%B0-13%20Video%20H%C6%B0%E1%BB%9Bng%20D%E1%BA%ABn-d97706?style=for-the-badge&logo=readthedocs&logoColor=white" alt="Bách khoa Toàn thư — 13 Video Hướng dẫn" /></a>
    &nbsp;
    <a href="https://discord.gg/DdA4qyvqH3"><img src="https://img.shields.io/badge/Discord-C%E1%BB%99ng%20%C4%91%E1%BB%93ng-5865F2?style=for-the-badge&logo=discord&logoColor=white" alt="Cộng đồng Discord" /></a>
  </p>
  <p>
    <img src="docs/media/demo-v57-vi.gif" alt="Demo Genshin-Helper v5.11.0: Đồng bộ Web Map 60 Hz, Tuyến đường trên Map M, Live Radar + Thẻ Hướng Dẫn, LAN Companion điện thoại và bằng chứng 100% CV" width="800" />
    <br/>
    <sub><em>Đồng bộ Web Map 60 Hz · Phủ tuyến lên Map (M) · Live Radar &amp; Thẻ Hướng Dẫn · LAN Companion Điện thoại · Chứng minh 100% CV (~2% CPU)</em></sub>
  </p>
  <p>
    <a href="#bản-đồ-được-hỗ-trợ">Bản đồ hỗ trợ</a>
    &nbsp;·&nbsp;
    <a href="#cài-đặt-nhanh">Cài đặt nhanh</a>
    &nbsp;·&nbsp;
    <a href="#hotkeys">Phím tắt</a>
    &nbsp;·&nbsp;
    <a href="#xử-lý-sự-cố-nhanh">Xử lý sự cố</a>
    &nbsp;·&nbsp;
    <a href="https://discord.gg/DdA4qyvqH3">Discord</a>
    &nbsp;·&nbsp;
    <a href="#ủng-hộ-tác-giả-donate">☕ Ủng hộ / Donate</a>
  </p>
</div>

> [!TIP]
> **Không cần đọc hết README dài dòng — hãy mở ngay [Bách Khoa Toàn Thư (13 Video Hướng Dẫn · VI / EN / JA / RU)](https://tuanminh26596.github.io/Genshin-helper/?lang=vi)!**
> Mỗi tính năng đều có clip 10–20 giây kèm dải bước bấm để tua, tìm kiếm nhanh và nút copy sẵn link cài đặt.

| Bạn đang cần xem gì? | Mở thẳng Video Hướng Dẫn (10–20 giây) |
| --- | --- |
| **Cài đặt 30 giây & nạp thư mục `extension`** | [▶ Cài Setup & Nạp Extension (`Chrome / Edge / Brave / Firefox`)](https://tuanminh26596.github.io/Genshin-helper/?lang=vi#sec-install) |
| **Phân biệt `M` đồng bộ vs `Alt+F` đánh dấu** | [▶ Vì sao `M` chỉ khớp vị trí + AppSample tự bỏ qua ghim NPC](https://tuanminh26596.github.io/Genshin-helper/?lang=vi#sec-sync) |
| **Mini-HUD, Thẻ ảnh & Live Radar 60 fps** | [▶ Bật `Alt+H` ảnh gợi ý, Radar (+2.8× zoom) & mẹo Borderless](https://tuanminh26596.github.io/Genshin-helper/?lang=vi#sec-hud-radar) |
| **Chạy Route & Phủ Tuyến lên Map (`M`)** | [▶ Trung tâm Route 4 Tab, `#gh-route-drawer`, Filter-OFF `Alt+F` & `Alt+V`](https://tuanminh26596.github.io/Genshin-helper/?lang=vi#sec-routes) · [Tạo & Xuất `.ghroute.json`](https://tuanminh26596.github.io/Genshin-helper/?lang=vi#sec-route-export) |
| **Đồng bộ 6 chiều & Cầu nguyện Paimon.moe** | [▶ Chuyển ghim (`HoYoLAB ↔ AppSample ↔ Kongying`) + Nhập Wish 1 chạm](https://tuanminh26596.github.io/Genshin-helper/?lang=vi#sec-crossmap) |
| **15 Phím tắt, Tay cầm & Báo lỗi `.zip`** | [▶ Đổi phím / Bộ an toàn Tay cầm + Chụp `Alt+F12` sạch UID](https://tuanminh26596.github.io/Genshin-helper/?lang=vi#sec-hotkeys) |

---

<a id="bản-đồ-được-hỗ-trợ"></a>

## Bản đồ được hỗ trợ

**Genshin-Helper** chạy trực tiếp trên **cả 3 trang bản đồ tương tác phổ biến nhất** — kèm công cụ **Đồng bộ Tiến độ Đa bản đồ 6 chiều** (`HoYoLAB ↔ AppSample ↔ Kongying`) có **Hoàn tác 1-click** ngay trong **Extension Popup → Tab 2 (Công cụ)**:

| Bản đồ tương tác | Đồng bộ Live 60 Hz & Radar | Tuyến đường có sẵn (Routes) | Đánh dấu & Thẻ hướng dẫn (`Alt+F` / `Alt+H` / `Alt+N`) | Đồng bộ tiến độ 6 chiều |
| --- | :---: | :---: | :---: | :---: |
| [**HoYoLAB Interactive Map**](https://act.hoyolab.com/ys/app/interactive-map/index.html#/map/2) | ✅ Đầy đủ | ✅ Đầy đủ | ✅ Chính chủ + Cộng đồng | ✅ Nguồn & Đích |
| [**AppSample Genshin Map**](https://genshin-impact-map.appsample.com/#/) | ✅ Đầy đủ | ✅ Route tích hợp sẵn | ✅ Tự đồng bộ + Bình luận | ✅ Nguồn & Đích |
| [**Kongying Tavern v3**](https://v3.yuanshen.site/#/) *(yuanshen.site)* | ✅ Đầy đủ | ➖ Theo Web Map | ✅ Tự đồng bộ + Ảnh | ✅ Nguồn & Đích |

> **Mẹo (Nhập từ Overwolf Travel Guide):** Trong bảng **Appsample** của công cụ Đồng bộ, kéo thả các file `.ldb` và `.log` từ `%LOCALAPPDATA%\Overwolf\CefBrowserCache\Default\Local Storage\leveldb` (có sẵn hướng dẫn từng bước ngay trong giao diện) — hoặc file `.json` `{ collected: { "<id>": <timestamp> } }` — khi mở sẵn một tab **AppSample** (chế độ khách cũng được, không cần đăng nhập). Extension chỉ đọc cục bộ khóa `genshin-collected` của Travel Guide ngay trên trình duyệt, tra tọa độ qua AppSample và đồng bộ sang **HoYoLAB** hoặc **Kongying** (muốn sang AppSample thì đồng bộ `Travel Guide → HoYoLAB → AppSample`).

---

## Tính năng nổi bật (`v5.11.0`)

**Genshin-Helper** là công cụ đồng bộ bản đồ chạy cục bộ hoàn toàn bằng **Thị giác Máy tính (Computer Vision) thụ động 100%** cho **Genshin Impact (Windows 10/11 64-bit)** — viết thuần Rust (`0` DLL ngoài, `~2%` CPU, `0%` khi Standby), không đọc RAM, không inject DLL và không gửi phím giả vào game.

- **Đa bản đồ 60 Hz (`VI / EN / JA / RU`) & Khóa tầng:** Đồng bộ HoYoLAB, AppSample & Kongying kèm tên ghim đủ 4 ngôn ngữ, bám Minimap 360° + hỗ trợ HDR, và **`Shift + Chuột phải`** để đặt vị trí / khóa tầng hang ngầm.
- **Live Radar (``Alt + ` ``) & Phủ Tuyến Map (`M`):** Radar 60 fps mặc định TẮT (`0%` CPU/RAM) hiển thị icon chính chủ, badge tầng `▲`/`▼`/`↕`, nón camera 360°, và vẽ trực tiếp tuyến farm lên bản đồ `M`.
- **Trung tâm Route, Đồng bộ 6 chiều & Paimon.moe:** Kho tuyến cộng đồng + bảng chọn chặng `#gh-route-drawer`, rẽ ngang `Alt + V` / dừng `Alt + F7`, chuyển tiến độ 6 chiều kèm Hoàn tác 1-click và nhập Wish không cần PowerShell.
- **Mini-HUD, Thẻ Hướng Dẫn (`Alt + H` / `Alt + N`) & Tay cầm:** Tự ưu tiên ảnh/mô tả đúng ngôn ngữ, công tắc hiện khi quay OBS / `Alt + F9`, và hỗ trợ `XInput` + HID (`DualSense`, `DualShock 4`, `Switch Pro`).
- **LAN Companion (`:8766`), Firefox `.xpi` đã ký & Tự cập nhật SHA-256:** Quét QR xem bản đồ trên điện thoại, gói `.xpi` ký bởi Mozilla, xác thực `SHA256SUMS.txt` + GitHub provenance và chạy nền không hiện UAC.

> Chi tiết & hình minh họa từng tính năng: xem **[Bách khoa Toàn thư](https://tuanminh26596.github.io/Genshin-helper/?lang=vi#sec-popup)**.

| Mini-HUD, Thẻ Hướng Dẫn & Live Radar theo Tuyến | Bằng chứng 100% CV Thụ động (~2% CPU · 181 MB RAM) |
| :---: | :---: |
| <img src="docs/media/v57-radar-guide-vi.jpg" alt="Mini-HUD, Thẻ Hướng Dẫn và Bản đồ nổi Live Radar vẽ tuyến đường ngay trong game" width="100%" /><br/><sub>Mini-HUD 360°, Thẻ Hướng Dẫn (<code>Alt + H</code>) &amp; đường nối tuyến trên Live Radar</sub> | <img src="docs/media/v57-cv-proof-vi.jpg" alt="Task Manager chứng minh chỉ dùng ~2% CPU, 181 MB RAM và chạy được ngay trên video phát lại" width="100%" /><br/><sub>Theo dõi mượt ngay cả trên video phát lại mà không cần mở game hay đọc RAM</sub> |

<details>
<summary><strong>📸 Xem thêm ảnh minh họa: Phủ tuyến Map (M), LAN Companion Điện thoại &amp; Extension Popup</strong></summary>
<br/>

| Phủ Tuyến đường trực tiếp lên Map (`M`) | LAN Companion trên Điện thoại (Tuyến & Hướng dẫn) |
| :---: | :---: |
| <img src="docs/media/v57-mmap-route-vi.jpg" alt="Tuyến đường HoYoLAB phủ trực tiếp lên bản đồ toàn màn hình M trong game" width="100%" /><br/><sub>Hiển thị từng chặng tuyến đường &amp; điểm dịch chuyển gần nhất ngay trên Map (<code>M</code>)</sub> | <img src="docs/media/v57-lan-mobile-vi.jpg" alt="LAN Companion trên điện thoại đồng bộ tuyến đường và xem ảnh hướng dẫn ghim" width="100%" /><br/><sub>Quét QR Wi-Fi cục bộ mở bản đồ 1:1 trên điện thoại, bấm ghim xem hướng dẫn &amp; đánh dấu nhanh</sub> |

<p align="center">
  <img src="docs/media/extension-popup.jpg" alt="Bản đồ HoYoLAB gọn gàng cùng bảng điều khiển Extension Popup" width="88%" />
  <br/>
  <sub><em>Bảng điều khiển Extension Control Center (MV3) trên nền Interactive Map gọn sạch</em></sub>
</p>
</details>

---

<a id="cài-đặt-nhanh"></a>

## Cài đặt nhanh

> ▶ **Muốn xem thao tác trực quan?** Mở ngay **[Video hướng dẫn cài đặt 30 giây](https://tuanminh26596.github.io/Genshin-helper/?lang=vi#sec-install)** (có sẵn nút copy 1-click `chrome://extensions` / `about:addons`).

1. **Cài Desktop App:** Tải **`GenshinHelper-Setup-v5.11.0.exe`** (`~9.0 MB`) từ [**GitHub Releases**](https://github.com/tuanminh26596/Genshin-helper/releases/latest) và chạy quyền **Administrator** *(app chạy ngầm ở Khay hệ thống `^`, không có cửa sổ chính, lần đầu tự tải ~15 MB dữ liệu bản đồ công khai)*.
2. **Nạp Extension (Chỉ làm 1 lần):** Bộ cài tự mở trang hướng dẫn sau khi xong:
   - **Chrome / Edge / Brave:** Mở `chrome://extensions` → bật **Developer mode** → **Load unpacked** → chọn đúng **thư mục `extension`** trong thư mục cài (`C:\Program Files\Genshin Helper\extension`, KHÔNG chọn `manifest.json`) → ghim icon lên thanh trình duyệt.
   - **Firefox 140+:** Kéo thả file **`GenshinHelper-Firefox-v5.11.0.xpi`** đã được Mozilla ký từ Releases vào Firefox / `about:addons`.
3. **Mở Map & kiểm tra `ON`:** Mở **HoYoLAB**, **AppSample** hoặc **Kongying v3** (`F5` nếu mở sẵn) và kiểm tra Popup hiện **`ON`** xanh lá.
4. **Không viền + bấm `M`:** Đặt game ở **Không viền (Borderless)** *(hoặc bấm **Mở Borderless** trong Tab Công cụ)* → nhấn **`M`** một lần (~1s) → bắt đầu thám hiểm! *(Cập nhật bản mới: chạy đè Setup EXE rồi bấm **Tải lại ↻** trên `chrome://extensions`.)*

<details>
<summary><strong>🛠️ Dành cho Dev: Build từ mã nguồn Rust (1.92+ / Edition 2024), Cờ CLI &amp; Cấu hình</strong></summary>
<br/>

Yêu cầu: [Rustup (`msvc` stable)](https://rustup.rs/) và Visual Studio Build Tools (C++ workload).

```powershell
git clone https://github.com/tuanminh26596/Genshin-helper.git
cd Genshin-helper

Copy-Item config.example.json config.json
cargo build --manifest-path rust/Cargo.toml --release -p gh-app -p gh-host
# (Tùy chọn) Tải trước dữ liệu bản đồ (mặc định cũng tự tải ở lần chạy đầu):
cargo run --manifest-path rust/Cargo.toml --release -p gh-app -- --sync-data
# Đăng ký Native Messaging Host cho thư mục extension/ dev:
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/register_dev_native_host.ps1
```

Chạy thẳng `GenshinHelper.exe` (tự xin quyền Admin; truyền `--no-elevate` hoặc `GH_NO_ELEVATE=1` nếu không muốn; dùng `installer/build_release.ps1` cùng Inno Setup 6 để đóng gói `dist/installer/GenshinHelper-Setup-v5.11.0.exe`).

- **Cờ CLI:** `--sync-data`, `--no-tray`, `--standby`, `--minimized`, `--record-minimap <GIÂY>`, `--port <PORT>`, `--lan-port <LAN_PORT>`, `--config <PATH>`, `--no-mutex`, `--no-elevate`.
- **`hoyolab_sync` (`config.json`):** Tự kiểm tra `map_version` khi khởi động (`"auto_check_on_startup": true`, `"auto_update_mode": "notify_only"` | `"auto_download"` | `"off"`).

</details>

---

<a id="hotkeys"></a>

## Bảng phím tắt mặc định (`v5.11.0`)

Tổ hợp `Alt` tay trái không dùng `Shift/Ctrl` — tùy chỉnh trực tiếp (kèm tổ hợp **Tay cầm / Gamepad**) trong **Extension Popup → Tab 4 (Phím tắt)**:

| Chức năng | Mặc định | Công dụng |
| --- | --- | --- |
| **Ghim / Hoàn tác mục tiêu HUD** | `Alt + F` / `Alt + T` | Đánh dấu mục tiêu trên cả App & Web Map (>25 m nhắc bấm xác nhận) / hoàn tác ghim nhầm. |
| **Thẻ Hướng Dẫn / Đổi mẹo** | `Alt + H` / `Alt + N` | Bật/tắt bảng ảnh & ghi chú hướng dẫn / lướt sang bài & ảnh hướng dẫn khác trên mọi bản đồ. |
| **Khóa mục tiêu / Hủy khóa** | `Alt + E` / `Alt + F2` | Khóa dẫn đường vào ghim đang hiện như nút Dẫn đường trên web, giữ khóa tới khi ghim xong. Bấm tiếp để chuyển khóa: ghim phía trước camera trước (gần → xa), rồi tới ghim xung quanh. Xoay camera giữa các lần bấm để nhắm; mỗi vòng mỗi ghim chỉ gặp một lần / bỏ khóa và quay về ghim gần nhất. |
| **Chặng Route trước / sau** | `Alt + F5` / `Alt + F6` | Chuyển sang đoạn trước hoặc đoạn kế tiếp trong tuyến farm đang chạy (tự quay vòng). |
| **Rẽ ngang ghim gần / Tắt Route** | `Alt + V` / `Alt + F7` | Khóa/chuyển nhanh rương hoặc Thần Đồng gần ngoài tuyến (không mất tiến độ route) / tắt và xóa gọn tuyến đang chạy. |
| **Live Radar / Mini-HUD** | ``Alt + ` `` / `Alt + X` | Bật/tắt Bản đồ nổi Live Radar 60 fps (mặc định TẮT) / ẩn hoặc hiện Mini-HUD. |
| **Chỉnh bố cục / Đảo cửa sổ** | `Alt + F3` / `Alt + Q` | Kéo thả vị trí & đổi cỡ Mini-HUD + Radar (dùng được ngay cả khi chưa có vị trí) / đảo nhanh Game ↔ Web Map. |
| **Báo lỗi nhanh (`.zip`)** | `Alt + F12` | Tạo gói chẩn đoán `.zip` đã che UID để gửi ticket Discord `#report-a-bug`. (Mở Map `M` tự đồng bộ vị trí & tầng hang.) |

- **Đủ 15 phím tắt + Bộ an toàn Tay cầm & kiểm tra xung đột:** xem chi tiết tại **[Bách khoa §9](https://tuanminh26596.github.io/Genshin-helper/?lang=vi#sec-hotkeys)** (`M` chỉ đồng bộ vị trí — `Alt + F` mới đánh dấu ghim).

<details>
<summary><strong>⚙️ Chống bật nhầm menu game, Khóa tầng thủ công &amp; Mẹo quay OBS / NVIDIA</strong></summary>
<br/>

- **Phím game không bị bật nhầm:** `Alt + F2` / `Alt + F3` / `Alt + F5` / `Alt + F6` trùng phím F2 (Co-op), F3 (Cầu Nguyện), F5 (Sự kiện) và F6 (Thiên Tinh Kỳ Vực) của Genshin, nhưng khi game đang ở trước app tự chặn phím nên menu không mở, kể cả khi đang giữ `Shift` chạy nhanh. Nếu phần mềm khác (overlay NVIDIA / AMD, Discord, Steam hay bất kỳ ứng dụng có phím tắt toàn cục) dùng trùng phím, tab Phím tắt sẽ cảnh báo và gợi ý phím trống. Khi cập nhật, phím bạn tự đặt được giữ nguyên.
- **Đặt vị trí & Khóa tầng thủ công:** **`Shift + Chuột phải`** bất kỳ chỗ nào trên web map (hoặc bấm nút **Đặt vị trí** trên thanh công cụ) để đặt lại vị trí nhân vật và khóa tầng hang ngầm.
- **Mẹo quay video:** Bật **Hiện HUD khi chụp ảnh / quay phim** trong Tab Điều khiển cho OBS / `Win+Shift+S` / Share Screen. Với NVIDIA `Alt + F9`, bật thêm **Desktop Capture** trong NVIDIA Overlay (`Alt + Z`) → Cài đặt → Quyền riêng tư.

</details>

---

## Xử lý sự cố nhanh

<details id="xử-lý-sự-cố-nhanh">
<summary><strong>❓ Giải đáp nhanh khi cài đặt (Chọn thư mục Extension, Không thấy HUD, Lệch tầng hang, Cloud Gaming)</strong></summary>
<br/>

1. **"Cài xong rồi thì nạp extension nào vào Chrome?"**
   Bạn **không** cần tìm trên Chrome Web Store. Bộ cài đã chép sẵn extension vào `C:\Program Files\Genshin Helper\extension`. Ở trang `chrome://extensions`, bật **Developer mode** → **Load unpacked** → chọn đúng **thư mục `extension`** (không chọn file lẻ bên trong). Nếu lỡ tắt trang hướng dẫn, mở lại qua **Start Menu → Genshin Helper → Hướng dẫn cài đặt Extension trình duyệt**.
2. **"Mở GenshinHelper.exe mà không thấy cửa sổ app đâu!"**
   App **không có cửa sổ chính** — hãy bấm mũi tên `^` ở góc phải thanh Taskbar (**Khay hệ thống**) để thấy biểu tượng la bàn, còn toàn bộ bảng điều khiển nằm trong **Extension Popup**.
3. **"Không thấy Mini-HUD hoặc Live Radar hiện trong game"**
   - Đảm bảo Genshin Impact đang để **Không viền (Borderless Windowed)** (Toàn màn hình độc quyền bị Windows chặn overlay — có nút **Mở Borderless** ngay trong Popup).
   - Lưu ý **Live Radar** mặc định **TẮT** — bấm ``Alt + ` `` (hoặc bật trong Popup), và kiểm tra Mini-HUD có đang bị ẩn bởi `Alt + X` không.
   - Đảm bảo app đang chạy quyền **Administrator** (yêu cầu Windows UIPI).
4. **"Vị trí hang ngầm bị lệch tầng"**
   Bấm **`M`** khoảng 1 giây để khóa lại, hoặc **`Shift + Chuột phải`** trên bản đồ web để đặt đúng vị trí & khóa tầng đang đi.
5. **"Có dùng được trên GeForce NOW / video phát lại không?" & Báo lỗi nhanh**
   Có — vì CV chỉ đọc điểm ảnh màn hình, app chạy được cả trên **GeForce NOW** / stream / video miễn sao minimap hiển thị rõ nét. Nếu gặp lỗi, bấm **`Alt + F12`** (hoặc **Báo lỗi** trong Popup) để tạo file `.zip` đã tự động che UID rồi mở ticket riêng tư 1-1 tại [#report-a-bug](https://discord.gg/FSG2untYs5) trên Discord.

</details>

---

## An toàn Chống gian lận, Quyền riêng tư & Minh bạch

- **Thụ động 100% — Nói thẳng về rủi ro:** Chính tác giả dùng hằng ngày trên tài khoản cá nhân với nguyên tắc **0 đọc/ghi RAM**, **0 inject DLL**, **0 hook DirectX** và **0 `SendInput`**. Dù vậy, đây vẫn là **phần mềm bên thứ ba không chính thức** không liên kết với HoYoverse — không ai cam kết 0% rủi ro; **bạn tự cân nhắc và chịu trách nhiệm khi sử dụng.**
- **Không thu thập tài khoản / Không telemetry:** Không bao giờ đọc mật khẩu hay cookie ngoài thao tác đồng bộ bản đồ do bạn kích hoạt; chỉ mở server cục bộ `127.0.0.1:8765`; gói chẩn đoán (`Alt + F12`) tự động làm mờ góc UID.
- **Mã nguồn mở & SmartScreen:** File `.exe` mã nguồn mở chưa ký chữ ký thương mại có dùng phím tắt toàn cục (`WH_KEYBOARD_LL`) có thể gặp cảnh báo SmartScreen. Mọi bản phát hành đều kèm `SHA256SUMS.txt` + chứng thực build GitHub và có thể tự kiểm tra / build từ nguồn.

<details>
<summary><strong>📋 Bảng tương thích chi tiết, Miễn trừ đầy đủ &amp; Kiến trúc hệ thống</strong></summary>
<br/>

| Cài đặt / Môi trường | Mức hỗ trợ | Hành vi & Khuyến nghị |
| --- | --- | --- |
| **Borderless Windowed / Windowed** | Hỗ trợ đầy đủ | Khuyên dùng cho Mini-HUD, Live Radar, Tuyến đường Map (`M`) & chơi 1 màn hình. |
| **Exclusive Fullscreen** *(Giới hạn OS)* | Không hiện overlay | Windows DWM chặn lớp phủ. Dùng nút **Mở Borderless 1-click** tích hợp (`-popupwindow -screen-fullscreen 0`). |
| **Quyền Admin / UIPI** *(Giới hạn Windows)* | Cần quyền Admin | Bộ cài tạo tác vụ `GenshinHelper_Elevated` bật không hiện lại UAC (tự dọn sạch khi gỡ cài đặt). |
| **Windows HDR / Auto-HDR** | Hỗ trợ đầy đủ *(Tự động WGC)* | Tự nhận diện HDR qua DXGI (`IDXGIOutput6`), chụp WGC 16-bit float kèm tone-map, tự lùi về GDI `SRCCOPY` trên SDR. |
| **Tỷ lệ màn / DPI / Tay cầm / Xoay Minimap** | Hỗ trợ đầy đủ | Hỗ trợ `16:9`, `16:10`, `21:9`, `4:3`, DPI `100%–200%`, Phím/Chuột & Tay cầm (XInput + HID), khóa hướng Bắc & xoay theo góc nhìn. |

- **Đổi phím NVIDIA Overlay:** Chỉ thay đổi khi bạn bấm xác nhận trong Popup, luôn sao lưu tự động để hoàn tác 1 chạm.
- **Phạm vi & Giấy phép:** Chỉ hỗ trợ Genshin Impact PC trên Windows 10/11 64-bit; phát hành theo [Giấy phép MIT](LICENSE) nguyên trạng (**AS IS**).

```text
+----------------------------------+          localhost:8765 (HTTP)         +-----------------------------------------+
|  Genshin-Helper Thuần Rust (x64) | <====================================> | Chrome / Edge / Brave / Firefox (140+)  |
|  GenshinHelper.exe (0 DLL ngoài) |  Ring buffer /poll?since=<seq> lossless|  Extension (MV3 + Firefox .xpi đã ký)   |
|  - Chụp WGC HDR / GDI SRCCOPY    |                                        |  - Cầu nối HoYoLAB, AppSample, Kongying |
|  - Định vị Map M & Minimap Rust  |        Native Messaging (stdio)        |  - Đồng bộ tiến độ 6 chiều & Hoàn tác   |
|  - Mini-HUD, Live Radar & Map M  | <------------------------------------> |  - Đồng bộ nền không giảm nhịp & Export |
|  - Cache cục bộ (%LOCALAPPDATA%) |   GenshinHelperHost.exe (ID cố định)   +-----------------------------------------+
+----------------------------------+
```

- **Cộng đồng (Discord):** [Tham gia Server Discord](https://discord.gg/DdA4qyvqH3)
- **Tài liệu:** [extension/README.md](extension/README.md) · [CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md) · [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)

</details>

---

<a id="ủng-hộ-tác-giả-donate"></a>

## Ủng hộ tác giả (Donate)

Genshin-Helper **miễn phí 100%, mở mã nguồn và không quảng cáo** — mọi tính năng đều mở trọn vẹn. Mỗi lần ra vùng đất mới (như Nod-Krai hay Snezhnaya sắp tới) đều cần thời gian cập nhật bản đồ, tầng hang ngầm và kiểm thử CV. Nếu công cụ giúp hành trình khám phá Teyvat của bạn nhàn hơn, một ly cà phê tự nguyện sẽ là động lực rất lớn để mình duy trì cập nhật nhanh & ổn định:

| Ủng hộ Quốc tế | Ủng hộ tại Việt Nam (MoMo / VietQR) |
| :---: | :---: |
| <a href="https://ko-fi.com/minmories"><img src="https://img.shields.io/badge/Support%20on%20Ko--fi-minmories-FF5E5B?style=for-the-badge&logo=kofi&logoColor=white" alt="Ủng hộ qua Ko-fi" /></a><br/><br/><strong>Ko-fi:</strong> <https://ko-fi.com/minmories><br/><strong>GitHub Sponsors:</strong> <code>@tuanminh26596</code> <em>(đang chờ duyệt)</em><br/><strong>Discord:</strong> <https://discord.gg/DdA4qyvqH3><br/><br/><sub>Hoàn toàn tự nguyện — cảm ơn bạn đã đồng hành cùng dự án!</sub> | <img src="assets/donate/momo_qr.jpg" alt="QR MoMo ủng hộ Genshin-Helper" width="180" /><br/><sub>Quét bằng MoMo hoặc app ngân hàng (VietQR)</sub> |
