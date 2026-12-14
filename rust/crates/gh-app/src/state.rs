//! Shared runtime state and cross-subsystem actions for `gh-app`.

use crate::capture_backend::FrameCapturer;
use crate::diagnostics::{DiagnosticManager, MinimapPreLostRingBuffer, RuntimeEventRing};
use crate::minimap_recorder::MinimapRecorder;
use crate::session_recorder::{NavFrameSnapshot, SessionRecorder, snapshot_nav_state};
use crate::updater::AppUpdater;
use crate::mmap_guide::{
    FallbackInput, GuideInput, SINGLE_PIN_MMAP_DISTANCE_M, build_single_pin_route_doc,
    compute_fallback_scene, compute_guide_scene, section_area_name,
};
use crate::mmap_view::MMapViewEngine;
use gh_core::config::{AppConfig, VALID_MMAP_OVERLAY_MODES};
use gh_core::frame::RectI32;
use gh_core::gamepad::{
    GAMEPAD_ACTION_NAMES, GamepadGlyphStyle, format_gamepad_combo_display,
    safe_default_gamepad_bindings,
};
use gh_core::i18n::{get_language, set_language, t, t_lang};
use gh_core::map_bridge::PerMapAffineRegistry;
use gh_core::multimap::MultimapDb;
use gh_core::nav_controller::{
    FloorResolver, InitialNavControllerState, NavPin, NavigationController, RouteSectionStepResult,
};
use gh_core::paths::AppPaths;
use gh_core::protocol::format_hotkey_display_name;
use gh_core::route_doc::{
    RouteStopKind, delete_saved_route, list_saved_routes, load_saved_route,
    parse_hoyolab_route_share_url, parse_route_auto, save_route_to_library,
};
use gh_core::traits::{ConflictAdvisor, UndergroundOverlaySource};
use gh_core::{CoreError, CoreResult, DEFAULT_SYNC_HOST};
use gh_cv::locator::{LocateResult, MapLocator};
use gh_cv::map_state::MapScreenStateMachine;
use gh_cv::minimap_tracker::HybridMinimapTracker;
use gh_cv::view_tracker::ViewTransform;
use gh_hud::mmap_overlay::{
    MMapGuideScene, MMapOverlayController, MMapOverlayMode, parse_hex_rgba,
};
use gh_hud::nav_hud::{HudPalette, NavMiniHud, PositionMode};
use gh_hud::radar_map::{
    DEFAULT_RADAR_ROUTE_COLOR, RadarAssetSource, RadarEditPlaceholder, RadarMapController,
    RadarPin, RadarRouteLeg, RadarScene, RadarTargetHint, parse_radar_pins_payload,
};
use gh_hud::toast::{HudToastOverlay, ToastKind};
use gh_net::community_guide::{CommunitySource, text_for_hud_lang};
use gh_net::hd_assets::{HoyolabHdTileProvider, UndergroundOverlayProvider};
use gh_net::lan_companion::LanCompanionServer;
use gh_net::pin_guide::{
    HoYoLABLabelCatalog, NextSuggestion, PinGuide, PinGuideFetcher, PinIconCache, clean_guide_text,
    hoyolab_lang_tag,
};
use gh_net::sync_server::{HOTKEY_ACTIONS, SyncServer};
use gh_platform::audio::AudioFeedback;
use gh_platform::capture::WindowFinder;
use gh_platform::game_settings::UipiStatus;
use gh_platform::gamepad::GamepadManager;
use gh_platform::hotkey::UnifiedHotkeyManager;
use gh_platform::hotkey_conflicts::HotkeyConflictAdvisor;
use gh_platform::locale::Win32LocaleProvider;
use gh_platform::switcher::WindowSwitcher;
use gh_platform::tray::{SystemTrayApp, TrayState};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Instant, SystemTime};
use tokio::sync::watch;

pub const WINDOW_TITLES: [&str; 2] = ["Genshin Impact", "原神"];
pub const NAV_MARK_CONFIRM_DIST_M: f64 = 25.0;

/// Hotkey actions whose handlers are pure app-state changes safe to dispatch during offline replay.
/// Excludes `sync` (real game window capture), `switch` (real window focus), and `debug` (writes a
/// diagnostic bundle).
pub const REPLAY_DISPATCHABLE_HOTKEYS: &[&str] = &[
    "nav_next",
    "nav_unlock",
    "nav_guide",
    "nav_layout",
    "nav_toggle",
    "nav_mark",
    "nav_undo",
    "radar_toggle",
    "route_prev",
    "route_next",
];

pub fn is_replay_dispatchable_hotkey(action: &str) -> bool {
    REPLAY_DISPATCHABLE_HOTKEYS.contains(&action)
}

/// Copies a loaded guide onto its pin. A community suggestion replaces the pin's text and image
/// outright (stepping to the next suggestion must swap them); other guides only fill gaps, so
/// the image the map sent is kept.
pub fn merge_guide_into_pin(pin: &mut NavPin, guide: &PinGuide) {
    if guide.suggestion.is_some() {
        pin.description = guide.description.clone();
        pin.image_url = guide.image_url.clone();
        return;
    }
    if !guide.description.is_empty() {
        pin.description = guide.description.clone();
    }
    if !guide.image_url.is_empty() && pin.image_url.is_empty() {
        pin.image_url = guide.image_url.clone();
    }
}

/// Toast title, detail, kind and chime for a finished diagnostic capture (`handle_debug_action`).
/// A bundle with a folder name was saved; anything else (`{"success": false, "error": ..}`) failed.
pub fn diagnostic_toast_content(bundle: &Value) -> (String, String, ToastKind, &'static str) {
    let folder = bundle.get("folder_name").and_then(Value::as_str).unwrap_or("").trim();
    let failed = bundle.get("success").and_then(Value::as_bool) == Some(false);
    if !folder.is_empty() && !failed {
        (
            t("toast.diagnostic_saved", &[("folder", folder)]),
            t("toast.diagnostic_saved_detail", &[]),
            ToastKind::Success,
            "success",
        )
    } else {
        let error = bundle.get("error").and_then(Value::as_str).unwrap_or("").trim();
        (
            t("toast.diagnostic_failed", &[("error", error)]),
            String::new(),
            ToastKind::Error,
            "error",
        )
    }
}

/// Shared production hotkey dispatcher invoked by both live `GenshinHelper.exe` and `gh-sim` replay.
pub fn dispatch_hotkey_action(state: &Arc<AppState>, action: &str) {
    match action {
        "sync" => state.handle_hotkey_action(),
        "debug" => {
            let _ = state.handle_debug_action("hotkey_debug", "", true);
        }
        "switch" => state.handle_switch_hotkey(),
        "nav_mark" => state.handle_nav_mark_hotkey(),
        "nav_undo" => state.handle_nav_undo_hotkey(),
        "nav_guide" => state.handle_nav_guide_hotkey(),
        "nav_guide_next" => state.handle_nav_guide_next_hotkey(),
        "nav_next" => state.handle_nav_next_hotkey(),
        "nav_layout" => state.handle_nav_layout_hotkey(),
        "nav_toggle" => state.handle_nav_toggle_hotkey(),
        "nav_unlock" => state.handle_nav_unlock_hotkey(),
        "radar_toggle" => state.handle_radar_toggle_hotkey(),
        "route_prev" => state.handle_route_prev_hotkey(),
        "route_next" => state.handle_route_next_hotkey(),
        _ => {}
    }
}

#[derive(Debug, Clone, Default)]
pub struct GameState {
    pub hwnd: Option<isize>,
    pub rect: Option<RectI32>,
    pub last_pos: Option<Value>,
    pub uipi_status: Option<UipiStatus>,
}

#[derive(Debug, Clone, Default)]
pub struct RouteState {
    pub legs: Vec<Value>,
    pub last_route: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct NavMarkConfirm {
    pub pin_id: Option<String>,
    pub until: Option<f64>,
}

/// Read-only snapshot of user-visible HUD/Radar toggle and edit-mode flags captured post-tick
/// during offline replay scenarios.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiFrameSnapshot {
    pub guide_open: bool,
    pub guide_zoomed: bool,
    pub nav_edit_mode: bool,
    pub nav_hud_enabled: bool,
    pub radar_enabled: bool,
    pub radar_active: bool,
    pub radar_edit_mode: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalizedFloor {
    pub short: String,
    pub full: Option<String>,
}

/// Resolves display-safe floor labels (`short` for badges/HUDs, `full` for toasts/B-map headers)
/// in `lang`. When `multimap_v4.json` was hydrated in `vi-vn` only and `lang` is English without
/// an English catalog hit, this falls back to `B{n}` / `"Underground"` instead of leaking Vietnamese.
#[allow(clippy::too_many_arguments)]
pub fn localize_floor_names(
    maps_db: &MultimapDb,
    catalog: &HoYoLABLabelCatalog,
    map_id: i32,
    floor_id: Option<i32>,
    raw_short: &str,
    raw_full: Option<&str>,
    is_underground: bool,
    lang: &str,
) -> LocalizedFloor {
    let clean_raw_short = raw_short.trim();
    let clean_raw_full = raw_full
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if !is_underground {
        return LocalizedFloor {
            short: if clean_raw_short.is_empty() {
                "G".to_owned()
            } else {
                clean_raw_short.to_owned()
            },
            full: clean_raw_full,
        };
    }

    if let Some(fid) = floor_id.filter(|&f| f > 0) {
        let db_entry = maps_db.find_floor(map_id, fid);
        let explicit_short = db_entry.and_then(|(_, fl)| fl.explicit_short());
        let loc_full = catalog
            .get_floor_name(map_id, fid, Some(lang))
            .or_else(|| {
                db_entry.and_then(|(_, fl)| fl.localized_floor_name(lang).map(str::to_owned))
            });
        if let Some(name) = loc_full {
            let short = explicit_short.unwrap_or_else(|| name.clone());
            return LocalizedFloor {
                short,
                full: Some(name),
            };
        }
        if let Some((f_idx, _)) = db_entry {
            let short = explicit_short
                .clone()
                .unwrap_or_else(|| format!("B{}", f_idx + 1));
            let full = explicit_short
                .or_else(|| Some(t_lang("hud.floor.underground_generic", Some(lang), &[])));
            return LocalizedFloor { short, full };
        }
    }

    LocalizedFloor {
        short: if clean_raw_short.is_empty() {
            "B1".to_owned()
        } else {
            clean_raw_short.to_owned()
        },
        full: clean_raw_full,
    }
}

pub fn localize_area_name(
    maps_db: &MultimapDb,
    catalog: &HoYoLABLabelCatalog,
    map_id: i32,
    area_id: Option<i32>,
    raw_area_name: Option<&str>,
    lang: &str,
) -> Option<String> {
    let raw_trimmed = raw_area_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(aid) = area_id.filter(|&a| a > 0) {
        return catalog
            .get_cached_area_name(map_id, aid, Some(lang))
            .or_else(|| {
                maps_db
                    .area_entry(map_id, aid)
                    .and_then(|a| a.localized_name(lang).map(str::to_owned))
            })
            .or_else(|| HoYoLABLabelCatalog::known_area_name(aid, Some(lang)).map(str::to_owned))
            .or(raw_trimmed);
    }
    raw_trimmed
}

pub fn localize_locate_payload(
    payload: &mut Map<String, Value>,
    res: &LocateResult,
    maps_db: &MultimapDb,
    catalog: &HoYoLABLabelCatalog,
    lang: &str,
) {
    let mid = res.map_id.unwrap_or(2);
    let loc_map =
        HoYoLABLabelCatalog::get_map_name(mid, Some(lang), res.map_name.as_deref().unwrap_or(""));
    payload.insert("map_name".to_owned(), Value::String(loc_map));

    if let Some(area) = localize_area_name(
        maps_db,
        catalog,
        mid,
        res.area_id,
        res.area_name.as_deref(),
        lang,
    ) {
        payload.insert("area_name".to_owned(), Value::String(area));
    }

    if res.is_underground {
        let loc = localize_floor_names(
            maps_db,
            catalog,
            mid,
            res.floor_id,
            &res.floor_short,
            res.hoyolab_floor_name.as_deref(),
            true,
            lang,
        );
        payload.insert("floor_short".to_owned(), Value::String(loc.short.clone()));
        payload.insert("floor_name".to_owned(), Value::String(loc.short));
        if let Some(ref hf_loc) = loc.full {
            payload.insert(
                "hoyolab_floor_name".to_owned(),
                Value::String(hf_loc.clone()),
            );
            if let (Some(orig_hf), Some(orig_grp)) = (
                res.hoyolab_floor_name.as_deref(),
                res.group_name.as_deref(),
            ) && !orig_hf.is_empty()
                && orig_grp == orig_hf
            {
                payload.insert("group_name".to_owned(), Value::String(hf_loc.clone()));
            }
        } else {
            payload.insert("hoyolab_floor_name".to_owned(), Value::Null);
        }
    }
}

pub struct AppFloorResolver {
    pub locator: Option<Arc<MapLocator>>,
    pub maps_db: Arc<MultimapDb>,
    pub label_catalog: HoYoLABLabelCatalog,
}

impl FloorResolver for AppFloorResolver {
    fn infer_unique_underground_floor(
        &self,
        map_id: i32,
        lat: f64,
        lng: f64,
    ) -> Option<(String, String)> {
        let (fid_str, raw_lbl) = if let Some(loc) = &self.locator {
            loc.infer_unique_underground_floor(map_id, lat, lng, 15.0)?
        } else {
            let (fid, lbl) = self
                .maps_db
                .infer_unique_underground_floor(map_id, lat, lng, 15.0)?;
            (fid.to_string(), lbl)
        };
        if let Ok(fid) = fid_str.trim().parse::<i32>()
            && fid > 0
        {
            let lang = get_language();
            let loc = localize_floor_names(
                &self.maps_db,
                &self.label_catalog,
                map_id,
                Some(fid),
                &raw_lbl,
                None,
                true,
                &lang,
            );
            return Some((fid_str, loc.short));
        }
        Some((fid_str, raw_lbl))
    }

    fn resolve_floor_label(&self, map_id: i32, floor_id: &str) -> Option<String> {
        let raw_lbl = if let Some(loc) = &self.locator {
            loc.resolve_floor_label_str(map_id, floor_id)
        } else {
            let fid: i32 = floor_id.trim().parse().ok()?;
            self.maps_db.resolve_floor_label(map_id, fid)?
        };
        if let Ok(fid) = floor_id.trim().parse::<i32>()
            && fid > 0
            && (self.maps_db.find_floor(map_id, fid).is_some()
                || self
                    .label_catalog
                    .get_floor_name(map_id, fid, Some(&get_language()))
                    .is_some())
        {
            let lang = get_language();
            let loc = localize_floor_names(
                &self.maps_db,
                &self.label_catalog,
                map_id,
                Some(fid),
                &raw_lbl,
                None,
                true,
                &lang,
            );
            if !loc.short.is_empty() {
                return Some(loc.short);
            }
        }
        if raw_lbl.is_empty() {
            None
        } else {
            Some(raw_lbl)
        }
    }
}

pub fn json_truthy(v: Option<&Value>, default: bool) -> bool {
    match v {
        None => default,
        Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub fn json_f64(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

pub fn json_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub fn json_str_trimmed(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

pub fn get_hotkey_field(cfg: &AppConfig, action: &str) -> String {
    match action {
        "sync" => cfg.hotkey_sync.clone(),
        "debug" => cfg.hotkey_debug.clone(),
        "switch" => cfg.hotkey_switch.clone(),
        "nav_mark" => cfg.hotkey_nav_mark.clone(),
        "nav_undo" => cfg.hotkey_nav_undo.clone(),
        "nav_guide" => cfg.hotkey_nav_guide.clone(),
        "nav_guide_next" => cfg.hotkey_nav_guide_next.clone(),
        "nav_next" => cfg.hotkey_nav_next.clone(),
        "nav_layout" => cfg.hotkey_nav_layout.clone(),
        "nav_toggle" => cfg.hotkey_nav_toggle.clone(),
        "nav_unlock" => cfg.hotkey_nav_unlock.clone(),
        "radar_toggle" => cfg.hotkey_radar_toggle.clone(),
        "route_prev" => cfg.hotkey_route_prev.clone(),
        "route_next" => cfg.hotkey_route_next.clone(),
        _ => String::new(),
    }
}

pub fn set_hotkey_field(cfg: &mut AppConfig, action: &str, new_hk: &str) -> bool {
    let norm = new_hk.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return false;
    }
    match action {
        "sync" => {
            cfg.hotkey = norm.clone();
            cfg.hotkey_sync = norm;
        }
        "debug" => cfg.hotkey_debug = norm,
        "switch" => cfg.hotkey_switch = norm,
        "nav_mark" => cfg.hotkey_nav_mark = norm,
        "nav_undo" => cfg.hotkey_nav_undo = norm,
        "nav_guide" => cfg.hotkey_nav_guide = norm,
        "nav_guide_next" => cfg.hotkey_nav_guide_next = norm,
        "nav_next" => cfg.hotkey_nav_next = norm,
        "nav_layout" => cfg.hotkey_nav_layout = norm,
        "nav_toggle" => cfg.hotkey_nav_toggle = norm,
        "nav_unlock" => cfg.hotkey_nav_unlock = norm,
        "radar_toggle" => cfg.hotkey_radar_toggle = norm,
        "route_prev" => cfg.hotkey_route_prev = norm,
        "route_next" => cfg.hotkey_route_next = norm,
        _ => return false,
    }
    true
}

pub fn read_config_file_stamp(path: &std::path::Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    Some((mtime, meta.len()))
}

/// Lock-free foreground/suppression state read synchronously inside `WH_KEYBOARD_LL`.
/// Zero locks or heap allocations so OS hook callbacks never risk `LowLevelHooksTimeout`.
#[derive(Debug, Default)]
pub struct HotkeySuppressContext {
    suppress_enabled: AtomicBool,
    game_hwnd: AtomicIsize,
    nav_hud_hwnd: AtomicIsize,
    radar_hwnd: AtomicIsize,
}

impl HotkeySuppressContext {
    pub fn new(suppress_enabled: bool) -> Self {
        Self {
            suppress_enabled: AtomicBool::new(suppress_enabled),
            game_hwnd: AtomicIsize::new(0),
            nav_hud_hwnd: AtomicIsize::new(0),
            radar_hwnd: AtomicIsize::new(0),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.suppress_enabled.store(enabled, Ordering::Release);
    }

    pub fn is_enabled(&self) -> bool {
        self.suppress_enabled.load(Ordering::Acquire)
    }

    pub fn set_game_hwnd(&self, hwnd: Option<isize>) {
        self.game_hwnd.store(hwnd.unwrap_or(0), Ordering::Release);
    }

    pub fn set_nav_hud_hwnd(&self, hwnd: Option<isize>) {
        self.nav_hud_hwnd.store(hwnd.unwrap_or(0), Ordering::Release);
    }

    pub fn set_radar_hwnd(&self, hwnd: Option<isize>) {
        self.radar_hwnd.store(hwnd.unwrap_or(0), Ordering::Release);
    }

    pub fn is_game_foreground(&self) -> bool {
        let game = self.game_hwnd.load(Ordering::Acquire);
        game != 0 && WindowFinder::is_window_foreground(game)
    }

    pub fn should_suppress(&self) -> bool {
        if !self.suppress_enabled.load(Ordering::Acquire) {
            return false;
        }
        if self.is_game_foreground() {
            return true;
        }
        let hud = self.nav_hud_hwnd.load(Ordering::Acquire);
        if hud != 0 && WindowFinder::is_window_foreground(hud) {
            return true;
        }
        let radar = self.radar_hwnd.load(Ordering::Acquire);
        radar != 0 && WindowFinder::is_window_foreground(radar)
    }
}

/// Lock-free tracking loop latency & capture backend counters for diagnostics.
#[derive(Debug, Default)]
pub struct TrackingPerfCounters {
    pub tick_count: AtomicU64,
    pub slow_tick_count: AtomicU64,
    pub max_tick_ms_x10: AtomicU64,
    pub last_tick_uptime_ms: AtomicU64,
    pub cutscene_pause_count: AtomicU64,
    pub last_capture_path_code: std::sync::atomic::AtomicU8,
}

impl TrackingPerfCounters {
    fn encode_capture_path(path: Option<&str>) -> u8 {
        match path {
            Some("gdi") => 1,
            Some("wgc_hdr") => 2,
            Some("wgc_window") => 3,
            _ => 0,
        }
    }

    const fn decode_capture_path(code: u8) -> &'static str {
        match code {
            1 => "gdi",
            2 => "wgc_hdr",
            3 => "wgc_window",
            _ => "none",
        }
    }

    pub fn record_tick(&self, elapsed_ms: f64, uptime_ms: u64, capture_path: Option<&str>) {
        self.tick_count.fetch_add(1, Ordering::Relaxed);
        self.last_tick_uptime_ms.store(uptime_ms, Ordering::Relaxed);
        if elapsed_ms.is_finite() && elapsed_ms > 50.0 {
            self.slow_tick_count.fetch_add(1, Ordering::Relaxed);
        }
        if elapsed_ms.is_finite() && elapsed_ms > 0.0 {
            let scaled = (elapsed_ms * 10.0).round().clamp(0.0, u64::MAX as f64) as u64;
            let _ = self
                .max_tick_ms_x10
                .fetch_max(scaled, Ordering::Relaxed);
        }
        let code = Self::encode_capture_path(capture_path);
        if code != 0 {
            self.last_capture_path_code.store(code, Ordering::Relaxed);
        }
    }

    pub fn record_cutscene_pause(&self) {
        self.cutscene_pause_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self, now_uptime_ms: u64) -> Value {
        let last_ms = self.last_tick_uptime_ms.load(Ordering::Relaxed);
        let last_tick_age_ms = if last_ms == 0 {
            None
        } else {
            Some(now_uptime_ms.saturating_sub(last_ms))
        };
        let max_ms = self.max_tick_ms_x10.load(Ordering::Relaxed) as f64 / 10.0;
        let path_code = self.last_capture_path_code.load(Ordering::Relaxed);
        json!({
            "tick_count": self.tick_count.load(Ordering::Relaxed),
            "slow_tick_count_gt50ms": self.slow_tick_count.load(Ordering::Relaxed),
            "max_tick_ms": max_ms,
            "last_tick_age_ms": last_tick_age_ms,
            "cutscene_pause_count": self.cutscene_pause_count.load(Ordering::Relaxed),
            "last_capture_path": Self::decode_capture_path(path_code),
        })
    }
}

/// Fresh authoritative unmarked-pin coverage disc from the most recent `POST /nearby_pins`.
/// Used to reconcile `radar_pins` when `/lan_pins` lags, is throttled/deduped, or carries
/// stale `marked = 0` flags for pins already marked on the web map.
#[derive(Debug, Clone)]
pub struct RadarNearbyCoverage {
    pub map_id: i32,
    pub lat: f64,
    pub lng: f64,
    pub radius: f64,
    pub live_ids: HashSet<String>,
    pub received_at: Instant,
}

const RADAR_NEARBY_COVERAGE_INSIDE_FACTOR: f64 = 0.95;
const RADAR_NEARBY_COVERAGE_TTL: std::time::Duration = std::time::Duration::from_secs(5);
const NEARBY_PINS_QUERY_LIMIT: usize = 40;

pub struct AppState {
    pub paths: AppPaths,
    pub config_path: PathBuf,
    pub config: Arc<RwLock<AppConfig>>,
    pub cli_port: Option<u16>,
    pub cli_lan_port: Option<u16>,
    pub disk_ports: Mutex<(u16, u16)>,
    pub config_io_lock: Mutex<()>,
    pub last_self_saved_mtime: Mutex<Option<(SystemTime, u64)>>,
    pub engine_active: AtomicBool,
    pub anchor_seq: AtomicU64,
    pub engine_sync_chimed_seqs: Mutex<VecDeque<u64>>,
    pub game_state: Mutex<GameState>,
    pub nav_state_snapshot: Mutex<Option<Value>>,
    pub nav_controller: Mutex<NavigationController>,
    pub route_state: Mutex<RouteState>,
    pub nav_mark_confirm: Mutex<NavMarkConfirm>,
    pub last_bcast_active_target_sig: Mutex<String>,
    pub tracker: Mutex<Option<(HybridMinimapTracker, f64)>>,
    pub locator: Option<Arc<MapLocator>>,
    pub state_machine: Mutex<MapScreenStateMachine>,
    pub capturer: Arc<dyn FrameCapturer>,
    pub server: SyncServer,
    pub lan_companion: Arc<LanCompanionServer>,
    pub nav_hud: Arc<NavMiniHud>,
    pub mmap_overlay: Arc<MMapOverlayController>,
    /// Live M-Map view tracking for route guidance (`None` without a map locator).
    pub mmap_view: Option<Arc<MMapViewEngine>>,
    /// Opt-in Native Floating Live Radar Map (`None` when disabled = strict zero-overhead).
    pub radar_map: Mutex<Option<RadarMapController>>,
    pub radar_active: AtomicBool,
    pub radar_pins: Mutex<Option<(i32, Arc<Vec<RadarPin>>)>>,
    pub radar_nearby_coverage: Mutex<Option<RadarNearbyCoverage>>,
    /// Screen offset passed to `RadarMapController::new_with_offset` (`(0, 0)` live;
    /// `OFFSCREEN_TEST_OFFSET` in tests and offline replay).
    pub radar_screen_offset: (i32, i32),
    pub pin_icon_cache: PinIconCache,
    pub hud_toast: Arc<HudToastOverlay>,
    pub audio: Arc<AudioFeedback>,
    pub tray: Mutex<Option<Arc<SystemTrayApp>>>,
    pub hotkey_mgr: Arc<UnifiedHotkeyManager>,
    pub gamepad_mgr: Arc<GamepadManager>,
    pub suppress_ctx: Arc<HotkeySuppressContext>,
    pub conflict_advisor: Arc<HotkeyConflictAdvisor>,
    pub guide_fetcher: PinGuideFetcher,
    pub label_catalog: HoYoLABLabelCatalog,
    pub maps_db: Arc<MultimapDb>,
    pub affine_registry: PerMapAffineRegistry,
    pub hd_provider: Arc<HoyolabHdTileProvider>,
    pub ug_provider: Arc<UndergroundOverlayProvider>,
    pub minimap_recorder: Mutex<Option<Arc<MinimapRecorder>>>,
    pub session_recorder: Mutex<Option<Arc<SessionRecorder>>>,
    pub minimap_ring: MinimapPreLostRingBuffer,
    pub event_ring: RuntimeEventRing,
    pub diag_perf: TrackingPerfCounters,
    pub previous_session: Option<Value>,
    pub diagnostics: Arc<DiagnosticManager>,
    pub updater: Arc<AppUpdater>,
    pub stop_tx: watch::Sender<bool>,
    pub start_instant: Instant,
}

impl AppState {
    pub fn record_diag_event(&self, kind: &str, detail: &str) {
        let up = self.start_instant.elapsed().as_secs_f64();
        self.event_ring.record(up, kind, detail);
    }

    pub fn record_session_event_with<F>(&self, kind: &str, build_fields: F)
    where
        F: FnOnce() -> Value,
    {
        if let Some(srec) = self
            .session_recorder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            && srec.active()
        {
            srec.record_event(
                self.start_instant.elapsed().as_secs_f64(),
                kind,
                build_fields(),
            );
        }
    }

    pub fn record_web_input(&self, callback: &str, payload: &Value) {
        if let Some(srec) = self
            .session_recorder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            && srec.active()
        {
            srec.record_web_input(
                self.start_instant.elapsed().as_secs_f64(),
                callback,
                payload,
            );
        }
    }

    pub fn record_engine_sync_chime(&self, seq: u64) {
        if seq == 0 {
            return;
        }
        let mut guard = self
            .engine_sync_chimed_seqs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.contains(&seq) {
            return;
        }
        if guard.len() >= 8 {
            guard.pop_front();
        }
        guard.push_back(seq);
    }

    pub fn take_engine_sync_chime(&self, seq: u64) -> bool {
        if seq == 0 {
            return false;
        }
        let mut guard = self
            .engine_sync_chimed_seqs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.iter().position(|&s| s == seq) {
            guard.remove(pos);
            return true;
        }
        false
    }

    pub fn snapshot_nav_state(&self) -> NavFrameSnapshot {
        let nav = self
            .nav_controller
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        snapshot_nav_state(&nav)
    }

    pub fn snapshot_ui_state(&self) -> UiFrameSnapshot {
        let (nav_hud_enabled, radar_enabled) = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            (cfg.nav_hud_enabled, cfg.radar_enabled)
        };
        let radar_edit_mode = self
            .radar_map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|c| c.is_edit_mode());
        UiFrameSnapshot {
            guide_open: self.nav_hud.is_guide_open(),
            guide_zoomed: self.nav_hud.is_guide_zoomed(),
            nav_edit_mode: self.nav_hud.is_edit_mode(),
            nav_hud_enabled,
            radar_enabled,
            radar_active: self.is_radar_active(),
            radar_edit_mode,
        }
    }

    /// Captures all carried-over navigation/HUD/route state at session recording start so offline
    /// replay can rebuild exact pre-frame-1 nav state without waiting for the next web callback.
    pub fn capture_initial_nav_state(&self) -> Value {
        let nav_hud_enabled = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .nav_hud_enabled;
        let nav_state = {
            let nav = self
                .nav_controller
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            nav.export_initial_state()
        };
        let (route_legs, last_route) = {
            let rs = self.route_state.lock().unwrap_or_else(|e| e.into_inner());
            (rs.legs.clone(), rs.last_route.clone())
        };
        let last_pos = self
            .game_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_pos
            .clone();
        json!({
            "schema_version": 1,
            "nav_hud_enabled": nav_hud_enabled,
            "nav_controller": nav_state,
            "route_state": {
                "legs": route_legs,
                "last_route": last_route,
            },
            "last_pos": last_pos,
        })
    }

    /// Restores a payload previously produced by [`Self::capture_initial_nav_state`].
    /// Returns `true` if a valid initial nav state payload was applied.
    pub fn apply_initial_nav_state(&self, payload: &Value) -> bool {
        let Some(obj) = payload.as_object() else {
            return false;
        };
        if let Some(enabled) = obj.get("nav_hud_enabled").and_then(Value::as_bool) {
            let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
            cfg.nav_hud_enabled = enabled;
        }
        let mut applied_nav = false;
        if let Some(nav_val) = obj.get("nav_controller")
            && let Ok(nav_st) = serde_json::from_value::<InitialNavControllerState>(nav_val.clone())
        {
            let mut nav = self
                .nav_controller
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            nav.restore_initial_state(nav_st);
            applied_nav = true;
        }
        if let Some(rs_obj) = obj.get("route_state").and_then(Value::as_object) {
            let mut rs = self.route_state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(legs) = rs_obj.get("legs").and_then(Value::as_array) {
                rs.legs = legs.clone();
            }
            rs.last_route = rs_obj.get("last_route").filter(|v| !v.is_null()).cloned();
        }
        if let Some(lp) = obj.get("last_pos").filter(|v| !v.is_null()) {
            let mut gs = self.game_state.lock().unwrap_or_else(|e| e.into_inner());
            gs.last_pos = Some(lp.clone());
        }
        applied_nav
    }

    /// Installs an active [`SessionRecorder`] and immediately records the carried-over initial
    /// navigation state snapshot into `web_inputs.jsonl` before frame 1.
    pub fn attach_session_recorder(&self, srec: Arc<SessionRecorder>) {
        let ts = self.start_instant.elapsed().as_secs_f64();
        let init_payload = self.capture_initial_nav_state();
        srec.record_initial_state(ts, &init_payload);
        *self
            .session_recorder
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(srec);
    }

    pub fn floor_resolver(&self) -> AppFloorResolver {
        AppFloorResolver {
            locator: self.locator.clone(),
            maps_db: Arc::clone(&self.maps_db),
            label_catalog: self.label_catalog.clone(),
        }
    }

    pub fn next_tracker_ts(&self) -> f64 {
        let now = self.start_instant.elapsed().as_secs_f64();
        let mut guard = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, ref mut last_ts)) = *guard {
            let next = if now < *last_ts { *last_ts } else { now };
            *last_ts = next;
            next
        } else {
            now
        }
    }

