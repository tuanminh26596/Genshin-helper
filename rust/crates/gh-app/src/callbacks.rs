//! Concrete `gh_core::traits::ServerCallbacks` & `ConflictAdvisor` bridging `gh-net` to subsystems.

use crate::state::{
    AppState, get_hotkey_field, json_f64, json_i64, json_str_trimmed, json_truthy,
    merge_guide_into_pin,
};
use gh_core::i18n::{get_language, t};
use gh_core::map_bridge::{
    CanonicalAnchor, execute_cross_map_export, execute_provider_calibration,
};
use gh_core::nav_controller::{NavAction, NavPin, normalize_raw_nav_pin};
use gh_core::traits::{ConflictAdvisor, ServerCallbacks};
use gh_core::tsp_route::{
    DEFAULT_TELEPORT_PENALTY, TspCoordInput, TspPinInput, TspPlanOptions, TspWaypoint,
    TspWaypointInput, normalize_waypoints, plan_route, waypoints_from_multimap,
};
use gh_core::{CoreError, CoreResult};
use gh_hud::toast::ToastKind;
use gh_net::community_guide::{CommunitySource, text_for_hud_lang};
use gh_net::pin_guide::{HoYoLABLabelCatalog, PinGuideFetcher, clean_guide_text, hoyolab_lang_tag};
use gh_net::sync_server::HOTKEY_ACTIONS;
use gh_platform::capture::WindowFinder;
use gh_platform::game_settings::launch_genshin_borderless;
use gh_platform::switcher::WindowSwitcher;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering;

pub struct AppServerCallbacks {
    pub state: Arc<AppState>,
    /// When `true` (offline replay), suppresses real desktop window focus changes (`auto_switch`).
    suppress_window_switch: bool,
}

impl AppServerCallbacks {
    pub fn new(state: Arc<AppState>) -> Self {
        Self {
            state,
            suppress_window_switch: false,
        }
    }

    pub fn new_offline_replay(state: Arc<AppState>) -> Self {
        Self {
            state,
            suppress_window_switch: true,
        }
    }

    fn record_in_game_feedback(&self, event_type: &str, status: &str, seq: u64, fb: &InGameFeedback<'_>) {
        self.state.record_session_event_with("hud_feedback", || {
            json!({
                "event_type": event_type,
                "status": status,
                "seq": seq,
                "shown": fb.shown,
                "reason": fb.reason,
                "output": fb.output,
                "delivered": fb.delivered,
                "sound": fb.sound,
                "sound_played": fb.sound_played,
            })
        });
    }

    fn on_launch_borderless_with<F>(&self, payload: &Value, launcher: F) -> CoreResult<Value>
    where
        F: FnOnce(Option<u32>, Option<u32>, Option<&str>, bool) -> gh_platform::game_settings::BorderlessLaunchResult,
    {
        let req = payload.as_object().cloned().unwrap_or_default();
        let dry_run = json_truthy(req.get("dry_run"), false);
        let force = json_truthy(req.get("force"), false);
        let width = json_i64(req.get("width")).and_then(|v| u32::try_from(v).ok());
        let height = json_i64(req.get("height")).and_then(|v| u32::try_from(v).ok());

        if !dry_run
            && !force
            && WindowFinder::get_game_window(&crate::state::WINDOW_TITLES, false).is_some()
        {
            let rect = self
                .state
                .game_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rect;
            let msg = t("borderless.already_running", &[]);
            self.state.hud_toast.show_toast(
                &t("app.name", &[]),
                &msg,
                ToastKind::Info,
                2800,
                rect,
            );
            return Ok(json!({
                "ok": false,
                "launched": false,
                "already_running": true,
                "message": msg,
            }));
        }

        // Security: never honor HTTP-supplied `exe_path`; always resolve from trusted HoYoPlay
        // registry + Authenticode verification inside `launch_genshin_borderless`.
        let res = launcher(width, height, None, dry_run);
        let msg = if let Some(ref err) = res.error {
            err.clone()
        } else if dry_run {
            "Dry run".to_owned()
        } else {
            t("borderless.launched", &[])
        };

        if !dry_run {
            let rect = self
                .state
                .game_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rect;
            self.state.hud_toast.show_toast(
                &t("app.name", &[]),
                &msg,
                if res.ok {
                    ToastKind::Success
                } else {
                    ToastKind::Warning
                },
                3200,
                rect,
            );
        }

        Ok(json!({
            "ok": res.ok,
            "launched": res.ok && !dry_run,
            "dry_run": res.dry_run,
            "pid": res.pid,
            "error": res.error,
            "message": msg,
        }))
    }
}

fn sanitize_third_party_pin_desc(pin: &mut NavPin, lang_tag: &str) {
    if !PinGuideFetcher::is_fetchable_id(&pin.id) && !pin.description.is_empty() {
        pin.description = text_for_hud_lang(&clean_guide_text(&pin.description), lang_tag);
    }
}

/// The community guide source of an AppSample pin from the extension payload
/// (`type_code` + `community_guide`, sent by `provider_runtime.js` for markers whose popup shows
/// comments). Returns `(pin_id, source)`.
fn community_source_of(raw: &Value) -> Option<(String, CommunitySource)> {
    let id = json_str_trimmed(raw.get("id"));
    let doc_id = id.strip_prefix("appsample:")?;
    if !json_truthy(raw.get("community_guide"), false) {
        return None;
    }
    let source = CommunitySource::appsample(&json_str_trimmed(raw.get("type_code")), doc_id)?;
    Some((id.clone(), source))
}

/// Whether the in-game HUD toast + chime should answer this web feedback.
///
/// A position-only M-Map sync (`SYNC_POSITION_ONLY` / `synced`) is always confirmed in game:
/// the HoYoLAB page never beeps or toasts for it, so deferring to a visible map tab (for example
/// on a second monitor) left the user with no feedback at all. Other feedback (marks, errors)
/// keeps the visibility rule because the page plays its own beep for those.
fn app_owns_feedback(event_type: &str, status: &str, native_feedback_wanted: impl FnOnce() -> bool) -> bool {
    let position_only_sync =
        event_type.eq_ignore_ascii_case("SYNC_POSITION_ONLY") && status.eq_ignore_ascii_case("synced");
    position_only_sync || native_feedback_wanted()
}

/// What the app did in game for one web feedback. Recorded as a `hud_feedback` session event
/// next to the `web_feedback` it answers, so `gh-sim qa` can check from a live recording that
/// every confirmed M-Map sync got a toast and a chime.
struct InGameFeedback<'a> {
    shown: bool,
    /// Why nothing was shown (empty when `shown`).
    reason: &'a str,
    /// `toast`, `nav_flash`, or empty when nothing was shown.
    output: &'a str,
    /// The toast/flash was handed to its HUD window (`show_toast` posted it).
    delivered: bool,
    sound: &'a str,
    /// The chime was queued (false when the user muted sounds).
    sound_played: bool,
}

impl<'a> InGameFeedback<'a> {
    fn skipped(reason: &'a str) -> Self {
        Self {
            shown: false,
            reason,
            output: "",
            delivered: false,
            sound: "",
            sound_played: false,
        }
    }
}

impl ServerCallbacks for AppServerCallbacks {
    fn get_status_overrides(&self) -> Value {
        let cfg = self.state.config.read().unwrap_or_else(|e| e.into_inner()).clone();
        let gs = self
            .state
            .game_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let engine_active = self.state.engine_active.load(Ordering::Acquire);
        let uipi_mismatch = gs.uipi_status.as_ref().is_some_and(|u| u.mismatch);
        let uipi_val = gs
            .uipi_status
            .as_ref()
            .and_then(|u| serde_json::to_value(u).ok())
            .unwrap_or(Value::Null);
        let sync_d = self.state.hotkey_mgr.get_display_name("sync");

        let locked_target_val = {
            let nav = self
                .state
                .nav_controller
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            nav.locked_target_pin()
                .map(NavPin::to_wire_json)
                .unwrap_or(Value::Null)
        };

        let mut out = json!({
            "hotkey": cfg.hotkey,
            "display_name": sync_d,
            "hotkey_sync": cfg.hotkey_sync,
            "display_name_sync": sync_d,
            "hotkey_debug": cfg.hotkey_debug,
            "display_name_debug": self.state.hotkey_mgr.get_display_name("debug"),
            "hotkey_switch": cfg.hotkey_switch,
            "display_name_switch": self.state.hotkey_mgr.get_display_name("switch"),
            "hotkey_nav_mark": cfg.hotkey_nav_mark,
            "display_name_nav_mark": self.state.hotkey_mgr.get_display_name("nav_mark"),
            "hotkey_nav_undo": cfg.hotkey_nav_undo,
            "display_name_nav_undo": self.state.hotkey_mgr.get_display_name("nav_undo"),
            "hotkey_nav_guide": cfg.hotkey_nav_guide,
            "display_name_nav_guide": self.state.hotkey_mgr.get_display_name("nav_guide"),
            "hotkey_nav_guide_next": cfg.hotkey_nav_guide_next,
            "display_name_nav_guide_next": self.state.hotkey_mgr.get_display_name("nav_guide_next"),
            "hotkey_nav_next": cfg.hotkey_nav_next,
            "display_name_nav_next": self.state.hotkey_mgr.get_display_name("nav_next"),
            "hotkey_nav_layout": cfg.hotkey_nav_layout,
            "display_name_nav_layout": self.state.hotkey_mgr.get_display_name("nav_layout"),
            "hotkey_nav_toggle": cfg.hotkey_nav_toggle,
            "display_name_nav_toggle": self.state.hotkey_mgr.get_display_name("nav_toggle"),
            "hotkey_nav_unlock": cfg.hotkey_nav_unlock,
            "display_name_nav_unlock": self.state.hotkey_mgr.get_display_name("nav_unlock"),
            "hotkey_radar_toggle": cfg.hotkey_radar_toggle,
            "display_name_radar_toggle": self.state.hotkey_mgr.get_display_name("radar_toggle"),
            "hotkey_suppress_conflicts": cfg.hotkey_suppress_conflicts,
            "locked_target": locked_target_val,
            "monitor_count": WindowFinder::get_monitor_count(),
            "engine_active": engine_active,
            "language": get_language(),
            "language_setting": cfg.language,
            "nav_hud_edit_mode": self.state.nav_hud.is_edit_mode(),
            "mmap_overlay_mode": cfg.mmap_overlay_mode,
            "radar_enabled": cfg.radar_enabled,
            "radar_rect": cfg.radar_rect,
            "radar_zoom": cfg.radar_zoom,
            "radar_opacity": cfg.radar_opacity,
            "lan_companion_running": self.state.lan_companion.is_running(),
            "uipi_mismatch": uipi_mismatch,
            "uipi_status": uipi_val,
        });
        // Insert update fields directly to stay under serde_json::json!'s default recursion limit.
        if let Value::Object(ref mut m) = out {
            m.insert("app_update_mode".into(), Value::String(cfg.app_update_mode.clone()));
            m.insert(
                "auto_check_app_updates".into(),
                Value::Bool(cfg.auto_check_app_updates),
            );
            m.insert(
                "app_update".into(),
                self.state.updater.status_summary_json(&cfg.app_update_mode),
            );
            m.insert(
                "active_map_provider".into(),
                Value::String(self.state.server.active_provider()),
            );
            m.insert(
                "active_target".into(),
                self.state.active_target_wire_json(),
            );
            m.insert(
                "hotkey_route_prev".into(),
                Value::String(cfg.hotkey_route_prev.clone()),
            );
            m.insert(
                "display_name_route_prev".into(),
                Value::String(self.state.hotkey_mgr.get_display_name("route_prev")),
            );
            m.insert(
                "hotkey_route_next".into(),
                Value::String(cfg.hotkey_route_next.clone()),
            );
            m.insert(
                "display_name_route_next".into(),
                Value::String(self.state.hotkey_mgr.get_display_name("route_next")),
            );
            m.insert("gamepad".into(), self.state.gamepad_status_json());
        }
        out
    }

    fn on_engine_state_change(&self, active: bool) -> CoreResult<bool> {
        Ok(self.state.set_engine_active(active))
    }

    fn on_auto_sync_change(&self, enabled: bool) -> CoreResult<bool> {
        let _ = self.state.mutate_and_save_config(|cfg| {
            cfg.auto_sync_m = enabled;
        });
        if !enabled {
            self.state
                .state_machine
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset();
        }
        Ok(enabled)
    }

    /// Deprecated: `single_monitor_mode` no longer drives behavior (the switch hotkey is always
    /// on and feedback ownership is auto-detected via `AppState::native_feedback_wanted`). The
    /// flag is still persisted so `/set_single_monitor` and old `config.json` files stay valid.
    fn on_single_monitor_change(&self, enabled: bool) -> CoreResult<bool> {
        let _ = self.state.mutate_and_save_config(|cfg| {
            cfg.single_monitor_mode = enabled;
        });
        Ok(enabled)
    }

    fn on_action_feedback(&self, payload: &Value) -> CoreResult<Value> {
        let req = payload.as_object().cloned().unwrap_or_default();
        let event_type = json_str_trimmed(req.get("event_type")).to_ascii_uppercase();
        let status = json_str_trimmed(req.get("status")).to_ascii_lowercase();
        let seq = req
            .get("seq")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| json_i64(Some(v)).and_then(|n| u64::try_from(n).ok()))
            })
            .unwrap_or(0);
        self.state.record_session_event_with("web_feedback", || {
            json!({
                "event_type": event_type,
                "status": status,
                "seq": seq,
            })
        });
        let action = json_str_trimmed(req.get("action")).to_ascii_lowercase();
        let pin_id = json_str_trimmed(req.get("pin_id"));
        let title_raw = json_str_trimmed(req.get("title"));
        let detail_raw = json_str_trimmed(req.get("detail"));
        let reason = json_str_trimmed(req.get("reason")).to_ascii_lowercase();

        if event_type == "NAV_MARK" {
            if status == "local_only" {
                if action == "unmark" {
                    self.record_in_game_feedback(
                        &event_type,
                        &status,
                        seq,
                        &InGameFeedback::skipped("local_unmark_ok"),
                    );
                    return Ok(json!(false));
                }
                if !pin_id.is_empty() {
                    let mut nav = self
                        .state
                        .nav_controller
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    nav.mark_local_only_collected(&pin_id);
                }
                let display_name = if !title_raw.is_empty() {
                    title_raw.clone()
                } else {
                    pin_id.clone()
                };
                let msg = if !detail_raw.is_empty() {
                    detail_raw
                } else if reason == "not_logged_in" {
                    t("hud.flash.route_local_login", &[("name", &display_name)])
                } else {
                    t("hud.flash.route_local_only", &[("name", &display_name)])
                };
                self.state
                    .nav_hud
                    .flash(&msg, gh_hud::nav_hud::HudPalette::Info, 3.2);
                self.record_in_game_feedback(
                    &event_type,
                    &status,
                    seq,
                    &InGameFeedback {
                        shown: true,
                        reason: "",
                        output: "nav_flash",
                        delivered: true,
                        sound: "",
                        sound_played: false,
                    },
                );
                return Ok(json!(true));
            }
            if matches!(status.as_str(), "error" | "no_nearby" | "not_found") {
                if action != "unmark" && !pin_id.is_empty() {
                    let restored = {
                        let mut nav = self
                            .state
                            .nav_controller
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        nav.rollback_collected(&pin_id).is_some()
                    };
                    if restored {
                        self.state.push_lan_snapshot(true);
                    }
                }
                let msg = if !detail_raw.is_empty() {
                    detail_raw
                } else if action == "unmark" {
                    t("hud.flash.web_unmark_failed", &[])
                } else {
                    t("hud.flash.web_failed", &[])
                };
                self.state
                    .nav_hud
                    .flash(&msg, gh_hud::nav_hud::HudPalette::Warning, 3.5);
                let sound_played = self.state.audio.play("warning", false);
                self.record_in_game_feedback(
                    &event_type,
                    &status,
                    seq,
                    &InGameFeedback {
                        shown: true,
                        reason: "",
                        output: "nav_flash",
                        delivered: true,
                        sound: "warning",
                        sound_played,
                    },
                );
                return Ok(json!(true));
            }
            self.record_in_game_feedback(&event_type, &status, seq, &InGameFeedback::skipped("page_handles"));
            return Ok(json!(false));
        }

        if !app_owns_feedback(&event_type, &status, || self.state.native_feedback_wanted()) {
            self.record_in_game_feedback(&event_type, &status, seq, &InGameFeedback::skipped("map_tab_visible"));
            return Ok(json!(false));
        }

        let rect = self
            .state
            .game_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rect;

        let (title_key, kind, duration_ms, sound) = match status.as_str() {
            "marked" => ("toast.marked.title", ToastKind::Success, 2400, "success"),
            "already_marked" => ("toast.already_marked.title", ToastKind::Info, 2200, "info"),
            "synced" => ("toast.synced.title", ToastKind::Info, 2000, "info"),
            "no_nearby" | "no_coords" | "error" => ("toast.no_nearby.title", ToastKind::Warning, 2500, "warning"),
            _ => {
                self.record_in_game_feedback(&event_type, &status, seq, &InGameFeedback::skipped("unknown_status"));
                return Ok(json!(false));
            }
        };
        let title = if title_raw.is_empty() {
            t(title_key, &[])
        } else {
            title_raw
        };
        let delivered = self
            .state
            .hud_toast
            .show_toast(&title, &detail_raw, kind, duration_ms, rect);
        let already_chimed =
            status == "synced" && sound == "info" && self.state.take_engine_sync_chime(seq);
        let sound_played = if already_chimed {
            true
        } else {
            self.state.audio.play(sound, false)
        };
        self.record_in_game_feedback(
            &event_type,
            &status,
            seq,
            &InGameFeedback {
                shown: true,
                reason: "",
                output: "toast",
                delivered,
                sound,
                sound_played,
            },
        );
        Ok(json!(true))
    }

    fn on_quick_switch(&self) -> CoreResult<String> {
        let active_prov = self.state.server.active_provider();
        let server_cb = self.state.server.clone();
        let cb = move || {
            server_cb.broadcast(json!({"type": "FOCUS_MAP_TAB"}), false, false);
        };
        let target = WindowSwitcher::toggle_game_and_browser_for_provider(
            &crate::state::WINDOW_TITLES,
            Some(active_prov.as_str()),
            Some(&cb),
        );
        Ok(target.to_owned())
    }

    fn on_shutdown(&self) {
        let _ = self.state.stop_tx.send(true);
    }

    fn on_set_hotkeys(&self, payload: &Value) -> CoreResult<Value> {
        self.state.set_hotkeys(payload)
    }

    fn on_set_language(&self, lang: &str) -> CoreResult<Value> {
        self.state.set_language(lang)
    }

    fn on_set_minimap_tracking(&self, enabled: bool) -> CoreResult<bool> {
        let _ = self.state.mutate_and_save_config(|cfg| {
            cfg.minimap_tracking = enabled;
        });
        if !enabled {
            self.state.pause_minimap_tracker("disabled");
            self.state.nav_hud.hide();
            self.state.hide_radar();
        }
        Ok(enabled)
    }

    fn on_set_nav_hud(&self, payload: &Value) -> CoreResult<Value> {
        self.state.record_web_input("on_set_nav_hud", payload);
        self.state.set_nav_hud(payload)
    }

    fn on_set_radar(&self, payload: &Value) -> CoreResult<Value> {
        self.state.set_radar(payload)
    }

    fn on_lan_pins(&self, payload: &Value) {
        self.state.on_lan_pins_received(payload);
    }

    fn on_set_audio(&self, payload: &Value) -> CoreResult<Value> {
        let req = payload.as_object().cloned().unwrap_or_default();
        let enabled_in = req.get("audio_enabled").or_else(|| req.get("enabled"));
        let vol_in = req.get("audio_volume").or_else(|| req.get("volume"));
        let test = json_truthy(req.get("test"), false);

        let (_, (audio_enabled, audio_volume), _) = self.state.mutate_and_save_config(|cfg| {
            if let Some(ev) = enabled_in {
                cfg.audio_enabled = json_truthy(Some(ev), cfg.audio_enabled);
            }
            if let Some(fv) = json_f64(vol_in)
                && fv.is_finite()
            {
                cfg.audio_volume = (fv.round() as i64).clamp(0, 100) as i32;
            }
            (cfg.audio_enabled, cfg.audio_volume)
        });

        self.state.audio.set_enabled(audio_enabled);
        self.state.audio.set_volume(audio_volume);
        if test {
            self.state.audio.play("success", true);
        }

        Ok(json!({
            "audio_enabled": audio_enabled,
            "audio_volume": audio_volume,
        }))
    }

    fn on_nearby_pins(&self, payload: &Value) -> CoreResult<usize> {
        self.state.record_web_input("on_nearby_pins", payload);
        let req = payload.as_object().cloned().unwrap_or_default();
        let map_id = json_i64(req.get("map_id")).unwrap_or(2) as i32;
        let raw_pins = req
            .get("pins")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        const MAX_NEARBY_PINS: usize = 10_000;
        let bounded_pins = &raw_pins[..raw_pins.len().min(MAX_NEARBY_PINS)];

        let resolver = self.state.floor_resolver();
        let mut norm_pins: Vec<NavPin> = bounded_pins
            .iter()
            .filter_map(|item| normalize_raw_nav_pin(item, map_id, Some(&resolver)))
            .collect();

        for item in bounded_pins {
            if let Some((pin_id, source)) = community_source_of(item) {
                self.state
                    .guide_fetcher
                    .register_community_source(&pin_id, source);
            }
        }

        let hud_lang_tag = hoyolab_lang_tag(Some(&get_language()));
        for pin in &mut norm_pins {
            sanitize_third_party_pin_desc(pin, hud_lang_tag);
            if !PinGuideFetcher::is_fetchable_id(&pin.id)
                && (!pin.description.is_empty() || !pin.image_url.is_empty())
            {
                self.state.guide_fetcher.register_inline_guide(
                    &pin.id,
                    &pin.description,
                    &pin.image_url,
                    None,
                );
            }
            if let Some(cached) = self.state.guide_fetcher.get_cached(&pin.id, None) {
                merge_guide_into_pin(pin, &cached);
            }
        }

        let filter_changed = json_truthy(req.get("filter_changed"), false);
        let raw_coverage = match (
            json_f64(req.get("lat")),
            json_f64(req.get("lng")),
            json_f64(req.get("coverage_radius")),
        ) {
            (Some(lat), Some(lng), Some(rad))
                if lat.is_finite() && lng.is_finite() && rad.is_finite() && rad > 0.0 =>
            {
                Some((lat, lng, rad))
            }
            _ => None,
        };
        if let Some((lat, lng, rad)) = raw_coverage {
            self.state
                .reconcile_radar_pins_with_nearby(map_id, lat, lng, rad, &norm_pins);
        }
        let coverage = if filter_changed { None } else { raw_coverage };

        let count = norm_pins.len();
        let any_unmarked = {
            let mut nav = self
                .state
                .nav_controller
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let before = nav.collected_ids.len();
            nav.set_pins(norm_pins, filter_changed, coverage);
            nav.collected_ids.len() < before
        };
        if any_unmarked {
            if !self.state.sync_active_route_progress_update() {
                self.state.push_lan_snapshot(true);
            }
        } else {
            self.state.push_lan_snapshot(false);
        }
        self.state.broadcast_active_target_state(false);
        Ok(count)
    }

    fn on_nav_command(&self, payload: &Value) -> CoreResult<Value> {
        self.state.record_web_input("on_nav_command", payload);
        let req = payload.as_object().cloned().unwrap_or_default();
        let act_str = json_str_trimmed(req.get("action")).to_ascii_lowercase();
        let pin_id = req
            .get("pin_id")
            .filter(|v| !v.is_null())
            .map(|v| json_str_trimmed(Some(v)))
            .filter(|s| !s.is_empty());

        if matches!(act_str.as_str(), "lock_target" | "lock_target_pin") {
            let pin_val = req
                .get("pin")
                .cloned()
                .unwrap_or_else(|| Value::Object(req.clone()));
            let map_id = json_i64(pin_val.get("map_id")).unwrap_or(2) as i32;
            let resolver = self.state.floor_resolver();
            let Some(mut pin) = normalize_raw_nav_pin(&pin_val, map_id, Some(&resolver)) else {
                return Err(CoreError::InvalidArgument(
                    "Invalid pin payload for lock_target".to_owned(),
                ));
            };
            let hud_lang_tag = hoyolab_lang_tag(Some(&get_language()));
            sanitize_third_party_pin_desc(&mut pin, hud_lang_tag);
            if let Some((pin_id, source)) = community_source_of(&pin_val) {
                self.state
                    .guide_fetcher
                    .register_community_source(&pin_id, source);
            }
            if !PinGuideFetcher::is_fetchable_id(&pin.id)
                && (!pin.description.is_empty() || !pin.image_url.is_empty())
            {
                self.state.guide_fetcher.register_inline_guide(
                    &pin.id,
                    &pin.description,
                    &pin.image_url,
                    None,
                );
            }
            if let Some(cached) = self.state.guide_fetcher.get_cached(&pin.id, None) {
                if cached.suggestion.is_some() {
                    merge_guide_into_pin(&mut pin, &cached);
                } else {
                    if !cached.description.is_empty() && pin.description.is_empty() {
                        pin.description = cached.description;
                    }
                    if !cached.image_url.is_empty() && pin.image_url.is_empty() {
                        pin.image_url = cached.image_url;
                    }
                }
            }
            let (locked_pin, summary) = {
                let mut nav = self
                    .state
                    .nav_controller
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let lp = nav.lock_target_pin(pin);
                let sum = serde_json::to_value(nav.summary()).unwrap_or(Value::Null);
                (lp, sum)
            };
            let disp = locked_pin.display_name();
            self.state.nav_flash(
                "hud.flash.locked_target",
                gh_hud::nav_hud::HudPalette::Info,
                2.8,
                &[("name", &disp)],
            );
            self.state.ensure_guide(Some(&locked_pin));
            self.state.broadcast_target_lock_state();
            self.state.push_lan_snapshot(true);
            self.state.broadcast_active_target_state(false);
            let mut switched_to: Option<String> = None;
            if !self.suppress_window_switch && json_truthy(req.get("auto_switch"), false) {
                switched_to = self.on_quick_switch().ok();
            }
            return Ok(json!({
                "ok": true,
                "action": "lock_target",
                "target": locked_pin.to_wire_json(),
                "switched_to": switched_to,
                "summary": summary,
            }));
        }

        if matches!(act_str.as_str(), "unlock_target" | "clear_target_lock") {
            let (cleared, target_val, summary) = {
                let mut nav = self
                    .state
                    .nav_controller
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let cleared = nav.clear_user_locks();
                let tgt = nav.current_target().map(NavPin::to_wire_json);
                let sum = serde_json::to_value(nav.summary()).unwrap_or(Value::Null);
                (cleared, tgt, sum)
            };
            if cleared {
                self.state.nav_flash(
                    "hud.flash.unlocked_target",
                    gh_hud::nav_hud::HudPalette::Info,
                    2.0,
                    &[],
                );
            }
            self.state.broadcast_target_lock_state();
            self.state.push_lan_snapshot(true);
            self.state.broadcast_active_target_state(false);
            return Ok(json!({
                "ok": true,
                "action": "unlock_target",
                "cleared": cleared,
                "target": target_val.unwrap_or(Value::Null),
                "summary": summary,
            }));
        }

        if act_str == "set_manual_location" {
            let lat = req
                .get("lat")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
                .ok_or_else(|| {
                    CoreError::InvalidArgument("set_manual_location requires finite lat".to_owned())
                })?;
            let lng = req
                .get("lng")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
                .ok_or_else(|| {
                    CoreError::InvalidArgument("set_manual_location requires finite lng".to_owned())
                })?;
            let map_id = req
                .get("map_id")
                .and_then(|v| json_i64(Some(v)))
                .unwrap_or(2) as i32;
            let is_ug = json_truthy(req.get("is_underground"), false);
            let group_id = req
                .get("group_id")
                .and_then(|v| json_i64(Some(v)))
                .map(|v| v as i32);
            let floor_id = req
                .get("floor_id")
                .and_then(|v| json_i64(Some(v)))
                .map(|v| v as i32);
            let floor_name = req.get("floor_name").and_then(Value::as_str);
            let lock_floor = json_truthy(req.get("lock_floor"), false);
            return self.state.apply_manual_anchor(
                map_id,
                lng,
                lat,
                is_ug,
                group_id,
                floor_id,
                floor_name,
                lock_floor,
            );
        }

        if act_str == "unlock_manual_floor" {
            let cleared = self.state.clear_manual_floor_lock();
            return Ok(json!({
                "ok": true,
                "action": "unlock_manual_floor",
                "cleared": cleared,
            }));
        }

        if matches!(act_str.as_str(), "select" | "select_target") {
            let pid = pin_id.as_deref().unwrap_or("");
            let (target_val, summary) = {
                let mut nav = self
                    .state
                    .nav_controller
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let tgt = nav.select_target(pid).map(NavPin::to_wire_json);
                let sum = serde_json::to_value(nav.summary()).unwrap_or(Value::Null);
                (tgt, sum)
            };
            self.state.push_lan_snapshot(true);
            self.state.broadcast_active_target_state(false);
            return Ok(json!({
                "ok": true,
                "action": act_str,
                "target": target_val.unwrap_or(Value::Null),
                "summary": summary,
            }));
        }

        let Some(action) = NavAction::parse_command_alias(&act_str) else {
            return Err(CoreError::InvalidArgument(format!(
                "Unsupported nav action: {act_str:?}"
            )));
        };

        match action {
            NavAction::Guide => {
                let opened = self.state.nav_hud.toggle_guide();
                let (cur, sum) = {
                    let mut nav = self
                        .state
                        .nav_controller
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    (
                        nav.current_target().cloned(),
                        serde_json::to_value(nav.summary()).unwrap_or(Value::Null),
                    )
                };
                if opened {
                    self.state.ensure_guide(cur.as_ref());
                }
                Ok(json!({
                    "ok": true,
                    "action": "guide",
                    "guide_open": opened,
                    "target": cur.map(|p| p.to_wire_json()).unwrap_or(Value::Null),
                    "summary": sum,
                }))
            }
            NavAction::Layout => {
                let editing = self.state.nav_hud.toggle_edit_mode();
                let (cur, sum) = {
                    let mut nav = self
                        .state
                        .nav_controller
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    (
                        nav.current_target().map(NavPin::to_wire_json),
                        serde_json::to_value(nav.summary()).unwrap_or(Value::Null),
                    )
                };
                Ok(json!({
                    "ok": true,
                    "action": "layout",
                    "edit_mode": editing,
                    "target": cur.unwrap_or(Value::Null),
                    "summary": sum,
                }))
            }
            _ => {
                let last_pos = self
                    .state
                    .game_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .last_pos
                    .clone();
                let (target_val, summary) = {
                    let mut nav = self
                        .state
                        .nav_controller
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let tgt = match action {
                        NavAction::Next => nav.next_target().map(NavPin::to_wire_json),
                        NavAction::Prev => nav.prev_target().map(NavPin::to_wire_json),
                        NavAction::Skip => nav.skip_current().map(NavPin::to_wire_json),
                        NavAction::Blacklist => nav.blacklist_current().map(NavPin::to_wire_json),
                        NavAction::Mark => {
                            nav.mark_collected(pin_id.as_deref()).map(NavPin::to_wire_json)
                        }
                        NavAction::Undo => nav.undo().map(NavPin::to_wire_json),
                        NavAction::Refresh => {
                            let (plat, plng, pmid, pfid, pug) = if let Some(ref lp) = last_pos {
                                (
                                    json_f64(lp.get("lat")),
                                    json_f64(lp.get("lng")),
                                    json_i64(lp.get("map_id")).map(|i| i as i32),
                                    lp.get("floor_id")
                                        .filter(|v| !v.is_null())
                                        .map(|v| json_str_trimmed(Some(v)))
                                        .filter(|s| !s.is_empty()),
                                    lp.get("is_underground").and_then(Value::as_bool),
                                )
                            } else {
                                (None, None, None, None, None)
                            };
                            nav.refresh_nearest(plat, plng, pmid, pfid.as_deref(), pug)
                                .map(NavPin::to_wire_json)
                        }
                        NavAction::ClearRoute => {
                            nav.clear_route_queue();
                            self.state
                                .route_state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .legs
                                .clear();
                            nav.current_target().map(NavPin::to_wire_json)
                        }
                        NavAction::Guide | NavAction::Layout => unreachable!(),
                    };
                    let sum = serde_json::to_value(nav.summary()).unwrap_or(Value::Null);
                    (tgt, sum)
                };
                self.state.push_lan_snapshot(true);
                self.state.broadcast_active_target_state(false);
                Ok(json!({
                    "ok": true,
                    "action": action.as_str(),
                    "target": target_val.unwrap_or(Value::Null),
                    "summary": summary,
                }))
            }
        }
    }

    fn on_plan_tsp_route(&self, payload: &Value) -> CoreResult<Value> {
        self.state.record_web_input("on_plan_tsp_route", payload);
        let req = payload.as_object().cloned().unwrap_or_default();
        let map_id = json_i64(req.get("map_id")).unwrap_or(2) as i32;
        let teleport_penalty = json_f64(req.get("teleport_penalty"))
            .filter(|f| f.is_finite())
            .unwrap_or(DEFAULT_TELEPORT_PENALTY);

        let pins_val = req
            .get("pins")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let pin_inputs: Vec<TspPinInput> = if pins_val.is_array() {
            let arr = pins_val.as_array().expect("checked array");
            if arr.len() > gh_core::tsp_route::MAX_TSP_PINS {
                return Err(CoreError::InvalidArgument(format!(
                    "Too many pins for TSP planning ({} > max {})",
                    arr.len(),
                    gh_core::tsp_route::MAX_TSP_PINS
                )));
            }
            serde_json::from_value(pins_val)?
        } else {
            Vec::new()
        };

        let start_pos: Option<TspCoordInput> = match req.get("start_pos") {
            Some(v) if !v.is_null() => Some(serde_json::from_value(v.clone())?),
            _ => {
                let last_pos = self
                    .state
                    .game_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .last_pos
                    .clone();
                last_pos.and_then(|lp| {
                    match (json_f64(lp.get("lat")), json_f64(lp.get("lng"))) {
                        (Some(lat), Some(lng)) if lat.is_finite() && lng.is_finite() => {
                            Some(TspCoordInput::LatLng { lat, lng })
                        }
                        _ => None,
                    }
                })
            }
        };

        let waypoints: Vec<TspWaypoint> = match req.get("waypoints") {
            Some(v) if !v.is_null() => {
                let raw_wps: Vec<TspWaypointInput> = serde_json::from_value(v.clone())?;
                normalize_waypoints(&raw_wps)
            }
            _ => waypoints_from_multimap(&self.state.maps_db, map_id, true),
        };

        let plan = plan_route(
            &pin_inputs,
            start_pos,
            Some(&waypoints),
            TspPlanOptions {
                teleport_penalty,
                ..Default::default()
            },
        )?;
        let route_val = serde_json::to_value(&plan)?;

        let legs = route_val
            .get("legs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let resolver = self.state.floor_resolver();
        let ordered_nav_pins: Vec<NavPin> = route_val
            .get("ordered_pins")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| normalize_raw_nav_pin(p, map_id, Some(&resolver)))
                    .collect()
            })
            .unwrap_or_default();

        {
            let mut rs = self
                .state
                .route_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            rs.legs = legs;
            rs.last_route = Some(route_val.clone());
        }
        {
            let mut nav = self
                .state
                .nav_controller
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if ordered_nav_pins.is_empty() {
                nav.clear_route_queue();
            } else {
                nav.set_route_queue(ordered_nav_pins);
            }
        }
        self.state.push_lan_snapshot(true);
        self.state.broadcast_active_target_state(false);

        Ok(route_val)
    }

    fn on_route_command(&self, payload: &Value) -> CoreResult<Value> {
        self.state.record_web_input("on_route_command", payload);
        self.state.handle_route_command(payload)
    }

    fn on_lan_companion(&self, payload: &Value) -> CoreResult<Value> {
        let req = payload.as_object().cloned().unwrap_or_default();
        let action = {
            let s = json_str_trimmed(req.get("action")).to_ascii_lowercase();
            if s.is_empty() { "status".to_owned() } else { s }
        };
        if !matches!(
            action.as_str(),
            "status" | "start" | "stop" | "rotate" | "rotate_pin" | "toggle"
        ) {
            return Err(CoreError::InvalidArgument(format!(
                "Unsupported lan_companion action: {action:?}"
            )));
        }

        let lan_port = self
            .state
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lan_companion_port;
        let lan = &self.state.lan_companion;
        let mut mutated = false;

        match action.as_str() {
            "status" => {}
            "start" => {
                if !lan.is_running() {
                    lan.set_port(lan_port);
                    lan.start_in_background()?;
                }
            }
            "stop" => {
                if lan.is_running() {
                    lan.stop_background();
                }
            }
            "rotate" | "rotate_pin" => {
                lan.rotate_credentials();
                mutated = true;
            }
            "toggle" => {
                if lan.is_running() {
                    lan.stop_background();
                } else {
                    lan.set_port(lan_port);
                    lan.start_in_background()?;
                }
            }
            _ => unreachable!(),
        }

        let running_now = lan.is_running();
        if matches!(action.as_str(), "start" | "stop" | "toggle") {
            mutated = true;
            let _ = self.state.mutate_and_save_config(|cfg| {
                cfg.lan_companion_enabled = running_now;
            });
        }
        if running_now && matches!(action.as_str(), "start" | "toggle") {
            self.state.push_lan_snapshot(true);
        }

        let info = lan.get_connection_info();
        if mutated {
            self.state.server.broadcast(
                json!({
                    "type": "LAN_COMPANION_UPDATED",
                    "running": info.is_running,
                }),
                false,
                false,
            );
        }

        let mut resp_map = match serde_json::to_value(&info) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        };
        resp_map.insert("ok".to_owned(), Value::Bool(true));
        resp_map.insert("running".to_owned(), Value::Bool(info.is_running));
        Ok(Value::Object(resp_map))
    }

    fn on_launch_borderless(&self, payload: &Value) -> CoreResult<Value> {
        self.on_launch_borderless_with(payload, |w, h, exe, dry| {
            launch_genshin_borderless(w, h, exe, dry)
        })
    }

    fn on_cross_map_export(&self, payload: &Value) -> CoreResult<Value> {
        execute_cross_map_export(payload, Some(&self.state.affine_registry), None)
    }

    fn on_app_update(&self, payload: &Value) -> CoreResult<Value> {
        self.state.handle_app_update_command(payload)
    }

    fn on_set_gamepad(&self, payload: &Value) -> CoreResult<Value> {
        self.state.set_gamepad(payload)
    }

    fn on_gamepad_record(&self, mode: &str, payload: &Value) -> CoreResult<Value> {
        self.state.handle_gamepad_record(mode, payload)
    }

    fn on_check_gamepad_conflicts(&self, payload: &Value) -> CoreResult<Value> {
        self.state.check_gamepad_conflicts(payload)
    }

    fn on_calibrate_provider(&self, payload: &Value) -> CoreResult<Value> {
        let map_id = payload
            .as_object()
            .and_then(|o| json_i64(o.get("map_id")))
            .unwrap_or(2) as i32;
        let canonical_anchors: Vec<CanonicalAnchor> = self
            .state
            .maps_db
            .maps
            .get(&map_id)
            .map(|m| {
                m.waypoints
                    .iter()
                    .filter(|w| matches!(w.label_id, 2 | 3 | 154))
                    .map(|w| CanonicalAnchor {
                        x: w.x_pos,
                        y: w.y_pos,
                        label_id: w.label_id,
                        area_id: w.area_id,
                    })
                    .collect()
            })
            .unwrap_or_default();
        execute_provider_calibration(payload, &canonical_anchors)
    }

    fn on_active_provider_change(&self, provider_id: &str) {
        self.state.record_diag_event("provider_switch", provider_id);
        let had_lock = {
            let mut nav = self
                .state
                .nav_controller
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            nav.clear_for_provider_switch()
        };
        if had_lock {
            self.state.server.broadcast(
                json!({
                    "type": "TARGET_LOCK_UPDATED",
                    "locked_target": Value::Null,
                }),
                false,
                false,
            );
        }
        self.state.broadcast_active_target_state(false);
        self.state.push_lan_snapshot(true);
    }
}