    pub fn pause_minimap_tracker(&self, reason: &str) {
        let now = self.start_instant.elapsed().as_secs_f64();
        self.pause_minimap_tracker_at(now, reason);
    }

    pub fn pause_minimap_tracker_at(&self, now_s: f64, reason: &str) {
        let mut guard = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ref mut tracker, ref mut last_ts)) = *guard {
            let ts = if now_s < *last_ts { *last_ts } else { now_s };
            *last_ts = ts;
            let _ = tracker.pause(Some(ts), reason, 0.0);
        }
    }

    fn save_config_locked(&self, cfg: &AppConfig) -> CoreResult<()> {
        self.server.update_config(cfg.clone());
        let mut disk_cfg = cfg.clone();
        {
            let mut disk = self.disk_ports.lock().unwrap_or_else(|e| e.into_inner());
            if self.cli_port.is_some() {
                disk_cfg.ws_port = disk.0;
            } else {
                disk.0 = disk_cfg.ws_port;
            }
            if self.cli_lan_port.is_some() {
                disk_cfg.lan_companion_port = disk.1;
            } else {
                disk.1 = disk_cfg.lan_companion_port;
            }
        }
        disk_cfg.save_to_file(&self.config_path)?;
        if let Some(stamp) = read_config_file_stamp(&self.config_path) {
            *self
                .last_self_saved_mtime
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(stamp);
        }
        Ok(())
    }

    pub fn save_config(&self, cfg: &AppConfig) -> CoreResult<()> {
        let _io_guard = self
            .config_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.save_config_locked(cfg)
    }

    pub fn mutate_and_save_config<R>(
        &self,
        mutator: impl FnOnce(&mut AppConfig) -> R,
    ) -> (AppConfig, R, CoreResult<()>) {
        let _io_guard = self
            .config_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (cfg_clone, out) = {
            let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
            let out = mutator(&mut cfg);
            (cfg.clone(), out)
        };
        self.suppress_ctx
            .set_enabled(cfg_clone.hotkey_suppress_conflicts);
        let save_res = self.save_config_locked(&cfg_clone);
        (cfg_clone, out, save_res)
    }

    pub fn refresh_tray_state(&self) {
        let tray_opt = self
            .tray
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(tray) = tray_opt else {
            return;
        };
        let active = self.engine_active.load(Ordering::Acquire);
        if !active {
            tray.set_state(TrayState::Paused, "", Some(false));
        } else if self.server.has_active_client(10.0) {
            tray.set_state(TrayState::Connected, "", Some(true));
        } else {
            tray.set_state(TrayState::Idle, "", Some(true));
        }
    }

    pub fn build_lan_state_payload(&self) -> Value {
        let last_pos = self
            .game_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_pos
            .clone();
        let legs = self
            .route_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .legs
            .clone();

        let mut payload = Map::new();
        if let Some(Value::Object(pos_obj)) = last_pos {
            if let (Some(lat), Some(lng)) = (
                json_f64(pos_obj.get("lat")),
                json_f64(pos_obj.get("lng")),
            ) {
                payload.insert("lat".to_owned(), json!(lat));
                payload.insert("lng".to_owned(), json!(lng));
            }
            if let Some(mid) = json_i64(pos_obj.get("map_id")) {
                payload.insert("map_id".to_owned(), json!(mid));
            }
            if let Some(h) = json_f64(pos_obj.get("heading")) {
                payload.insert("heading".to_owned(), json!(h));
            }
            if let Some(ch) = json_f64(pos_obj.get("camera_heading")) {
                payload.insert("camera_heading".to_owned(), json!(ch));
            }
            let is_ug = json_truthy(pos_obj.get("is_underground"), false);
            payload.insert("is_underground".to_owned(), Value::Bool(is_ug));
            let pos_mid = json_i64(pos_obj.get("map_id")).map(|m| m as i32).unwrap_or(2);
            let pos_fid = json_i64(pos_obj.get("floor_id")).map(|f| f as i32);
            if let Some(fid) = pos_obj.get("floor_id")
                && !fid.is_null()
            {
                payload.insert("floor_id".to_owned(), fid.clone());
            }
            let raw_fname = pos_obj
                .get("floor_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let lang = get_language();
            let fname = if is_ug && pos_fid.is_some_and(|f| f > 0) {
                self.localize_floor(pos_mid, pos_fid, raw_fname, None, true, &lang)
                    .short
            } else if !raw_fname.trim().is_empty() {
                raw_fname.trim().to_owned()
            } else if is_ug {
                "B1".to_owned()
            } else {
                "G".to_owned()
            };
            payload.insert("floor_name".to_owned(), Value::String(fname));
        }

        let lang = get_language();
        {
            let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
            let cur_target = nav
                .current_target()
                .map(NavPin::to_wire_json)
                .unwrap_or(Value::Null);
            let target_locked = nav.locked_target_pin().is_some();
            payload.insert("target_pin".to_owned(), cur_target);
            payload.insert("target_locked".to_owned(), Value::Bool(target_locked));
            let excluded = nav.excluded_ids();
            let nearby: Vec<Value> = nav
                .pins()
                .into_iter()
                .filter(|p| !excluded.contains(&p.id))
                .take(25)
                .map(|p| {
                    let pin_fname = if p.is_underground
                        && let Some(fid) = p
                            .floor_id
                            .as_deref()
                            .and_then(|s| s.trim().parse::<i32>().ok())
                            .filter(|&f| f > 0)
                    {
                        self.localize_floor(
                            p.map_id,
                            Some(fid),
                            p.floor_name_str(),
                            None,
                            true,
                            &lang,
                        )
                        .short
                    } else {
                        p.floor_name_str().to_owned()
                    };
                    json!({
                        "id": p.id,
                        "name": p.name,
                        "category": p.category,
                        "lat": p.lat,
                        "lng": p.lng,
                        "map_id": p.map_id,
                        "label_id": p.label_id,
                        "floor_id": p.floor_id,
                        "floor_name": pin_fname,
                        "is_underground": p.is_underground,
                    })
                })
                .collect();
            payload.insert("nearby_pins".to_owned(), Value::Array(nearby));
        }

        payload.insert(
            "anchor_seq".to_owned(),
            json!(self.anchor_seq.load(Ordering::Acquire)),
        );
        payload.insert("route_legs".to_owned(), Value::Array(legs));
        Value::Object(payload)
    }

    pub fn push_lan_snapshot(&self, force: bool) {
        if !self.lan_companion.is_running() {
            return;
        }
        let payload = self.build_lan_state_payload();
        self.lan_companion.broadcast_state(payload, force);
    }

    pub fn handle_lan_client_message(&self, msg: Value) {
        let Some(obj) = msg.as_object() else {
            return;
        };
        let msg_type = json_str_trimmed(obj.get("type")).to_ascii_uppercase();
        match msg_type.as_str() {
            "MARK_PIN" => {
                let pid = json_str_trimmed(obj.get("pin_id"));
                if pid.is_empty() {
                    return;
                }
                let action = if json_str_trimmed(obj.get("action")).eq_ignore_ascii_case("unmark") {
                    "unmark"
                } else {
                    "mark"
                };
                let map_id = json_i64(obj.get("map_id")).unwrap_or(2) as i32;
                let lat = json_f64(obj.get("lat")).filter(|v| v.is_finite());
                let lng = json_f64(obj.get("lng")).filter(|v| v.is_finite());
                let name = {
                    let s = json_str_trimmed(obj.get("name"));
                    if s.is_empty() {
                        format!("Pin {pid}")
                    } else {
                        s
                    }
                };
                let floor_id = {
                    let s = json_str_trimmed(obj.get("floor_id"));
                    if s.is_empty() { None } else { Some(s) }
                };
                let is_ug = json_truthy(obj.get("is_underground"), floor_id.is_some());

                let resolved_pin = {
                    let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
                    let existing = nav.get_pin(&pid).cloned();
                    let pin = existing.unwrap_or_else(|| NavPin {
                        id: pid.clone(),
                        map_id,
                        lat: lat.unwrap_or(0.0),
                        lng: lng.unwrap_or(0.0),
                        name,
                        floor_id,
                        is_underground: is_ug,
                        ..Default::default()
                    });
                    if nav.get_pin(&pid).is_none() {
                        let mut merged: Vec<NavPin> = nav.pins().into_iter().cloned().collect();
                        merged.push(pin.clone());
                        nav.set_pins(merged, false, None);
                    }
                    if action == "mark" {
                        nav.mark_collected(Some(&pid));
                    } else {
                        nav.rollback_collected(&pid);
                        nav.protect_pin(&pid, 15.0);
                    }
                    pin
                };

                let sent = self.broadcast_nav_mark(&resolved_pin, action);
                if action == "mark" && !sent {
                    self.nav_controller
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .mark_local_only_collected(&resolved_pin.id);
                }
                let section_pushed = action == "mark" && self.maybe_notify_route_section_completion();
                if !section_pushed && !self.sync_active_route_progress_update() {
                    self.push_lan_snapshot(true);
                    self.broadcast_active_target_state(false);
                }
                self.lan_companion.send_event_to_clients(json!({
                    "type": "ACTION_ACK",
                    "ok": sent || action == "mark" || action == "unmark",
                    "action": action,
                    "pin_id": pid,
                }));
            }
            "SELECT_TARGET" => {
                let pid = json_str_trimmed(obj.get("pin_id"));
                if pid.is_empty() {
                    return;
                }
                let map_id = json_i64(obj.get("map_id")).unwrap_or(2) as i32;
                let lat = json_f64(obj.get("lat")).filter(|v| v.is_finite());
                let lng = json_f64(obj.get("lng")).filter(|v| v.is_finite());
                let name = {
                    let s = json_str_trimmed(obj.get("name"));
                    if s.is_empty() {
                        format!("Pin {pid}")
                    } else {
                        s
                    }
                };
                let floor_id = {
                    let s = json_str_trimmed(obj.get("floor_id"));
                    if s.is_empty() { None } else { Some(s) }
                };
                let is_ug = json_truthy(obj.get("is_underground"), floor_id.is_some());

                let selected = {
                    let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
                    if nav.get_pin(&pid).is_none()
                        && let (Some(plat), Some(plng)) = (lat, lng)
                    {
                        let mut merged: Vec<NavPin> = nav.pins().into_iter().cloned().collect();
                        merged.push(NavPin {
                            id: pid.clone(),
                            map_id,
                            lat: plat,
                            lng: plng,
                            name,
                            floor_id,
                            is_underground: is_ug,
                            ..Default::default()
                        });
                        nav.set_pins(merged, false, None);
                    }
                    nav.protect_pin(&pid, 15.0);
                    nav.select_target(&pid).is_some()
                };
                self.push_lan_snapshot(true);
                self.broadcast_active_target_state(false);
                self.lan_companion.send_event_to_clients(json!({
                    "type": "ACTION_ACK",
                    "ok": selected,
                    "action": "select_target",
                    "pin_id": pid,
                }));
            }
            "UNDO_LAST" => {
                self.handle_nav_undo_hotkey();
            }
            "PLAN_TSP" => {
                self.server
                    .broadcast(json!({"type": "GH_CMD_PLAN_TSP"}), false, true);
            }
            "SET_FLOOR_PC" => {
                let floor_id = match obj.get("floor_id") {
                    Some(Value::Number(n)) => Value::Number(n.clone()),
                    Some(Value::String(s)) => {
                        let t = s.trim();
                        if t.is_empty() || t.len() > 64 {
                            Value::Null
                        } else {
                            Value::String(t.to_owned())
                        }
                    }
                    _ => Value::Null,
                };
                self.server.broadcast(
                    json!({
                        "type": "LAN_SET_FLOOR",
                        "floor_id": floor_id,
                        "floor_name": json_str_trimmed(obj.get("floor_name")),
                    }),
                    false,
                    true,
                );
            }
            "SELECT_ROUTE_SECTION" => {
                let idx = json_i64(obj.get("section_index")).unwrap_or(0).max(0) as usize;
                let ok = self
                    .handle_route_command(&json!({
                        "action": "section",
                        "section_index": idx,
                    }))
                    .is_ok();
                self.lan_companion.send_event_to_clients(json!({
                    "type": "ACTION_ACK",
                    "ok": ok,
                    "action": "select_route_section",
                    "section_index": idx,
                }));
            }
            "LOCK_TARGET" => {
                let pid = json_str_trimmed(obj.get("pin_id"));
                let map_id = json_i64(obj.get("map_id")).unwrap_or(2) as i32;
                let lat = json_f64(obj.get("lat")).filter(|v| v.is_finite());
                let lng = json_f64(obj.get("lng")).filter(|v| v.is_finite());
                if pid.is_empty() || lat.is_none() || lng.is_none() {
                    return;
                }
                let name = {
                    let s = json_str_trimmed(obj.get("name"));
                    if s.is_empty() { format!("Pin {pid}") } else { s }
                };
                let floor_id = {
                    let s = json_str_trimmed(obj.get("floor_id"));
                    if s.is_empty() { None } else { Some(s) }
                };
                let is_ug = json_truthy(obj.get("is_underground"), floor_id.is_some());
                let label_id = json_i64(obj.get("label_id")).filter(|&v| v > 0);
                let mut pin = NavPin {
                    id: pid.clone(),
                    map_id,
                    lat: lat.unwrap_or(0.0),
                    lng: lng.unwrap_or(0.0),
                    name: name.clone(),
                    floor_id,
                    is_underground: is_ug,
                    label_id,
                    ..Default::default()
                };
                if let Some(cached) = self.guide_fetcher.get_cached(&pin.id, None) {
                    if !cached.description.is_empty() {
                        pin.description = cached.description;
                    }
                    if !cached.image_url.is_empty() {
                        pin.image_url = cached.image_url;
                    }
                }
                let locked = {
                    let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
                    nav.lock_target_pin(pin)
                };
                let disp = locked.display_name();
                self.nav_flash("hud.flash.locked_target", HudPalette::Info, 2.8, &[("name", &disp)]);
                self.broadcast_target_lock_state();
                self.push_lan_snapshot(true);
                self.broadcast_active_target_state(false);
                self.lan_companion.send_event_to_clients(json!({
                    "type": "ACTION_ACK",
                    "ok": true,
                    "action": "lock_target",
                    "pin_id": pid,
                }));
            }
            "UNLOCK_TARGET" => {
                let cleared = {
                    let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
                    nav.clear_user_locks()
                };
                if cleared {
                    self.nav_flash("hud.flash.unlocked_target", HudPalette::Info, 2.0, &[]);
                    self.audio.play("info", false);
                }
                self.broadcast_target_lock_state();
                self.push_lan_snapshot(true);
                self.broadcast_active_target_state(false);
                self.lan_companion.send_event_to_clients(json!({
                    "type": "ACTION_ACK",
                    "ok": true,
                    "action": "unlock_target",
                    "cleared": cleared,
                }));
            }
            "RESET_ROUTE" => {
                let ok = self
                    .handle_route_command(&json!({ "action": "reset" }))
                    .is_ok();
                self.lan_companion.send_event_to_clients(json!({
                    "type": "ACTION_ACK",
                    "ok": ok,
                    "action": "reset_route",
                }));
            }
            "REQUEST_SYNC" => {
                self.push_lan_snapshot(true);
            }
            _ => {}
        }
    }

    pub fn has_active_route_doc(&self) -> bool {
        self.nav_controller
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_route_doc()
            .is_some()
    }

    /// True when M-Map overlay guidance should track the M-Map view: either an active route
    /// document is loaded, OR a single locked pin is on another map / far away (> 180 m).
    pub fn has_mmap_guide_target(&self) -> bool {
        let locked = {
            let nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
            if nav.active_route_doc().is_some() {
                return true;
            }
            nav.locked_target_pin().cloned()
        };
        let Some(pin) = locked else {
            return false;
        };
        let last_pos = self
            .game_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_pos
            .clone();
        let Some(lp) = last_pos else {
            return true;
        };
        let p_mid = json_i64(lp.get("map_id")).map(|v| v as i32);
        if p_mid.is_some_and(|mid| mid != pin.map_id) {
            return true;
        }
        match (json_f64(lp.get("lat")), json_f64(lp.get("lng"))) {
            (Some(plat), Some(plng)) if plat.is_finite() && plng.is_finite() => {
                (pin.lat - plat).hypot(pin.lng - plng) > SINGLE_PIN_MMAP_DISTANCE_M
            }
            _ => true,
        }
    }

    pub fn mmap_guide_map_id(&self) -> i32 {
        let nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pin) = nav.locked_target_pin() {
            return pin.map_id;
        }
        nav.active_route_doc().map_or(2, |(d, _)| d.map_id)
    }

    pub fn push_route_state_update(&self, status_json: &Value) {
        self.lan_companion.update_route_snapshot(status_json.clone());
        self.push_lan_snapshot(true);
        let mut bcast = status_json.as_object().cloned().unwrap_or_default();
        bcast.insert("type".to_owned(), Value::String("ROUTE_UPDATED".to_owned()));
        self.server.broadcast(Value::Object(bcast), false, false);
        self.broadcast_active_target_state(false);
    }

    pub fn notify_route_loaded_in_game(&self, status_json: &Value) {
        let title = status_json
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Route");
        let secs = status_json
            .get("section_count")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .to_string();
        let game_rect = self
            .game_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rect;
        let toast_title = t("toast.route.loaded_title", &[("title", title)]);
        let toast_detail = t("toast.route.loaded_detail", &[("sections", &secs)]);
        self.hud_toast
            .show_toast(&toast_title, &toast_detail, ToastKind::Info, 4200, game_rect);
        self.nav_flash(
            "toast.route.loaded_title",
            HudPalette::Info,
            3.2,
            &[("title", title)],
        );
    }

    pub fn maybe_notify_route_section_completion(&self) -> bool {
        let evt = {
            let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
            nav.check_and_advance_completed_section()
        };
        let Some(evt) = evt else {
            return false;
        };
        let st = self
            .nav_controller
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .route_status_json();
        self.push_route_state_update(&st);
        if let Some(next_idx) = evt.next_section_index {
            let sec_num = format!("S{}", next_idx + 1);
            let done_num = format!("S{}", evt.finished_section_index + 1);
            self.nav_flash(
                "hud.route.section_done",
                HudPalette::Success,
                3.4,
                &[("done", &done_num), ("next", &sec_num)],
            );
        } else {
            let title = st.get("title").and_then(Value::as_str).unwrap_or("");
            self.nav_flash("hud.route.all_done", HudPalette::Success, 4.0, &[("title", title)]);
        }
        true
    }

    pub fn sync_active_route_progress_update(&self) -> bool {
        let st_opt = {
            let nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
            nav.active_route_doc().map(|_| nav.route_status_json())
        };
        if let Some(st) = st_opt {
            self.push_route_state_update(&st);
            true
        } else {
            false
        }
    }

    pub fn handle_route_command(&self, payload: &Value) -> CoreResult<Value> {
        let req = payload.as_object().cloned().unwrap_or_default();
        let action = json_str_trimmed(req.get("action")).to_ascii_lowercase();
        let action = if action.is_empty() {
            if req.contains_key("sections")
                || req.contains_key("data")
                || req.contains_key("format")
                || req.contains_key("raw")
                || req.contains_key("document")
            {
                "load".to_owned()
            } else {
                "status".to_owned()
            }
        } else {
            action
        };

        match action.as_str() {
            "status" => {
                let nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
                Ok(nav.route_status_json())
            }
            "load" | "import" => {
                let mut doc = parse_route_auto(payload, Some(&self.maps_db))?;
                if !doc.source.provider.eq_ignore_ascii_case("hoyolab") {
                    let lang_tag = hoyolab_lang_tag(Some(&get_language()));
                    for sec in &mut doc.sections {
                        for stop in &mut sec.stops {
                            if !stop.note.is_empty() {
                                stop.note =
                                    text_for_hud_lang(&clean_guide_text(&stop.note), lang_tag);
                            }
                        }
                    }
                }
                let preserve_section = json_truthy(req.get("preserve_section"), false);
                let silent = json_truthy(req.get("silent"), false);
                let mut sec_idx = json_i64(req.get("section_index"))
                    .filter(|&v| v >= 0)
                    .map(|v| v as usize);
                let mut marked: Vec<String> = req
                    .get("marked_ids")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();

                if let Some(sources) = req.get("community_sources").and_then(Value::as_array) {
                    for src_val in sources {
                        let pin_id = json_str_trimmed(src_val.get("pin_id"));
                        let doc_id = pin_id
                            .strip_prefix("appsample:")
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let type_code = json_str_trimmed(src_val.get("type_code"));
                        if let Some(doc_id) = doc_id
                            && let Some(source) = CommunitySource::appsample(&type_code, doc_id)
                        {
                            self.guide_fetcher.register_community_source(&pin_id, source);
                        }
                    }
                }

                {
                    let mut rs = self.route_state.lock().unwrap_or_else(|e| e.into_inner());
                    rs.legs.clear();
                    rs.last_route = Some(payload.clone());
                }
                let st = {
                    let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
                    if sec_idx.is_none()
                        && preserve_section
                        && let Some((cur_doc, cur_sec)) = nav.active_route_doc()
                        && cur_doc.source.provider == doc.source.provider
                        && cur_doc.source.path_id == doc.source.path_id
                        && !doc.sections.is_empty()
                    {
                        sec_idx = Some(cur_sec.min(doc.sections.len().saturating_sub(1)));
                    }
                    marked.extend(nav.collected_ids.iter().cloned());
                    nav.load_route_document(doc, sec_idx, &marked);
                    nav.route_status_json()
                };
                self.push_route_state_update(&st);
                self.record_diag_event(
                    "route_load",
                    &format!(
                        "provider={} map={} secs={}",
                        st.get("provider").and_then(Value::as_str).unwrap_or(""),
                        st.get("map_id").and_then(Value::as_i64).unwrap_or(0),
                        st.get("section_count").and_then(Value::as_u64).unwrap_or(0)
                    ),
                );
                if !silent {
                    self.notify_route_loaded_in_game(&st);
                }
                Ok(st)
            }
            "sync_marked" => {
                let marked: Vec<String> = req
                    .get("marked_ids")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let changed = {
                    let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
                    nav.sync_route_marked_ids(&marked)
                };
                let section_pushed = if changed {
                    self.maybe_notify_route_section_completion()
                } else {
                    false
                };
                let st = self
                    .nav_controller
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .route_status_json();
                if changed && !section_pushed {
                    self.push_route_state_update(&st);
                }
                Ok(st)
            }
            "section" => {
                let idx = json_i64(req.get("section_index")).unwrap_or(0).max(0) as usize;
                let (ok_sel, lock_cleared, st) = {
                    let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
                    let had_lock = nav.locked_target_pin().is_some();
                    let ok_sel = nav.select_route_section(idx);
                    let has_lock = nav.locked_target_pin().is_some();
                    (ok_sel, had_lock && !has_lock, nav.route_status_json())
                };
                if !ok_sel {
                    return Err(CoreError::InvalidArgument(format!(
                        "Invalid section_index: {idx}"
                    )));
                }
                if lock_cleared {
                    self.broadcast_target_lock_state();
                }
                self.push_route_state_update(&st);
                Ok(st)
            }
            "reset" => {
                let (was_reset, st) = {
                    let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
                    let ok = nav.reset_route_progress();
                    (ok, nav.route_status_json())
                };
                if !was_reset {
                    return Err(CoreError::InvalidArgument("No active route".to_owned()));
                }
                self.push_route_state_update(&st);
                self.nav_flash("hud.flash.route_reset", HudPalette::Info, 2.8, &[]);
                Ok(st)
            }
            "clear" => {
                self.mmap_overlay.hide();
                {
                    let mut rs = self.route_state.lock().unwrap_or_else(|e| e.into_inner());
                    rs.legs.clear();
                    rs.last_route = None;
                }
                let st = {
                    let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
                    nav.clear_route_document();
                    nav.route_status_json()
                };
                self.push_route_state_update(&st);
                self.record_diag_event("route_clear", "cleared");
                Ok(st)
            }
            "export" => {
                let nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
                let Some((doc, _)) = nav.active_route_doc() else {
                    return Err(CoreError::InvalidArgument("No active route".to_owned()));
                };
                Ok(json!({
                    "filename": doc.suggested_filename(),
                    "doc": doc.to_value()?,
                }))
            }
            "save" => {
                let doc = {
                    let nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
                    nav.active_route_doc().map(|(d, _)| d.clone())
                }
                .ok_or_else(|| CoreError::InvalidArgument("No active route".to_owned()))?;
                let saved_path = save_route_to_library(&self.paths.routes_dir(), &doc)?;
                Ok(json!({
                    "saved": true,
                    "filename": doc.suggested_filename(),
                    "path": saved_path.to_string_lossy(),
                }))
            }
            "list_saved" => {
                let routes = list_saved_routes(&self.paths.routes_dir())?;
                Ok(json!({ "routes": routes }))
            }
            "load_saved" => {
                let fname = json_str_trimmed(req.get("filename"));
                if fname.is_empty() {
                    return Err(CoreError::InvalidArgument("Missing filename".to_owned()));
                }
                let doc = load_saved_route(&self.paths.routes_dir(), &fname, Some(&self.maps_db))?;
                let st = {
                    let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
                    let marked: Vec<String> = nav.collected_ids.iter().cloned().collect();
                    nav.load_route_document(doc, None, &marked);
                    nav.route_status_json()
                };
                self.push_route_state_update(&st);
                self.notify_route_loaded_in_game(&st);
                Ok(st)
            }
            "delete_saved" => {
                let fname = json_str_trimmed(req.get("filename"));
                if fname.is_empty() {
                    return Err(CoreError::InvalidArgument("Missing filename".to_owned()));
                }
                let deleted = delete_saved_route(&self.paths.routes_dir(), &fname)?;
                Ok(json!({ "deleted": deleted, "filename": fname }))
            }
            "parse_share_url" => {
                let url = json_str_trimmed(req.get("url"));
                if let Some((map_id, share_id)) = parse_hoyolab_route_share_url(&url) {
                    Ok(json!({
                        "map_id": map_id,
                        "share_id": share_id,
                        "url": url,
                    }))
                } else {
                    Err(CoreError::InvalidArgument(
                        "Invalid HoYoLAB interactive-map share URL".to_owned(),
                    ))
                }
            }
            other => Err(CoreError::InvalidArgument(format!(
                "Unsupported route action: {other}"
            ))),
        }
    }

    /// Route-guidance (or locked single-pin) scene for the registered M-Map `view`.
    pub fn build_mmap_guide_scene(
        &self,
        game_rect: RectI32,
        view: ViewTransform,
        mode: MMapOverlayMode,
        lang: &str,
    ) -> Option<MMapGuideScene> {
        if mode == MMapOverlayMode::Off {
            return None;
        }
        let (doc, active, done) = {
            let nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pin) = nav.locked_target_pin().cloned() {
                let mname = self.localized_map_name(pin.map_id, "", lang);
                let sdoc = build_single_pin_route_doc(&self.maps_db, &pin, &mname);
                let sdone = vec![vec![false; sdoc.sections.first().map_or(0, |s| s.stops.len())]];
                (sdoc, 0usize, sdone)
            } else {
                let (doc, active) = nav.active_route_doc()?;
                let done: Vec<Vec<bool>> = doc
                    .sections
                    .iter()
                    .map(|sec| sec.stops.iter().map(|st| nav.is_route_stop_done(&st.id)).collect())
                    .collect();
                (doc.clone(), active, done)
            }
        };
        let route_map_name = self.localized_map_name(doc.map_id, &doc.map_name, lang);
        let view_map_name = self.localized_map_name(view.map_id, "", lang);
        compute_guide_scene(&GuideInput {
            doc: &doc,
            active,
            done: &done,
            view,
            game_rect,
            mode,
            lang,
            route_map_name: &route_map_name,
            view_map_name: &view_map_name,
        })
    }

    /// Text-only M-Map banner (route/locked pin, section, area / map to go to) for when no view is
    /// registered or the map drawer is open.
    pub fn build_mmap_fallback_scene(
        &self,
        game_rect: RectI32,
        mode: MMapOverlayMode,
        lang: &str,
        drawer_open: bool,
    ) -> Option<MMapGuideScene> {
        if mode == MMapOverlayMode::Off {
            return None;
        }
        let (doc, active) = {
            let nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pin) = nav.locked_target_pin().cloned() {
                let mname = self.localized_map_name(pin.map_id, "", lang);
                (build_single_pin_route_doc(&self.maps_db, &pin, &mname), 0usize)
            } else {
                let (doc, active) = nav.active_route_doc()?;
                (doc.clone(), active)
            }
        };
        let route_map_name = self.localized_map_name(doc.map_id, &doc.map_name, lang);
        let region = section_area_name(&self.maps_db, &doc, active, lang);
        compute_fallback_scene(&FallbackInput {
            doc: &doc,
            active,
            game_rect,
            mode,
            lang,
            route_map_name: &route_map_name,
            region_name: region.as_deref(),
            drawer_open,
        })
    }

    fn localized_map_name(&self, map_id: i32, raw: &str, lang: &str) -> String {
        let raw = if raw.trim().is_empty() {
            self.maps_db.map_name(map_id).unwrap_or("")
        } else {
            raw
        };
        HoYoLABLabelCatalog::get_map_name(map_id, Some(lang), raw)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn localize_floor(
        &self,
        map_id: i32,
        floor_id: Option<i32>,
        raw_short: &str,
        raw_full: Option<&str>,
        is_underground: bool,
        lang: &str,
    ) -> LocalizedFloor {
        localize_floor_names(
            &self.maps_db,
            &self.label_catalog,
            map_id,
            floor_id,
            raw_short,
            raw_full,
            is_underground,
            lang,
        )
    }

    pub fn localize_area(
        &self,
        map_id: i32,
        area_id: Option<i32>,
        raw_area_name: Option<&str>,
        lang: &str,
    ) -> Option<String> {
        localize_area_name(
            &self.maps_db,
            &self.label_catalog,
            map_id,
            area_id,
            raw_area_name,
            lang,
        )
    }

    pub fn prefetch_map_locales_for_lang(&self, lang: &str) {
        if lang.trim().to_ascii_lowercase().starts_with("vi") {
            return;
        }
        let mut map_ids: Vec<i32> = self
            .maps_db
            .maps
            .iter()
            .filter(|&(&mid, meta)| mid == 2 || !meta.point_groups.is_empty())
            .map(|(&mid, _)| mid)
            .collect();
        if map_ids.is_empty() {
            map_ids.push(2);
        }
        for mid in map_ids {
            self.label_catalog.prefetch_map_locale(mid, Some(lang));
        }
    }

    pub fn refresh_last_sync_localization(&self, lang: &str) {
        if let Some(last_sync) = self.server.last_sync_info()
            && let Some(mid) = json_i64(last_sync.get("map_id")).map(|m| m as i32)
        {
            let loc_map = HoYoLABLabelCatalog::get_map_name(mid, Some(lang), "");
            let area_id = json_i64(last_sync.get("area_id")).map(|a| a as i32);
            let prev_area = last_sync.get("area_name").and_then(Value::as_str);
            let loc_area = area_id
                .filter(|&a| a > 0)
                .and_then(|aid| self.localize_area(mid, Some(aid), prev_area, lang));
            let is_ug = json_truthy(last_sync.get("is_underground"), false);
            let floor_id = json_i64(last_sync.get("floor_id")).map(|f| f as i32);
            let prev_floor = last_sync.get("floor").and_then(Value::as_str);
            let loc_floor = if is_ug && floor_id.is_some_and(|f| f > 0) {
                let lf = self.localize_floor(
                    mid,
                    floor_id,
                    prev_floor.unwrap_or(""),
                    prev_floor,
                    true,
                    lang,
                );
                lf.full.or(Some(lf.short))
            } else {
                None
            };
            self.server.update_last_sync_localized(
                mid,
                &loc_map,
                loc_area.as_deref(),
                loc_floor.as_deref(),
            );
        }

        let pos_snap = {
            self.game_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_pos
                .clone()
        };
        if let Some(Value::Object(ref pos_obj)) = pos_snap {
            let mid = json_i64(pos_obj.get("map_id")).map(|m| m as i32).unwrap_or(2);
            let area_id = json_i64(pos_obj.get("area_id")).map(|a| a as i32);
            let prev_area = pos_obj.get("area_name").and_then(Value::as_str);
            let new_area = area_id
                .filter(|&a| a > 0)
                .and_then(|aid| self.localize_area(mid, Some(aid), prev_area, lang));
            let is_ug = json_truthy(pos_obj.get("is_underground"), false);
            let floor_id = json_i64(pos_obj.get("floor_id")).map(|f| f as i32);
            let prev_floor = pos_obj.get("floor_name").and_then(Value::as_str);
            let new_floor = if is_ug && floor_id.is_some_and(|f| f > 0) {
                Some(
                    self.localize_floor(
                        mid,
                        floor_id,
                        prev_floor.unwrap_or(""),
                        None,
                        true,
                        lang,
                    )
                    .short,
                )
            } else {
                None
            };
            if new_area.is_some() || new_floor.is_some() {
                let mut gs = self.game_state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(Value::Object(ref mut obj)) = gs.last_pos {
                    if let Some(area) = new_area {
                        obj.insert("area_name".to_owned(), Value::String(area));
                    }
                    if let Some(floor) = new_floor {
                        obj.insert("floor_name".to_owned(), Value::String(floor));
                    }
                }
            }
        }
    }

    pub fn apply_map_m_anchor(&self, res: &LocateResult) {
        self.apply_map_m_anchor_at(res, self.start_instant.elapsed().as_secs_f64());
    }

    pub fn apply_map_m_anchor_at(&self, res: &LocateResult, now_s: f64) {
        if !res.has_world_coords {
            return;
        }
        let Some(world_x) = res.world_x else {
            return;
        };
        let Some(world_y) = res.world_y else {
            return;
        };
        let map_id = res.map_id.unwrap_or(2);
        let is_ug = res.is_underground;
        let floor_id = res.floor_id;
        let lang = get_language();
        let floor_name = self
            .localize_floor(
                map_id,
                floor_id,
                &res.floor_short,
                res.hoyolab_floor_name.as_deref(),
                is_ug,
                &lang,
            )
            .short;
        let area_name = self.localize_area(map_id, res.area_id, res.area_name.as_deref(), &lang);

        let pos_info = json!({
            "map_id": map_id,
            "area_id": res.area_id,
            "area_name": area_name,
            "lat": world_y,
            "lng": world_x,
            "world_x": world_x,
            "world_y": world_y,
            "heading": res.heading,
            "camera_heading": res.heading,
            "view_heading": res.heading,
            "is_underground": is_ug,
            "group_id": res.group_id,
            "floor_id": floor_id,
            "floor_name": floor_name,
        });
        {
            let mut gs = self.game_state.lock().unwrap_or_else(|e| e.into_inner());
            gs.last_pos = Some(pos_info);
        }

        {
            let mut guard = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((ref mut tracker, ref mut last_ts)) = *guard {
                let ts = if now_s < *last_ts { *last_ts } else { now_s };
                *last_ts = ts;
                let _ = tracker.set_map_m_anchor(
                    map_id,
                    world_x,
                    world_y,
                    is_ug,
                    floor_id,
                    &floor_name,
                    Some(ts),
                );
            }
        }

        self.anchor_seq.fetch_add(1, Ordering::AcqRel);
        self.prefetch_underground_overlays_around(map_id, world_x, world_y);
        if self.radar_active.load(Ordering::Acquire) {
            self.prefetch_radar_tiles_around(map_id, world_x, world_y);
        }
        self.push_lan_snapshot(true);
    }

    /// Manually anchors player position & floor from the web map (and optionally locks floor).
    #[allow(clippy::too_many_arguments)]
    pub fn apply_manual_anchor(
        &self,
        map_id: i32,
        world_x: f64,
        world_y: f64,
        is_underground: bool,
        group_id: Option<i32>,
        floor_id: Option<i32>,
        floor_name: Option<&str>,
        lock_floor: bool,
    ) -> CoreResult<Value> {
        if !world_x.is_finite() || !world_y.is_finite() {
            return Err(CoreError::InvalidArgument(
                "Manual location requires finite coordinates".to_owned(),
            ));
        }
        let eff_map_id = if map_id > 0 { map_id } else { 2 };
        let has_map_meta = self.maps_db.map(eff_map_id).is_some();
        let eff_fid = if is_underground {
            floor_id
                .filter(|&f| {
                    f > 0 && (!has_map_meta || self.maps_db.get_floor_overlay(eff_map_id, f, None).is_some())
                })
                .or_else(|| {
                    self.maps_db
                        .infer_unique_underground_floor(eff_map_id, world_y, world_x, 20.0)
                        .map(|(fid, _)| fid)
                })
                .or_else(|| {
                    let mut cands = self
                        .maps_db
                        .find_overlapping_floors(eff_map_id, world_x, world_y, 20.0);
                    cands.sort_by(|a, b| {
                        let ia = a.lx <= world_x && world_x <= a.rx && a.ly <= world_y && world_y <= a.ry;
                        let ib = b.lx <= world_x && world_x <= b.rx && b.ly <= world_y && world_y <= b.ry;
                        ib.cmp(&ia).then_with(|| {
                            let aa = (a.rx - a.lx) * (a.ry - a.ly);
                            let ab = (b.rx - b.lx) * (b.ry - b.ly);
                            aa.total_cmp(&ab)
                        })
                    });
                    cands.first().map(|r| r.floor_id)
                })
        } else {
            None
        };
        let eff_gid = if is_underground {
            group_id
                .filter(|&g| g > 0)
                .or_else(|| eff_fid.and_then(|f| self.maps_db.resolve_floor_group_id(eff_map_id, f)))
        } else {
            None
        };
        let lang = get_language();
        let supplied_name = floor_name.map(str::trim).filter(|s| !s.is_empty());
        let eff_fname = if is_underground {
            if let Some(s) = supplied_name {
                s.to_owned()
            } else if eff_fid.is_some() {
                self.localize_floor(eff_map_id, eff_fid, "", None, true, &lang)
                    .short
            } else {
                "B1".to_owned()
            }
        } else {
            "G".to_owned()
        };
        let (eff_area_id, raw_area_name) = self
            .maps_db
            .nearest_area_for_pos(eff_map_id, world_x, world_y)
            .map(|(aid, aname)| (Some(aid), aname))
            .unwrap_or((None, None));
        let eff_area_name =
            self.localize_area(eff_map_id, eff_area_id, raw_area_name.as_deref(), &lang);
        let eff_map_name = HoYoLABLabelCatalog::get_map_name(
            eff_map_id,
            Some(&lang),
            self.maps_db.map_name(eff_map_id).unwrap_or(""),
        );

        self.prefetch_underground_overlays_around(eff_map_id, world_x, world_y);
        self.prefetch_radar_tiles_around(eff_map_id, world_x, world_y);

        let now_s = self.start_instant.elapsed().as_secs_f64();
        let heading_opt = {
            let gs = self.game_state.lock().unwrap_or_else(|e| e.into_inner());
            gs.last_pos
                .as_ref()
                .and_then(|lp| lp.get("heading").and_then(Value::as_f64))
                .filter(|v| v.is_finite())
        };
        let pos_info = json!({
            "map_id": eff_map_id,
            "area_id": eff_area_id,
            "area_name": eff_area_name,
            "lat": world_y,
            "lng": world_x,
            "world_x": world_x,
            "world_y": world_y,
            "heading": heading_opt,
            "camera_heading": heading_opt,
            "view_heading": heading_opt,
            "is_underground": is_underground,
            "group_id": eff_gid,
            "floor_id": eff_fid,
            "floor_name": eff_fname,
        });
        {
            let mut gs = self.game_state.lock().unwrap_or_else(|e| e.into_inner());
            gs.last_pos = Some(pos_info);
        }
        {
            let mut guard = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((ref mut tracker, ref mut last_ts)) = *guard {
                let ts = if now_s < *last_ts { *last_ts } else { now_s };
                *last_ts = ts;
                tracker
                    .set_manual_anchor(
                        eff_map_id,
                        world_x,
                        world_y,
                        is_underground,
                        eff_fid,
                        &eff_fname,
                        lock_floor,
                        Some(ts),
                    )
                    .map_err(|e| CoreError::InvalidArgument(e.to_string()))?;
            }
        }
        self.anchor_seq.fetch_add(1, Ordering::AcqRel);
        let payload = json!({
            "type": "SYNC_POSITION_ONLY",
            "source": "manual",
            "detected": true,
            "has_world_coords": true,
            "map_id": eff_map_id,
            "map_name": eff_map_name,
            "area_id": eff_area_id,
            "area_name": eff_area_name,
            "world_x": world_x,
            "world_y": world_y,
            "lat": world_y,
            "lng": world_x,
            "heading": heading_opt,
            "is_underground": is_underground,
            "group_id": eff_gid,
            "floor_id": eff_fid,
            "floor_short": eff_fname,
            "floor_name": eff_fname,
            "manual_floor_locked": lock_floor,
        });
        self.server.broadcast(payload, false, false);
        self.push_lan_snapshot(true);
        let _ = self.audio.play("info", false);
        self.nav_flash(
            "hud.flash.manual_location_set",
            HudPalette::Info,
            2.4,
            &[("floor", &eff_fname)],
        );
        Ok(json!({
            "ok": true,
            "action": "set_manual_location",
            "map_id": eff_map_id,
            "lat": world_y,
            "lng": world_x,
            "world_x": world_x,
            "world_y": world_y,
            "is_underground": is_underground,
            "group_id": eff_gid,
            "floor_id": eff_fid,
            "floor_name": eff_fname,
            "manual_floor_locked": lock_floor,
        }))
    }

    /// Clears any active manual floor lock on the minimap tracker.
    pub fn clear_manual_floor_lock(&self) -> bool {
        let cleared = {
            let mut guard = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_mut()
                .is_some_and(|(tr, _)| tr.clear_manual_floor_lock())
        };
        if cleared {
            self.server.broadcast(
                json!({
                    "type": "MANUAL_FLOOR_LOCK_UPDATED",
                    "locked": false,
                }),
                false,
                false,
            );
            self.nav_flash(
                "hud.flash.manual_floor_unlocked",
                HudPalette::Info,
                2.0,
                &[],
            );
        }
        cleared
    }

    pub fn resolve_nav_hud_labels(&self) -> (String, String, String, String) {
        let gp_cfg = self.config.read().unwrap_or_else(|e| e.into_inner()).gamepad.clone();
        let snap = self.gamepad_mgr.telemetry_snapshot();
        let style = GamepadGlyphStyle::from_str_lossy(&snap.detected_glyph_style);

        let resolve = |act: &str| -> String {
            if gp_cfg.enabled
                && let Some(raw) = gp_cfg.bindings.get(act)
                && !raw.trim().is_empty()
            {
                let disp = format_gamepad_combo_display(raw, style);
                if !disp.is_empty() {
                    return disp;
                }
            }
            self.hotkey_mgr.get_display_name(act)
        };

        (
            resolve("nav_mark"),
            resolve("nav_guide"),
            resolve("nav_layout"),
            resolve("nav_guide_next"),
        )
    }

    pub fn refresh_nav_hud_labels(&self) {
        let (mark, guide, layout, guide_next) = self.resolve_nav_hud_labels();
        self.nav_hud
            .set_hotkey_labels(Some(&mark), Some(&guide), Some(&layout));
        self.nav_hud.set_guide_next_hotkey_label(&guide_next);
    }

    pub fn nav_flash(&self, key: &str, kind: HudPalette, duration_s: f64, args: &[(&str, &str)]) {
        self.nav_hud.flash(&t(key, args), kind, duration_s);
    }

    pub fn apply_guide(self: &Arc<Self>, guide: &PinGuide) {
        let cur_id = {
            let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pin) = nav.get_pin_mut(&guide.pin_id) {
                merge_guide_into_pin(pin, guide);
            }
            nav.current_target().map(|p| p.id.clone())
        };
        let img_decoded = if let Some(ref bytes) = guide.image_bytes
            && !guide.image_url.is_empty()
        {
            self.nav_hud.put_guide_image(&guide.image_url, bytes)
        } else {
            false
        };
        if cur_id.as_deref() == Some(guide.pin_id.as_str()) {
            let status = if guide.ok && (!guide.description.is_empty() || img_decoded) {
                "ready"
            } else if !guide.ok || (!guide.image_url.is_empty() && !img_decoded) {
                "error"
            } else {
                "empty"
            };
            self.nav_hud.set_guide_status(status);
            self.nav_hud.set_guide_suggestion(
                guide.suggestion.map(|(i, n)| (guide.pin_id.as_str(), i, n)),
            );
        }
    }

    pub fn ensure_guide(self: &Arc<Self>, pin: Option<&NavPin>) {
        let Some(pin) = pin else {
            self.nav_hud.set_guide_status("");
            self.nav_hud.set_guide_suggestion(None);
            return;
        };
        if let Some(cached) = self.guide_fetcher.get_cached(&pin.id, None) {
            self.apply_guide(&cached);
            return;
        }
        let state_weak = Arc::downgrade(self);
        let queued = self.guide_fetcher.request(
            &pin.id,
            pin.map_id,
            move |guide| {
                if let Some(st) = state_weak.upgrade() {
                    st.apply_guide(&guide);
                }
            },
            None,
        ) || self.guide_fetcher.request_community_guide(
            &pin.id,
            &pin.description,
            &pin.image_url,
            {
                let state_weak = Arc::downgrade(self);
                move |guide| {
                    if let Some(st) = state_weak.upgrade() {
                        st.apply_guide(&guide);
                    }
                }
            },
            None,
        ) || (!pin.image_url.is_empty()
            && self.guide_fetcher.request_inline_guide(
                &pin.id,
                &pin.description,
                &pin.image_url,
                {
                    let state_weak = Arc::downgrade(self);
                    move |guide| {
                        if let Some(st) = state_weak.upgrade() {
                            st.apply_guide(&guide);
                        }
                    }
                },
                None,
            ));
        if queued {
            self.nav_hud.set_guide_status("loading");
        } else if !self.guide_fetcher.is_loading(&pin.id, None) {
            self.nav_hud.set_guide_status(if pin.has_spot_content() {
                ""
            } else {
                "empty"
            });
        }
    }

    pub fn broadcast_nav_mark(&self, pin: &NavPin, action: &str) -> bool {
        if !self.server.has_active_client(10.0) {
            return false;
        }
        self.server.broadcast(
            json!({
                "type": "NAV_MARK_PIN",
                "action": action,
                "pin_id": pin.id,
                "lat": pin.lat,
                "lng": pin.lng,
                "map_id": pin.map_id,
                "floor_id": pin.floor_id,
                "is_underground": pin.is_underground,
                "is_route_stop": pin.stop_kind.is_some(),
                "name": pin.display_name(),
            }),
            false,
            false,
        );
        true
    }

    pub fn broadcast_target_lock_state(&self) {
        let locked_val = self
            .nav_controller
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .locked_target_pin()
            .map(NavPin::to_wire_json);
        self.server.broadcast(
            json!({
                "type": "TARGET_LOCK_UPDATED",
                "locked_target": locked_val,
            }),
            false,
            false,
        );
    }

    pub fn active_target_wire_json(&self) -> Value {
        let nav = self
            .nav_controller
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(pin) = nav.current_target_peek().cloned() else {
            return Value::Null;
        };
        let is_locked = nav
            .locked_target_pin()
            .is_some_and(|locked| locked.id == pin.id);
        let is_route_stop = pin.stop_kind.is_some();
        let mode = if is_locked {
            "locked"
        } else if is_route_stop {
            "route"
        } else {
            "auto"
        };
        let accent: Option<String> = if is_route_stop {
            nav.active_route_doc()
                .filter(|(doc, _)| doc.map_id == pin.map_id)
                .and_then(|(doc, sec_idx)| doc.sections.get(sec_idx))
                .map(|sec| sec.color.clone())
        } else {
            None
        };
        let mut val = pin.to_wire_json();
        if let Value::Object(ref mut m) = val {
            m.insert("is_locked".to_owned(), Value::Bool(is_locked));
            m.insert("is_route_stop".to_owned(), Value::Bool(is_route_stop));
            m.insert("mode".to_owned(), Value::String(mode.to_owned()));
            m.insert(
                "accent".to_owned(),
                accent.map(Value::String).unwrap_or(Value::Null),
            );
        }
        val
    }

    pub fn broadcast_active_target_state(&self, force: bool) {
        let target_val = self.active_target_wire_json();
        let sig = match target_val.as_object() {
            Some(obj) => {
                let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
                let mode = obj.get("mode").and_then(Value::as_str).unwrap_or("auto");
                let map_id = obj.get("map_id").and_then(Value::as_i64).unwrap_or(2);
                let lat = obj.get("lat").and_then(Value::as_f64).unwrap_or(0.0);
                let lng = obj.get("lng").and_then(Value::as_f64).unwrap_or(0.0);
                let accent = obj.get("accent").and_then(Value::as_str).unwrap_or("");
                format!("{id}|{mode}|{map_id}|{lat:.2}|{lng:.2}|{accent}")
            }
            None => String::new(),
        };
        {
            let mut guard = self
                .last_bcast_active_target_sig
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !force && *guard == sig {
                return;
            }
            *guard = sig;
        }
        self.server.broadcast_ephemeral(json!({
            "type": "NAV_TARGET_UPDATED",
            "target": target_val,
        }));
    }

    pub fn set_engine_active(&self, active: bool) -> bool {
        self.engine_active.store(active, Ordering::Release);
        self.server.set_engine_active(active);

        for act in HOTKEY_ACTIONS {
            self.hotkey_mgr.set_enabled(act, active);
        }

        if !active {
            self.nav_hud.set_edit_mode(false);
            self.nav_hud.set_guide_open(false, None);
            self.set_radar_edit_mode(false);
            self.hide_radar();
            self.state_machine
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset();
            self.pause_minimap_tracker("standby");
            self.nav_hud.hide();
        }
        self.refresh_tray_state();
        active
    }

    pub fn set_hotkeys(&self, payload: &Value) -> CoreResult<Value> {
        let req_map = payload.as_object().cloned().unwrap_or_default();
        let has_batch = HOTKEY_ACTIONS
            .iter()
            .any(|act| req_map.contains_key(&format!("hotkey_{act}")));

        let mut results = Map::new();
        let mut all_ok = true;
        let mut nav_changed = false;
        let mut applied: Vec<(String, String)> = Vec::new();

        // Keep `config_io_lock` outermost and NEVER hold `self.config.write()` across
        // `hotkey_mgr.update_binding` -> `join_hook_thread`, because `gh-kb-hook` invokes
        // `should_suppress` -> `config.read()`, which would AB-BA deadlock.
        let _io_guard = self
            .config_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        {
            let mut apply_one = |act: &str, raw_key: &str| {
                let norm = raw_key.trim().to_ascii_lowercase();
                if norm.is_empty() || !HOTKEY_ACTIONS.contains(&act) {
                    all_ok = false;
                    results.insert(
                        act.to_owned(),
                        json!({"ok": false, "hotkey": norm, "display_name": ""}),
                    );
                    return;
                }
                let ok = self.hotkey_mgr.update_binding(act, &norm);
                let dname = if ok {
                    applied.push((act.to_owned(), norm.clone()));
                    if act.starts_with("nav_") {
                        nav_changed = true;
                    }
                    self.hotkey_mgr.get_display_name(act)
                } else {
                    all_ok = false;
                    format_hotkey_display_name(&norm)
                };
                results.insert(
                    act.to_owned(),
                    json!({"ok": ok, "hotkey": norm, "display_name": dname}),
                );
            };

            if has_batch {
                for act in HOTKEY_ACTIONS {
                    let kname = format!("hotkey_{act}");
                    let val_str = json_str_trimmed(req_map.get(&kname));
                    if !val_str.is_empty() {
                        apply_one(act, &val_str);
                    }
                }
            } else if req_map.contains_key("action") && req_map.contains_key("hotkey") {
                let act = json_str_trimmed(req_map.get("action")).to_ascii_lowercase();
                let new_k = json_str_trimmed(req_map.get("hotkey"));
                apply_one(&act, &new_k);
            } else if req_map.contains_key("hotkey") {
                let new_k = json_str_trimmed(req_map.get("hotkey"));
                apply_one("sync", &new_k);
            }
        }

        if nav_changed {
            self.refresh_nav_hud_labels();
        }

        if !applied.is_empty() {
            let cfg_clone = {
                let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
                for (act, norm) in &applied {
                    set_hotkey_field(&mut cfg, act, norm);
                }
                cfg.clone()
            };
            if let Err(err) = self.save_config_locked(&cfg_clone) {
                tracing::warn!(
                    "Failed to save config after set_hotkeys ({}): {err}",
                    self.config_path.display()
                );
            }
        }

        Ok(json!({
            "ok": all_ok,
            "results": results,
        }))
    }

    pub fn is_foreground_for_gamepad(&self) -> bool {
        if !self.engine_active.load(Ordering::Acquire) {
            return false;
        }
        let mut own_hwnds = Vec::new();
        if let Some(h) = self.nav_hud.hwnd() {
            own_hwnds.push(h);
        }
        own_hwnds.extend(self.mmap_overlay.hwnds());
        if let Ok(guard) = self.radar_map.try_lock()
            && let Some(ref ctrl) = *guard
            && let Some(h) = ctrl.hwnd()
        {
            own_hwnds.push(h);
        }
        if WindowFinder::is_foreground_game_or_own(&WINDOW_TITLES, &own_hwnds) {
            return true;
        }
        let active_prov = self.server.active_provider();
        WindowFinder::is_foreground_map_browser(Some(active_prov.as_str()))
    }

    pub fn gamepad_status_json(&self) -> Value {
        let gp_cfg = self.config.read().unwrap_or_else(|e| e.into_inner()).gamepad.clone();
        let snap = self.gamepad_mgr.telemetry_snapshot();
        let style = GamepadGlyphStyle::from_str_lossy(&snap.detected_glyph_style);
        let bindings = gp_cfg.resolved_bindings_map();
        let mut display_bindings = Map::new();
        for act in GAMEPAD_ACTION_NAMES {
            let combo = bindings.get(act).map(String::as_str).unwrap_or("");
            let disp = if combo.is_empty() {
                String::new()
            } else {
                format_gamepad_combo_display(combo, style)
            };
            display_bindings.insert(act.to_owned(), Value::String(disp));
        }

        json!({
            "enabled": gp_cfg.enabled,
            "hud_safe_area": gp_cfg.hud_safe_area,
            "glyph_style": gp_cfg.glyph_style,
            "detected_glyph_style": snap.detected_glyph_style,
            "trigger_threshold": gp_cfg.trigger_threshold,
            "stick_deadzone": gp_cfg.stick_deadzone,
            "bindings": bindings,
            "display_bindings": Value::Object(display_bindings),
            "connected_controllers": snap.connected_controllers,
            "poll_hz": snap.poll_hz,
            "foreground_active": snap.foreground_active,
        })
    }

    fn apply_gamepad_runtime_update(&self, next_gp: &gh_core::gamepad::GamepadConfig, safe_changed: bool) -> Value {
        self.gamepad_mgr.update_config(next_gp.clone());
        if safe_changed {
            self.nav_hud.set_gamepad_mode(next_gp.hud_safe_area);
        }
        self.refresh_nav_hud_labels();
        let status_json = self.gamepad_status_json();
        self.server.broadcast(
            json!({
                "type": "GAMEPAD_UPDATED",
                "gamepad": status_json,
            }),
            false,
            false,
        );
        status_json
    }

    pub fn maybe_auto_enable_gamepad_on_controller_connect(self: &Arc<Self>) -> bool {
        let count = self.gamepad_mgr.telemetry_snapshot().connected_controllers.len();
        self.maybe_auto_enable_gamepad_with_count(count)
    }

    pub fn maybe_auto_enable_gamepad_with_count(
        self: &Arc<Self>,
        connected_count: usize,
    ) -> bool {
        if connected_count == 0 {
            return false;
        }
        {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            if !cfg.gamepad.should_auto_enable_on_connect() {
                return false;
            }
        }
        let (_cfg_clone, (activated, next_gp, safe_changed), _) = self.mutate_and_save_config(|cfg| {
            let prev_safe = cfg.gamepad.hud_safe_area;
            if !cfg.gamepad.should_auto_enable_on_connect() {
                return (false, cfg.gamepad.clone(), false);
            }
            cfg.gamepad.activate_safe_defaults();
            let safe_changed = cfg.gamepad.hud_safe_area != prev_safe;
            (true, cfg.gamepad.clone(), safe_changed)
        });
        if !activated {
            return false;
        }
        tracing::info!("[Gamepad] Auto-enabled safe default bindings on first controller connect");
        self.apply_gamepad_runtime_update(&next_gp, safe_changed);
        true
    }

    pub fn set_gamepad(self: &Arc<Self>, payload: &Value) -> CoreResult<Value> {
        let req = payload.as_object().cloned().unwrap_or_default();
        let (_cfg_clone, (next_gp, safe_changed), _) = self.mutate_and_save_config(|cfg| {
            let prev_safe = cfg.gamepad.hud_safe_area;
            cfg.gamepad.user_configured = true;

            if let Some(b) = req.get("enabled").and_then(Value::as_bool) {
                cfg.gamepad.enabled = b;
            }
            if let Some(b) = req
                .get("hud_safe_area")
                .or_else(|| req.get("gamepad_hud_layout"))
                .and_then(Value::as_bool)
            {
                cfg.gamepad.hud_safe_area = b;
            }
            if let Some(gs) = req.get("glyph_style").and_then(Value::as_str) {
                cfg.gamepad.glyph_style = gs.to_owned();
            }
            if let Some(tt) = req.get("trigger_threshold").and_then(Value::as_f64)
                && tt.is_finite()
            {
                cfg.gamepad.trigger_threshold = tt as f32;
            }
            if let Some(sd) = req.get("stick_deadzone").and_then(Value::as_f64)
                && sd.is_finite()
            {
                cfg.gamepad.stick_deadzone = sd as f32;
            }
            if req.get("clear").and_then(Value::as_bool) == Some(true) {
                cfg.gamepad.bindings.clear();
            }
            if let Some(preset) = req.get("preset").and_then(Value::as_str)
                && preset.trim().eq_ignore_ascii_case("safe")
            {
                cfg.gamepad.bindings = safe_default_gamepad_bindings();
            }
            if let Some(map) = req.get("bindings").and_then(Value::as_object) {
                for (act, val) in map {
                    if let Some(combo) = val.as_str() {
                        cfg.gamepad.set_action_binding(act, combo);
                    }
                }
            }
            if let (Some(act), Some(combo)) = (
                req.get("action").and_then(Value::as_str),
                req.get("combo").or_else(|| req.get("binding")).and_then(Value::as_str),
            ) {
                cfg.gamepad.set_action_binding(act, combo);
            }

            cfg.gamepad.normalize();
            let safe_changed = cfg.gamepad.hud_safe_area != prev_safe;
            (cfg.gamepad.clone(), safe_changed)
        });

        let status_json = self.apply_gamepad_runtime_update(&next_gp, safe_changed);
        Ok(json!({
            "ok": true,
            "gamepad": status_json,
        }))
    }

    pub fn handle_gamepad_record(&self, mode: &str, payload: &Value) -> CoreResult<Value> {
        let req = payload.as_object().cloned().unwrap_or_default();
        match mode {
            "start" => {
                let action = req
                    .get("action")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                self.gamepad_mgr
                    .start_recording(action)
                    .map_err(CoreError::InvalidArgument)?;
            }
            "cancel" => {
                self.gamepad_mgr.cancel_recording();
            }
            _ => {}
        }
        let record = self.gamepad_mgr.poll_record_status();
        Ok(json!({
            "ok": true,
            "record": record,
        }))
    }

    pub fn check_gamepad_conflicts(&self, payload: &Value) -> CoreResult<Value> {
        let req = payload.as_object().cloned().unwrap_or_default();
        let cfg_gp = self.config.read().unwrap_or_else(|e| e.into_inner()).gamepad.clone();
        let snap = self.gamepad_mgr.telemetry_snapshot();
        let lang = req
            .get("lang")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(get_language);

        let mut bindings = cfg_gp.bindings;
        if let Some(map) = req.get("bindings").and_then(Value::as_object) {
            for (k, v) in map {
                if let Some(s) = v.as_str() {
                    bindings.insert(k.to_ascii_lowercase(), s.to_owned());
                }
            }
        }
        let raw_style = req
            .get("glyph_style")
            .and_then(Value::as_str)
            .unwrap_or(&cfg_gp.glyph_style);
        let style = match GamepadGlyphStyle::from_str_lossy(raw_style) {
            GamepadGlyphStyle::Auto => GamepadGlyphStyle::from_str_lossy(&snap.detected_glyph_style),
            other => other,
        };

        Ok(HotkeyConflictAdvisor::analyze_gamepad_bindings(
            &bindings,
            &lang,
            style,
        ))
    }

    pub fn set_language(self: &Arc<Self>, lang: &str) -> CoreResult<Value> {
        let lower = lang.trim().to_ascii_lowercase();
        let raw = if matches!(lower.as_str(), "vi" | "en" | "auto") {
            lower
        } else {
            "auto".to_owned()
        };

        let (_cfg_clone, (resolved, offline_gate), _) = self.mutate_and_save_config(|cfg| {
            let resolved = set_language(Some(&raw), Some(&Win32LocaleProvider::new()));
            cfg.language = raw.clone();
            let offline = !cfg.hoyolab_sync.auto_check_on_startup
                || cfg.hoyolab_sync.auto_update_mode.eq_ignore_ascii_case("off");
            (resolved, offline)
        });

        let cur_map_id = self
            .game_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_pos
            .as_ref()
            .and_then(|v| json_i64(v.get("map_id")))
            .map(|i| i as i32)
            .unwrap_or(2);

        if !offline_gate {
            self.label_catalog.prefetch(cur_map_id, Some(&resolved));
            self.prefetch_map_locales_for_lang(&resolved);
        }
        self.refresh_last_sync_localization(&resolved);
        self.nav_hud.set_language(Some(&resolved));

        let cur_target = {
            let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
            let cur_id = nav.current_target().map(|p| p.id.clone());
            if let Some(ref pid) = cur_id
                && let Some(pin) = nav.get_pin_mut(pid)
            {
                pin.description.clear();
            }
            nav.current_target().cloned()
        };
        if let Some(ref tgt) = cur_target
            && !offline_gate
        {
            self.ensure_guide(Some(tgt));
        }

        if let Some(tray) = self
            .tray
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            tray.set_language(Some(&resolved));
        }
        self.refresh_tray_state();

        Ok(json!({
            "language": raw,
            "resolved": resolved,
        }))
    }

    pub fn set_nav_hud(&self, payload: &Value) -> CoreResult<Value> {
        #[derive(Default)]
        struct NavHudApplyPlan {
            custom_pos_set: Option<Option<[f64; 2]>>,
            position_set: Option<(String, Option<[f64; 2]>)>,
            force_edit_true_on_custom: bool,
            edit_req_toggle: bool,
            edit_req_set: Option<bool>,
            capture_visible_set: Option<bool>,
            guide_zoom_set: Option<String>,
            hide_mmap: bool,
        }

        let req = payload.as_object().cloned().unwrap_or_default();
        let (cfg_clone, plan, _) = self.mutate_and_save_config(|cfg| {
            let mut plan = NavHudApplyPlan::default();

            if let Some(v) = req.get("enabled").or_else(|| req.get("nav_hud_enabled"))
                && !v.is_null()
            {
                cfg.nav_hud_enabled = json_truthy(Some(v), true);
            }

            if let Some(cp_val) = req.get("custom_pos") {
                let parsed = if let Some(arr) = cp_val.as_array()
                    && arr.len() == 2
                    && let (Some(fx), Some(fy)) = (json_f64(Some(&arr[0])), json_f64(Some(&arr[1])))
                    && fx.is_finite()
                    && fy.is_finite()
                {
                    NavMiniHud::norm_custom_pos(Some([fx, fy]))
                } else {
                    None
                };
                cfg.nav_hud_custom_pos = parsed;
                plan.custom_pos_set = Some(parsed);
            }

            if let Some(pos_raw) = req
                .get("position")
                .or_else(|| req.get("nav_hud_position"))
                .and_then(Value::as_str)
            {
                let norm = pos_raw.trim().to_ascii_lowercase();
                if !norm.is_empty() {
                    if norm == "custom" && cfg.nav_hud_custom_pos.is_none() {
                        if cfg.nav_hud_position == "custom" {
                            cfg.nav_hud_position = "under_minimap".to_owned();
                        }
                        plan.position_set =
                            Some((cfg.nav_hud_position.clone(), cfg.nav_hud_custom_pos));
                        plan.force_edit_true_on_custom = true;
                    } else {
                        let parsed = NavMiniHud::norm_position_mode(Some(&norm));
                        cfg.nav_hud_position = parsed.as_str().to_owned();
                        plan.position_set =
                            Some((cfg.nav_hud_position.clone(), cfg.nav_hud_custom_pos));
                    }
                }
            }

            if let Some(edit_req) = req.get("edit_mode").filter(|v| !v.is_null()) {
                if edit_req
                    .as_str()
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("toggle"))
                {
                    plan.edit_req_toggle = true;
                } else {
                    plan.edit_req_set = Some(json_truthy(Some(edit_req), false));
                }
            }

            if let Some(cap_req) = req
                .get("capture_visible")
                .or_else(|| req.get("nav_hud_capture_visible"))
                .filter(|v| !v.is_null())
            {
                let vis = json_truthy(Some(cap_req), false);
                cfg.nav_hud_capture_visible = vis;
                plan.capture_visible_set = Some(vis);
            }

            if let Some(zoom_req) = req
                .get("guide_zoom_mode")
                .or_else(|| req.get("nav_hud_guide_zoom_mode"))
                .and_then(Value::as_str)
            {
                let norm = NavMiniHud::norm_guide_zoom_mode(Some(zoom_req));
                cfg.nav_hud_guide_zoom_mode = norm.as_str().to_owned();
                plan.guide_zoom_set = Some(cfg.nav_hud_guide_zoom_mode.clone());
            }

            if let Some(ov_req) = req.get("mmap_overlay_mode").and_then(Value::as_str) {
                let norm = ov_req.trim().to_ascii_lowercase();
                if VALID_MMAP_OVERLAY_MODES.contains(&norm.as_str()) {
                    cfg.mmap_overlay_mode = norm;
                    if cfg.mmap_overlay_mode == "off" {
                        plan.hide_mmap = true;
                    }
                }
            }

            plan
        });

        // Apply all HUD / Radar / M-Map / Capturer side effects AFTER releasing config_io_lock &
        // config.write() to eliminate AB-BA deadlocks with apply_radar_enabled & config_watcher.
        if let Some(parsed) = plan.custom_pos_set {
            self.nav_hud.set_custom_position(parsed);
        }
        if let Some((pos, custom)) = plan.position_set {
            self.nav_hud.set_position_mode(&pos, custom);
            if plan.force_edit_true_on_custom {
                self.nav_hud.set_edit_mode(true);
            }
        }
        if plan.edit_req_toggle {
            let editing = self.nav_hud.toggle_edit_mode();
            self.set_radar_edit_mode(editing);
        } else if let Some(want) = plan.edit_req_set {
            self.nav_hud.set_edit_mode(want);
            self.set_radar_edit_mode(want);
        }
        if let Some(vis) = plan.capture_visible_set {
            self.nav_hud.set_capture_visible(vis);
            if self.radar_active.load(Ordering::Acquire)
                && let Ok(guard) = self.radar_map.lock()
                && let Some(ref ctrl) = *guard
            {
                ctrl.set_capture_visible(vis);
            }
            if !vis {
                self.mmap_overlay.set_capture_visible(false);
                self.capturer.release_window_capture();
            }
        }
        if let Some(ref gz) = plan.guide_zoom_set {
            self.nav_hud.set_guide_zoom_mode(gz);
        }
        if plan.hide_mmap {
            self.mmap_overlay.hide();
        }
        let edit_mode = self.nav_hud.is_edit_mode();
        if !cfg_clone.nav_hud_enabled && !edit_mode {
            self.nav_hud.hide();
        }

        Ok(json!({
            "enabled": cfg_clone.nav_hud_enabled,
            "nav_hud_enabled": cfg_clone.nav_hud_enabled,
            "position": cfg_clone.nav_hud_position,
            "nav_hud_position": cfg_clone.nav_hud_position,
            "custom_pos": cfg_clone.nav_hud_custom_pos,
            "edit_mode": edit_mode,
            "capture_visible": cfg_clone.nav_hud_capture_visible,
            "nav_hud_capture_visible": cfg_clone.nav_hud_capture_visible,
            "guide_zoom_mode": cfg_clone.nav_hud_guide_zoom_mode,
            "nav_hud_guide_zoom_mode": cfg_clone.nav_hud_guide_zoom_mode,
            "mmap_overlay_mode": cfg_clone.mmap_overlay_mode,
        }))
    }

    /// Who owns sync/mark feedback for the event happening now: `true` = in-game HUD toast +
    /// chime, `false` = the HoYoLAB page (its own toast/beep/animation). Replaces the old manual
    /// "Single-Monitor Mode" toggle: the in-game HUD speaks up whenever the user cannot see a map
    /// tab (no fresh `visible` report), and always on a single monitor where the browser sits
    /// behind the game even if Chromium's occlusion tracking misreports it.
    pub fn native_feedback_wanted(&self) -> bool {
        WindowFinder::get_monitor_count() <= 1 || !self.server.any_map_tab_visible()
    }

    pub fn handle_hotkey_action(&self) {
        let native_fb = self.native_feedback_wanted();

        let (mut game_hwnd, mut rect) = {
            let gs = self.game_state.lock().unwrap_or_else(|e| e.into_inner());
            (gs.hwnd, gs.rect)
        };
        if rect.is_none_or(|r| r.width < 1000 || r.height < 600)
            && let Some((hwnd_found, l, t, w, h)) =
                WindowFinder::get_game_window(&WINDOW_TITLES, true)
        {
            let r = RectI32 {
                x: l,
                y: t,
                width: w,
                height: h,
            };
            rect = Some(r);
            if hwnd_found != 0 {
                game_hwnd = Some(hwnd_found);
            }
            let mut gs = self.game_state.lock().unwrap_or_else(|e| e.into_inner());
            gs.rect = Some(r);
            if hwnd_found != 0 {
                gs.hwnd = Some(hwnd_found);
            }
        }

        if native_fb && !self.server.has_active_client(10.0) {
            self.hud_toast.show_toast(
                &t("toast.map_not_ready.title", &[]),
                &t("toast.map_not_ready.detail", &[]),
                ToastKind::Error,
                2800,
                rect,
            );
            self.audio.play("error", false);
            return;
        }

        let Some(r) = rect else {
            if native_fb {
                self.hud_toast.show_toast(
                    &t("toast.not_detected.title", &[]),
                    &t("toast.not_detected.detail", &[]),
                    ToastKind::Warning,
                    2500,
                    None,
                );
                self.audio.play("warning", false);
            }
            self.server.broadcast(
                json!({"type": "SYNC_AND_MARK", "detected": false, "native_feedback": native_fb}),
                native_fb,
                false,
            );
            return;
        };

        let full_frame_opt = if self.mmap_overlay.capture_visible()
            && let Some(hwnd) = game_hwnd
            && hwnd != 0
        {
            self.capturer
                .capture_window_client(hwnd, r.x, r.y, r.width, r.height)
                .or_else(|| self.capturer.capture_region(r.x, r.y, r.width, r.height))
        } else {
            self.capturer.capture_region(r.x, r.y, r.width, r.height)
        };
        let Some(full_frame) = full_frame_opt else {
            if native_fb {
                self.hud_toast.show_toast(
                    &t("toast.not_detected.title", &[]),
                    &t("borderless.tip", &[]),
                    ToastKind::Warning,
                    2500,
                    Some(r),
                );
                self.audio.play("warning", false);
            }
            self.server.broadcast(
                json!({"type": "SYNC_AND_MARK", "detected": false, "native_feedback": native_fb}),
                native_fb,
                false,
            );
            return;
        };

        let res_opt = self
            .locator
            .as_ref()
            .and_then(|loc| {
                let res = loc.locate_player_frame(full_frame.as_view(), false, None);
                gh_cv::locator::release_thread_scratch();
                res
            });

        if let Ok(bgr) = gh_cv::ops::color::frame_view_to_bgr(full_frame.as_view()) {
            self.state_machine
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .mark_synced(Some(bgr.view()));
        }

        if let Some(res) = res_opt
            && res.detected
        {
            let lang = get_language();
            let mut payload = match res.to_json_value() {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            payload.insert("type".to_owned(), Value::String("SYNC_AND_MARK".to_owned()));
            payload.insert("native_feedback".to_owned(), Value::Bool(native_fb));
            localize_locate_payload(
                &mut payload,
                &res,
                &self.maps_db,
                &self.label_catalog,
                &lang,
            );
            self.server
                .broadcast(Value::Object(payload), false, false);
            if res.has_world_coords {
                self.apply_map_m_anchor(&res);
            }
        } else {
            if native_fb {
                self.hud_toast.show_toast(
                    &t("toast.not_detected.title", &[]),
                    &t("toast.not_detected.detail", &[]),
                    ToastKind::Warning,
                    2500,
                    Some(r),
                );
                self.audio.play("warning", false);
            }
            self.server.broadcast(
                json!({"type": "SYNC_AND_MARK", "detected": false, "native_feedback": native_fb}),
                native_fb,
                false,
            );
        }
    }

    pub fn handle_debug_action(&self, trigger_source: &str, user_note: &str, broadcast: bool) -> Value {
        let create_zip = trigger_source != "hotkey_debug";
        let bundle = self
            .diagnostics
            .capture_and_create_bundle_with_zip(
                None,
                None,
                trigger_source,
                user_note,
                true,
                None,
                "",
                None,
                None,
                create_zip,
            )
            .unwrap_or_else(|e| json!({"success": false, "error": e.to_string()}));
        if broadcast {
            self.server.broadcast(
                json!({
                    "type": "DIAGNOSTIC_CAPTURED",
                    "folder_name": bundle.get("folder_name").and_then(Value::as_str).unwrap_or(""),
                    "zip_name": bundle.get("zip_name").and_then(Value::as_str).unwrap_or(""),
                    "zip_created": bundle.get("zip_created").and_then(Value::as_bool).unwrap_or(false),
                    "zip_size_bytes": bundle.get("zip_size_bytes").and_then(Value::as_u64).unwrap_or(0),
                    "has_world_coords": bundle.get("has_world_coords").and_then(Value::as_bool).unwrap_or(false),
                    "reason": bundle.get("reason").and_then(Value::as_str).unwrap_or(""),
                    "summary": bundle.get("summary").cloned().unwrap_or(Value::Null),
                }),
                false,
                false,
            );
        }
        self.confirm_diagnostic_in_game(trigger_source, &bundle);
        bundle
    }

    /// Confirms an `Alt+F12` capture in game with a toast and chime.
    ///
    /// The only other sign of a save is the HoYoLAB page's note modal, which sits on another
    /// monitor or behind the fullscreen game, and third-party map tabs show nothing at all. So
    /// without this the player cannot tell whether the report was saved. Captures started from
    /// the web page or the tray are confirmed there and get no toast. Returns the toast title
    /// when one was shown.
    pub fn confirm_diagnostic_in_game(&self, trigger_source: &str, bundle: &Value) -> Option<String> {
        if trigger_source != "hotkey_debug" {
            return None;
        }
        let (title, detail, kind, sound) = diagnostic_toast_content(bundle);
        let rect = self.game_state.lock().unwrap_or_else(|e| e.into_inner()).rect;
        let delivered = self.hud_toast.show_toast(&title, &detail, kind, 3500, rect);
        let sound_played = self.audio.play(sound, false);
        self.record_session_event_with("hud_feedback", || {
            json!({
                "event_type": "DIAGNOSTIC",
                "status": if kind == ToastKind::Success { "saved" } else { "error" },
                "seq": 0,
                "shown": true,
                "reason": "",
                "output": "toast",
                "delivered": delivered,
                "sound": sound,
                "sound_played": sound_played,
            })
        });
        Some(title)
    }

    pub fn build_diag_env_health(&self) -> Value {
        let mut contended_locks: Vec<&'static str> = Vec::new();
        let cfg_opt = match self.config.try_read() {
            Ok(c) => Some(c.clone()),
            Err(_) => {
                contended_locks.push("config");
                None
            }
        };
        let (game_hwnd, uipi_val) = match self.game_state.try_lock() {
            Ok(gs) => (
                gs.hwnd,
                gs.uipi_status
                    .as_ref()
                    .and_then(|u| serde_json::to_value(u).ok())
                    .unwrap_or(Value::Null),
            ),
            Err(_) => {
                contended_locks.push("game_state");
                (None, Value::Null)
            }
        };

        let (paimon_bootstrapped, global_relocator_ready, tracker_json) =
            match self.tracker.try_lock() {
                Ok(g) => g
                    .as_ref()
                    .map(|(tr, _)| {
                        let (dx, dy) = tr.calibrated_offset_px();
                        let paimon = tr.has_paimon_tpl();
                        let reloc = tr.global_relocator_ready();
                        let tj = json!({
                            "state": tr.state().as_str(),
                            "mode": tr.minimap_mode().as_str(),
                            "zoom_regime": tr.zoom_regime().as_str(),
                            "hud_layout": if tr.active_gamepad_hud() { "gamepad" } else { "desktop" },
                            "calibrated_offset_px": [dx, dy],
                            "matcher_calls": tr.matcher_calls(),
                            "stationary_skips": tr.stationary_skips(),
                            "last_match_ms": (tr.last_match_ms() * 100.0).round() / 100.0,
                        });
                        (paimon, reloc, tj)
                    })
                    .unwrap_or((false, false, json!({"state": "unavailable"}))),
                Err(_) => {
                    contended_locks.push("tracker");
                    (false, false, json!({"state": "contended"}))
                }
            };

        let (route_active, route_provider, route_sections) = match self.nav_controller.try_lock() {
            Ok(nav) => {
                if let Some((doc, _)) = nav.active_route_doc() {
                    (true, doc.source.provider.clone(), doc.sections.len())
                } else {
                    (false, String::new(), 0)
                }
            }
            Err(_) => {
                contended_locks.push("nav_controller");
                (false, "contended".to_owned(), 0)
            }
        };

        let (radar_running, radar_visible, radar_edit_mode) = match self.radar_map.try_lock() {
            Ok(g) => match g.as_ref() {
                Some(c) => (c.is_running(), c.is_visible(), c.is_edit_mode()),
                None => (false, false, false),
            },
            Err(_) => {
                contended_locks.push("radar_map");
                (self.is_radar_active(), false, false)
            }
        };

        let (terrain_count, cave_count, ui_anchors_count, ocr_available) = self
            .locator
            .as_ref()
            .map(|l| {
                (
                    l.terrain_map_count(),
                    l.cave_masks().len(),
                    l.ui_anchors().len(),
                    l.has_ocr(),
                )
            })
            .unwrap_or((0, 0, 0, false));

        let conflicts_summary = if let Some(ref cfg) = cfg_opt {
            let mut bindings = BTreeMap::new();
            for act in HOTKEY_ACTIONS {
                bindings.insert(act.to_owned(), get_hotkey_field(cfg, act));
            }
            let req = json!({
                "bindings": bindings,
                "lang": get_language(),
                "suppress_enabled": cfg.hotkey_suppress_conflicts,
            });
            let analysis = self
                .conflict_advisor
                .check_conflicts(&req)
                .unwrap_or(Value::Null);
            let mut internal_count = 0usize;
            let mut genshin_count = 0usize;
            let mut external_count = 0usize;
            if let Some(actions) = analysis.get("actions").and_then(Value::as_object) {
                for act_val in actions.values() {
                    if let Some(list) = act_val.get("conflicts").and_then(Value::as_array) {
                        for c in list {
                            match c.get("kind").and_then(Value::as_str).unwrap_or("") {
                                "internal" => internal_count += 1,
                                "genshin" => genshin_count += 1,
                                _ => external_count += 1,
                            }
                        }
                    }
                }
            }
            json!({
                "internal_count": internal_count,
                "genshin_count": genshin_count,
                "external_count": external_count,
            })
        } else {
            json!({})
        };

        let radar_pins_cached = match self.radar_pins.try_lock() {
            Ok(g) => g.as_ref().map(|(_, pins)| pins.len()).unwrap_or(0),
            Err(_) => {
                contended_locks.push("radar_pins");
                0
            }
        };
        let app_update_mode = cfg_opt
            .as_ref()
            .map(|c| c.app_update_mode.clone())
            .unwrap_or_else(|| "notify".to_owned());
        let updater_snap = self.updater.status_summary_json(&app_update_mode);

        let provider_and_overlays = json!({
            "active_provider": self.server.active_provider(),
            "poll_waiters": self.server.active_poll_waiters(),
            "has_active_client": self.server.has_active_client(15.0),
            "radar_pins_cached": radar_pins_cached,
            "radar_active": self.is_radar_active(),
            "radar_running": radar_running,
            "radar_visible": radar_visible,
            "radar_edit_mode": radar_edit_mode,
            "nav_hud_guide_open": self.nav_hud.is_guide_open(),
            "nav_hud_edit_mode": self.nav_hud.is_edit_mode(),
            "route_active": route_active,
            "route_provider": route_provider,
            "route_sections": route_sections,
            "lan_companion_running": self.lan_companion.is_running(),
            "app_update_mode": app_update_mode,
            "app_update_phase": updater_snap.get("phase").cloned().unwrap_or(Value::Null),
        });

        let hook_health =
            serde_json::to_value(self.hotkey_mgr.health_snapshot()).unwrap_or(Value::Null);
        let process_resources =
            serde_json::to_value(gh_platform::sys_info::collect_process_resources())
                .unwrap_or(Value::Null);
        let tracking_perf = self
            .diag_perf
            .snapshot(self.start_instant.elapsed().as_millis() as u64);
        let gamepad_health = self.gamepad_mgr.telemetry_snapshot();

        json!({
            "uptime_sec": self.start_instant.elapsed().as_secs(),
            "elevated_self": gh_platform::game_settings::is_process_elevated(),
            "engine_active": self.engine_active.load(Ordering::Acquire),
            "game_hwnd": game_hwnd,
            "uipi_status": uipi_val,
            "datasets": {
                "multimap_maps_count": self.maps_db.maps.len(),
                "terrain_maps_count": terrain_count,
                "cave_masks_count": cave_count,
                "ui_anchors_count": ui_anchors_count,
                "paimon_bootstrapped": paimon_bootstrapped,
                "global_relocator_ready": global_relocator_ready,
                "ocr_available": ocr_available,
                "hd_tile_downloads": self.hd_provider.downloads(),
            },
            "minimap_tracker": tracker_json,
            "wgc_window_capture": self.capturer.window_capture_status(),
            "mmap_overlay_capture_visible": self.mmap_overlay.capture_visible(),
            "hotkey_conflicts_summary": conflicts_summary,
            "hook_health": hook_health,
            "connected_controllers": gamepad_health.connected_controllers,
            "gamepad_health": gamepad_health,
            "process_resources": process_resources,
            "tracking_perf": tracking_perf,
            "provider_and_overlays": provider_and_overlays,
            "previous_session": self.previous_session.clone().unwrap_or(Value::Null),
            "contended_locks": contended_locks,
            "runtime_timeline": self.event_ring.snapshot(),
        })
    }

    pub fn handle_switch_hotkey(&self) {
        if !self.engine_active.load(Ordering::Acquire) {
            return;
        }
        let active_prov = self.server.active_provider();
        let server_cb = self.server.clone();
        let cb = move || {
            server_cb.broadcast(json!({"type": "FOCUS_MAP_TAB"}), false, false);
        };
        let target = WindowSwitcher::toggle_game_and_browser_for_provider(
            &WINDOW_TITLES,
            Some(active_prov.as_str()),
            Some(&cb),
        );
        if target == "no_browser" {
            let rect = self
                .game_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rect;
            self.hud_toast.show_toast(
                &t("toast.map_not_ready.title", &[]),
                &t("toast.map_not_ready.detail", &[]),
                ToastKind::Warning,
                2400,
                rect,
            );
            self.audio.play("warning", false);
        }
    }

    pub fn handle_nav_mark_hotkey(&self) {
        if !self.engine_active.load(Ordering::Acquire) {
            return;
        }
        let (target, dist, ready, now_s) = {
            let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
            let tgt = nav.current_target().cloned();
            let d = nav.last_guidance().and_then(|g| {
                if g.target.as_ref().map(|t| &t.id) == tgt.as_ref().map(|t| &t.id) {
                    g.target_distance_m
                } else {
                    None
                }
            });
            (tgt, d, nav.selection_ready(), nav.now_s())
        };
        let Some(target) = target else {
            self.nav_flash("hud.flash.no_target", HudPalette::Warning, 2.6, &[]);
            self.audio.play("warning", false);
            return;
        };
        if !ready {
            self.nav_flash("hud.flash.no_target", HudPalette::Warning, 2.6, &[]);
            self.audio.play("warning", false);
            return;
        }

        let confirmed = {
            let conf = self
                .nav_mark_confirm
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            conf.pin_id.as_deref() == Some(target.id.as_str())
                && conf.until.is_some_and(|u| now_s < u)
        };
        if let Some(d) = dist
            && d > NAV_MARK_CONFIRM_DIST_M
            && !confirmed
        {
            let mut conf = self
                .nav_mark_confirm
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            conf.pin_id = Some(target.id.clone());
            conf.until = Some(now_s + 3.0);
            let meters = (d.round() as i64).to_string();
            let hk = self.hotkey_mgr.get_display_name("nav_mark");
            self.nav_flash(
                "hud.flash.far_confirm",
                HudPalette::Warning,
                3.0,
                &[("meters", &meters), ("hotkey", &hk)],
            );
            return;
        }

        {
            let mut conf = self
                .nav_mark_confirm
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            conf.pin_id = None;
            conf.until = None;
        }

        let (marked, lock_changed) = {
            let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
            let had_lock = nav.locked_target_pin().is_some();
            nav.mark_collected(Some(&target.id));
            let has_lock = nav.locked_target_pin().is_some();
            (nav.collected_ids.contains(&target.id), had_lock != has_lock)
        };
        if !marked {
            self.nav_flash("hud.flash.no_target", HudPalette::Warning, 2.6, &[]);
            return;
        }
        if lock_changed {
            self.broadcast_target_lock_state();
        }

        let name = target.display_name().to_owned();
        if self.broadcast_nav_mark(&target, "mark") {
            let undo_hk = self.hotkey_mgr.get_display_name("nav_undo");
            self.nav_flash(
                "hud.flash.marked",
                HudPalette::Success,
                3.2,
                &[("name", &name), ("undo", &undo_hk)],
            );
        } else {
            self.nav_controller
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .mark_local_only_collected(&target.id);
            self.nav_flash(
                "hud.flash.marked_local",
                HudPalette::Success,
                3.2,
                &[("name", &name)],
            );
        }
        self.audio.play("success", false);
        let section_pushed = self.maybe_notify_route_section_completion();
        if !section_pushed && !self.sync_active_route_progress_update() {
            self.push_lan_snapshot(true);
            self.broadcast_active_target_state(false);
        }
    }

    pub fn handle_nav_undo_hotkey(&self) {
        if !self.engine_active.load(Ordering::Acquire) {
            return;
        }
        let (last_action, pin_id, pin_opt) = {
            let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
            match nav.peek_history() {
                None => (None, String::new(), None),
                Some((act, pid)) => {
                    let act_owned = act.to_owned();
                    let pid_owned = pid.to_owned();
                    let pin = nav.get_pin(&pid_owned).cloned();
                    nav.undo();
                    (Some(act_owned), pid_owned, pin)
                }
            }
        };
        let Some(action) = last_action else {
            self.nav_flash("hud.flash.nothing_to_undo", HudPalette::Info, 2.6, &[]);
            return;
        };
        let mut web_synced = true;
        if action == "collected" {
            web_synced = pin_opt
                .as_ref()
                .is_some_and(|pin| self.broadcast_nav_mark(pin, "unmark"));
        }
        let display = pin_opt
            .as_ref()
            .map(|p| p.display_name().to_owned())
            .unwrap_or(pin_id);
        if action == "collected" && !web_synced {
            self.nav_flash("hud.flash.web_unmark_failed", HudPalette::Warning, 3.5, &[]);
            self.audio.play("warning", false);
        } else {
            self.nav_flash(
                "hud.flash.undone",
                HudPalette::Info,
                2.6,
                &[("name", &display)],
            );
            self.audio.play("info", false);
        }
        if !self.sync_active_route_progress_update() {
            self.push_lan_snapshot(true);
            self.broadcast_active_target_state(false);
        }
    }

    pub fn handle_nav_guide_hotkey(self: &Arc<Self>) {
        if !self.engine_active.load(Ordering::Acquire) {
            return;
        }
        let opened = self.nav_hud.toggle_guide();
        if opened {
            let cur = self
                .nav_controller
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .current_target()
                .cloned();
            if cur.is_none() {
                self.nav_flash("hud.flash.no_target", HudPalette::Warning, 2.6, &[]);
            }
            self.ensure_guide(cur.as_ref());
        }
    }

    /// Shows the target pin's next community guide suggestion (AppSample screenshots, by votes),
    /// so the player can skip memes and unrelated photos. Opens the guide card if it is closed.
    pub fn handle_nav_guide_next_hotkey(self: &Arc<Self>) {
        if !self.engine_active.load(Ordering::Acquire) {
            return;
        }
        let cur = self
            .nav_controller
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_target()
            .cloned();
        let Some(pin) = cur else {
            self.nav_flash("hud.flash.no_target", HudPalette::Warning, 2.6, &[]);
            return;
        };
        if !self.nav_hud.is_guide_open() {
            self.nav_hud.set_guide_open(true, None);
        }
        let state_weak = Arc::downgrade(self);
        let result = self.guide_fetcher.next_community_suggestion(
            &pin.id,
            move |guide| {
                if let Some(st) = state_weak.upgrade() {
                    st.apply_guide(&guide);
                    if let Some((i, n)) = guide.suggestion {
                        st.nav_flash(
                            "hud.flash.guide_next",
                            HudPalette::Info,
                            1.6,
                            &[("index", &i.to_string()), ("total", &n.to_string())],
                        );
                    }
                }
            },
            None,
        );
        match result {
            NextSuggestion::Queued => {
                self.nav_flash("hud.flash.guide_next_loading", HudPalette::Info, 1.6, &[]);
            }
            NextSuggestion::Single => {
                self.nav_flash("hud.flash.guide_single", HudPalette::Info, 2.0, &[]);
            }
            NextSuggestion::Unavailable => {
                if self.guide_fetcher.has_community_source(&pin.id) {
                    // The list is not loaded yet: load the first suggestion.
                    self.ensure_guide(Some(&pin));
                } else {
                    self.nav_flash("hud.flash.guide_no_suggestions", HudPalette::Info, 2.2, &[]);
                }
            }
        }
    }

    /// Alt+E: locks navigation like clicking a pin and Navigate on the web map, so the player
    /// never has to Alt+Tab. The first press locks the pin already shown; each further press
    /// moves the lock to the next pin. The lock holds until Alt+F marks the pin (guidance then
    /// returns to the nearest pin) or Cancel lock (Alt+F2) clears it. Routes only step.
    pub fn handle_nav_next_hotkey(&self) {
        if !self.engine_active.load(Ordering::Acquire) {
            return;
        }
        let (picked, locked, lock_changed) = {
            let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
            let had_lock = nav.locked_target_pin().map(|p| p.id.clone());
            let picked = nav.lock_or_cycle_target().map(|p| p.display_name().to_owned());
            let has_lock = nav.locked_target_pin().map(|p| p.id.clone());
            (picked, has_lock.is_some(), had_lock != has_lock)
        };
        if lock_changed {
            self.broadcast_target_lock_state();
            self.push_lan_snapshot(true);
        }
        self.broadcast_active_target_state(false);
        match picked {
            Some(name) if locked => {
                self.nav_flash("hud.flash.locked_target", HudPalette::Info, 2.8, &[("name", &name)]);
            }
            Some(name) => {
                self.nav_flash("hud.flash.next", HudPalette::Info, 2.0, &[("name", &name)]);
            }
            None => self.nav_flash("hud.flash.no_target", HudPalette::Warning, 2.6, &[]),
        }
    }

    pub fn handle_nav_unlock_hotkey(&self) {
        if !self.engine_active.load(Ordering::Acquire) {
            return;
        }
        let cleared = {
            let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
            nav.clear_user_locks()
        };
        if cleared {
            self.nav_flash("hud.flash.unlocked_target", HudPalette::Info, 2.2, &[]);
            self.audio.play("info", false);
            self.broadcast_target_lock_state();
            self.push_lan_snapshot(true);
            self.broadcast_active_target_state(false);
        } else {
            // Nothing was locked: say so instead of staying silent.
            self.nav_flash("hud.flash.no_lock", HudPalette::Info, 1.8, &[]);
        }
    }

    pub fn handle_route_prev_hotkey(self: &Arc<Self>) {
        self.handle_route_section_step_hotkey(-1);
    }

    pub fn handle_route_next_hotkey(self: &Arc<Self>) {
        self.handle_route_section_step_hotkey(1);
    }

    fn handle_route_section_step_hotkey(self: &Arc<Self>, delta: isize) {
        if !self.engine_active.load(Ordering::Acquire) {
            return;
        }
        let (step, status_opt, next_target) = {
            let mut nav = self.nav_controller.lock().unwrap_or_else(|e| e.into_inner());
            let step = nav.step_route_section(delta);
            if matches!(step, RouteSectionStepResult::Switched { .. }) {
                let st = nav.route_status_json();
                let tgt = nav.current_target_peek().cloned();
                (step, Some(st), tgt)
            } else {
                (step, None, None)
            }
        };
        let nav_hud_enabled = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .nav_hud_enabled;
        let game_rect = self
            .game_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rect;

        match step {
            RouteSectionStepResult::NoRoute => {
                self.nav_flash("hud.flash.route_none", HudPalette::Warning, 2.4, &[]);
                if !nav_hud_enabled {
                    self.hud_toast.show_toast(
                        &t("hud.flash.route_none", &[]),
                        "",
                        ToastKind::Warning,
                        2200,
                        game_rect,
                    );
                }
            }
            RouteSectionStepResult::SingleSection { section_name, .. } => {
                self.nav_flash(
                    "hud.flash.route_single_section",
                    HudPalette::Info,
                    2.2,
                    &[("name", &section_name)],
                );
                if !nav_hud_enabled {
                    self.hud_toast.show_toast(
                        &t("hud.flash.route_single_section", &[("name", &section_name)]),
                        "",
                        ToastKind::Info,
                        2200,
                        game_rect,
                    );
                }
            }
            RouteSectionStepResult::Switched {
                section_index,
                section_total,
                section_name,
                done,
                total,
                lock_cleared,
            } => {
                if lock_cleared {
                    self.broadcast_target_lock_state();
                }
                if let Some(ref st) = status_opt {
                    self.push_route_state_update(st);
                }
                self.ensure_guide(next_target.as_ref());
                self.audio.play("info", false);

                let sec = format!("S{}/{}", section_index + 1, section_total);
                let progress = format!("{done}/{total}");
                let short_tag = format!("S{}", section_index + 1);
                let sec_name = section_name.trim();
                let msg = if sec_name.is_empty() || sec_name.eq_ignore_ascii_case(&short_tag) {
                    t(
                        "hud.flash.route_section_switched_short",
                        &[("sec", &sec), ("progress", &progress)],
                    )
                } else {
                    t(
                        "hud.flash.route_section_switched",
                        &[("sec", &sec), ("name", sec_name), ("progress", &progress)],
                    )
                };
                self.nav_hud.flash(&msg, HudPalette::Info, 2.6);
                if !nav_hud_enabled {
                    self.hud_toast
                        .show_toast(&msg, "", ToastKind::Info, 2200, game_rect);
                }
                self.record_diag_event(
                    "route_section_hotkey",
                    &format!("delta={delta} sec={}/{}", section_index + 1, section_total),
                );
            }
        }
    }

    pub fn handle_nav_layout_hotkey(&self) {
        let editing = self.nav_hud.toggle_edit_mode();
        self.set_radar_edit_mode(editing);
        if !editing {
            self.nav_flash("hud.edit.saved", HudPalette::Success, 2.0, &[]);
        } else if self.radar_waiting_for_position() {
            // The Mini-HUD shows the edit hint instead of flashes, so explain the empty Radar
            // card with a toast: without it a first-time user sees no map and gives up.
            self.hud_toast.show_toast(
                &t("toast.radar_no_position.title", &[]),
                &t("toast.radar_no_position.body", &[]),
                ToastKind::Info,
                5000,
                Some(self.overlay_anchor_rect()),
            );
        }
    }

    pub fn is_radar_active(&self) -> bool {
        self.radar_active.load(Ordering::Acquire)
    }

    /// `true` when the Radar is on but the tracker feeds it no position (first run, login
    /// screen, menus, pause, map open).
    fn radar_waiting_for_position(&self) -> bool {
        self.radar_active.load(Ordering::Acquire)
            && self
                .radar_map
                .lock()
                .map(|g| g.as_ref().is_none_or(|c| !c.has_live_scene()))
                .unwrap_or(false)
    }

    /// Game window to anchor overlays on when the tracker may have none: the last tracked
    /// rect, else the game window found now, else the primary screen.
    fn overlay_anchor_rect(&self) -> RectI32 {
        let known = self.game_state.lock().unwrap_or_else(|e| e.into_inner()).rect;
        if let Some(r) = known.filter(|r| r.width >= 1000 && r.height >= 600) {
            return r;
        }
        let (x, y, width, height) = match WindowFinder::get_game_window(&WINDOW_TITLES, true) {
            Some((_, l, t, w, h)) => (l, t, w, h),
            None => {
                let (sw, sh) = WindowFinder::get_screen_dimensions();
                (0, 0, sw, sh)
            }
        };
        RectI32 {
            x,
            y,
            width: width.max(640),
            height: height.max(480),
        }
    }

    /// Empty card the Radar shows in Edit Mode until the tracker sends a scene.
    fn radar_edit_placeholder(&self) -> RadarEditPlaceholder {
        let layout_hk = self.hotkey_mgr.get_display_name("nav_layout");
        RadarEditPlaceholder {
            game_rect: self.overlay_anchor_rect(),
            edit_hint: t("radar.edit.hint", &[("hotkey", &layout_hk)]),
            status: t("radar.edit.no_position", &[]),
        }
    }

    pub fn set_radar_edit_mode(&self, enabled: bool) {
        if !self.radar_active.load(Ordering::Acquire) {
            return;
        }
        // Built before locking `radar_map`: it takes `game_state` and may enumerate windows.
        let placeholder = enabled.then(|| self.radar_edit_placeholder());
        if let Ok(guard) = self.radar_map.lock()
            && let Some(ref ctrl) = *guard
        {
            if placeholder.is_some() {
                ctrl.set_edit_placeholder(placeholder);
            }
            ctrl.set_edit_mode(enabled);
        }
    }

    pub fn hide_radar(&self) {
        if !self.radar_active.load(Ordering::Acquire) {
            return;
        }
        if let Ok(guard) = self.radar_map.lock()
            && let Some(ref ctrl) = *guard
        {
            ctrl.hide();
        }
    }

    pub fn shutdown_radar(&self) {
        self.radar_active.store(false, Ordering::Release);
        self.suppress_ctx.set_radar_hwnd(None);
        let ctrl_opt = self
            .radar_map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(ctrl) = ctrl_opt {
            ctrl.close();
        }
        self.pin_icon_cache.stop();
        *self.radar_pins.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Enables or completely tears down the Native Floating Live Radar Map.
    /// Turning OFF destroys the Win32 window, UI/decoder threads, icon worker, and all RGBA caches
    /// so zero CPU, threads, HWND, or RAM remain allocated.
    pub fn apply_radar_enabled(self: &Arc<Self>, enabled: bool) {
        self.record_diag_event("radar_toggle", if enabled { "on" } else { "off" });
        if !enabled {
            self.shutdown_radar();
            return;
        }
        // Snapshot config BEFORE locking radar_map to preserve lock order (config -> radar_map).
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner()).clone();
        let edit_placeholder = self
            .nav_hud
            .is_edit_mode()
            .then(|| self.radar_edit_placeholder());
        let mut slot = self.radar_map.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            self.radar_active.store(true, Ordering::Release);
            return;
        }
        self.pin_icon_cache.reopen();
        let assets: Arc<dyn RadarAssetSource> = Arc::new(AppRadarAssetSource {
            hd_provider: Arc::clone(&self.hd_provider),
            ug_provider: Arc::clone(&self.ug_provider),
            icon_cache: self.pin_icon_cache.clone(),
            maps_db: Arc::clone(&self.maps_db),
        });
        let st_weak = Arc::downgrade(self);
        let on_layout_saved: gh_hud::radar_map::RadarLayoutCallback =
            Arc::new(move |rel_rect, zoom, opacity| {
                if let Some(st) = st_weak.upgrade() {
                    let (cfg_saved, _, _) = st.mutate_and_save_config(|c| {
                        c.radar_rect = rel_rect;
                        c.radar_zoom = zoom;
                        c.radar_opacity = opacity;
                        c.normalize();
                    });
                    st.server.broadcast(
                        json!({
                            "type": "RADAR_UPDATED",
                            "enabled": cfg_saved.radar_enabled,
                            "radar_enabled": cfg_saved.radar_enabled,
                            "radar_rect": cfg_saved.radar_rect,
                            "radar_zoom": cfg_saved.radar_zoom,
                            "radar_opacity": cfg_saved.radar_opacity,
                        }),
                        false,
                        false,
                    );
                }
            });
        let radar_offset = self.radar_screen_offset;
        let ctrl = RadarMapController::new_with_offset(
            assets,
            cfg.radar_rect,
            cfg.radar_zoom,
            cfg.radar_opacity,
            cfg.nav_hud_capture_visible,
            Some(on_layout_saved),
            radar_offset,
        );
        self.suppress_ctx.set_radar_hwnd(ctrl.hwnd());
        if edit_placeholder.is_some() {
            ctrl.set_edit_placeholder(edit_placeholder);
            ctrl.set_edit_mode(true);
        }
        *slot = Some(ctrl);
        drop(slot);
        self.radar_active.store(true, Ordering::Release);

        // Immediately hydrate pins from any already-cached `/lan_pins` snapshot & warm coarse layer.
        if let Some(raw_json) = self.lan_companion.latest_pins_snapshot_json()
            && let Ok(val) = serde_json::from_str::<Value>(&raw_json)
        {
            self.on_lan_pins_received(&val);
        }
        let cur_mid = self
            .game_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_pos
            .as_ref()
            .and_then(|v| json_i64(v.get("map_id")))
            .map(|i| i as i32)
            .unwrap_or(2);
        self.hd_provider.prefetch_coarse_overview_async(cur_mid);
    }

    pub fn set_radar(self: &Arc<Self>, payload: &Value) -> CoreResult<Value> {
        let req = payload.as_object().cloned().unwrap_or_default();
        let (cfg_clone, _, _) = self.mutate_and_save_config(|cfg| {
            if let Some(v) = req.get("enabled").or_else(|| req.get("radar_enabled"))
                && !v.is_null()
            {
                cfg.radar_enabled = json_truthy(Some(v), cfg.radar_enabled);
            }
            if let Some(z) = json_f64(req.get("radar_zoom")) {
                cfg.radar_zoom = z;
            }
            if let Some(op) = json_f64(req.get("radar_opacity")) {
                cfg.radar_opacity = op;
            }
            if let Some(r) = req.get("radar_rect") {
                if r.is_null() {
                    cfg.radar_rect = None;
                } else if let Some(arr) = r.as_array()
                    && arr.len() == 4
                    && let (Some(x), Some(y), Some(w), Some(h)) = (
                        arr[0].as_f64(),
                        arr[1].as_f64(),
                        arr[2].as_f64(),
                        arr[3].as_f64(),
                    )
                {
                    cfg.radar_rect = Some([x, y, w, h]);
                }
            }
            cfg.normalize();
        });

        self.apply_radar_enabled(cfg_clone.radar_enabled);
        if cfg_clone.radar_enabled
            && let Ok(guard) = self.radar_map.lock()
            && let Some(ref ctrl) = *guard
        {
            ctrl.set_layout_params(
                cfg_clone.radar_rect,
                cfg_clone.radar_zoom,
                cfg_clone.radar_opacity,
            );
        }

        Ok(json!({
            "enabled": cfg_clone.radar_enabled,
            "radar_enabled": cfg_clone.radar_enabled,
            "radar_rect": cfg_clone.radar_rect,
            "radar_zoom": cfg_clone.radar_zoom,
            "radar_opacity": cfg_clone.radar_opacity,
        }))
    }

    pub fn handle_radar_toggle_hotkey(self: &Arc<Self>) {
        if !self.engine_active.load(Ordering::Acquire) {
            return;
        }
        let next_enabled = !self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .radar_enabled;
        let Ok(res) = self.set_radar(&json!({"enabled": next_enabled})) else {
            return;
        };
        let final_enabled = res
            .get("radar_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(next_enabled);

        let mut bcast = match res {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        bcast.insert(
            "type".to_owned(),
            Value::String("RADAR_UPDATED".to_owned()),
        );
        self.server.broadcast(Value::Object(bcast), false, false);

        let rect = self
            .game_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rect;
        let toast_key = if final_enabled {
            "toast.radar_shown"
        } else {
            "toast.radar_hidden"
        };
        self.hud_toast.show_toast(
            &t(toast_key, &[]),
            &self.hotkey_mgr.get_display_name("radar_toggle"),
            ToastKind::Info,
            1500,
            rect,
        );
        self.audio.play("info", false);
    }

    /// Reconciles cached `radar_pins` against the authoritative unmarked-pin coverage disc from
    /// `POST /nearby_pins` so pins already marked on HoYoLAB/providers disappear from the Radar
    /// immediately even when `/lan_pins` lags, is throttled/deduped, or carries stale `marked = 0`.
    pub fn reconcile_radar_pins_with_nearby(
        &self,
        map_id: i32,
        lat: f64,
        lng: f64,
        coverage_radius: f64,
        norm_pins: &[NavPin],
    ) {
        if !lat.is_finite()
            || !lng.is_finite()
            || !coverage_radius.is_finite()
            || coverage_radius <= 0.0
        {
            return;
        }
        let mut effective_radius = coverage_radius;
        if norm_pins.len() >= NEARBY_PINS_QUERY_LIMIT {
            let max_dist = norm_pins
                .iter()
                .map(|p| (p.lat - lat).hypot(p.lng - lng))
                .filter(|d| d.is_finite())
                .fold(0.0_f64, f64::max);
            if max_dist > 0.0 {
                effective_radius = effective_radius.min(max_dist);
            }
        }
        let inside_r = effective_radius * RADAR_NEARBY_COVERAGE_INSIDE_FACTOR;
        let live_ids: HashSet<String> = norm_pins.iter().map(|p| p.id.clone()).collect();
        {
            let mut cov_guard = self
                .radar_nearby_coverage
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *cov_guard = Some(RadarNearbyCoverage {
                map_id,
                lat,
                lng,
                radius: effective_radius,
                live_ids: live_ids.clone(),
                received_at: Instant::now(),
            });
        }
        if !self.radar_active.load(Ordering::Acquire) {
            return;
        }
        let mut pins_guard = self.radar_pins.lock().unwrap_or_else(|e| e.into_inner());
        let Some((cached_map_id, pins_arc)) = pins_guard.as_mut() else {
            return;
        };
        if *cached_map_id != map_id {
            return;
        }
        let needs_update = pins_arc.iter().any(|p| {
            let inside = (p.lat - lat).hypot(p.lng - lng) <= inside_r;
            if !inside {
                return false;
            }
            let is_live = live_ids.contains(&p.id);
            (!p.marked && !is_live) || (p.marked && is_live)
        });
        if needs_update {
            let mut updated = (**pins_arc).clone();
            for p in &mut updated {
                if (p.lat - lat).hypot(p.lng - lng) <= inside_r {
                    p.marked = !live_ids.contains(&p.id);
                }
            }
            *pins_arc = Arc::new(updated);
        }
    }

    pub fn on_lan_pins_received(&self, payload: &Value) {
        let radar_on = self.radar_active.load(Ordering::Acquire);
        let has_collected = {
            let nav = self
                .nav_controller
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            !nav.collected_ids.is_empty()
        };
        if !radar_on && !has_collected {
            return;
        }
        let (map_id, mut pins) = parse_radar_pins_payload(payload);
        {
            let cov_guard = self
                .radar_nearby_coverage
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(ref cov) = *cov_guard
                && cov.map_id == map_id
                && cov.received_at.elapsed() <= RADAR_NEARBY_COVERAGE_TTL
            {
                let inside_r = cov.radius * RADAR_NEARBY_COVERAGE_INSIDE_FACTOR;
                for p in &mut pins {
                    if !p.marked
                        && (p.lat - cov.lat).hypot(p.lng - cov.lng) <= inside_r
                        && !cov.live_ids.contains(&p.id)
                    {
                        p.marked = true;
                    }
                }
            }
        }
        let any_unmarked = {
            let mut nav = self
                .nav_controller
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            nav.reconcile_web_pin_states(pins.iter().map(|p| (p.id.as_str(), p.marked)))
        };
        if radar_on {
            *self.radar_pins.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((map_id, Arc::new(pins)));
        }
        if any_unmarked && !self.sync_active_route_progress_update() {
            self.push_lan_snapshot(true);
            self.broadcast_active_target_state(false);
        }
    }

    /// Pre-warms overlapping underground floor PNGs asynchronously around `(world_x, world_y)`
    /// regardless of whether Radar is active so post-M-Map/manual floor checks have overlays ready.
    pub fn prefetch_underground_overlays_around(&self, map_id: i32, world_x: f64, world_y: f64) {
        if !world_x.is_finite() || !world_y.is_finite() {
            return;
        }
        for rec in self
            .maps_db
            .find_overlapping_floors(map_id, world_x, world_y, 120.0)
        {
            let spec = format!("{}:{}", rec.group_id, rec.floor_id);
            let _ = self.ug_provider.get_overlay_bytes(map_id, &spec, true);
        }
    }

    pub fn prefetch_radar_tiles_around(&self, map_id: i32, world_x: f64, world_y: f64) {
        if !self.radar_active.load(Ordering::Acquire) {
            return;
        }
        let Some(d2) = self
            .maps_db
            .map(map_id)
            .and_then(|m| m.detail_v2.as_ref())
        else {
            return;
        };
        let zoom = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .radar_zoom;
        let tz = (zoom.ceil() as i32).clamp(d2.min_zoom, d2.max_zoom);
        let tile_world = 256.0 / 2f64.powi(tz);
        let (tx0, tx1, ty0, ty1) = d2.tile_range_for_world_rect(
            world_x - tile_world,
            world_x + tile_world,
            world_y - tile_world,
            world_y + tile_world,
            tz,
        );
        let mut tiles = Vec::with_capacity(9);
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                tiles.push((tz, tx, ty));
            }
        }
        self.hd_provider.prefetch_color_tiles_async(map_id, &tiles);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_radar_frame(
        &self,
        game_rect: RectI32,
        map_id: i32,
        world_x: f64,
        world_y: f64,
        body_heading: Option<f64>,
        camera_heading: Option<f64>,
        is_underground: bool,
        floor_id: Option<i32>,
        floor_short: String,
        capture_visible: bool,
    ) {
        if !self.radar_active.load(Ordering::Acquire) {
            return;
        }
        let filter_pins = {
            let g = self.radar_pins.lock().unwrap_or_else(|e| e.into_inner());
            match g.as_ref() {
                Some((mid, list)) if *mid == map_id => Arc::clone(list),
                _ => Arc::new(Vec::new()),
            }
        };
        let overlay = {
            let mut nav = self
                .nav_controller
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            build_radar_route_overlay(&mut nav, map_id, &filter_pins)
        };
        let pins = overlay.pins;
        let excluded_ids = overlay.excluded_ids;
        let target = overlay.target;
        let route_anchor = overlay.route_anchor;
        let route_legs = match overlay.route_legs {
            Some(legs) => Arc::new(legs),
            None => {
                let rs = self.route_state.lock().unwrap_or_else(|e| e.into_inner());
                let mut legs_out = Vec::with_capacity(rs.legs.len());
                for (idx, leg) in rs.legs.iter().enumerate() {
                    if let (Some(fl), Some(fg), Some(tl), Some(tg)) = (
                        json_f64(leg.get("from_lat")),
                        json_f64(leg.get("from_lng")),
                        json_f64(leg.get("to_lat")),
                        json_f64(leg.get("to_lng")),
                    ) {
                        legs_out.push(RadarRouteLeg {
                            from_lat: fl,
                            from_lng: fg,
                            to_lat: tl,
                            to_lng: tg,
                            done: json_truthy(leg.get("done"), false),
                            step_index: idx,
                            color: DEFAULT_RADAR_ROUTE_COLOR,
                            emphasized: true,
                        });
                    }
                }
                Arc::new(legs_out)
            }
        };
        let layout_hk = self.hotkey_mgr.get_display_name("nav_layout");
        let edit_hint = t("radar.edit.hint", &[("hotkey", &layout_hk)]);

        if let Ok(guard) = self.radar_map.lock()
            && let Some(ref ctrl) = *guard
        {
            ctrl.update(RadarScene {
                game_rect,
                map_id,
                world_x,
                world_y,
                vx: 0.0,
                vy: 0.0,
                body_heading,
                camera_heading,
                is_underground,
                group_id: None,
                floor_id,
                floor_short,
                pins,
                excluded_ids,
                target,
                route_anchor,
                route_legs,
                capture_visible,
                edit_hint,
            });
        }
    }

    pub fn handle_nav_toggle_hotkey(&self) {
        if !self.engine_active.load(Ordering::Acquire) {
            return;
        }
        let next_enabled = !self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .nav_hud_enabled;
        let Ok(res) = self.set_nav_hud(&json!({"enabled": next_enabled})) else {
            return;
        };
        let final_enabled = res
            .get("nav_hud_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(next_enabled);

        let mut bcast = match res {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        bcast.insert(
            "type".to_owned(),
            Value::String("NAV_HUD_UPDATED".to_owned()),
        );
        self.server.broadcast(Value::Object(bcast), false, false);

        if final_enabled {
            let has_guidance = self
                .nav_controller
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_guidance()
                .is_some();
            if has_guidance && self.nav_hud.hwnd().is_some() {
                self.nav_hud.invalidate_render();
            }
            self.nav_flash("toast.hud_shown", HudPalette::Info, 1.8, &[]);
            self.audio.play("info", false);
        } else {
            let rect = self
                .game_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rect;
            self.hud_toast.show_toast(
                &t("toast.hud_hidden", &[]),
                &self.hotkey_mgr.get_display_name("nav_toggle"),
                ToastKind::Info,
                1400,
                rect,
            );
            self.audio.play("info", false);
        }
    }

    pub fn on_hud_position_changed(&self, mode: PositionMode, custom_pos: Option<[f64; 2]>) {
        let (cfg_clone, _, _) = self.mutate_and_save_config(|cfg| {
            cfg.nav_hud_position = mode.as_str().to_owned();
            cfg.nav_hud_custom_pos = custom_pos;
        });
        let enabled = cfg_clone.nav_hud_enabled;
        let pos_str = cfg_clone.nav_hud_position;
        self.server.broadcast(
            json!({
                "type": "NAV_HUD_UPDATED",
                "enabled": enabled,
                "position": pos_str,
                "custom_pos": custom_pos,
                "nav_hud_enabled": enabled,
                "nav_hud_position": pos_str,
            }),
            false,
            false,
        );
    }

    pub fn current_sync_url(&self) -> String {
        format!("http://{}:{}", DEFAULT_SYNC_HOST, self.server.port())
    }
}

#[cfg(test)]
pub fn make_test_state(root: &std::path::Path) -> Arc<AppState> {
    make_test_state_with_cli_ports(root, None, None)
}

#[cfg(test)]
pub fn make_test_state_with_cli_ports(
    root: &std::path::Path,
    cli_port: Option<u16>,
    cli_lan_port: Option<u16>,
) -> Arc<AppState> {
    make_test_state_with_db(root, cli_port, cli_lan_port, None)
}

#[cfg(test)]
pub fn make_test_state_with_db(
    root: &std::path::Path,
    cli_port: Option<u16>,
    cli_lan_port: Option<u16>,
    custom_maps_db: Option<Arc<MultimapDb>>,
) -> Arc<AppState> {
    make_test_state_full(root, cli_port, cli_lan_port, custom_maps_db, None, None)
}

#[cfg(test)]
pub fn make_test_state_with_capturer(
    root: &std::path::Path,
    capturer: Arc<dyn FrameCapturer>,
) -> Arc<AppState> {
    make_test_state_full(root, None, None, None, Some(capturer), None)
}

/// Test state whose `guide_fetcher` is supplied by the test (e.g. with mocked `fetch_json` /
/// `fetch_bytes` hooks), so Guide-card flows run without network access.
#[cfg(test)]
pub fn make_test_state_with_guide_fetcher(
    root: &std::path::Path,
    guide_fetcher: PinGuideFetcher,
) -> Arc<AppState> {
    make_test_state_full(root, None, None, None, None, Some(guide_fetcher))
}

#[cfg(test)]
fn make_test_state_full(
    root: &std::path::Path,
    cli_port: Option<u16>,
    cli_lan_port: Option<u16>,
    custom_maps_db: Option<Arc<MultimapDb>>,
    custom_capturer: Option<Arc<dyn FrameCapturer>>,
    custom_guide_fetcher: Option<PinGuideFetcher>,
) -> Arc<AppState> {
    use gh_core::paths::RuntimeMode;
    use gh_net::sync_server::SyncServerConfig;
    use std::time::Duration;

    let mut cfg = AppConfig::default();
    cfg.hoyolab_sync.auto_check_on_startup = false;
    cfg.hoyolab_sync.auto_update_mode = "off".to_owned();
    let config_path = root.join("config.json");
    let _ = cfg.save_to_file(&config_path);
    let disk_ports = (cfg.ws_port, cfg.lan_companion_port);
    if let Some(p) = cli_port
        && p > 0
    {
        cfg.ws_port = p;
    }
    if let Some(lp) = cli_lan_port
        && lp > 0
    {
        cfg.lan_companion_port = lp;
    }

    let paths = AppPaths {
        mode: RuntimeMode::Installed,
        config_path: config_path.clone(),
        diagnostics_dir: root.join("diagnostics"),
        data_dir: root.join("data"),
        tiles_dir: root.join("tiles"),
        ug_overlays_dir: root.join("ug_overlays"),
        cache_dir: root.join("cache"),
        dev_data_dir: None,
    };

    let config = Arc::new(RwLock::new(cfg.clone()));
    let capturer: Arc<dyn FrameCapturer> = custom_capturer
        .unwrap_or_else(|| Arc::new(gh_platform::capture::ScreenCapturer::new(2)));
    let maps_db = custom_maps_db.unwrap_or_else(|| Arc::new(MultimapDb::default()));
    let hd_provider = Arc::new(
        HoyolabHdTileProvider::new(
            Some(paths.tiles_dir.clone()),
            Some(Arc::clone(&maps_db)),
            Duration::from_secs(1),
            true,
            true,
            1,
        )
        .unwrap(),
    );
    let ug_provider = Arc::new(
        UndergroundOverlayProvider::new(
            Some(paths.ug_overlays_dir.clone()),
            Some(Arc::clone(&maps_db)),
            Duration::from_secs(1),
            true,
            true,
            1,
        )
        .unwrap(),
    );

    let lan_companion = Arc::new(LanCompanionServer::new(gh_net::lan_companion::LanCompanionConfig {
        host: "127.0.0.1".to_owned(),
        port: cfg.lan_companion_port,
        advertised_host: Some("127.0.0.1".to_owned()),
        ..Default::default()
    }));
    let server = SyncServer::new(SyncServerConfig {
        port: 0,
        config: cfg.clone(),
        config_path: Some(config_path.clone()),
        diagnostics_dir: Some(paths.diagnostics_dir.clone()),
        lan_companion: Some(Arc::clone(&lan_companion)),
        ..Default::default()
    });

    let game_state = Mutex::new(GameState::default());
    let nav_state_snapshot = Mutex::new(None);

    let srv_for_bs = server.clone();
    let test_log_buf = crate::log_buffer::LogRingBuffer::default();
    let test_mm_ring = MinimapPreLostRingBuffer::default();
    let test_event_ring = RuntimeEventRing::default();
    let diagnostics = Arc::new(
        DiagnosticManager::new(
            paths.clone(),
            Arc::clone(&capturer),
            None,
            Arc::clone(&config),
            Arc::new(move || srv_for_bs.last_browser_state()),
            Arc::new(|| None),
            Arc::new(|| None),
        )
        .with_log_buffer(test_log_buf)
        .with_minimap_ring(test_mm_ring.clone())
        .with_event_ring(test_event_ring.clone()),
    );

    let test_icons_dir = paths.cache_dir.join("lan_icons");
    let (stop_tx, _stop_rx) = watch::channel(false);

    let test_label_catalog = HoYoLABLabelCatalog::new_offline();

    Arc::new(AppState {
        paths,
        config_path,
        config,
        cli_port: cli_port.filter(|&p| p > 0),
        cli_lan_port: cli_lan_port.filter(|&lp| lp > 0),
        disk_ports: Mutex::new(disk_ports),
        config_io_lock: Mutex::new(()),
        last_self_saved_mtime: Mutex::new(None),
        engine_active: AtomicBool::new(true),
        anchor_seq: AtomicU64::new(0),
        engine_sync_chimed_seqs: Mutex::default(),
        game_state,
        nav_state_snapshot,
        nav_controller: Mutex::new(NavigationController::new().with_space_debounce_frames(4)),
        route_state: Mutex::new(RouteState::default()),
        nav_mark_confirm: Mutex::new(NavMarkConfirm::default()),
        last_bcast_active_target_sig: Mutex::new(String::new()),
        tracker: Mutex::new(None),
        locator: None,
        state_machine: Mutex::new(MapScreenStateMachine::with_anchors_path(None)),
        capturer,
        server,
        lan_companion,
        nav_hud: Arc::new(NavMiniHud::new(gh_hud::nav_hud::NavHudConfig {
            screen_offset: gh_hud::layered::OFFSCREEN_TEST_OFFSET,
            ..Default::default()
        })),
        mmap_overlay: Arc::new(MMapOverlayController::new_with_offset(
            gh_hud::layered::OFFSCREEN_TEST_OFFSET,
        )),
        mmap_view: None,
        radar_map: Mutex::new(None),
        radar_active: AtomicBool::new(false),
        radar_pins: Mutex::new(None),
        radar_nearby_coverage: Mutex::new(None),
        radar_screen_offset: gh_hud::layered::OFFSCREEN_TEST_OFFSET,
        pin_icon_cache: PinIconCache::new_offline(
            test_icons_dir,
            Arc::new(test_label_catalog.clone()),
            std::time::Duration::from_secs(2),
        ),
        hud_toast: Arc::new(HudToastOverlay::with_screen_offset(
            gh_hud::layered::OFFSCREEN_TEST_OFFSET,
        )),
        audio: Arc::new(AudioFeedback::with_sink(false, 50, Arc::new(|_| {}))),
        tray: Mutex::new(None),
        hotkey_mgr: Arc::new(UnifiedHotkeyManager::new(false, None)),
        gamepad_mgr: GamepadManager::new(
            gh_core::gamepad::GamepadConfig::default(),
            Arc::new(|_| {}),
        ),
        suppress_ctx: Arc::new(HotkeySuppressContext::new(false)),
        conflict_advisor: Arc::new(HotkeyConflictAdvisor::new()),
        guide_fetcher: custom_guide_fetcher
            .unwrap_or_else(|| PinGuideFetcher::new(Arc::new(get_language))),
        label_catalog: test_label_catalog,
        maps_db,
        affine_registry: PerMapAffineRegistry::new(),
        hd_provider,
        ug_provider,
        minimap_recorder: Mutex::new(None),
        session_recorder: Mutex::new(None),
        minimap_ring: test_mm_ring,
        event_ring: test_event_ring,
        diag_perf: TrackingPerfCounters::default(),
        previous_session: None,
        diagnostics,
        updater: Arc::new(AppUpdater::default()),
        stop_tx,
        start_instant: Instant::now(),
    })
}

pub struct AppRadarAssetSource {
    pub hd_provider: Arc<HoyolabHdTileProvider>,
    pub ug_provider: Arc<UndergroundOverlayProvider>,
    pub icon_cache: PinIconCache,
    pub maps_db: Arc<MultimapDb>,
}

impl RadarAssetSource for AppRadarAssetSource {
    fn maps_db(&self) -> Arc<MultimapDb> {
        Arc::clone(&self.maps_db)
    }

    fn tile_generation(&self) -> u64 {
        self.hd_provider.tile_generation()
    }

    fn icon_generation(&self) -> u64 {
        self.icon_cache.generation()
    }

    fn get_color_tile_bytes(&self, map_id: i32, zoom: i32, tx: i32, ty: i32) -> Option<Vec<u8>> {
        self.hd_provider
            .get_color_tile_bytes(map_id, zoom, tx, ty, Some(true))
    }

    fn prefetch_color_tiles_async(&self, map_id: i32, tiles: &[(i32, i32, i32)]) {
        self.hd_provider.prefetch_color_tiles_async(map_id, tiles);
    }

    fn get_ug_overlay_bytes(&self, map_id: i32, group_id: i32, floor_id: i32) -> Option<Vec<u8>> {
        use gh_core::traits::UndergroundOverlaySource;
        let spec = format!("{group_id}:{floor_id}");
        self.ug_provider.get_overlay_bytes(map_id, &spec, true)
    }

    fn get_icon_bytes_or_request(&self, map_id: i32, label_id: i32) -> Option<Vec<u8>> {
        if let Some(bytes) = self.icon_cache.get_cached_bytes(map_id, label_id) {
            return Some(bytes);
        }
        self.icon_cache.request_icon_async(map_id, label_id);
        None
    }

    fn get_icon_url_bytes_or_request(&self, url: &str) -> Option<Vec<u8>> {
        if let Some(bytes) = self.icon_cache.get_cached_url_bytes(url) {
            return Some(bytes);
        }
        self.icon_cache.request_url_icon_async(url);
        None
    }

    fn get_marker_ui_asset_or_request(&self, key: &str) -> Option<Vec<u8>> {
        let asset = gh_net::pin_guide::MarkerUiAsset::from_key(key)?;
        if let Some(bytes) = self.icon_cache.get_ui_asset_bytes(asset) {
            return Some(bytes);
        }
        self.icon_cache.request_ui_asset_async(asset);
        None
    }
}

pub(crate) struct RadarRouteOverlayData {
    pub pins: Arc<Vec<RadarPin>>,
    pub excluded_ids: Arc<HashSet<String>>,
    pub target: Option<RadarTargetHint>,
    pub route_anchor: Option<RadarTargetHint>,
    pub route_legs: Option<Vec<RadarRouteLeg>>,
}

/// Single-source-of-truth Radar overlay projection built directly from `NavigationController`
/// (shared with Mini-HUD and M-Map Overlay):
/// - Preserves existing sidebar filter pins (`filter_pins`) intact (Mode A).
/// - When an active `RouteDocument` matches `map_id`, emits section-colored `RadarRouteLeg`s
///   (identical edges & colors to M-Map), merges missing uncollected `Collectible` stops into
///   the pin list, and surfaces the active section's suggested `anchor_teleport` waypoint highlight.
pub(crate) fn build_radar_route_overlay(
    nav: &mut NavigationController,
    map_id: i32,
    filter_pins: &Arc<Vec<RadarPin>>,
) -> RadarRouteOverlayData {
    let excluded = Arc::new(nav.excluded_ids());
    let locked_id = nav.locked_target_pin().map(|p| p.id.clone());
    let active_accent = nav
        .active_route_doc()
        .filter(|(doc, _)| doc.map_id == map_id)
        .and_then(|(doc, sec_idx)| doc.sections.get(sec_idx))
        .map(|sec| parse_hex_rgba(&sec.color, 235));

    let target = nav.current_target().map(|p| RadarTargetHint {
        id: p.id.clone(),
        lat: p.lat,
        lng: p.lng,
        is_locked: locked_id.as_deref() == Some(p.id.as_str()),
        is_underground: p.is_underground,
        floor_id: p.floor_id.clone(),
        is_route_stop: p.stop_kind.is_some(),
        accent: p.stop_kind.as_ref().and(active_accent),
    });

    let Some((doc, active_sec_idx)) = nav
        .active_route_doc()
        .filter(|(doc, _)| doc.map_id == map_id)
    else {
        return RadarRouteOverlayData {
            pins: Arc::clone(filter_pins),
            excluded_ids: excluded,
            target,
            route_anchor: None,
            route_legs: None,
        };
    };

    let mut legs: Vec<RadarRouteLeg> = Vec::new();
    let mut seen_ids: HashSet<&str> = filter_pins
        .iter()
        .filter(|p| !p.marked)
        .map(|p| p.id.as_str())
        .collect();
    let mut extra_pins: Vec<RadarPin> = Vec::new();
    let mut step_counter = 0usize;
    let continuous_sections = doc.source.provider.eq_ignore_ascii_case("appsample");

    for (si, sec) in doc.sections.iter().enumerate() {
        let emphasized = si == active_sec_idx;
        let color = parse_hex_rgba(&sec.color, if emphasized { 235 } else { 125 });

        if emphasized
            && let Some(ref anchor) = sec.anchor_teleport
            && let Some(first) = sec.stops.first()
            && (anchor.lat - first.lat).hypot(anchor.lng - first.lng) > 12.0
        {
            legs.push(RadarRouteLeg {
                from_lat: anchor.lat,
                from_lng: anchor.lng,
                to_lat: first.lat,
                to_lng: first.lng,
                done: nav.is_route_stop_done(&first.id),
                step_index: step_counter,
                color,
                emphasized: true,
            });
            step_counter += 1;
        }

        if sec.edges.is_empty() {
            for pair in sec.stops.windows(2) {
                let (a, b) = (&pair[0], &pair[1]);
                legs.push(RadarRouteLeg {
                    from_lat: a.lat,
                    from_lng: a.lng,
                    to_lat: b.lat,
                    to_lng: b.lng,
                    done: nav.is_route_stop_done(&a.id) && nav.is_route_stop_done(&b.id),
                    step_index: step_counter,
                    color,
                    emphasized,
                });
                step_counter += 1;
            }
        } else {
            for &(ai, bi) in &sec.edges {
                if let (Some(a), Some(b)) = (sec.stops.get(ai), sec.stops.get(bi)) {
                    legs.push(RadarRouteLeg {
                        from_lat: a.lat,
                        from_lng: a.lng,
                        to_lat: b.lat,
                        to_lng: b.lng,
                        done: nav.is_route_stop_done(&a.id) && nav.is_route_stop_done(&b.id),
                        step_index: step_counter,
                        color,
                        emphasized,
                    });
                    step_counter += 1;
                }
            }
        }

        if continuous_sections
            && let Some(next_sec) = doc.sections.get(si + 1)
            && let (Some(last_cur), Some(first_next)) =
                (sec.stops.last(), next_sec.stops.first())
            && (last_cur.lat - first_next.lat).hypot(last_cur.lng - first_next.lng) > 1.0
        {
            legs.push(RadarRouteLeg {
                from_lat: last_cur.lat,
                from_lng: last_cur.lng,
                to_lat: first_next.lat,
                to_lng: first_next.lng,
                done: nav.is_route_stop_done(&last_cur.id) && nav.is_route_stop_done(&first_next.id),
                step_index: step_counter,
                color,
                emphasized,
            });
            step_counter += 1;
        }

        for stop in &sec.stops {
            if stop.kind != RouteStopKind::Collectible
                || nav.is_route_stop_done(&stop.id)
                || !seen_ids.insert(stop.id.as_str())
            {
                continue;
            }
            extra_pins.push(RadarPin {
                id: stop.id.clone(),
                lat: stop.lat,
                lng: stop.lng,
                label_id: stop.label_id,
                icon_url: (!stop.icon_url.trim().is_empty()).then(|| stop.icon_url.trim().to_owned()),
                floor_id: stop.floor_id.clone(),
                marked: false,
                is_underground: stop.is_underground,
                icon_sign: if stop.is_underground { 1 } else { 0 },
                z_level: 0,
            });
        }
    }

    let route_anchor = doc.sections.get(active_sec_idx).and_then(|sec| {
        let has_remaining = sec
            .stops
            .iter()
            .any(|s| s.kind == RouteStopKind::Collectible && !nav.is_route_stop_done(&s.id));
        if !has_remaining {
            return None;
        }
        let anchor = sec.anchor_teleport.as_ref()?;
        let already_targeted = target
            .as_ref()
            .is_some_and(|t| (t.lat - anchor.lat).hypot(t.lng - anchor.lng) <= 14.0);
        if already_targeted {
            return None;
        }
        Some(RadarTargetHint {
            id: anchor
                .point_id
                .clone()
                .unwrap_or_else(|| "__route_anchor__".to_owned()),
            lat: anchor.lat,
            lng: anchor.lng,
            is_locked: false,
            is_underground: anchor.is_underground,
            floor_id: anchor.floor_id.clone(),
            is_route_stop: true,
            accent: active_accent,
        })
    });

    let merged_pins = if extra_pins.is_empty() {
        Arc::clone(filter_pins)
    } else {
        let mut combined = Vec::with_capacity(filter_pins.len() + extra_pins.len());
        combined.extend(filter_pins.iter().cloned());
        combined.extend(extra_pins);
        Arc::new(combined)
    };

    RadarRouteOverlayData {
        pins: merged_pins,
        excluded_ids: excluded,
        target,
        route_anchor,
        route_legs: Some(legs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    static STATE_TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn set_hotkeys_rebinding_kb_to_mouse_under_read_contention_does_not_deadlock() {
        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_state_hk_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let state = make_test_state(&root);
        let state_weak = Arc::downgrade(&state);
        state.hotkey_mgr.set_should_suppress(Some(Arc::new(move |_| {
            state_weak
                .upgrade()
                .map(|st| st.config.read().unwrap_or_else(|e| e.into_inner()).hotkey_suppress_conflicts)
                .unwrap_or(false)
        })));

        {
            let cfg = state.config.read().unwrap().clone();
            for act in HOTKEY_ACTIONS {
                let hk = get_hotkey_field(&cfg, act);
                state
                    .hotkey_mgr
                    .register(act, &hk, Arc::new(|| {}), true, None);
            }
        }
        assert!(state.hotkey_mgr.start());

        let stop_reader = Arc::new(AtomicBool::new(false));
        let reader_ready = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::clone(&stop_reader);
        let reader_ready_tx = Arc::clone(&reader_ready);
        let reader_state = Arc::clone(&state);
        let reader_handle = std::thread::spawn(move || {
            let mut reads = 0usize;
            while !reader_stop.load(Ordering::Acquire) {
                let _suppress = reader_state
                    .config
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .hotkey_suppress_conflicts;
                let _disp = reader_state.hotkey_mgr.get_display_name("sync");
                reads += 1;
                if reads == 1 {
                    reader_ready_tx.store(true, Ordering::Release);
                }
                if reads.is_multiple_of(64) {
                    std::thread::yield_now();
                }
            }
            reads
        });

        let wait_start = Instant::now();
        while !reader_ready.load(Ordering::Acquire) {
            assert!(
                wait_start.elapsed() < Duration::from_secs(15),
                "reader_handle did not enter read loop within 15s"
            );
            std::thread::yield_now();
        }

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker_state = Arc::clone(&state);
        let worker_handle = std::thread::spawn(move || {
            // Transition all 9 actions from keyboard -> mouse4 so `need_kb` becomes false
            // and `UnifiedHotkeyManager::update_binding` runs `join_hook_thread` on `gh-kb-hook`.
            let mut to_mouse = Map::new();
            for act in HOTKEY_ACTIONS {
                to_mouse.insert(format!("hotkey_{act}"), json!("mouse4"));
            }
            let r1 = worker_state.set_hotkeys(&Value::Object(to_mouse)).unwrap();
            assert_eq!(r1["ok"], json!(true));

            // Transition back to keyboard (`f9`) and then back to mouse (`mouse5`) under contention.
            let r2 = worker_state
                .set_hotkeys(&json!({"action": "sync", "hotkey": "f9"}))
                .unwrap();
            assert_eq!(r2["ok"], json!(true));
            assert_eq!(r2["results"]["sync"]["hotkey"], json!("f9"));

            let r3 = worker_state
                .set_hotkeys(&json!({"action": "sync", "hotkey": "mouse5"}))
                .unwrap();
            assert_eq!(r3["ok"], json!(true));
            assert_eq!(r3["results"]["sync"]["hotkey"], json!("mouse5"));

            // Partial batch failure: valid `nav_mark` updates, invalid `debug` stays at prior binding.
            let r4 = worker_state
                .set_hotkeys(&json!({
                    "hotkey_nav_mark": "f10",
                    "hotkey_debug": "not_a_valid_key_xyz",
                }))
                .unwrap();
            assert_eq!(r4["ok"], json!(false));
            assert_eq!(r4["results"]["nav_mark"]["ok"], json!(true));
            assert_eq!(r4["results"]["nav_mark"]["hotkey"], json!("f10"));
            assert_eq!(r4["results"]["debug"]["ok"], json!(false));

            let _ = done_tx.send(());
        });

        done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("set_hotkeys deadlocked during kb <-> mouse rebinding under config.read contention");
        worker_handle.join().unwrap();

        stop_reader.store(true, Ordering::Release);
        let read_iters = reader_handle.join().unwrap();
        assert!(read_iters > 0);

        {
            let cfg = state.config.read().unwrap();
            assert_eq!(cfg.hotkey_sync, "mouse5");
            assert_eq!(cfg.hotkey, "mouse5");
            assert_eq!(cfg.hotkey_nav_mark, "f10");
            assert_eq!(cfg.hotkey_debug, "mouse4");
        }
        let disk_cfg = AppConfig::load_from_file(&state.config_path).unwrap();
        assert_eq!(disk_cfg.hotkey_sync, "mouse5");
        assert_eq!(disk_cfg.hotkey_nav_mark, "f10");
        assert_eq!(disk_cfg.hotkey_debug, "mouse4");

        state.hotkey_mgr.stop();
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    async fn http_get_json(port: u16, path: &str) -> Value {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect test sync_server");
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.expect("write GET");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read response");
        let sep = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header separator");
        serde_json::from_slice(&raw[sep + 4..]).expect("JSON response body")
    }

    #[tokio::test]
    async fn handle_nav_undo_hotkey_warns_when_web_offline_and_broadcasts_unmark_when_online() {
        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_state_undo_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let state = make_test_state(&root);
        state
            .nav_hud
            .update(Default::default(), None, None, None, None, None, None, 0.0, None, None);

        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.set_pins(vec![NavPin::new("201", "Test Chest", 15.0, 25.0)], true, None);
            nav.mark_collected(Some("201"));
            assert!(nav.collected_ids.contains("201"));
        }

        // Offline web map -> local undo succeeds, HUD flashes web_unmark_failed warning.
        state.handle_nav_undo_hotkey();
        assert!(
            !state
                .nav_controller
                .lock()
                .unwrap()
                .collected_ids
                .contains("201")
        );
        let want_offline = t("hud.flash.web_unmark_failed", &[]);
        let dl1 = Instant::now() + Duration::from_secs(15);
        while Instant::now() < dl1 {
            if state.nav_hud.last_render_meta().subtitle == want_offline {
                break;
            }
            let rem = dl1.saturating_duration_since(Instant::now());
            state.nav_hud.wait_for_render_meta(rem, |m| m.subtitle == want_offline);
        }
        assert_eq!(state.nav_hud.last_render_meta().subtitle, want_offline);
        assert_eq!(state.nav_hud.last_render_meta().palette, HudPalette::Warning);

        // Online web map -> broadcasts NAV_MARK_PIN { action: "unmark" } and flashes undone.
        let port = state.server.start().await.unwrap();
        let hb_resp = http_get_json(port, "/poll?since=-1").await;
        let start_seq = hb_resp["_seq"].as_u64().unwrap_or(0);

        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.mark_collected(Some("201"));
            assert!(nav.collected_ids.contains("201"));
        }
        state.handle_nav_undo_hotkey();
        assert!(
            !state
                .nav_controller
                .lock()
                .unwrap()
                .collected_ids
                .contains("201")
        );

        let ev = http_get_json(port, &format!("/poll?since={start_seq}")).await;
        assert_eq!(ev["type"], json!("NAV_MARK_PIN"));
        assert_eq!(ev["action"], json!("unmark"));
        assert_eq!(ev["pin_id"], json!("201"));

        let want_online = t("hud.flash.undone", &[("name", "Test Chest")]);
        let dl2 = Instant::now() + Duration::from_secs(15);
        while Instant::now() < dl2 {
            if state.nav_hud.last_render_meta().subtitle == want_online {
                break;
            }
            let rem = dl2.saturating_duration_since(Instant::now());
            state.nav_hud.wait_for_render_meta(rem, |m| m.subtitle == want_online);
        }
        assert_eq!(state.nav_hud.last_render_meta().subtitle, want_online);

        state.server.stop().await;
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn handle_lan_client_message_handles_mark_select_target_and_floor_sync() {
        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_state_lan_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let state = make_test_state(&root);
        let port = state.server.start().await.unwrap();
        let hb = http_get_json(port, "/poll?since=-1").await;
        let seq0 = hb["_seq"].as_u64().unwrap_or(0);

        {
            let mut gs = state.game_state.lock().unwrap();
            gs.last_pos = Some(json!({
                "map_id": 2,
                "lat": 100.0,
                "lng": 200.0,
                "floor_id": "372",
                "floor_name": "B1",
                "is_underground": true
            }));
        }
        let payload = state.build_lan_state_payload();
        assert_eq!(payload["floor_id"], json!("372"));
        assert!(payload.get("mirror").is_none());

        // SELECT_TARGET outside nearby window merges & locks target
        state.handle_lan_client_message(json!({
            "type": "SELECT_TARGET",
            "pin_id": "555",
            "map_id": 2,
            "lat": 300.0,
            "lng": 400.0,
            "name": "Distant Luxurious Chest",
            "floor_id": "372",
            "is_underground": true
        }));
        {
            let mut nav = state.nav_controller.lock().unwrap();
            assert_eq!(nav.current_target().map(|p| p.id.as_str()), Some("555"));
        }

        // MARK_PIN mark & unmark broadcasts NAV_MARK_PIN and toggles collected_ids
        state.handle_lan_client_message(json!({
            "type": "MARK_PIN",
            "action": "mark",
            "pin_id": "555",
            "map_id": 2,
            "lat": 300.0,
            "lng": 400.0,
            "name": "Distant Luxurious Chest"
        }));
        assert!(state.nav_controller.lock().unwrap().collected_ids.contains("555"));

        state.handle_lan_client_message(json!({
            "type": "MARK_PIN",
            "action": "unmark",
            "pin_id": "555",
            "map_id": 2,
            "lat": 300.0,
            "lng": 400.0,
            "name": "Distant Luxurious Chest"
        }));
        assert!(!state.nav_controller.lock().unwrap().collected_ids.contains("555"));

        // SET_FLOOR_PC relays LAN_SET_FLOOR
        state.handle_lan_client_message(json!({
            "type": "SET_FLOOR_PC",
            "floor_id": "372",
            "floor_name": "B1"
        }));

        let mut saw_mark = false;
        let mut saw_unmark = false;
        let mut saw_set_floor = false;
        let mut cur_seq = seq0;
        for _ in 0..8 {
            let ev = http_get_json(port, &format!("/poll?since={cur_seq}")).await;
            let next_s = ev["_seq"].as_u64().unwrap_or(cur_seq);
            if next_s > cur_seq {
                cur_seq = next_s;
            }
            match ev["type"].as_str() {
                Some("NAV_MARK_PIN") => {
                    if ev["action"] == "mark" {
                        saw_mark = true;
                    } else if ev["action"] == "unmark" {
                        saw_unmark = true;
                    }
                }
                Some("LAN_SET_FLOOR") if ev["floor_id"] == json!("372") => {
                    saw_set_floor = true;
                }
                _ => {}
            }
            if saw_mark && saw_unmark && saw_set_floor {
                break;
            }
        }
        assert!(saw_mark && saw_unmark && saw_set_floor);

        state.server.stop().await;
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn build_mmap_guide_scene_follows_the_registered_view_not_the_player() {
        use gh_hud::mmap_overlay::MMapGuideStage;

        let root = std::env::temp_dir().join(format!(
            "gh_state_mmap_guide_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let state = make_test_state(&root);
        let route_payload = json!({
            "format": "genshin-helper-route",
            "version": 1,
            "title": "Nod-Krai Farm",
            "map_id": 2,
            "sections": [{
                "index": 0,
                "name": "S1",
                "anchor_teleport": { "lat": -3301.0, "lng": -10804.0, "label_id": 3 },
                "stops": [
                    { "id": "s1", "kind": "collectible", "lat": -3250.0, "lng": -10760.0, "label_id": 17 },
                    { "id": "s2", "kind": "collectible", "lat": -3150.0, "lng": -10600.0, "label_id": 17 }
                ]
            }]
        });
        let _ = state
            .handle_route_command(&route_payload)
            .expect("load test route");
        let rect = RectI32 { x: 0, y: 0, width: 2560, height: 1440 };
        let centred = |cx: f64, cy: f64, scale: f64, map_id: i32| ViewTransform {
            map_id,
            scale,
            tx: cx - scale * 1280.0,
            ty: cy - scale * 720.0,
        };
        // The player position is irrelevant: put it right at the target.
        state.game_state.lock().unwrap().last_pos =
            Some(json!({ "map_id": 2, "lat": -3301.0, "lng": -10804.0 }));

        // View far away on Teyvat -> edge arrow toward the route.
        let s1 = state
            .build_mmap_guide_scene(rect, centred(0.0, 0.0, 1.9, 2), MMapOverlayMode::Full, "vi")
            .expect("route arrow");
        assert_eq!(s1.stage, MMapGuideStage::Route);
        assert!(s1.arrow.expect("arrow").label.contains("Nod-Krai Farm"));

        // Zoomed into the section -> teleport ring + card.
        let s2 = state
            .build_mmap_guide_scene(rect, centred(-10700.0, -3220.0, 0.5, 2), MMapOverlayMode::Full, "vi")
            .expect("teleport");
        assert_eq!(s2.stage, MMapGuideStage::Teleport);
        assert_eq!(s2.teleport.expect("teleport").title, "Dịch chuyển tại đây");

        // Viewing Enkanomiya -> wrong-map banner naming Teyvat's localised name.
        let s3 = state
            .build_mmap_guide_scene(rect, centred(0.0, 0.0, 1.0, 7), MMapOverlayMode::Full, "vi")
            .expect("wrong map");
        assert_eq!(s3.stage, MMapGuideStage::WrongMap);

        assert!(
            state
                .build_mmap_guide_scene(rect, centred(0.0, 0.0, 1.0, 2), MMapOverlayMode::Off, "vi")
                .is_none()
        );

        // No registered view -> text banner; drawer open -> which map to pick.
        let fb = state
            .build_mmap_fallback_scene(rect, MMapOverlayMode::Full, "vi", false)
            .expect("fallback");
        assert_eq!(fb.stage, MMapGuideStage::Locating);
        let (title, _) = fb.banner.expect("banner");
        assert!(title.contains("Nod-Krai Farm") && title.contains("S1/1"), "{title}");
        let (_, sub) = state
            .build_mmap_fallback_scene(rect, MMapOverlayMode::Full, "vi", true)
            .and_then(|s| s.banner)
            .expect("drawer banner");
        assert!(sub.starts_with("Chọn bản đồ:"), "{sub}");

        state.mmap_overlay.close();
        state.server.stop().await;
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn target_lock_can_be_cleared_via_hotkey_and_lan_message() {
        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_state_unlock_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let state = make_test_state(&root);

        // 1. Lock via LAN message, then clear via in-game hotkey (`nav_unlock`).
        state.handle_lan_client_message(json!({
            "type": "LOCK_TARGET",
            "pin_id": "pin_9001",
            "map_id": 2,
            "lat": -100.0,
            "lng": 200.0,
            "name": "Exquisite Chest",
        }));
        assert_eq!(
            state
                .nav_controller
                .lock()
                .unwrap()
                .locked_target_pin()
                .map(|p| p.id.as_str()),
            Some("pin_9001")
        );
        state.handle_nav_unlock_hotkey();
        assert!(state.nav_controller.lock().unwrap().locked_target_pin().is_none());

        // 2. Lock again, then clear via LAN `UNLOCK_TARGET` message.
        state.handle_lan_client_message(json!({
            "type": "LOCK_TARGET",
            "pin_id": "pin_9002",
            "map_id": 2,
            "lat": -50.0,
            "lng": 75.0,
            "name": "Precious Chest",
        }));
        assert!(state.nav_controller.lock().unwrap().locked_target_pin().is_some());
        state.handle_lan_client_message(json!({ "type": "UNLOCK_TARGET" }));
        assert!(state.nav_controller.lock().unwrap().locked_target_pin().is_none());

        state.mmap_overlay.close();
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn alt_e_locks_then_cycles_lock_and_unlock_or_mark_returns_to_nearest() {
        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_state_cycle_unlock_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let state = make_test_state(&root);
        let locked_id = |s: &AppState| {
            s.nav_controller
                .lock()
                .unwrap()
                .locked_target_pin()
                .map(|p| p.id.clone())
        };
        let current_id = |s: &AppState| {
            s.nav_controller
                .lock()
                .unwrap()
                .current_target()
                .map(|p| p.id.clone())
        };
        let guide_at = |s: &AppState, lat: f64, lng: f64| {
            s.nav_controller
                .lock()
                .unwrap()
                .compute_guidance(lat, lng, None, 2, None, false, "TRACKING", "")
                .target
                .map(|p| p.id)
        };
        state.nav_controller.lock().unwrap().set_pins(
            vec![
                NavPin::new("pin_near", "Near Chest", 0.0, 0.0),
                NavPin::new("pin_mid", "Mid Chest", -30.0, 0.0),
                NavPin::new("pin_far", "Far Chest", -60.0, 0.0),
            ],
            true,
            None,
        );
        assert_eq!(guide_at(&state, -5.0, 0.0).as_deref(), Some("pin_near"));

        // 1. Alt+E locks the pin already shown, like Navigate on the web map.
        state.handle_nav_next_hotkey();
        assert_eq!(locked_id(&state).as_deref(), Some("pin_near"));
        assert_eq!(
            state.nav_hud.flash_text(),
            Some(t("hud.flash.locked_target", &[("name", "Near Chest")]))
        );

        // 2. Further presses move the lock along the pins.
        state.handle_nav_next_hotkey();
        assert_eq!(locked_id(&state).as_deref(), Some("pin_mid"));
        state.handle_nav_next_hotkey();
        assert_eq!(locked_id(&state).as_deref(), Some("pin_far"));
        assert_eq!(state.nav_controller.lock().unwrap().user_locked_id(), Some("pin_far"));

        // 3. Walking right past the other pins keeps the lock.
        for (lat, lng) in [(0.0, 0.5), (-30.0, 0.5)] {
            assert_eq!(guide_at(&state, lat, lng).as_deref(), Some("pin_far"));
        }

        // 4. Cancel lock (Alt+F2) points guidance straight at the nearest pin, without waiting for a takeover.
        state.handle_nav_unlock_hotkey();
        assert!(locked_id(&state).is_none());
        assert!(state.nav_controller.lock().unwrap().user_locked_id().is_none());
        assert_eq!(current_id(&state).as_deref(), Some("pin_mid"));

        // 5. Lock the far pin again, walk to it and mark it with Alt+F: the lock goes and
        //    guidance returns to the nearest pin left.
        state.handle_nav_next_hotkey();
        state.handle_nav_next_hotkey();
        assert_eq!(locked_id(&state).as_deref(), Some("pin_far"));
        assert_eq!(guide_at(&state, -60.0, 0.5).as_deref(), Some("pin_far"));
        state.handle_nav_mark_hotkey();
        assert!(state.nav_controller.lock().unwrap().collected_ids.contains("pin_far"));
        assert!(locked_id(&state).is_none());
        assert_eq!(guide_at(&state, -60.0, 0.5).as_deref(), Some("pin_mid"));

        // 6. A LAN `UNLOCK_TARGET` clears an Alt+E lock the same way.
        state.handle_nav_next_hotkey();
        assert_eq!(locked_id(&state).as_deref(), Some("pin_mid"));
        state.handle_lan_client_message(json!({ "type": "UNLOCK_TARGET" }));
        assert!(locked_id(&state).is_none());

        state.mmap_overlay.close();
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn set_radar_enforces_default_off_and_strict_zero_overhead_teardown() {
        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_state_radar_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let state = make_test_state(&root);

        // 1. Default OFF: zero threads/HWND/pins allocated.
        assert!(!state.config.read().unwrap().radar_enabled);
        assert_eq!(state.config.read().unwrap().hotkey_radar_toggle, "alt+`");
        assert!(!state.is_radar_active());
        assert!(state.radar_map.lock().unwrap().is_none());
        assert!(state.radar_pins.lock().unwrap().is_none());

        let sample_pins = json!({
            "map_id": 2,
            "names": ["Chest"],
            "pins": [["7001", -12.0, 34.0, 17, null, 0, 0, 0]]
        });
        // While OFF, incoming `/lan_pins` must be a zero-cost no-op.
        state.on_lan_pins_received(&sample_pins);
        assert!(state.radar_pins.lock().unwrap().is_none());

        // 2. Turn ON via `set_radar`: spawns controller + hydrates pins.
        let r_on = state
            .set_radar(&json!({"enabled": true, "radar_zoom": -0.3, "radar_opacity": 0.88}))
            .expect("enable radar");
        assert_eq!(r_on["radar_enabled"], json!(true));
        assert!(state.is_radar_active());
        assert!(state.radar_map.lock().unwrap().is_some());
        state.on_lan_pins_received(&sample_pins);
        {
            let pins_guard = state.radar_pins.lock().unwrap();
            let (mid, list) = pins_guard.as_ref().expect("radar pins cached while ON");
            assert_eq!(*mid, 2);
            assert_eq!(list.len(), 1);
        }

        // 3. Turn OFF via `set_radar`: tears down controller, threads, HWND, and pin cache.
        let r_off = state
            .set_radar(&json!({"enabled": false}))
            .expect("disable radar");
        assert_eq!(r_off["radar_enabled"], json!(false));
        assert!(!state.is_radar_active());
        assert!(state.radar_map.lock().unwrap().is_none());
        assert!(state.radar_pins.lock().unwrap().is_none());

        // Incoming `/lan_pins` is again ignored while OFF.
        state.on_lan_pins_received(&sample_pins);
        assert!(state.radar_pins.lock().unwrap().is_none());

        state.shutdown_radar();
        state.mmap_overlay.close();
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn radar_route_overlay_merges_filter_pins_with_route_legs_and_waypoint_anchor() {
        use gh_core::route_doc::{RouteAnchor, RouteDocument, RouteSection, RouteStop};

        let mut nav = NavigationController::new();
        let doc = RouteDocument {
            title: "Unified Radar Route".to_owned(),
            map_id: 2,
            sections: vec![
                RouteSection {
                    index: 0,
                    name: "Section 1".to_owned(),
                    color: "#fde047".to_owned(),
                    anchor_teleport: Some(RouteAnchor {
                        point_id: Some("wp_anchor_1".to_owned()),
                        lat: 10.0,
                        lng: 10.0,
                        label_id: 3,
                        ..Default::default()
                    }),
                    stops: vec![
                        RouteStop {
                            id: "route_pin_1".to_owned(),
                            kind: RouteStopKind::Collectible,
                            lat: 50.0,
                            lng: 20.0,
                            label_id: 17,
                            name: "Chest 1".to_owned(),
                            ..Default::default()
                        },
                        RouteStop {
                            id: "route_pin_2".to_owned(),
                            kind: RouteStopKind::Collectible,
                            lat: 90.0,
                            lng: 40.0,
                            label_id: 17,
                            name: "Chest 2".to_owned(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                RouteSection {
                    index: 1,
                    name: "Section 2".to_owned(),
                    color: "#4ade80".to_owned(),
                    stops: vec![
                        RouteStop {
                            id: "sec2_a".to_owned(),
                            kind: RouteStopKind::Collectible,
                            lat: 300.0,
                            lng: 300.0,
                            label_id: 44,
                            name: "Oculus A".to_owned(),
                            ..Default::default()
                        },
                        RouteStop {
                            id: "sec2_b".to_owned(),
                            kind: RouteStopKind::Collectible,
                            lat: 350.0,
                            lng: 320.0,
                            label_id: 44,
                            name: "Oculus B".to_owned(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(nav.load_route_document(doc, Some(0), &[]), Some(0));

        // Sidebar filter has 1 unrelated pin + 1 overlapping route pin ("route_pin_1").
        let filter_pins = Arc::new(vec![
            RadarPin {
                id: "filter_only_99".to_owned(),
                lat: 12.0,
                lng: 15.0,
                label_id: 18,
                icon_url: None,
                floor_id: None,
                marked: false,
                is_underground: false,
                icon_sign: 0,
                z_level: 0,
            },
            RadarPin {
                id: "route_pin_1".to_owned(),
                lat: 50.0,
                lng: 20.0,
                label_id: 17,
                icon_url: None,
                floor_id: None,
                marked: false,
                is_underground: false,
                icon_sign: 0,
                z_level: 0,
            },
        ]);

        let ov = build_radar_route_overlay(&mut nav, 2, &filter_pins);

        // Mode A: keeps both filter pins + appends missing route collectibles without duplicating route_pin_1.
        let ids: Vec<&str> = ov.pins.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["filter_only_99", "route_pin_1", "route_pin_2", "sec2_a", "sec2_b"]
        );

        // Active target is route_pin_1 with route styling; anchor_teleport is surfaced separately for highlighting.
        let tgt = ov.target.expect("active route target");
        assert_eq!(tgt.id, "route_pin_1");
        assert!(tgt.is_route_stop);
        assert_eq!(tgt.accent, Some([0xfd, 0xe0, 0x47, 235]));

        let anc = ov.route_anchor.expect("suggested anchor teleport highlight");
        assert_eq!(anc.id, "wp_anchor_1");
        assert!(anc.is_route_stop);

        // Legs include anchor->pin1 (active), pin1->pin2 (active), and sec2_a->sec2_b (secondary).
        let legs = ov.route_legs.expect("route legs from active RouteDocument");
        assert_eq!(legs.len(), 3);
        assert!(legs[0].emphasized && !legs[0].done);
        assert!(legs[1].emphasized && !legs[1].done);
        assert!(!legs[2].emphasized && !legs[2].done);
        assert_eq!(legs[0].color, [0xfd, 0xe0, 0x47, 235]);
        assert_eq!(legs[2].color, [0x4a, 0xde, 0x80, 125]);

        // Different map_id returns filter pins unchanged and None legs.
        let other = build_radar_route_overlay(&mut nav, 9, &filter_pins);
        assert_eq!(other.pins.len(), 2);
        assert!(other.route_anchor.is_none());
        assert!(other.route_legs.is_none());
    }

    #[test]
    fn apply_map_m_anchor_at_uses_supplied_timestamp_without_wall_clock_skew() {
        use gh_cv::minimap_tracker::{HybridMinimapTracker, MinimapTrackerConfig};
        use gh_cv::tile_cache::{LruTerrainTileCache, TileCacheConfig};

        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_state_anchor_ts_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mut state = make_test_state(&root);
        if let Some(st) = Arc::get_mut(&mut state) {
            st.start_instant = Instant::now()
                .checked_sub(std::time::Duration::from_secs(60))
                .expect("60s monotonic offset");
        } else {
            panic!("make_test_state should return a unique Arc<AppState>");
        }

        let tile_cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                use_default_npz: false,
                ..Default::default()
            })
            .expect("empty tile cache"),
        );
        let tracker = HybridMinimapTracker::new(
            tile_cache,
            MinimapTrackerConfig::production_defaults(),
        )
        .expect("tracker");
        *state.tracker.lock().unwrap() = Some((tracker, 0.0));

        let res = LocateResult {
            detected: true,
            has_world_coords: true,
            map_id: Some(7),
            map_name: None,
            area_id: None,
            area_name: None,
            world_x: Some(99.4),
            world_y: Some(-47.5),
            lat: Some(-47.5),
            lng: Some(99.4),
            pixel_x: 1280.0,
            pixel_y: 720.0,
            heading: 0.0,
            scale: Some(1.0),
            inliers_count: Some(6),
            rmse: Some(1.0),
            is_underground: false,
            in_game_is_underground: None,
            floor_idx: 0,
            total_floors: 1,
            active_floor_idx: 0,
            surface_idx: 0,
            floor_name: "G".to_owned(),
            floor_short: "G".to_owned(),
            hoyolab_floor_name: None,
            group_id: None,
            group_name: None,
            floor_id: None,
            has_layers: false,
            zoom_ratio_t: None,
            candidates: None,
            inliers: None,
            slider_res: None,
            region_text: None,
            target_map_id: None,
            target_area_id: None,
            slot_types: None,
            reason: None,
            debug_included: false,
        };

        // Simulated M-Map sync at 26.257 s must NOT be pulled forward by the 60 s wall-clock start_instant.
        state.apply_map_m_anchor_at(&res, 26.257);
        {
            let guard = state.tracker.lock().unwrap();
            let (_, last_ts) = guard.as_ref().unwrap();
            assert!(
                (*last_ts - 26.257).abs() < 1e-9 && *last_ts < 30.0,
                "expected simulated anchor timestamp 26.257, got {last_ts}"
            );
        }

        // Subsequent simulated pause at 26.414 s keeps monotonic delta (28.044 - 26.414 = 1.630 >= 1.2 s).
        state.pause_minimap_tracker_at(26.414, "map_m_open");
        {
            let guard = state.tracker.lock().unwrap();
            let (_, last_ts) = guard.as_ref().unwrap();
            assert!((*last_ts - 26.414).abs() < 1e-9);
        }

        // Contrast with live wall-clock wrapper apply_map_m_anchor(&res): uses elapsed() >= 55 s.
        state.apply_map_m_anchor(&res);
        {
            let guard = state.tracker.lock().unwrap();
            let (_, last_ts) = guard.as_ref().unwrap();
            assert!(
                *last_ts >= 55.0,
                "live apply_map_m_anchor should read wall-clock elapsed (>=55s), got {last_ts}"
            );
        }

        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn diagnostic_toast_says_where_the_report_went_or_why_it_failed() {
        let (title, detail, kind, sound) =
            diagnostic_toast_content(&json!({"success": true, "folder_name": "diag_20261128_120336"}));
        assert!(title.contains("diag_20261128_120336"), "{title}");
        assert!(!detail.is_empty());
        assert_eq!(kind, ToastKind::Success);
        assert_eq!(sound, "success");

        let (title, detail, kind, sound) =
            diagnostic_toast_content(&json!({"success": false, "error": "disk full"}));
        assert!(title.contains("disk full"), "{title}");
        assert!(detail.is_empty());
        assert_eq!(kind, ToastKind::Error);
        assert_eq!(sound, "error");
    }

    #[test]
    fn alt_f12_capture_is_confirmed_in_game_but_web_captures_are_not() {
        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("gh_app_state_diag_toast_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let state = make_test_state(&root);

        let saved = json!({"success": true, "folder_name": "diag_20261128_120336"});
        let shown = state.confirm_diagnostic_in_game("hotkey_debug", &saved);
        assert!(shown.is_some_and(|t| t.contains("diag_20261128_120336")));
        // Captures started from the web page or tray are confirmed there.
        assert!(state.confirm_diagnostic_in_game("web_popup", &saved).is_none());
        assert!(state.confirm_diagnostic_in_game("tray", &saved).is_none());

        state.nav_hud.close();
        state.hud_toast.close();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn community_guides_replace_pin_media_other_guides_fill_gaps() {
        let mut pin = NavPin { id: "appsample:1".into(), image_url: "https://a/official.jpg".into(), ..Default::default() };
        let mut guide = PinGuide {
            pin_id: "appsample:1".into(),
            description: "under the snow".into(),
            image_url: "https://a/shot2.jpg".into(),
            image_bytes: None,
            ok: true,
            lang: "vi-vn".into(),
            suggestion: Some((2, 3)),
        };
        merge_guide_into_pin(&mut pin, &guide);
        assert_eq!(pin.image_url, "https://a/shot2.jpg");
        assert_eq!(pin.description, "under the snow");

        let mut hoyolab = NavPin { id: "1".into(), image_url: "https://a/map.jpg".into(), ..Default::default() };
        guide.suggestion = None;
        merge_guide_into_pin(&mut hoyolab, &guide);
        assert_eq!(hoyolab.image_url, "https://a/map.jpg", "the map's own image is kept");
        assert_eq!(hoyolab.description, "under the snow");
    }

    /// Capturer that never returns pixels: hotkey tests must not read the real screen even when
    /// the game happens to be running on the test machine.
    struct NoPixelsCapturer;

    impl FrameCapturer for NoPixelsCapturer {
        fn capture_region(&self, _: i32, _: i32, _: i32, _: i32) -> Option<gh_core::frame::FrameBuf> {
            None
        }
        fn capture_region_bgra(&self, _: i32, _: i32, _: i32, _: i32) -> Option<gh_core::frame::FrameBuf> {
            None
        }
        fn capture_window_client_outcome(
            &self,
            _: isize,
            _: i32,
            _: i32,
            _: i32,
            _: i32,
        ) -> gh_platform::wgc_hdr::WgcWindowCaptureOutcome {
            gh_platform::wgc_hdr::WgcWindowCaptureOutcome::Failed
        }
        fn window_capture_status(&self) -> String {
            "test".to_owned()
        }
        fn release_window_capture(&self) {}
        fn close(&self) {}
    }

    /// What the player can see or hear change after a hotkey: a toast, the HUD flash line, or a
    /// HUD / Radar state change (guide card, edit mode, HUD or Radar on/off).
    fn feedback_probe(state: &AppState) -> (u64, Option<String>, UiFrameSnapshot) {
        (state.hud_toast.last_request().0, state.nav_hud.flash_text(), state.snapshot_ui_state())
    }

    /// Hotkeys left out of the contract below, each with the reason. Keep this list short: every
    /// entry is a hotkey whose silence no test would notice.
    const HOTKEY_FEEDBACK_EXEMPT: &[(&str, &str)] = &[(
        "switch",
        "moves focus between the real game and browser windows; the focus change is the feedback \
         (toast only when no browser is found), and running it would move the tester's windows",
    )];

    /// Every hotkey the app registers must answer in game, with or without a target pin. A
    /// hotkey that only talks to the web page leaves the player guessing whenever the page is
    /// on another monitor, hidden, or a provider page that ignores the event (how Alt+F12 went
    /// unnoticed). New entries in HOTKEY_ACTIONS are covered automatically.
    #[test]
    fn every_hotkey_gives_in_game_feedback() {
        for (act, why) in HOTKEY_FEEDBACK_EXEMPT {
            assert!(HOTKEY_ACTIONS.contains(act), "stale exemption {act}: {why}");
        }
        let mut silent: Vec<String> = Vec::new();
        for with_target in [false, true] {
            for act in HOTKEY_ACTIONS {
                if HOTKEY_FEEDBACK_EXEMPT.iter().any(|(a, _)| *a == act) {
                    continue;
                }
                let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
                let root = std::env::temp_dir()
                    .join(format!("gh_app_state_hk_feedback_{}_{seq}", std::process::id()));
                let _ = std::fs::remove_dir_all(&root);
                std::fs::create_dir_all(&root).unwrap();
                let state = make_test_state_with_capturer(&root, Arc::new(NoPixelsCapturer));
                if with_target {
                    let mut nav = state.nav_controller.lock().unwrap();
                    nav.set_pins(
                        vec![NavPin {
                            id: "107596".into(),
                            name: "Chest".into(),
                            lat: 100.0,
                            lng: 200.0,
                            map_id: 2,
                            ..Default::default()
                        }],
                        true,
                        None,
                    );
                    let g = nav.compute_guidance(100.0, 200.5, Some(0.0), 2, None, false, "TRACKING", "");
                    assert!(g.target.is_some(), "scenario needs a target");
                }

                let before = feedback_probe(&state);
                dispatch_hotkey_action(&state, act);
                let after = feedback_probe(&state);
                if after == before {
                    silent.push(format!("{act} ({})", if with_target { "with target" } else { "no target" }));
                }

                state.nav_hud.close();
                state.hud_toast.close();
                state.guide_fetcher.stop();
                state.audio.close();
                state.capturer.close();
                let _ = std::fs::remove_dir_all(&root);
            }
        }
        assert!(silent.is_empty(), "hotkeys with no in-game feedback: {silent:?}");
    }

    /// Issue #8: Edit layout (Alt+F3, Alt+F7 at the time) before the tracker has a position must
    /// say why the Radar shows no map, and only then (not when leaving Edit Mode, and not with the
    /// Radar off).
    #[test]
    fn layout_hotkey_explains_radar_without_position() {
        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir()
            .join(format!("gh_app_state_radar_edit_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let state = make_test_state_with_capturer(&root, Arc::new(NoPixelsCapturer));
        let radar_title = t("toast.radar_no_position.title", &[]);
        let last_title = |s: &AppState| s.hud_toast.last_request().1;

        // Radar off: Edit layout only edits the Mini-HUD, no Radar toast.
        state.handle_nav_layout_hotkey();
        assert!(state.nav_hud.is_edit_mode());
        assert_ne!(last_title(&state), Some(radar_title.clone()));
        state.handle_nav_layout_hotkey();

        // Radar on, no position yet: entering Edit Mode explains the empty card.
        state.radar_active.store(true, Ordering::Release);
        assert!(state.radar_waiting_for_position());
        state.handle_nav_layout_hotkey();
        assert!(state.nav_hud.is_edit_mode());
        assert_eq!(last_title(&state), Some(radar_title.clone()));

        // Leaving Edit Mode does not repeat it.
        let seq_before = state.hud_toast.last_request().0;
        state.handle_nav_layout_hotkey();
        assert!(!state.nav_hud.is_edit_mode());
        assert_eq!(state.hud_toast.last_request().0, seq_before);

        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn appsample_route_load_feeds_mmap_radar_community_guides_and_sync_marked() {
        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir()
            .join(format!("gh_app_appsample_route_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let state = make_test_state_with_capturer(&root, Arc::new(NoPixelsCapturer));

        let payload = json!({
            "action": "load",
            "document": {
                "format": "genshin-helper-route",
                "version": 1,
                "title": "Aberrant Chimeric Monsters farming route",
                "map_id": 2,
                "source": {
                    "provider": "appsample",
                    "path_id": "100000076",
                    "share_url": "https://genshin-impact-map.appsample.com/?m=100000076"
                },
                "sections": [
                    {
                        "index": 0,
                        "name": "Section 1",
                        "color": "",
                        "stops": [
                            { "id": "appsample:103581", "kind": "teleport", "lat": 200.0, "lng": 200.0, "label_id": 3, "name": "Teleport" },
                            { "id": "appsample:103998", "kind": "collectible", "lat": 215.0, "lng": 210.0, "label_id": 845, "name": "Monster 1" },
                            { "id": "appsample:wp:1", "kind": "waypoint", "lat": 225.0, "lng": 215.0, "label_id": 0, "name": "Path" }
                        ],
                        "edges": [[0, 1], [1, 2]]
                    },
                    {
                        "index": 1,
                        "name": "Section 2",
                        "color": "",
                        "stops": [
                            { "id": "appsample:103580", "kind": "teleport", "lat": 300.0, "lng": 300.0, "label_id": 3, "name": "Teleport 2" },
                            { "id": "appsample:103974", "kind": "collectible", "lat": 318.0, "lng": 312.0, "label_id": 845, "name": "Monster 2" }
                        ],
                        "edges": [[0, 1]]
                    }
                ]
            },
            "marked_ids": [],
            "community_sources": [
                { "pin_id": "appsample:103998", "type_code": "o845" },
                { "pin_id": "appsample:103974", "type_code": "o845" }
            ]
        });

        let st = state.handle_route_command(&payload).expect("load appsample route");
        assert_eq!(st["active"], true);
        assert_eq!(st["provider"], "appsample");
        assert_eq!(st["section_count"], 2);
        assert!(state.has_mmap_guide_target());
        assert!(
            state
                .guide_fetcher
                .has_community_source("appsample:103998"),
            "community_sources should register appsample pin guide source"
        );

        let view = ViewTransform {
            map_id: 2,
            scale: 1.0,
            tx: 200.0 - 960.0,
            ty: 200.0 - 540.0,
        };
        let scene = state.build_mmap_guide_scene(
            RectI32 {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            view,
            MMapOverlayMode::Full,
            "en",
        );
        assert!(scene.is_some(), "M-Map scene should render active AppSample route");

        let empty_pins = Arc::new(Vec::new());
        let radar_ov = {
            let mut nav = state.nav_controller.lock().unwrap();
            build_radar_route_overlay(&mut nav, 2, &empty_pins)
        };
        assert!(
            radar_ov.route_legs.as_ref().is_some_and(|l| !l.is_empty()),
            "Live Radar overlay should emit route legs for AppSample route"
        );
        assert!(
            radar_ov.pins.iter().any(|p| p.id == "appsample:103998"),
            "Live Radar should merge uncollected AppSample route stops"
        );

        // Select section 1, then silently re-load with preserve_section: true (post-calibration refresh).
        let _ = state
            .handle_route_command(&json!({ "action": "section", "section_index": 1 }))
            .unwrap();
        let mut reload = payload.clone();
        reload["preserve_section"] = Value::Bool(true);
        reload["silent"] = Value::Bool(true);
        let st_reloaded = state.handle_route_command(&reload).unwrap();
        assert_eq!(st_reloaded["active_section"], 1);

        // Mark stop via sync_marked and verify progress updates cleanly.
        let st_marked = state
            .handle_route_command(&json!({
                "action": "sync_marked",
                "marked_ids": ["appsample:103998"]
            }))
            .unwrap();
        assert_eq!(st_marked["route_done"], 1);
        assert_eq!(st_marked["route_total"], 2);

        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn suppress_ctx_tracks_flags_lock_free_and_hud_radar_config_watcher_never_deadlock() {
        let ctx = HotkeySuppressContext::new(true);
        assert!(ctx.is_enabled());
        ctx.set_enabled(false);
        assert!(!ctx.should_suppress());
        ctx.set_game_hwnd(Some(0x1234));
        ctx.set_nav_hud_hwnd(Some(0x5678));
        ctx.set_radar_hwnd(Some(0x9ABC));
        assert!(!ctx.should_suppress());
        ctx.set_enabled(true);
        // Synthetic non-Win32 HWNDs are never the real OS foreground window.
        assert!(!ctx.should_suppress());

        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_abba_stress_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let state = make_test_state_with_capturer(&root, Arc::new(NoPixelsCapturer));

        let done_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let p1 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let p2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let p3 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let st1 = Arc::clone(&state);
        let dc1 = Arc::clone(&done_count);
        let p1_c = Arc::clone(&p1);
        let t1 = std::thread::spawn(move || {
            for i in 0..8 {
                let _ = st1.set_nav_hud(&json!({
                    "capture_visible": i % 2 == 0,
                    "edit_mode": i % 2 == 1,
                }));
                p1_c.store(i + 1, Ordering::Release);
            }
            dc1.fetch_add(1, Ordering::AcqRel);
        });

        let st2 = Arc::clone(&state);
        let dc2 = Arc::clone(&done_count);
        let p2_c = Arc::clone(&p2);
        let t2 = std::thread::spawn(move || {
            for i in 0..8 {
                st2.apply_radar_enabled(i % 2 == 0);
                p2_c.store(i + 1, Ordering::Release);
            }
            st2.shutdown_radar();
            dc2.fetch_add(1, Ordering::AcqRel);
        });

        let st3 = Arc::clone(&state);
        let dc3 = Arc::clone(&done_count);
        let p3_c = Arc::clone(&p3);
        let t3 = std::thread::spawn(move || {
            let mut mtime = None;
            for i in 0..8 {
                let mut cfg = AppConfig {
                    ws_port: st3.config.read().unwrap().ws_port,
                    lan_companion_port: st3.config.read().unwrap().lan_companion_port,
                    radar_enabled: i % 2 == 1,
                    hotkey_suppress_conflicts: i % 2 == 0,
                    ..Default::default()
                };
                cfg.hoyolab_sync.auto_check_on_startup = false;
                cfg.hoyolab_sync.auto_update_mode = "off".to_owned();
                let _ = cfg.save_to_file(&st3.config_path);
                let _ = crate::config_watcher::check_config_file_once(&st3, &mut mtime);
                p3_c.store(i + 1, Ordering::Release);
            }
            dc3.fetch_add(1, Ordering::AcqRel);
        });

        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        while done_count.load(Ordering::Acquire) < 3 && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            done_count.load(Ordering::Acquire),
            3,
            "AB-BA stress test timed out / deadlocked after 20s (t1={}/8, t2={}/8, t3={}/8)",
            p1.load(Ordering::Acquire),
            p2.load(Ordering::Acquire),
            p3.load(Ordering::Acquire),
        );
        t1.join().unwrap();
        t2.join().unwrap();
        t3.join().unwrap();

        state.shutdown_radar();
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_diag_env_health_collects_telemetry_and_reports_contended_locks() {
        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_diag_env_health_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let state = make_test_state_with_capturer(&root, Arc::new(NoPixelsCapturer));

        state.record_diag_event("test_ev", "ok");
        state.diag_perf.record_tick(4.2, 100, Some("gdi"));

        let h1 = state.build_diag_env_health();
        assert!(h1.get("hook_health").is_some());
        assert!(h1.get("process_resources").is_some());
        assert_eq!(h1["tracking_perf"]["tick_count"], json!(1));
        assert_eq!(h1["tracking_perf"]["last_capture_path"], json!("gdi"));
        assert!(h1.get("provider_and_overlays").is_some());
        assert_eq!(h1["contended_locks"], json!([]));
        let timeline = h1["runtime_timeline"].as_array().unwrap();
        assert!(timeline.iter().any(|e| e["kind"] == "test_ev" && e["detail"] == "ok"));

        let _held = state.game_state.lock().unwrap();
        let h2 = state.build_diag_env_health();
        let contended = h2["contended_locks"].as_array().unwrap();
        assert!(
            contended.iter().any(|v| v == "game_state"),
            "expected contended_locks to contain game_state, got {contended:?}"
        );
        drop(_held);

        state.shutdown_radar();
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn appsample_radar_route_overlay_bridges_consecutive_sections_continuously() {
        use gh_core::route_doc::{RouteDocument, RouteSection, RouteSource, RouteStop};

        let make_doc = |provider: &str| RouteDocument {
            title: "Glaze Lily Route".to_owned(),
            map_id: 2,
            source: RouteSource {
                provider: provider.to_owned(),
                path_id: Some("100000100".to_owned()),
                ..Default::default()
            },
            sections: vec![
                RouteSection {
                    index: 0,
                    name: "Section 1".to_owned(),
                    color: "#fde047".to_owned(),
                    stops: vec![
                        RouteStop {
                            id: format!("{provider}:s1_0"),
                            kind: RouteStopKind::Collectible,
                            lat: 100.0,
                            lng: 100.0,
                            name: "Stop 1".to_owned(),
                            ..Default::default()
                        },
                        RouteStop {
                            id: format!("{provider}:s1_1"),
                            kind: RouteStopKind::Collectible,
                            lat: 200.0,
                            lng: 150.0,
                            name: "Stop 2".to_owned(),
                            ..Default::default()
                        },
                    ],
                    edges: vec![(0, 1)],
                    ..Default::default()
                },
                RouteSection {
                    index: 1,
                    name: "Section 2".to_owned(),
                    color: "#fb923c".to_owned(),
                    stops: vec![
                        RouteStop {
                            id: format!("{provider}:s2_tp"),
                            kind: RouteStopKind::Teleport,
                            lat: 450.0,
                            lng: 320.0,
                            name: "Teleport 2".to_owned(),
                            ..Default::default()
                        },
                        RouteStop {
                            id: format!("{provider}:s2_1"),
                            kind: RouteStopKind::Collectible,
                            lat: 520.0,
                            lng: 380.0,
                            name: "Stop 3".to_owned(),
                            ..Default::default()
                        },
                    ],
                    edges: vec![(0, 1)],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let empty_pins = Arc::new(Vec::new());

        let mut nav_as = NavigationController::new();
        nav_as.load_route_document(make_doc("appsample"), Some(0), &[]);
        let ov_as = build_radar_route_overlay(&mut nav_as, 2, &empty_pins);
        let legs_as = ov_as.route_legs.expect("appsample radar route legs");
        assert_eq!(legs_as.len(), 3, "S1 leg + S1->S2 bridge + S2 leg: {legs_as:?}");
        let bridge = &legs_as[1];
        assert_eq!((bridge.from_lat, bridge.from_lng), (200.0, 150.0));
        assert_eq!((bridge.to_lat, bridge.to_lng), (450.0, 320.0));
        assert_eq!(bridge.color, [0xfd, 0xe0, 0x47, 235]);
        assert!(bridge.emphasized);

        let status_as = nav_as.route_status_json();
        assert_eq!(status_as["next_section_start"]["id"], "appsample:s2_tp");

        let mut nav_hy = NavigationController::new();
        nav_hy.load_route_document(make_doc("hoyolab"), Some(0), &[]);
        let ov_hy = build_radar_route_overlay(&mut nav_hy, 2, &empty_pins);
        let legs_hy = ov_hy.route_legs.expect("hoyolab radar route legs");
        assert_eq!(legs_hy.len(), 2, "HoYoLAB sections must NOT bridge");
        let status_hy = nav_hy.route_status_json();
        assert!(status_hy["next_section_start"].is_null());
    }

    #[test]
    fn set_gamepad_record_and_conflicts_roundtrip() {
        static GP_SEQ: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let seq = GP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_gamepad_state_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let state = make_test_state(&root);
        let res = state
            .set_gamepad(&json!({
                "enabled": true,
                "hud_safe_area": true,
                "glyph_style": "playstation",
                "preset": "safe",
            }))
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["gamepad"]["enabled"], true);
        assert_eq!(res["gamepad"]["hud_safe_area"], true);
        assert_eq!(res["gamepad"]["bindings"]["nav_mark"], "r3+x");
        assert_eq!(res["gamepad"]["display_bindings"]["nav_mark"], "R3 + □");

        // Unbind a single action cleanly.
        let res_unbind = state
            .set_gamepad(&json!({ "action": "nav_mark", "combo": "" }))
            .unwrap();
        assert_eq!(res_unbind["gamepad"]["bindings"]["nav_mark"], "");

        // Record start/cancel roundtrip without physical hardware.
        let rec_start = state
            .handle_gamepad_record("start", &json!({ "action": "nav_mark" }))
            .unwrap();
        assert_eq!(rec_start["record"]["state"], "listening");
        let rec_cancel = state
            .handle_gamepad_record("cancel", &json!({}))
            .unwrap();
        assert_eq!(rec_cancel["record"]["state"], "cancelled");

        // Conflict check catches un-anchored single button warning.
        let conf = state
            .check_gamepad_conflicts(&json!({
                "bindings": { "nav_mark": "dpad_up" },
                "lang": "vi"
            }))
            .unwrap();
        assert_eq!(conf["actions"]["nav_mark"]["ok"], false);

        // Mini-HUD labels prefer gamepad glyphs when enabled, and revert to KB when disabled.
        state
            .set_gamepad(&json!({
                "enabled": true,
                "glyph_style": "playstation",
                "preset": "safe",
            }))
            .unwrap();
        let (gp_mark, gp_guide, _gp_layout, gp_guide_next) = state.resolve_nav_hud_labels();
        assert_eq!(gp_mark, "R3 + □");
        assert_eq!(gp_guide, "R3 + △");
        assert_eq!(gp_guide_next, "R3 + ✕");

        state.set_gamepad(&json!({ "enabled": false })).unwrap();
        let (kb_mark, _, _, _) = state.resolve_nav_hud_labels();
        assert_ne!(kb_mark, "R3 + □");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gamepad_auto_enables_safe_defaults_once_and_respects_user_disable() {
        static GP_AUTO_SEQ: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let seq = GP_AUTO_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_gamepad_auto_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let state = make_test_state(&root);
        assert!(!state.config.read().unwrap().gamepad.enabled);

        // Zero connected controllers -> stays disabled.
        assert!(!state.maybe_auto_enable_gamepad_with_count(0));
        assert!(!state.config.read().unwrap().gamepad.enabled);

        // First real controller connects -> activates safe default chords cleanly.
        assert!(state.maybe_auto_enable_gamepad_with_count(1));
        {
            let gp = &state.config.read().unwrap().gamepad;
            assert!(gp.enabled);
            assert_eq!(gp.bindings.get("nav_mark").map(String::as_str), Some("r3+x"));
        }

        // User explicitly disables gamepad (and clears) -> subsequent controller connects stay off!
        state.set_gamepad(&json!({ "enabled": false, "clear": true }))
            .unwrap();
        assert!(!state.maybe_auto_enable_gamepad_with_count(1));
        assert!(!state.config.read().unwrap().gamepad.enabled);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn route_mark_and_undo_stamp_is_route_stop_and_emit_route_updated() {
        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_state_route_mark_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let state = make_test_state(&root);
        let port = state.server.start().await.unwrap();
        let _hb = http_get_json(port, "/poll?since=-1").await;

        let route_payload = json!({
            "format": "genshin-helper-route",
            "version": 1,
            "title": "Natlan Quenepa",
            "map_id": 2,
            "sections": [{
                "index": 0,
                "name": "S1",
                "stops": [
                    { "id": "72253", "name": "Quenepa #1", "kind": "collectible", "lat": 4532.75, "lng": -9293.625, "label_id": 17 },
                    { "id": "72254", "name": "Quenepa #2", "kind": "collectible", "lat": 4535.0, "lng": -9291.0, "label_id": 17 }
                ],
                "edges": [[0, 1]]
            }]
        });
        state.handle_route_command(&route_payload).unwrap();
        {
            let mut nav = state.nav_controller.lock().unwrap();
            let _ = nav.compute_guidance(4531.2, -9294.5, Some(226.0), 2, None, false, "TRACKING", "");
        }

        // Skip initial ROUTE_UPDATED / NAV_TARGET_UPDATED from load without triggering a long-poll HEARTBEAT.
        let mut cur_seq = state.server.latest_seq();

        state.handle_nav_mark_hotkey();

        let mut saw_mark = false;
        let mut saw_route_done1 = false;
        for _ in 0..8 {
            let ev = http_get_json(port, &format!("/poll?since={cur_seq}")).await;
            let next_s = ev["_seq"].as_u64().unwrap_or(cur_seq);
            if next_s > cur_seq {
                cur_seq = next_s;
            }
            match ev["type"].as_str() {
                Some("NAV_MARK_PIN") if ev["action"] == "mark" => {
                    assert_eq!(ev["pin_id"], json!("72253"));
                    assert_eq!(ev["is_route_stop"], json!(true));
                    saw_mark = true;
                }
                Some("ROUTE_UPDATED") if ev["section_done"] == json!(1) => {
                    saw_route_done1 = true;
                }
                _ => {}
            }
            if saw_mark && saw_route_done1 {
                break;
            }
        }
        assert!(saw_mark && saw_route_done1, "expected NAV_MARK_PIN(is_route_stop=true) & ROUTE_UPDATED(section_done=1)");

        state.handle_nav_undo_hotkey();

        let mut saw_unmark = false;
        let mut saw_route_done0 = false;
        for _ in 0..8 {
            let ev = http_get_json(port, &format!("/poll?since={cur_seq}")).await;
            let next_s = ev["_seq"].as_u64().unwrap_or(cur_seq);
            if next_s > cur_seq {
                cur_seq = next_s;
            }
            match ev["type"].as_str() {
                Some("NAV_MARK_PIN") if ev["action"] == "unmark" => {
                    assert_eq!(ev["pin_id"], json!("72253"));
                    assert_eq!(ev["is_route_stop"], json!(true));
                    saw_unmark = true;
                }
                Some("ROUTE_UPDATED") if ev["section_done"] == json!(0) => {
                    saw_route_done0 = true;
                }
                _ => {}
            }
            if saw_unmark && saw_route_done0 {
                break;
            }
        }
        assert!(saw_unmark && saw_route_done0, "expected NAV_MARK_PIN(unmark, is_route_stop=true) & ROUTE_UPDATED(section_done=0)");

        state.server.stop().await;
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn route_prev_and_next_hotkeys_switch_sections_broadcast_and_resist_bounce() {
        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_state_route_sec_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let state = make_test_state(&root);
        let port = state.server.start().await.unwrap();
        let _hb = http_get_json(port, "/poll?since=-1").await;

        // 1. No route -> warning HUD flash.
        state.handle_route_next_hotkey();
        assert_eq!(
            state.nav_hud.flash_text(),
            Some(t("hud.flash.route_none", &[]))
        );

        // 2. Load a 2-section route and lock a single pin beforehand.
        let route_payload = json!({
            "format": "genshin-helper-route",
            "version": 1,
            "title": "Two Section Route",
            "map_id": 2,
            "sections": [
                {
                    "index": 0,
                    "name": "Mondstadt",
                    "stops": [
                        { "id": "81001", "name": "Chest 1", "kind": "collectible", "lat": 0.0, "lng": 0.0, "label_id": 17 }
                    ],
                    "edges": []
                },
                {
                    "index": 1,
                    "name": "Liyue",
                    "stops": [
                        { "id": "81002", "name": "Chest 2", "kind": "collectible", "lat": 1200.0, "lng": 0.0, "label_id": 17 }
                    ],
                    "edges": []
                }
            ]
        });
        state.handle_route_command(&route_payload).unwrap();
        {
            let mut nav = state.nav_controller.lock().unwrap();
            let _ = nav.compute_guidance(0.0, 0.0, Some(0.0), 2, None, false, "TRACKING", "");
            nav.lock_target_pin(NavPin {
                id: "999999".to_owned(),
                name: "Locked".to_owned(),
                lat: -400.0,
                lng: 0.0,
                map_id: 2,
                ..Default::default()
            });
        }
        let mut cur_seq = state.server.latest_seq();

        // 3. route_next switches 0 -> 1, clears target lock, flashes S2/2, broadcasts ROUTE_UPDATED.
        state.handle_route_next_hotkey();
        assert!(state.nav_controller.lock().unwrap().locked_target_pin().is_none());
        assert_eq!(
            state
                .nav_controller
                .lock()
                .unwrap()
                .active_route_doc()
                .map(|(_, idx)| idx),
            Some(1)
        );
        let expected_s2 = t(
            "hud.flash.route_section_switched",
            &[("sec", "S2/2"), ("name", "Liyue"), ("progress", "0/1")],
        );
        assert_eq!(state.nav_hud.flash_text(), Some(expected_s2));

        let mut saw_sec1 = false;
        let mut saw_unlock = false;
        for _ in 0..8 {
            let ev = http_get_json(port, &format!("/poll?since={cur_seq}")).await;
            let next_s = ev["_seq"].as_u64().unwrap_or(cur_seq);
            if next_s > cur_seq {
                cur_seq = next_s;
            }
            match ev["type"].as_str() {
                Some("ROUTE_UPDATED") if ev["active_section"] == json!(1) => {
                    saw_sec1 = true;
                }
                Some("TARGET_LOCK_UPDATED") if ev["locked_target"].is_null() => {
                    saw_unlock = true;
                }
                _ => {}
            }
            if saw_sec1 && saw_unlock {
                break;
            }
        }
        assert!(saw_sec1 && saw_unlock, "expected ROUTE_UPDATED(active_section=1) and TARGET_LOCK_UPDATED(null)");

        // 4. Even while standing at Section 1 (0, 0), tick must NOT bounce back to Section 0.
        {
            let mut nav = state.nav_controller.lock().unwrap();
            assert!(nav.advance_route_on_position(2, 5.0, 0.0).is_none());
            assert_eq!(nav.active_route_doc().map(|(_, idx)| idx), Some(1));
        }

        // 5. route_prev returns 1 -> 0 and emits ROUTE_UPDATED(active_section=0).
        state.handle_route_prev_hotkey();
        assert_eq!(
            state
                .nav_controller
                .lock()
                .unwrap()
                .active_route_doc()
                .map(|(_, idx)| idx),
            Some(0)
        );
        let mut saw_sec0 = false;
        for _ in 0..8 {
            let ev = http_get_json(port, &format!("/poll?since={cur_seq}")).await;
            let next_s = ev["_seq"].as_u64().unwrap_or(cur_seq);
            if next_s > cur_seq {
                cur_seq = next_s;
            }
            if ev["type"].as_str() == Some("ROUTE_UPDATED") && ev["active_section"] == json!(0) {
                saw_sec0 = true;
                break;
            }
        }
        assert!(saw_sec0, "expected ROUTE_UPDATED(active_section=0)");

        state.server.stop().await;
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn manual_unmark_via_lan_pins_restores_radar_and_hud_target() {
        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_manual_unmark_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let state = make_test_state(&root);
        state.radar_active.store(true, Ordering::Release);
        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.set_pins(
                vec![NavPin {
                    id: "pin_r1".to_owned(),
                    name: "Luxurious Chest".to_owned(),
                    lat: 10.0,
                    lng: 20.0,
                    map_id: 2,
                    ..Default::default()
                }],
                true,
                None,
            );
            nav.mark_collected(Some("pin_r1"));
            assert!(nav.excluded_ids().contains("pin_r1"));
            assert!(
                nav.compute_guidance(10.0, 20.0, Some(0.0), 2, None, false, "TRACKING", "")
                    .target
                    .is_none()
            );
        }

        // 1. Confirm pin_r1 as marked on web via /lan_pins.
        state.on_lan_pins_received(&json!({
            "map_id": 2,
            "pins": [["pin_r1", 10.0, 20.0, "Luxurious Chest", "", 1, 0, ""]]
        }));
        assert!(state.nav_controller.lock().unwrap().collected_ids.contains("pin_r1"));

        // 2. Manual unmark on web sends marked=0 -> pin returns to Radar & HUD guidance.
        state.on_lan_pins_received(&json!({
            "map_id": 2,
            "pins": [["pin_r1", 10.0, 20.0, "Luxurious Chest", "", 0, 0, ""]]
        }));
        {
            let mut nav = state.nav_controller.lock().unwrap();
            assert!(!nav.collected_ids.contains("pin_r1"));
            assert!(!nav.excluded_ids().contains("pin_r1"));
            let g = nav.compute_guidance(10.0, 20.0, Some(0.0), 2, None, false, "TRACKING", "");
            assert_eq!(
                g.target
                    .as_ref()
                    .expect("restored pin must become HUD target again")
                    .id,
                "pin_r1"
            );
        }
        {
            let guard = state.radar_pins.lock().unwrap();
            let (mid, pins) = guard.as_ref().expect("radar_pins updated");
            assert_eq!(*mid, 2);
            assert_eq!(pins.len(), 1);
            assert_eq!(pins[0].id, "pin_r1");
            assert!(!pins[0].marked);
        }

        state.server.stop().await;
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn set_language_refreshes_last_sync_info_last_pos_and_floor_resolver() {
        use gh_core::multimap::{AreaEntry, FloorEntry, MapMeta, PointGroupEntry};
        use std::collections::BTreeMap;

        let seq = STATE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gh_app_state_lang_refresh_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mut maps = BTreeMap::new();
        maps.insert(
            2,
            MapMeta {
                id: 2,
                name: "Bản Đồ Tương Tác Teyvat".to_owned(),
                areas: vec![AreaEntry {
                    id: 6,
                    name: "Vực Đá Sâu - Khu Mỏ Ngầm".to_owned(),
                    name_en: None,
                }],
                point_groups: vec![PointGroupEntry {
                    id: 242,
                    map_id: 2,
                    name: String::new(),
                    floors: vec![FloorEntry {
                        id: 362,
                        floor_name: "Cung Điện Băng Phản Chiếu".to_owned(),
                        floor_name_en: None,
                        floor_name_short: String::new(),
                        overlay: None,
                        index: 0,
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let db = Arc::new(MultimapDb {
            maps,
            ..Default::default()
        });
        let state = make_test_state_with_db(&root, None, None, Some(db));
        state.server.start().await.expect("start test sync server");
        let prev_lang = get_language();

        // Start in Vietnamese with synced Discord #1579772014506410045 coordinates.
        state.set_language("vi").unwrap();
        state.server.broadcast(
            json!({
                "type": "SYNC_POSITION_ONLY",
                "has_world_coords": true,
                "map_id": 2,
                "map_name": "Bản Đồ Tương Tác Teyvat",
                "area_id": 6,
                "area_name": "Vực Đá Sâu - Khu Mỏ Ngầm",
                "lat": -6949.0,
                "lng": -3618.0,
                "is_underground": true,
                "floor_id": 362,
                "hoyolab_floor_name": "Cung Điện Băng Phản Chiếu"
            }),
            false,
            false,
        );
        {
            let mut gs = state.game_state.lock().unwrap();
            gs.last_pos = Some(json!({
                "map_id": 2,
                "area_id": 6,
                "area_name": "Vực Đá Sâu - Khu Mỏ Ngầm",
                "lat": -6949.0,
                "lng": -3618.0,
                "is_underground": true,
                "floor_id": 362,
                "floor_name": "Cung Điện Băng Phản Chiếu"
            }));
        }

        // Before EN catalog is seeded: switching to EN never leaves Vietnamese strings behind.
        state.set_language("en").unwrap();
        let sync_en_miss = state.server.last_sync_info().expect("last_sync_info");
        assert_eq!(sync_en_miss["map_name"], "Teyvat Interactive Map");
        assert_eq!(sync_en_miss["area_name"], "The Chasm: Underground Mines");
        assert_eq!(sync_en_miss["floor"], "Underground");
        assert_eq!(
            state.floor_resolver().resolve_floor_label(2, "362").as_deref(),
            Some("B1")
        );

        // Once EN catalog is seeded and language refreshes -> full official English name appears.
        state.label_catalog.seed_floor_names(
            2,
            "en",
            BTreeMap::from([(362, "Palace of Glacial Reflections".to_owned())]),
        );
        state.refresh_last_sync_localization("en");
        let sync_en_hit = state.server.last_sync_info().expect("last_sync_info");
        assert_eq!(sync_en_hit["floor"], "Palace of Glacial Reflections");
        {
            let gs = state.game_state.lock().unwrap();
            let lp = gs.last_pos.as_ref().unwrap();
            assert_eq!(lp["area_name"], "The Chasm: Underground Mines");
            assert_eq!(lp["floor_name"], "Palace of Glacial Reflections");
        }
        assert_eq!(
            state.floor_resolver().resolve_floor_label(2, "362").as_deref(),
            Some("Palace of Glacial Reflections")
        );

        // Switching back to Vietnamese restores Vietnamese names.
        state.set_language("vi").unwrap();
        let sync_vi = state.server.last_sync_info().expect("last_sync_info");
        assert_eq!(sync_vi["map_name"], "Bản Đồ Tương Tác Teyvat");
        assert_eq!(sync_vi["area_name"], "Vực Đá Sâu - Khu Mỏ Ngầm");
        assert_eq!(sync_vi["floor"], "Cung Điện Băng Phản Chiếu");

        let _ = set_language(Some(&prev_lang), None);
        state.server.stop().await;
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }
}