pub struct AppConflictAdvisor {
    state: Arc<AppState>,
}

impl AppConflictAdvisor {
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }

    fn enrich_request(&self, request: &Value) -> Value {
        let mut obj = request.as_object().cloned().unwrap_or_default();
        let cfg = self.state.config.read().unwrap_or_else(|e| e.into_inner()).clone();

        if !obj.contains_key("lang") {
            obj.insert("lang".to_owned(), Value::String(get_language()));
        }
        if !obj.contains_key("suppress_enabled") {
            obj.insert(
                "suppress_enabled".to_owned(),
                Value::Bool(cfg.hotkey_suppress_conflicts),
            );
        }
        let needs_bindings = obj
            .get("bindings")
            .and_then(Value::as_object)
            .is_none_or(|b| b.is_empty());
        if needs_bindings {
            let mut bindings = Map::new();
            for act in HOTKEY_ACTIONS {
                bindings.insert(act.to_owned(), Value::String(get_hotkey_field(&cfg, act)));
            }
            obj.insert("bindings".to_owned(), Value::Object(bindings));
        }
        Value::Object(obj)
    }
}

impl ConflictAdvisor for AppConflictAdvisor {
    fn check_conflicts(&self, request: &Value) -> CoreResult<Value> {
        let enriched = self.enrich_request(request);
        self.state.conflict_advisor.check_conflicts(&enriched)
    }

    fn remap_external(&self, request: &Value) -> CoreResult<Value> {
        let enriched = self.enrich_request(request);
        let mut res = self.state.conflict_advisor.remap_external(&enriched)?;
        if res.get("ok").and_then(Value::as_bool) == Some(true) {
            let claim_action = json_str_trimmed(request.get("claim_action")).to_ascii_lowercase();
            let claim_hotkey = json_str_trimmed(request.get("claim_hotkey")).to_ascii_lowercase();
            if !claim_action.is_empty() && !claim_hotkey.is_empty() {
                let set_res = self.state.set_hotkeys(&json!({
                    "action": claim_action,
                    "hotkey": claim_hotkey,
                }))?;
                if let Some(entry) = set_res
                    .get("results")
                    .and_then(|r| r.get(&claim_action))
                    .and_then(Value::as_object)
                    && entry.get("ok").and_then(Value::as_bool) == Some(true)
                    && let Some(obj) = res.as_object_mut()
                {
                    obj.insert(
                        "claim_updated".to_owned(),
                        json!({
                            "action": claim_action,
                            "hotkey": entry.get("hotkey").and_then(Value::as_str).unwrap_or(&claim_hotkey),
                            "display_name": entry.get("display_name").and_then(Value::as_str).unwrap_or(""),
                        }),
                    );
                }
            }
        }
        Ok(res)
    }

    fn restore_external(&self, request: &Value) -> CoreResult<Value> {
        self.state.conflict_advisor.restore_external(request)
    }
}

pub fn prefetch_startup_labels_if_online(state: &AppState) {
    let cfg = state.config.read().unwrap_or_else(|e| e.into_inner()).clone();
    if cfg.hoyolab_sync.auto_check_on_startup
        && !cfg.hoyolab_sync.auto_update_mode.eq_ignore_ascii_case("off")
    {
        let lang = get_language();
        state.label_catalog.prefetch(2, Some(&lang));
        state.prefetch_map_locales_for_lang(&lang);
    }
}

pub fn refresh_map_name_for_sync(map_id: i32, lang: &str, fallback: &str) -> String {
    HoYoLABLabelCatalog::get_map_name(map_id, Some(lang), fallback)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::DiagnosticManager;
    use crate::state::make_test_state;
    use gh_core::frame::{FrameBuf, PixelFormat};
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static CB_TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn http_request(
        port: u16,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> (u16, Value) {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect(addr).unwrap();
        let payload = body.unwrap_or("");
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw);
        let (head, body_str) = text.split_once("\r\n\r\n").unwrap();
        let status_line = head.lines().next().unwrap();
        let code: u16 = status_line.split_whitespace().nth(1).unwrap().parse().unwrap();
        let val: Value = serde_json::from_str(body_str).unwrap_or(Value::Null);
        (code, val)
    }

    #[tokio::test]
    async fn headless_sync_server_with_app_callbacks_handles_core_routes_and_clamps() {
        let seq = CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_test_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let state = make_test_state(&tmp_root);
        let cb = Arc::new(AppServerCallbacks::new(Arc::clone(&state)));
        let adv = Arc::new(AppConflictAdvisor::new(Arc::clone(&state)));
        state.server.set_callbacks(Some(cb));
        state.server.set_conflict_advisor(Some(adv));
        state
            .server
            .set_diagnostic_service(Some(Arc::clone(&state.diagnostics)
                as Arc<dyn gh_core::traits::DiagnosticService>));

        let port = state.server.start().await.unwrap();

        let (code, status) = tokio::task::spawn_blocking(move || {
            http_request(port, "GET", "/status", None)
        })
        .await
        .unwrap();
        assert_eq!(code, 200);
        assert_eq!(status["version"], json!(gh_core::APP_VERSION));
        assert!(status.get("hotkey_sync").is_some());

        // Language switch
        let (code, lang_res) = tokio::task::spawn_blocking(move || {
            http_request(port, "POST", "/set_language", Some(r#"{"language":"vi"}"#))
        })
        .await
        .unwrap();
        assert_eq!(code, 200);
        assert_eq!(lang_res["resolved"], json!("vi"));

        // Nav HUD custom_pos clamped to [0.0, 0.98]
        let (code, hud_res) = tokio::task::spawn_blocking(move || {
            http_request(
                port,
                "POST",
                "/set_nav_hud",
                Some(r#"{"enabled":true,"position":"custom","custom_pos":[1.5,-0.25]}"#),
            )
        })
        .await
        .unwrap();
        assert_eq!(code, 200);
        assert_eq!(hud_res["custom_pos"], json!([0.98, 0.0]));

        // Nearby pins + nav command + TSP route
        let (code, np_res) = tokio::task::spawn_blocking(move || {
            http_request(
                port,
                "POST",
                "/nearby_pins",
                Some(r#"{"map_id":2,"pins":[{"id":"101","lat":100.0,"lng":200.0,"name":"Chest A"},{"id":"102","lat":110.0,"lng":210.0,"name":"Chest B"}]}"#),
            )
        })
        .await
        .unwrap();
        assert_eq!(code, 200);
        assert_eq!(np_res["count"], json!(2));

        let (code, tsp_res) = tokio::task::spawn_blocking(move || {
            http_request(
                port,
                "POST",
                "/plan_tsp_route",
                Some(r#"{"map_id":2,"pins":[{"id":101,"lat":100.0,"lng":200.0},{"id":102,"lat":110.0,"lng":210.0}],"start_pos":{"lat":90.0,"lng":190.0}}"#),
            )
        })
        .await
        .unwrap();
        assert_eq!(code, 200);
        assert_eq!(tsp_res["pin_count"], json!(2));

        // Diagnostic bundle + traversal guard + valid UTF-8 save_diagnostic_note
        let gf = FrameBuf::new_zeroed(64, 64, PixelFormat::Bgr8);
        let bf = FrameBuf::new_zeroed(64, 64, PixelFormat::Bgr8);
        let diag_res = state
            .diagnostics
            .create_bundle_with_frames(Some(&gf), Some(&bf), "test", "", true, None)
            .unwrap();
        let fname = diag_res["folder_name"].as_str().unwrap().to_owned();

        let (c_bad, _) = tokio::task::spawn_blocking(move || {
            http_request(
                port,
                "POST",
                "/save_diagnostic_note",
                Some(r#"{"folder_name":"../bad","note":"x"}"#),
            )
        })
        .await
        .unwrap();
        assert_eq!(c_bad, 400);

        let (c_miss, _) = tokio::task::spawn_blocking(move || {
            http_request(
                port,
                "POST",
                "/save_diagnostic_note",
                Some(r#"{"folder_name":"diag_99991231_235959","note":"x"}"#),
            )
        })
        .await
        .unwrap();
        assert_eq!(c_miss, 404);

        let body_ok = json!({"folder_name": fname, "note": "Lỗi bản đồ tiếng Việt"}).to_string();
        let (c_ok, ok_res) = tokio::task::spawn_blocking(move || {
            http_request(port, "POST", "/save_diagnostic_note", Some(&body_ok))
        })
        .await
        .unwrap();
        assert_eq!(c_ok, 200);
        assert_eq!(ok_res["user_note"], json!("Lỗi bản đồ tiếng Việt"));

        // Shutdown via POST
        let (c_shut, _) = tokio::task::spawn_blocking(move || {
            http_request(port, "POST", "/shutdown", Some("{}"))
        })
        .await
        .unwrap();
        assert_eq!(c_shut, 200);
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        state.server.stop().await;
        state.server.set_callbacks(None);
        state.server.set_conflict_advisor(None);
        state.server.set_diagnostic_service(None);
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }


    #[test]
    fn nav_mark_error_feedback_flashes_action_specific_web_error_and_preserves_unmark() {
        let seq = CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_nav_fb_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let state = make_test_state(&tmp_root);
        let cb = AppServerCallbacks::new(Arc::clone(&state));
        state
            .nav_hud
            .update(Default::default(), None, None, None, None, None, None, 0.0, None, None);

        {
            let mut nav = state.nav_controller.lock().unwrap();
            let pin = NavPin::new("101", "Test Chest", 10.0, 20.0);
            nav.set_pins(vec![pin], true, None);
            nav.mark_collected(Some("101"));
            assert!(nav.collected_ids.contains("101"));
        }

        // Unmark failure must NOT roll back into collected, and must flash web_unmark_failed.
        let handled_unmark = cb
            .on_action_feedback(&json!({
                "event_type": "NAV_MARK",
                "action": "unmark",
                "status": "error",
                "pin_id": "101",
                "detail": ""
            }))
            .unwrap();
        assert_eq!(handled_unmark, json!(true));

        let want_unmark = t("hud.flash.web_unmark_failed", &[]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            if state.nav_hud.last_render_meta().subtitle == want_unmark {
                break;
            }
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            state.nav_hud.wait_for_render_meta(rem, |m| m.subtitle == want_unmark);
        }
        let meta_unmark = state.nav_hud.last_render_meta();
        assert_eq!(meta_unmark.subtitle, want_unmark);
        assert_eq!(meta_unmark.palette, gh_hud::nav_hud::HudPalette::Warning);

        // Mark failure rolls back collected pin and flashes web_failed.
        let handled_mark = cb
            .on_action_feedback(&json!({
                "event_type": "NAV_MARK",
                "action": "mark",
                "status": "not_found",
                "pin_id": "101",
                "detail": ""
            }))
            .unwrap();
        assert_eq!(handled_mark, json!(true));
        assert!(
            !state
                .nav_controller
                .lock()
                .unwrap()
                .collected_ids
                .contains("101")
        );

        let want_mark = t("hud.flash.web_failed", &[]);
        let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < deadline2 {
            if state.nav_hud.last_render_meta().subtitle == want_mark {
                break;
            }
            let rem = deadline2.saturating_duration_since(std::time::Instant::now());
            state.nav_hud.wait_for_render_meta(rem, |m| m.subtitle == want_mark);
        }
        let meta_mark = state.nav_hud.last_render_meta();
        assert_eq!(meta_mark.subtitle, want_mark);
        assert_eq!(meta_mark.palette, gh_hud::nav_hud::HudPalette::Warning);

        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }


    #[test]
    fn m_map_position_sync_is_always_confirmed_in_game_even_with_a_visible_map_tab() {
        // A visible map tab on a second monitor makes native_feedback_wanted() false.
        assert!(app_owns_feedback("SYNC_POSITION_ONLY", "synced", || false));
        assert!(app_owns_feedback("sync_position_only", "SYNCED", || false));
        // Marks and errors keep deferring to a visible page (it beeps itself).
        assert!(!app_owns_feedback("SYNC_AND_MARK", "marked", || false));
        assert!(!app_owns_feedback("SYNC_POSITION_ONLY", "error", || false));
        assert!(!app_owns_feedback("SYNC_AND_MARK", "synced", || false));
        // Nobody can see a map tab: the app answers everything, as before.
        assert!(app_owns_feedback("SYNC_AND_MARK", "marked", || true));
        assert!(app_owns_feedback("SYNC_POSITION_ONLY", "error", || true));
    }

    #[test]
    fn on_action_feedback_records_web_feedback_event_only_when_recorder_active() {
        let seq_id = CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_fb_ev_{}_{seq_id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let state = make_test_state(&tmp_root);
        let cb = AppServerCallbacks::new(Arc::clone(&state));
        let rec = crate::session_recorder::SessionRecorder::new(
            crate::session_recorder::SessionRecorderConfig {
                seconds: 0.0,
                fps: crate::session_recorder::DEFAULT_SESSION_FPS,
                codec: crate::session_recorder::SessionCodec::Libx264Rgb,
                ffmpeg_path: std::env::current_exe().unwrap(),
                out_root: tmp_root.join("out"),
                tiles_dir: tmp_root.join("tiles"),
                ug_overlays_dir: tmp_root.join("ug"),
                paimon_cache_path: tmp_root.join("paimon.npz"),
                data_dir: tmp_root.join("data"),
                data_source: "dev".to_owned(),
                maps_db: Arc::clone(&state.maps_db),
                max_queue: 16,
            },
            None,
        )
        .unwrap();

        // Active recorder receives events for every feedback, including missing seq -> 0
        *state.session_recorder.lock().unwrap() = Some(Arc::clone(&rec));
        let _ = cb
            .on_action_feedback(&json!({
                "event_type": "sync_position_only",
                "status": "Synced",
                "seq": 42
            }))
            .unwrap();
        let _ = cb
            .on_action_feedback(&json!({
                "event_type": "NAV_MARK",
                "status": "marked"
            }))
            .unwrap();

        // Every web feedback is followed by one `hud_feedback` saying what the game showed.
        let evs = rec.take_pending_events_for_test();
        assert_eq!(evs.len(), 4, "events: {evs:?}");
        assert_eq!(evs[0]["kind"], "web_feedback");
        assert_eq!(evs[0]["event_type"], "SYNC_POSITION_ONLY");
        assert_eq!(evs[0]["status"], "synced");
        assert_eq!(evs[0]["seq"], 42);
        assert!(evs[0]["ts"].as_f64().is_some());

        // A confirmed M-Map sync always gets a toast + info chime in game, whatever the tab state.
        assert_eq!(evs[1]["kind"], "hud_feedback");
        assert_eq!(evs[1]["event_type"], "SYNC_POSITION_ONLY");
        assert_eq!(evs[1]["seq"], 42);
        assert_eq!(evs[1]["shown"], true);
        assert_eq!(evs[1]["output"], "toast");
        assert_eq!(evs[1]["sound"], "info");

        assert_eq!(evs[2]["kind"], "web_feedback");
        assert_eq!(evs[2]["event_type"], "NAV_MARK");
        assert_eq!(evs[2]["status"], "marked");
        assert_eq!(evs[2]["seq"], 0);

        // A successful NAV_MARK is the page's to confirm.
        assert_eq!(evs[3]["kind"], "hud_feedback");
        assert_eq!(evs[3]["event_type"], "NAV_MARK");
        assert_eq!(evs[3]["shown"], false);
        assert_eq!(evs[3]["reason"], "page_handles");

        // Finished recorder records nothing
        rec.finish();
        let _ = cb
            .on_action_feedback(&json!({
                "event_type": "SYNC_POSITION_ONLY",
                "status": "synced",
                "seq": 43
            }))
            .unwrap();
        assert!(rec.take_pending_events_for_test().is_empty());

        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn on_action_feedback_deduplicates_engine_sync_chime_by_seq() {
        let seq_id = CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_chime_dedup_{}_{seq_id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let state = make_test_state(&tmp_root);
        let cb = AppServerCallbacks::new(Arc::clone(&state));
        let rec = crate::session_recorder::SessionRecorder::new(
            crate::session_recorder::SessionRecorderConfig {
                seconds: 0.0,
                fps: crate::session_recorder::DEFAULT_SESSION_FPS,
                codec: crate::session_recorder::SessionCodec::Libx264Rgb,
                ffmpeg_path: std::env::current_exe().unwrap(),
                out_root: tmp_root.join("out"),
                tiles_dir: tmp_root.join("tiles"),
                ug_overlays_dir: tmp_root.join("ug"),
                paimon_cache_path: tmp_root.join("paimon.npz"),
                data_dir: tmp_root.join("data"),
                data_source: "dev".to_owned(),
                maps_db: Arc::clone(&state.maps_db),
                max_queue: 16,
            },
            None,
        )
        .unwrap();

        *state.session_recorder.lock().unwrap() = Some(Arc::clone(&rec));
        // `make_test_state` keeps audio disabled, so `audio.play("info", false)` returns false.
        // Recording seq 99 as already engine-chimed must bypass the duplicate `play()` call
        // (keeping `sound_played == true` and consuming seq 99), while unrecorded seq 100 calls `play()`.
        state.record_engine_sync_chime(99);
        let _ = cb
            .on_action_feedback(&json!({
                "event_type": "SYNC_POSITION_ONLY",
                "status": "synced",
                "seq": 99
            }))
            .unwrap();
        let _ = cb
            .on_action_feedback(&json!({
                "event_type": "SYNC_POSITION_ONLY",
                "status": "synced",
                "seq": 100
            }))
            .unwrap();

        let evs = rec.take_pending_events_for_test();
        assert_eq!(evs.len(), 4, "events: {evs:?}");
        assert_eq!(evs[1]["kind"], "hud_feedback");
        assert_eq!(evs[1]["seq"], 99);
        assert_eq!(evs[1]["sound_played"], true);
        assert_eq!(evs[3]["kind"], "hud_feedback");
        assert_eq!(evs[3]["seq"], 100);
        assert_eq!(evs[3]["sound_played"], false);
        assert!(!state.take_engine_sync_chime(99));

        rec.finish();
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn web_input_callbacks_record_sanitized_deduplicated_payloads_when_active() {
        let seq_id = CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_web_rec_{}_{seq_id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let state = make_test_state(&tmp_root);
        let cb = AppServerCallbacks::new_offline_replay(Arc::clone(&state));
        let rec = crate::session_recorder::SessionRecorder::new(
            crate::session_recorder::SessionRecorderConfig {
                seconds: 0.0,
                fps: crate::session_recorder::DEFAULT_SESSION_FPS,
                codec: crate::session_recorder::SessionCodec::Libx264Rgb,
                ffmpeg_path: std::env::current_exe().unwrap(),
                out_root: tmp_root.join("out"),
                tiles_dir: tmp_root.join("tiles"),
                ug_overlays_dir: tmp_root.join("ug"),
                paimon_cache_path: tmp_root.join("paimon.npz"),
                data_dir: tmp_root.join("data"),
                data_source: "dev".to_owned(),
                maps_db: Arc::clone(&state.maps_db),
                max_queue: 16,
            },
            None,
        )
        .unwrap();
        *state.session_recorder.lock().unwrap() = Some(Arc::clone(&rec));

        // 1. on_nearby_pins (with sensitive key + duplicate)
        let pins_payload = json!({
            "map_id": 2,
            "cookie": "ltoken_v2=secret",
            "pins": [{"id": "101", "lat": 10.0, "lng": 20.0, "name": "Chest A"}]
        });
        assert_eq!(cb.on_nearby_pins(&pins_payload).unwrap(), 1);
        assert_eq!(cb.on_nearby_pins(&pins_payload).unwrap(), 1);

        // 2. on_nav_command (lock_target with auto_switch suppressed in offline replay)
        let _ = cb
            .on_nav_command(&json!({
                "action": "lock_target",
                "pin": {"id": "101", "lat": 10.0, "lng": 20.0, "name": "Chest A"},
                "auto_switch": true,
                "authorization": "Bearer secret"
            }))
            .unwrap();

        // 3. on_route_command
        let _ = cb.on_route_command(&json!({"action": "status"})).unwrap();

        // 4. on_plan_tsp_route
        let _ = cb
            .on_plan_tsp_route(&json!({
                "map_id": 2,
                "pins": [{"id": 101, "lat": 10.0, "lng": 20.0}],
                "start_pos": {"lat": 0.0, "lng": 0.0}
            }))
            .unwrap();

        // 5. on_set_nav_hud
        let _ = cb
            .on_set_nav_hud(&json!({"enabled": true, "position": "under_minimap"}))
            .unwrap();

        let (recorded, skipped, by_cb) = rec.web_input_stats();
        assert_eq!(recorded, 5);
        assert_eq!(skipped, 1);
        assert_eq!(by_cb.get("on_nearby_pins"), Some(&1));

        let items = rec.drain_pending_web_inputs();
        assert_eq!(items.len(), 5);
        let cbs: Vec<&str> = items.iter().map(|i| i.callback.as_str()).collect();
        assert_eq!(
            cbs,
            vec![
                "on_nearby_pins",
                "on_nav_command",
                "on_route_command",
                "on_plan_tsp_route",
                "on_set_nav_hud",
            ]
        );
        assert!(items[0].payload.get("cookie").is_none());
        assert!(items[1].payload.get("authorization").is_none());

        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }


    #[test]
    fn on_nav_command_unlock_clears_cycle_lock_and_restores_proximity_takeover() {
        let seq_id = CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_cycle_unlock_{}_{seq_id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let state = make_test_state(&tmp_root);
        let cb = AppServerCallbacks::new_offline_replay(Arc::clone(&state));
        assert_eq!(
            cb.on_nearby_pins(&json!({
                "map_id": 2,
                "pins": [
                    {"id": "pin_near", "lat": 0.0, "lng": 0.0, "name": "Near Chest"},
                    {"id": "pin_far", "lat": -60.0, "lng": 0.0, "name": "Far Chest"}
                ]
            }))
            .unwrap(),
            2
        );
        {
            let mut nav = state.nav_controller.lock().unwrap();
            let g0 = nav.compute_guidance(-5.0, 0.0, Some(0.0), 2, None, false, "TRACKING", "");
            assert_eq!(g0.target.as_ref().map(|p| p.id.as_str()), Some("pin_near"));
        }

        // Cycle via web nav_command `next`, then unlock via `unlock_target`.
        let next_res = cb.on_nav_command(&json!({"action": "next"})).unwrap();
        assert_eq!(next_res["target"]["id"], "pin_far");
        assert_eq!(
            state.nav_controller.lock().unwrap().user_locked_id(),
            Some("pin_far")
        );

        let unlock_res = cb.on_nav_command(&json!({"action": "unlock_target"})).unwrap();
        assert_eq!(unlock_res["ok"], json!(true));
        assert_eq!(unlock_res["cleared"], json!(true));
        {
            let mut nav = state.nav_controller.lock().unwrap();
            assert!(nav.user_locked_id().is_none());
            let g_after =
                nav.compute_guidance(0.0, 0.0, Some(0.0), 2, None, false, "TRACKING", "");
            assert_eq!(
                g_after.target.as_ref().map(|p| p.id.as_str()),
                Some("pin_near")
            );
        }

        // Second unlock when no lock is active reports cleared = false.
        let noop_res = cb
            .on_nav_command(&json!({"action": "clear_target_lock"}))
            .unwrap();
        assert_eq!(noop_res["ok"], json!(true));
        assert_eq!(noop_res["cleared"], json!(false));

        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }


    #[test]
    fn on_calibrate_provider_filters_waypoint_labels_and_handles_insufficient_anchors() {
        use crate::state::make_test_state_with_db;
        use gh_core::multimap::{MapMeta, MultimapDb, WaypointEntry};

        let seq_id = CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_calibrate_{}_{seq_id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let sx = 0.00015_f64;
        let sy = -0.00015_f64;
        let bx = 0.42_f64;
        let dy = 0.18_f64;

        let mut waypoints = Vec::new();
        let mut provider_anchors = Vec::new();
        // 12 valid calibration anchors across label_id in {2 (Statue), 3 (Teleport), 154 (Domain)}.
        let valid_labels = [2, 3, 154];
        for i in 0..12 {
            let cx = -4000.0 + (i as f64) * 700.0;
            let cy = -2500.0 + ((i % 4) as f64) * 1400.0;
            let lid = valid_labels[i % valid_labels.len()];
            waypoints.push(WaypointEntry {
                id: 1000 + i as i64,
                label_id: lid,
                x_pos: cx,
                y_pos: cy,
                area_id: 1,
                map_id: 2,
                ..Default::default()
            });
            provider_anchors.push(json!({
                "x": sx * cx + bx,
                "y": sy * cy + dy,
                "is_statue": lid == 2,
            }));
        }
        // Non-anchor distractors (label_id = 5, 17, 85) MUST be excluded by on_calibrate_provider.
        for (idx, lid) in [5, 17, 85].iter().enumerate() {
            waypoints.push(WaypointEntry {
                id: 9000 + idx as i64,
                label_id: *lid,
                x_pos: 50000.0 + (idx as f64) * 100.0,
                y_pos: -50000.0,
                area_id: 1,
                map_id: 2,
                ..Default::default()
            });
        }

        let mut db = MultimapDb::default();
        db.maps.insert(
            2,
            MapMeta {
                id: 2,
                name: "Teyvat".to_owned(),
                waypoints,
                ..Default::default()
            },
        );

        let state = make_test_state_with_db(&tmp_root, None, None, Some(Arc::new(db)));
        let cb = AppServerCallbacks::new_offline_replay(Arc::clone(&state));

        // 1. Valid anchors calibrate cleanly and count ONLY the 12 anchors with label_id in 2|3|154.
        let res = cb
            .on_calibrate_provider(&json!({
                "provider_id": "custom_cb",
                "map_id": 2,
                "expected_y_flip": true,
                "anchors": provider_anchors,
            }))
            .expect("valid calibration");
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["provider"], json!("custom_cb"));
        assert_eq!(res["map_id"], json!(2));
        assert_eq!(res["transform"]["total_canonical_anchors"], json!(12));
        assert_eq!(res["transform"]["matched_anchors"], json!(12));
        assert!(res["transform"]["rmse_canonical"].as_f64().unwrap() < 0.05);

        // 2. Insufficient provider anchors (< 3) on non-seed provider returns Err.
        let err_few = cb.on_calibrate_provider(&json!({
            "provider_id": "custom_cb",
            "map_id": 2,
            "anchors": [{"x": 0.1, "y": 0.2}, {"x": 0.3, "y": 0.4}],
        }));
        assert!(err_few.is_err(), "expected error on < 3 provider anchors");

        // 3. Missing map_id in maps_db yields 0 canonical anchors -> Err on non-seed provider.
        let err_missing_map = cb.on_calibrate_provider(&json!({
            "provider_id": "custom_cb",
            "map_id": 999,
            "anchors": provider_anchors,
        }));
        assert!(err_missing_map.is_err(), "expected error on missing map_id");

        // 4. Built-in seed provider (appsample map 2) falls back to seed when anchors are missing.
        let seed_fb = cb
            .on_calibrate_provider(&json!({
                "provider_id": "appsample",
                "map_id": 2,
                "anchors": [],
            }))
            .expect("appsample seed fallback");
        assert_eq!(seed_fb["ok"], json!(true));
        assert_eq!(seed_fb["transform"]["source"], json!("seed_appsample_v72"));

        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }


    #[tokio::test]
    async fn on_active_provider_change_clears_lock_and_broadcasts_only_when_locked() {
        let seq_id = CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_prov_switch_{}_{seq_id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let state = make_test_state(&tmp_root);
        let cb = AppServerCallbacks::new_offline_replay(Arc::clone(&state));
        let port = state.server.start().await.expect("start sync server");

        // 1. Unlocked state: switching provider emits NO spurious TARGET_LOCK_UPDATED broadcast.
        let seq0 = state.server.latest_seq();
        cb.on_active_provider_change("appsample");
        assert_eq!(
            state.server.latest_seq(),
            seq0,
            "unlocked provider change must not emit spurious broadcast"
        );

        // 2. Lock a target pin via on_nav_command, then switch provider -> clears lock and
        //    broadcasts TARGET_LOCK_UPDATED { locked_target: null }.
        let lock_res = cb
            .on_nav_command(&json!({
                "action": "lock_target",
                "pin": {
                    "id": "appsample:7101",
                    "name": "Exquisite Chest",
                    "lat": 10.0,
                    "lng": 20.0,
                    "map_id": 2
                }
            }))
            .expect("lock target");
        assert_eq!(lock_res["ok"], json!(true));
        assert!(
            state
                .nav_controller
                .lock()
                .unwrap()
                .locked_target_pin()
                .is_some()
        );

        let seq_before = state.server.latest_seq();
        cb.on_active_provider_change("kongying");
        assert!(
            state
                .nav_controller
                .lock()
                .unwrap()
                .locked_target_pin()
                .is_none(),
            "active provider switch must clear locked_target_pin"
        );
        assert!(
            state.server.latest_seq() > seq_before,
            "clearing active lock must broadcast TARGET_LOCK_UPDATED"
        );

        let (code, ev) = tokio::task::spawn_blocking(move || {
            http_request(port, "GET", &format!("/poll?since={seq_before}"), None)
        })
        .await
        .unwrap();
        assert_eq!(code, 200);
        assert_eq!(ev["type"], json!("TARGET_LOCK_UPDATED"));
        assert_eq!(ev["locked_target"], Value::Null);

        // 3. Subsequent switch while unlocked emits no spurious clear broadcast.
        let seq_after = state.server.latest_seq();
        cb.on_active_provider_change("hoyolab");
        assert_eq!(state.server.latest_seq(), seq_after);

        state.server.stop().await;
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }


    /// End-to-end over the real sync server: the user follows a locked HoYoLAB pin, closes the
    /// HoYoLAB tab and opens AppSample while the app keeps running. The old target and lock must
    /// go, the HUD must pick an AppSample pin, and its Guide card must come from AppSample's inline
    /// image (no HoYoLAB lookup for the namespaced id) and name AppSample as the source.
    #[tokio::test]
    async fn switching_web_map_tabs_moves_target_and_guide_to_the_new_provider() {
        use gh_net::pin_guide::{PinGuideConfig, PinGuideFetcher};
        use std::sync::Mutex as StdMutex;
        use std::time::{Duration, Instant};

        const AS_IMG: &str = "https://game-cdn.appsample.com/gim/item-imgs/15130.jpg";
        let seq_id = CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_tab_switch_guide_{}_{seq_id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        // Guide fetcher with mocked network: HoYoLAB point-info JSON and image bytes are recorded.
        let json_urls: Arc<StdMutex<Vec<String>>> = Arc::default();
        let byte_urls: Arc<StdMutex<Vec<String>>> = Arc::default();
        let png = {
            let mut buf = std::io::Cursor::new(Vec::new());
            image::RgbaImage::from_pixel(4, 4, image::Rgba([200, 120, 40, 255]))
                .write_to(&mut buf, image::ImageFormat::Png)
                .unwrap();
            buf.into_inner()
        };
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some({
                let urls = Arc::clone(&json_urls);
                Arc::new(move |url: &str| {
                    urls.lock().unwrap().push(url.to_owned());
                    Ok(json!({"retcode": 0, "data": {"info": {"content": "HoYoLAB tip", "img": ""}}}))
                })
            }),
            fetch_bytes: Some({
                let urls = Arc::clone(&byte_urls);
                Arc::new(move |url: &str| {
                    urls.lock().unwrap().push(url.to_owned());
                    Ok(png.clone())
                })
            }),
            ..Default::default()
        });

        let state = crate::state::make_test_state_with_guide_fetcher(&tmp_root, fetcher);
        let cb = Arc::new(AppServerCallbacks::new(Arc::clone(&state)));
        state
            .server
            .set_callbacks(Some(Arc::clone(&cb) as Arc<dyn ServerCallbacks>));
        let port = state.server.start().await.expect("start sync server");
        let post = |path: &'static str, body: Value| async move {
            tokio::task::spawn_blocking(move || {
                http_request(port, "POST", path, Some(&body.to_string()))
            })
            .await
            .unwrap()
        };
        // Same per-tick step the tracking loop runs: compute guidance, then refresh the Guide card.
        let tick_target = |state: &Arc<AppState>| {
            let g = state.nav_controller.lock().unwrap().compute_guidance(
                100.0, 200.5, Some(0.0), 2, None, false, "TRACKING", "",
            );
            state.ensure_guide(g.target.as_ref());
            g.target
        };
        // Hang guard only; returns as soon as the async guide worker has filled the cache.
        let wait_guide = |state: &Arc<AppState>, pin_id: &str| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(g) = state.guide_fetcher.get_cached(pin_id, None) {
                    return g;
                }
                assert!(Instant::now() < deadline, "guide for {pin_id} never arrived");
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        // 1. HoYoLAB tab is the owner; the user locks a HoYoLAB pin and opens its guide.
        let (code, _) = post(
            "/nearby_pins",
            json!({
                "tab_id": "hl_tab", "provider_id": "hoyolab", "tab_visible": true,
                "tab_focused": true, "user_initiated": true, "map_id": 2,
                "pins": [{"id": "107596", "name": "Chest", "lat": 100.0, "lng": 200.0, "map_id": 2}]
            }),
        )
        .await;
        assert_eq!(code, 200);
        cb.on_nav_command(&json!({
            "action": "lock_target",
            "pin": {"id": "107596", "name": "Chest", "lat": 100.0, "lng": 200.0, "map_id": 2}
        }))
        .expect("lock HoYoLAB pin");
        let t1 = tick_target(&state).expect("HoYoLAB target");
        assert_eq!(t1.id, "107596");
        assert_eq!(wait_guide(&state, "107596").description, "HoYoLAB tip");
        let hoyolab_calls = json_urls.lock().unwrap().len();
        assert!(hoyolab_calls > 0, "HoYoLAB pin guide comes from HoYoLAB");

        // 2. The user closes the HoYoLAB tab and opens AppSample, which reports its nearby pins.
        let (code, _) = post(
            "/tab_visibility",
            json!({"tab_id": "hl_tab", "visible": false, "closing": true, "provider_id": "hoyolab"}),
        )
        .await;
        assert_eq!(code, 200);
        let (code, _) = post(
            "/nearby_pins",
            json!({
                "tab_id": "as_tab", "provider_id": "appsample", "tab_visible": true,
                "tab_focused": true, "user_initiated": true, "map_id": 2,
                "pins": [
                    {"id": "appsample:15130", "name": "Book", "lat": 100.0, "lng": 200.3,
                     "map_id": 2, "image_url": AS_IMG, "description": ""},
                    {"id": "appsample:301", "name": "Anemoculus", "lat": 100.0, "lng": 202.0,
                     "map_id": 2, "image_url": "", "description": ""}
                ]
            }),
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(state.server.active_provider(), "appsample");
        {
            let nav = state.nav_controller.lock().unwrap();
            assert!(nav.locked_target_pin().is_none(), "old HoYoLAB lock must be cleared");
            assert!(nav.get_pin("107596").is_none(), "HoYoLAB pin must not survive the switch");
        }

        // 3. Next tick: the target and its Guide card come from AppSample.
        let t2 = tick_target(&state).expect("AppSample target");
        assert_eq!(t2.id, "appsample:15130");
        assert_eq!(t2.image_url, AS_IMG);
        let g2 = wait_guide(&state, "appsample:15130");
        assert!(g2.ok, "inline AppSample guide must load: {g2:?}");
        assert_eq!(g2.image_url, AS_IMG);
        assert_eq!(
            json_urls.lock().unwrap().len(),
            hoyolab_calls,
            "a namespaced AppSample pin must never trigger a HoYoLAB lookup: {:?}",
            json_urls.lock().unwrap()
        );
        assert!(byte_urls.lock().unwrap().iter().any(|u| u == AS_IMG));
        assert_eq!(gh_hud::nav_hud::guide_source_name(&t2.id), "AppSample");

        state.server.set_callbacks(None);
        state.server.stop().await;
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }


    /// End-to-end over the real sync server: an AppSample pin whose popup shows community
    /// comments gets the summary and the top-voted screenshot as its guide, a non-screenshot is
    /// skipped, and the "next guide suggestion" hotkey swaps the target's image and text.
    #[tokio::test]
    async fn appsample_community_guide_steps_with_next_suggestion_hotkey() {
        use gh_net::pin_guide::{PinGuideConfig, PinGuideFetcher};
        use std::sync::Mutex as StdMutex;
        use std::time::{Duration, Instant};

        const SHOT1: &str = "https://game-cdn.appsample.com/gim/comments/o17/107156/one.jpg";
        const SHOT2: &str = "https://game-cdn.appsample.com/gim/comments/o17/107156/two.jpg";
        let seq_id = CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_community_guide_{}_{seq_id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let png = |w: u32, h: u32| {
            let mut buf = std::io::Cursor::new(Vec::new());
            image::RgbaImage::from_pixel(w, h, image::Rgba([90, 120, 160, 255]))
                .write_to(&mut buf, image::ImageFormat::Png)
                .unwrap();
            buf.into_inner()
        };
        let (landscape, portrait) = (png(640, 360), png(360, 640));
        let json_urls: Arc<StdMutex<Vec<String>>> = Arc::default();
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            lang_getter: Arc::new(|| "vi".to_owned()),
            fetch_json: Some({
                let urls = Arc::clone(&json_urls);
                Arc::new(move |url: &str| {
                    urls.lock().unwrap().push(url.to_owned());
                    Ok(json!({"data": {
                        "summary": {"content": "Between the boxes below the ledge."},
                        "comments": [
                            {"content": "selfie time", "lang": "en", "vote": 99,
                             "image": "/gim/comments/o17/107156/selfie.jpg"},
                            {"content": "between the boxes", "lang": "en", "vote": 50,
                             "image": "/gim/comments/o17/107156/one.jpg"},
                            {"content": "under the snow", "lang": "en", "vote": 20,
                             "image": "/gim/comments/o17/107156/two.jpg"}
                        ]
                    }}))
                })
            }),
            fetch_bytes: Some(Arc::new(move |url: &str| {
                Ok(if url.ends_with("/selfie.jpg") { portrait.clone() } else { landscape.clone() })
            })),
            ..Default::default()
        });

        let state = crate::state::make_test_state_with_guide_fetcher(&tmp_root, fetcher);
        let cb = Arc::new(AppServerCallbacks::new(Arc::clone(&state)));
        state
            .server
            .set_callbacks(Some(Arc::clone(&cb) as Arc<dyn ServerCallbacks>));
        let port = state.server.start().await.expect("start sync server");
        let post = |path: &'static str, body: Value| async move {
            tokio::task::spawn_blocking(move || {
                http_request(port, "POST", path, Some(&body.to_string()))
            })
            .await
            .unwrap()
        };
        // Hang guard only: returns as soon as the condition holds.
        let wait_until = |what: &str, mut ok: Box<dyn FnMut() -> bool + '_>| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ok() {
                assert!(Instant::now() < deadline, "{what} never happened");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let target_pin = |state: &Arc<AppState>| {
            state.nav_controller.lock().unwrap().get_pin("appsample:107156").cloned().unwrap()
        };

        let (code, _) = post(
            "/nearby_pins",
            json!({
                "tab_id": "as_tab", "provider_id": "appsample", "tab_visible": true,
                "tab_focused": true, "user_initiated": true, "map_id": 2,
                "pins": [
                    {"id": "appsample:107156", "name": "Common Chest", "lat": 100.0, "lng": 200.3,
                     "map_id": 2, "image_url": "", "description": "",
                     "type_code": "o17", "community_guide": true},
                    {"id": "appsample:55", "name": "Plant", "lat": 100.0, "lng": 260.0,
                     "map_id": 2, "image_url": "", "description": "",
                     "type_code": "o90", "community_guide": false}
                ]
            }),
        )
        .await;
        assert_eq!(code, 200);
        assert!(state.guide_fetcher.has_community_source("appsample:107156"));
        assert!(!state.guide_fetcher.has_community_source("appsample:55"), "level-0 pins have no thread");

        // The tracking loop's per-tick step picks the pin and loads its guide.
        let g = state.nav_controller.lock().unwrap().compute_guidance(
            100.0, 200.5, Some(0.0), 2, None, false, "TRACKING", "",
        );
        assert_eq!(g.target.as_ref().map(|t| t.id.as_str()), Some("appsample:107156"));
        state.ensure_guide(g.target.as_ref());
        wait_until("first suggestion", Box::new(|| target_pin(&state).image_url == SHOT1));
        let pin = target_pin(&state);
        assert_eq!(
            pin.description,
            "Between the boxes below the ledge.\n\u{201C}between the boxes\u{201D}"
        );
        assert_eq!(state.guide_fetcher.community_position(&pin.id, None), Some((1, 2)));
        assert_eq!(json_urls.lock().unwrap().len(), 1);
        assert!(json_urls.lock().unwrap()[0].contains("collection=o17&docId=107156"));

        // Next suggestion hotkey: opens the guide card and swaps image and text.
        assert!(!state.nav_hud.is_guide_open());
        state.handle_nav_guide_next_hotkey();
        assert!(state.nav_hud.is_guide_open());
        wait_until("second suggestion", Box::new(|| target_pin(&state).image_url == SHOT2));
        assert!(target_pin(&state).description.ends_with("\u{201C}under the snow\u{201D}"));
        assert_eq!(state.guide_fetcher.community_position("appsample:107156", None), Some((2, 2)));

        // A /nearby_pins refresh keeps the suggestion the player picked.
        let (code, _) = post(
            "/nearby_pins",
            json!({
                "tab_id": "as_tab", "provider_id": "appsample", "tab_visible": true,
                "tab_focused": true, "user_initiated": false, "map_id": 2,
                "pins": [
                    {"id": "appsample:107156", "name": "Common Chest", "lat": 100.0, "lng": 200.3,
                     "map_id": 2, "image_url": "", "description": "",
                     "type_code": "o17", "community_guide": true}
                ]
            }),
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(target_pin(&state).image_url, SHOT2);

        // Past the last suggestion it wraps to the first; the thread is fetched only once.
        state.handle_nav_guide_next_hotkey();
        wait_until("wrap to first", Box::new(|| target_pin(&state).image_url == SHOT1));
        assert_eq!(json_urls.lock().unwrap().len(), 1);

        state.server.set_callbacks(None);
        state.server.stop().await;
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }


    #[tokio::test]
    async fn kongying_pin_strips_cjk_description_and_allows_oss_image_guide() {
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_ky_guide_{}_{}",
            std::process::id(),
            CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let state = make_test_state(&tmp_root);
        let cb = Arc::new(AppServerCallbacks::new_offline_replay(Arc::clone(&state)));
        state
            .server
            .set_callbacks(Some(cb.clone() as Arc<dyn ServerCallbacks>));
        state.server.start_in_background().unwrap();
        let port = state.server.port();

        let body = json!({
            "tab_id": "ky_tab",
            "provider_id": "kongying",
            "tab_visible": true,
            "tab_focused": true,
            "user_initiated": true,
            "map_id": 2,
            "pins": [
                {
                    "id": "kongying:1288",
                    "name": "Exquisite Chest",
                    "lat": 100.0,
                    "lng": 200.0,
                    "map_id": 2,
                    "description": "在此处击败【丘丘人】解锁【精致的宝箱】",
                    "image_url": "https://oss.yuanshen.site/kyjg/2024-12-14/sample.png"
                },
                {
                    "id": "kongying:1289",
                    "name": "Common Chest",
                    "lat": 105.0,
                    "lng": 205.0,
                    "map_id": 2,
                    "description": "Chest behind wooden crate",
                    "image_url": "https://yuanshen.site/comment_png/1679383366757.jpg"
                }
            ]
        })
        .to_string();
        let (code, _) = tokio::task::spawn_blocking(move || {
            http_request(port, "POST", "/nearby_pins", Some(&body))
        })
        .await
        .unwrap();
        assert_eq!(code, 200);

        let (p1288, p1289) = {
            let nav = state.nav_controller.lock().unwrap();
            (
                nav.get_pin("kongying:1288").cloned().unwrap(),
                nav.get_pin("kongying:1289").cloned().unwrap(),
            )
        };
        assert_eq!(p1288.description, "", "CJK-only description must be stripped in VI/EN HUD");
        assert_eq!(
            p1288.image_url,
            "https://oss.yuanshen.site/kyjg/2024-12-14/sample.png"
        );
        assert!(gh_net::pin_guide::is_allowed_provider_image_url(&p1288.image_url));
        assert_eq!(p1289.description, "Chest behind wooden crate");
        assert!(gh_net::pin_guide::is_allowed_provider_image_url(&p1289.image_url));

        state.server.set_callbacks(None);
        state.server.stop().await;
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }


    #[tokio::test]
    async fn active_target_status_and_broadcast_cover_auto_lock_route_and_dedup() {
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_active_target_{}_{}",
            std::process::id(),
            CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let state = make_test_state(&tmp_root);
        let cb = Arc::new(AppServerCallbacks::new_offline_replay(Arc::clone(&state)));
        state
            .server
            .set_callbacks(Some(cb.clone() as Arc<dyn ServerCallbacks>));
        let port = state.server.start().await.expect("start sync server");

        let poll_until_type = |start_seq: u64, expected_type: &'static str| async move {
            let mut cur = start_seq;
            for _ in 0..8 {
                let (code, ev) = tokio::task::spawn_blocking(move || {
                    http_request(port, "GET", &format!("/poll?since={cur}"), None)
                })
                .await
                .unwrap();
                assert_eq!(code, 200);
                if ev["type"] == expected_type {
                    return ev;
                }
                cur = ev["_seq"].as_u64().unwrap_or(cur + 1);
            }
            panic!("did not observe {expected_type} after seq {start_seq}");
        };

        // 1. Empty state -> active_target is null.
        assert_eq!(cb.get_status_overrides()["active_target"], Value::Null);

        // 2. Auto-selected pin from /nearby_pins -> mode = "auto", broadcasts NAV_TARGET_UPDATED.
        let seq0 = state.server.latest_seq();
        let nb_body = json!({
            "tab_id": "hl_tab",
            "provider_id": "hoyolab",
            "tab_visible": true,
            "tab_focused": true,
            "user_initiated": true,
            "map_id": 2,
            "lat": 100.0,
            "lng": 200.0,
            "pins": [
                {"id": "101", "name": "Near Chest", "lat": 102.0, "lng": 202.0, "map_id": 2},
                {"id": "102", "name": "Far Chest", "lat": 140.0, "lng": 240.0, "map_id": 2}
            ]
        })
        .to_string();
        let (code, _) = tokio::task::spawn_blocking(move || {
            http_request(port, "POST", "/nearby_pins", Some(&nb_body))
        })
        .await
        .unwrap();
        assert_eq!(code, 200);
        // Simulate tracking-loop compute_guidance tick selecting the nearest pin ("101").
        {
            let mut nav = state.nav_controller.lock().unwrap();
            let g = nav.compute_guidance(100.0, 200.0, None, 2, None, false, "TRACKING", "");
            assert_eq!(g.target.as_ref().map(|p| p.id.as_str()), Some("101"));
        }
        state.broadcast_active_target_state(false);
        let st_auto = cb.get_status_overrides();
        assert_eq!(st_auto["active_target"]["id"], json!("101"));
        assert_eq!(st_auto["active_target"]["mode"], json!("auto"));
        assert_eq!(st_auto["active_target"]["is_locked"], json!(false));
        assert_eq!(st_auto["active_target"]["is_route_stop"], json!(false));

        let ev_auto = poll_until_type(seq0, "NAV_TARGET_UPDATED").await;
        assert_eq!(ev_auto["target"]["id"], json!("101"));
        assert_eq!(ev_auto["target"]["mode"], json!("auto"));

        // Deduplication: calling broadcast_active_target_state(false) with no change emits nothing.
        let seq_dedup = state.server.latest_seq();
        state.broadcast_active_target_state(false);
        assert_eq!(state.server.latest_seq(), seq_dedup);

        // 3. Alt+E (handle_nav_next_hotkey) locks the shown pin 101, a second press moves the lock
        //    to 102; each broadcasts NAV_TARGET_UPDATED.
        state.handle_nav_next_hotkey();
        let ev_lock_shown = poll_until_type(seq_dedup, "NAV_TARGET_UPDATED").await;
        assert_eq!(ev_lock_shown["target"]["id"], json!("101"));
        assert_eq!(ev_lock_shown["target"]["mode"], json!("locked"));
        let seq_lock_shown = state.server.latest_seq();
        state.handle_nav_next_hotkey();
        let ev_next = poll_until_type(seq_lock_shown, "NAV_TARGET_UPDATED").await;
        assert_eq!(ev_next["target"]["id"], json!("102"));
        assert_eq!(ev_next["target"]["mode"], json!("locked"));

        // 4. Lock target -> mode = "locked", is_locked = true; unlock -> reverts to auto.
        let seq_before_lock = state.server.latest_seq();
        cb.on_nav_command(&json!({
            "action": "lock_target",
            "pin": {"id": "101", "name": "Near Chest", "lat": 102.0, "lng": 202.0, "map_id": 2}
        }))
        .unwrap();
        let st_lock = cb.get_status_overrides();
        assert_eq!(st_lock["active_target"]["id"], json!("101"));
        assert_eq!(st_lock["active_target"]["mode"], json!("locked"));
        assert_eq!(st_lock["active_target"]["is_locked"], json!(true));
        let ev_lock = poll_until_type(seq_before_lock, "NAV_TARGET_UPDATED").await;
        assert_eq!(ev_lock["target"]["mode"], json!("locked"));

        let seq_before_unlock = state.server.latest_seq();
        cb.on_nav_command(&json!({"action": "unlock_target"})).unwrap();
        let ev_unlock = poll_until_type(seq_before_unlock, "NAV_TARGET_UPDATED").await;
        assert_eq!(ev_unlock["target"]["mode"], json!("auto"));

        // 5. Mark & undo update active target cleanly.
        let seq_before_mark = state.server.latest_seq();
        state.handle_nav_mark_hotkey();
        let ev_mark = poll_until_type(seq_before_mark, "NAV_TARGET_UPDATED").await;
        assert_ne!(ev_mark["target"]["id"], ev_unlock["target"]["id"]);

        let seq_before_undo = state.server.latest_seq();
        state.handle_nav_undo_hotkey();
        let ev_undo = poll_until_type(seq_before_undo, "NAV_TARGET_UPDATED").await;
        assert_eq!(ev_undo["target"]["id"], ev_unlock["target"]["id"]);

        // 6. Active route -> mode = "route", is_route_stop = true, accent = section color; clear -> reverts.
        let seq_before_route = state.server.latest_seq();
        state
            .handle_route_command(&json!({
                "action": "load",
                "silent": true,
                "document": {
                    "format": "genshin-helper-route",
                    "version": 1,
                    "title": "Reticle Route",
                    "map_id": 2,
                    "source": {"provider": "hoyolab", "path_id": "rt1"},
                    "sections": [{
                        "index": 0,
                        "name": "S1",
                        "color": "#fde047",
                        "stops": [{
                            "id": "555",
                            "kind": "collectible",
                            "lat": 300.0,
                            "lng": 400.0,
                            "name": "Route Chest"
                        }]
                    }]
                }
            }))
            .unwrap();
        let st_route = cb.get_status_overrides();
        assert_eq!(st_route["active_target"]["id"], json!("555"));
        assert_eq!(st_route["active_target"]["mode"], json!("route"));
        assert_eq!(st_route["active_target"]["is_route_stop"], json!(true));
        assert_eq!(st_route["active_target"]["accent"], json!("#fde047"));
        let ev_route = poll_until_type(seq_before_route, "NAV_TARGET_UPDATED").await;
        assert_eq!(ev_route["target"]["id"], json!("555"));
        assert_eq!(ev_route["target"]["mode"], json!("route"));
        assert_eq!(ev_route["target"]["accent"], json!("#fde047"));

        let seq_before_clear = state.server.latest_seq();
        state.handle_route_command(&json!({"action": "clear"})).unwrap();
        let ev_clear = poll_until_type(seq_before_clear, "NAV_TARGET_UPDATED").await;
        assert_ne!(ev_clear["target"]["id"], json!("555"));

        // 7. Switching active provider clears target and emits NAV_TARGET_UPDATED { target: null }.
        let seq_before_switch = state.server.latest_seq();
        cb.on_active_provider_change("appsample");
        let ev_sw = poll_until_type(seq_before_switch, "NAV_TARGET_UPDATED").await;
        assert_eq!(ev_sw["target"], Value::Null);
        assert_eq!(cb.get_status_overrides()["active_target"], Value::Null);

        state.server.set_callbacks(None);
        state.server.stop().await;
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn on_nav_command_set_manual_location_and_unlock() {
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_manual_loc_{}_{}",
            std::process::id(),
            CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let state = make_test_state(&tmp_root);
        let tile_cache = gh_cv::tile_cache::LruTerrainTileCache::from_config(
            gh_cv::tile_cache::TileCacheConfig {
                max_tiles: 8,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp_root.join("tiles")),
                terrain_data: Default::default(),
                tile_provider: None,
                async_fetch: false,
            },
        )
        .unwrap();
        let tracker = gh_cv::minimap_tracker::HybridMinimapTracker::new(
            tile_cache,
            gh_cv::minimap_tracker::MinimapTrackerConfig::production_defaults(),
        )
        .unwrap();
        *state.tracker.lock().unwrap() = Some((tracker, 0.0));

        let cb = Arc::new(AppServerCallbacks::new_offline_replay(Arc::clone(&state)));
        state
            .server
            .set_callbacks(Some(cb.clone() as Arc<dyn ServerCallbacks>));
        let port = state.server.start().await.expect("start sync server");

        let poll_until_type = |start_seq: u64, expected_type: &'static str| async move {
            let mut cur = start_seq;
            for _ in 0..8 {
                let (code, ev) = tokio::task::spawn_blocking(move || {
                    http_request(port, "GET", &format!("/poll?since={cur}"), None)
                })
                .await
                .unwrap();
                assert_eq!(code, 200);
                if ev["type"] == expected_type {
                    return ev;
                }
                cur = ev["_seq"].as_u64().unwrap_or(cur + 1);
            }
            panic!("did not observe {expected_type} after seq {start_seq}");
        };

        // Missing or non-finite coords must return InvalidArgument.
        assert!(
            cb.on_nav_command(&json!({"action": "set_manual_location", "lat": 100.0}))
                .is_err()
        );
        assert!(
            cb.on_nav_command(&json!({"action": "set_manual_location", "lat": "bad", "lng": 10.0}))
                .is_err()
        );

        let seq_before = state.server.latest_seq();
        let res = cb
            .on_nav_command(&json!({
                "action": "set_manual_location",
                "map_id": 2,
                "lat": 5173.6,
                "lng": -9441.3,
                "is_underground": true,
                "floor_id": 184,
                "floor_name": "L1",
                "lock_floor": true,
                "tab_id": "tab_m",
                "provider_id": "hoyolab"
            }))
            .unwrap();
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["manual_floor_locked"], json!(true));
        assert_eq!(res["floor_id"], json!(184));
        assert_eq!(res["floor_name"], json!("L1"));
        assert!(state.tracker.lock().unwrap().as_ref().unwrap().0.manual_floor_locked());

        let sync_ev = poll_until_type(seq_before, "SYNC_POSITION_ONLY").await;
        assert_eq!(sync_ev["source"], json!("manual"));
        assert_eq!(sync_ev["manual_floor_locked"], json!(true));
        assert_eq!(sync_ev["floor_id"], json!(184));

        let seq_unlock = state.server.latest_seq();
        let res_u = cb
            .on_nav_command(&json!({ "action": "unlock_manual_floor" }))
            .unwrap();
        assert_eq!(res_u["ok"], json!(true));
        assert_eq!(res_u["cleared"], json!(true));
        assert!(!state.tracker.lock().unwrap().as_ref().unwrap().0.manual_floor_locked());

        let unlock_ev = poll_until_type(seq_unlock, "MANUAL_FLOOR_LOCK_UPDATED").await;
        assert_eq!(unlock_ev["locked"], json!(false));

        state.server.set_callbacks(None);
        state.server.stop().await;
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn nav_mark_local_only_preserves_route_stop_without_rollback() {
        let seq = CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_route_local_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let state = make_test_state(&tmp_root);
        let cb = AppServerCallbacks::new(Arc::clone(&state));
        state
            .nav_hud
            .update(Default::default(), None, None, None, None, None, None, 0.0, None, None);

        let route_payload = json!({
            "format": "genshin-helper-route",
            "version": 1,
            "title": "Test Route",
            "map_id": 2,
            "sections": [{
                "index": 0,
                "name": "S1",
                "stops": [
                    { "id": "72253", "name": "Quả Quenepa", "kind": "collectible", "lat": 4532.75, "lng": -9293.625, "label_id": 17 },
                    { "id": "route_custom_99", "name": "Custom Spot", "kind": "collectible", "lat": 4540.0, "lng": -9280.0, "label_id": 17 }
                ],
                "edges": [[0, 1]]
            }]
        });
        let doc = gh_core::route_doc::parse_route_auto(&route_payload, None).unwrap();
        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.load_route_document(doc, Some(0), &[]);
            nav.mark_collected(Some("72253"));
            assert!(nav.collected_ids.contains("72253"));
        }

        // local_only with not_logged_in keeps collected_ids and flashes Info route_local_login.
        let handled = cb
            .on_action_feedback(&json!({
                "event_type": "NAV_MARK",
                "action": "mark",
                "status": "local_only",
                "reason": "not_logged_in",
                "pin_id": "72253",
                "title": "Quả Quenepa",
                "detail": ""
            }))
            .unwrap();
        assert_eq!(handled, json!(true));
        assert!(
            state
                .nav_controller
                .lock()
                .unwrap()
                .collected_ids
                .contains("72253"),
            "route stop must NOT be rolled back on local_only"
        );
        let want_login = t("hud.flash.route_local_login", &[("name", "Quả Quenepa")]);
        let dl1 = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < dl1 {
            if state.nav_hud.last_render_meta().subtitle == want_login {
                break;
            }
            let rem = dl1.saturating_duration_since(std::time::Instant::now());
            state.nav_hud.wait_for_render_meta(rem, |m| m.subtitle == want_login);
        }
        assert_eq!(state.nav_hud.last_render_meta().subtitle, want_login);
        assert_eq!(state.nav_hud.last_render_meta().palette, gh_hud::nav_hud::HudPalette::Info);

        // local_only with custom_pin flashes Info route_local_only.
        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.mark_collected(Some("route_custom_99"));
        }
        let handled_custom = cb
            .on_action_feedback(&json!({
                "event_type": "NAV_MARK",
                "action": "mark",
                "status": "local_only",
                "reason": "custom_pin",
                "pin_id": "route_custom_99",
                "title": "Custom Spot",
                "detail": ""
            }))
            .unwrap();
        assert_eq!(handled_custom, json!(true));
        assert!(state.nav_controller.lock().unwrap().collected_ids.contains("route_custom_99"));
        let want_custom = t("hud.flash.route_local_only", &[("name", "Custom Spot")]);
        let dl2 = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < dl2 {
            if state.nav_hud.last_render_meta().subtitle == want_custom {
                break;
            }
            let rem = dl2.saturating_duration_since(std::time::Instant::now());
            state.nav_hud.wait_for_render_meta(rem, |m| m.subtitle == want_custom);
        }
        assert_eq!(state.nav_hud.last_render_meta().subtitle, want_custom);
        assert_eq!(state.nav_hud.last_render_meta().palette, gh_hud::nav_hud::HudPalette::Info);

        // local_only on unmark skips quietly (returns false) and leaves warning/info unchanged.
        let handled_unmark = cb
            .on_action_feedback(&json!({
                "event_type": "NAV_MARK",
                "action": "unmark",
                "status": "local_only",
                "reason": "not_logged_in",
                "pin_id": "72253",
                "title": "Quả Quenepa",
                "detail": ""
            }))
            .unwrap();
        assert_eq!(handled_unmark, json!(false));
        assert_eq!(state.nav_hud.last_render_meta().subtitle, want_custom);

        // local_only mark prevents subsequent /nearby_pins from auto-unmarking pin "72253".
        cb.on_nearby_pins(&json!({
            "map_id": 2,
            "filter_changed": false,
            "lat": 100.0,
            "lng": 200.0,
            "coverage_radius": 500.0,
            "pins": [{
                "id": "72253",
                "title": "Quả Quenepa",
                "lat": 100.0,
                "lng": 200.0,
                "map_id": 2
            }]
        }))
        .unwrap();
        assert!(
            state
                .nav_controller
                .lock()
                .unwrap()
                .collected_ids
                .contains("72253"),
            "local_only mark must survive unmarked /nearby_pins reconciliation"
        );

        // Confirming an online mark via coverage drop and then receiving the unmarked pin in /nearby_pins restores it.
        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.set_pins(
                vec![gh_core::nav_controller::NavPin {
                    id: "90001".to_owned(),
                    name: "Chest".to_owned(),
                    lat: 105.0,
                    lng: 205.0,
                    map_id: 2,
                    ..Default::default()
                }],
                false,
                Some((100.0, 200.0, 500.0)),
            );
            nav.mark_collected(Some("90001"));
            assert!(nav.collected_ids.contains("90001"));
        }
        cb.on_nearby_pins(&json!({
            "map_id": 2,
            "filter_changed": false,
            "lat": 100.0,
            "lng": 200.0,
            "coverage_radius": 500.0,
            "pins": []
        }))
        .unwrap();
        assert!(
            state
                .nav_controller
                .lock()
                .unwrap()
                .collected_ids
                .contains("90001"),
            "missing inside coverage confirms web mark without unmarking"
        );
        cb.on_nearby_pins(&json!({
            "map_id": 2,
            "filter_changed": false,
            "lat": 100.0,
            "lng": 200.0,
            "coverage_radius": 500.0,
            "pins": [{
                "id": "90001",
                "title": "Chest",
                "lat": 105.0,
                "lng": 205.0,
                "map_id": 2
            }]
        }))
        .unwrap();
        assert!(
            !state
                .nav_controller
                .lock()
                .unwrap()
                .collected_ids
                .contains("90001"),
            "manually unmarked pin returned in /nearby_pins must be restored"
        );

        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn on_launch_borderless_ignores_request_exe_path_and_omits_paths() {
        let seq_id = CB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_launch_{}_{seq_id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let state = make_test_state(&tmp_root);
        let cb = AppServerCallbacks::new(Arc::clone(&state));

        let mut seen_exe_arg: Option<Option<String>> = None;
        let res = cb
            .on_launch_borderless_with(
                &json!({
                    "exe_path": r"C:\Windows\System32\notepad.exe",
                    "force": true,
                    "dry_run": false,
                    "width": 1920,
                    "height": 1080,
                }),
                |w, h, exe, dry| {
                    seen_exe_arg = Some(exe.map(ToOwned::to_owned));
                    assert_eq!(w, Some(1920));
                    assert_eq!(h, Some(1080));
                    assert!(!dry);
                    gh_platform::game_settings::BorderlessLaunchResult {
                        ok: true,
                        dry_run: false,
                        exe_path: Some(r"D:\Secret\GenshinImpact.exe".to_owned()),
                        cmd: vec![r"D:\Secret\GenshinImpact.exe".to_owned()],
                        pid: Some(4242),
                        error: None,
                    }
                },
            )
            .unwrap();

        assert_eq!(seen_exe_arg, Some(None));
        assert_eq!(res["ok"], true);
        assert_eq!(res["launched"], true);
        assert!(res.get("exe_path").is_none());
        assert!(res.get("cmd").is_none());

        let dry = cb
            .on_launch_borderless(&json!({
                "exe_path": r"C:\Windows\System32\notepad.exe",
                "dry_run": true,
                "width": 1920,
                "height": 1080,
            }))
            .unwrap();
        assert!(dry.get("exe_path").is_none());
        assert!(dry.get("cmd").is_none());

        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn nearby_pins_coverage_hides_stale_marked_radar_pins_and_survives_stale_lan_pins() {
        let tmp_root = std::env::temp_dir().join(format!(
            "gh_app_cb_radar_marked_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let state = make_test_state(&tmp_root);
        state.radar_active.store(true, Ordering::Release);
        let cb = AppServerCallbacks::new(Arc::clone(&state));

        // 1. /lan_pins delivers 3 pins with marked=0 (two inside coverage, one far outside).
        let stale_lan_payload = json!({
            "map_id": 2,
            "pins": [
                ["72829", 5157.875, -9818.625, 17, null, 0, 0, 0, 0, 0, -1],
                ["72828", 5180.0, -9790.0, 17, null, 0, 0, 0, 0, 0, -1],
                ["99001", 4500.0, -9783.3, 17, null, 0, 0, 0, 0, 0, -1]
            ]
        });
        cb.on_lan_pins(&stale_lan_payload);

        // 2. /nearby_pins reports only "72828" is uncollected inside radius 260 around (5226.8, -9783.3).
        //    "72829" (~77 units away) is absent => already marked on HoYoLAB.
        cb.on_nearby_pins(&json!({
            "map_id": 2,
            "lat": 5226.8,
            "lng": -9783.3,
            "coverage_radius": 260.0,
            "filter_changed": false,
            "pins": [
                {
                    "id": "72828",
                    "name": "Common Chest",
                    "lat": 5180.0,
                    "lng": -9790.0,
                    "map_id": 2,
                    "label_id": 17
                }
            ]
        }))
        .unwrap();

        let is_marked = |id: &str| {
            let guard = state.radar_pins.lock().unwrap();
            let (_, pins) = guard.as_ref().expect("radar_pins cached");
            pins.iter().find(|p| p.id == id).expect("pin present").marked
        };
        assert!(
            is_marked("72829"),
            "pin absent from authoritative /nearby_pins coverage must be marked hidden on Radar"
        );
        assert!(
            !is_marked("72828"),
            "pin present in /nearby_pins must remain visible on Radar"
        );
        assert!(
            !is_marked("99001"),
            "pin outside /nearby_pins coverage must remain untouched on Radar"
        );

        // 3. A stale /lan_pins arriving right after with marked=0 must not resurrect "72829".
        cb.on_lan_pins(&stale_lan_payload);
        assert!(
            is_marked("72829"),
            "stale /lan_pins must not resurrect a pin already excluded by fresh /nearby_pins coverage"
        );
        assert!(!is_marked("72828"));
        assert!(!is_marked("99001"));

        // 4. When "72829" is unmarked on web and returns in /nearby_pins, Radar restores it immediately.
        cb.on_nearby_pins(&json!({
            "map_id": 2,
            "lat": 5226.8,
            "lng": -9783.3,
            "coverage_radius": 260.0,
            "filter_changed": false,
            "pins": [
                {
                    "id": "72829",
                    "name": "Common Chest",
                    "lat": 5157.875,
                    "lng": -9818.625,
                    "map_id": 2,
                    "label_id": 17
                },
                {
                    "id": "72828",
                    "name": "Common Chest",
                    "lat": 5180.0,
                    "lng": -9790.0,
                    "map_id": 2,
                    "label_id": 17
                }
            ]
        }))
        .unwrap();
        assert!(
            !is_marked("72829"),
            "unmarked pin returning in /nearby_pins must immediately reappear on Radar"
        );

        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[allow(dead_code)]
    fn _ensure_diag_import(_: &DiagnosticManager) {}
}
