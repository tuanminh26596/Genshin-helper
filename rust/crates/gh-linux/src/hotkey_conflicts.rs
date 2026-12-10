//! Hotkey conflict detection (stub for Linux — no NVIDIA Overlay or similar remapping).
//!
//! Implements `gh_core::traits::ConflictAdvisor` with no-op stubs since Linux
//! doesn't have the same hotkey conflict ecosystem as Windows.

use gh_core::traits::ConflictAdvisor;
use gh_core::CoreResult;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Modifier virtual key codes for Linux (evdev).
pub const MODIFIER_VKS: &[&str] = &["alt", "ctrl", "shift", "super", "meta"];

/// Returns the mouse alias for a mouse button name, or `None`.
pub fn lookup_mouse_alias(name: &str) -> Option<&'static str> {
    match name {
        "mouse4" | "xbutton1" | "back" => Some("mouse4"),
        "mouse5" | "xbutton2" | "forward" => Some("mouse5"),
        "middle" | "mbtn" | "middlebutton" => Some("middle"),
        _ => None,
    }
}

/// Maps a hotkey string to a (modifiers, main_key) pair for display.
pub fn hotkey_to_key_combo(hotkey: &str) -> Option<(Vec<&'static str>, String)> {
    let parsed = crate::hotkey::parse_hotkey(hotkey);
    if parsed.main_key.is_empty() {
        return None;
    }
    Some((parsed.modifiers.iter().copied().collect(), parsed.main_key))
}

/// Linux hotkey conflict advisor — always reports no conflicts.
#[derive(Debug, Default)]
pub struct LinuxConflictAdvisor;

/// Alias for cross-platform `gh_platform::hotkey_conflicts::HotkeyConflictAdvisor` parity.
pub type HotkeyConflictAdvisor = LinuxConflictAdvisor;

impl LinuxConflictAdvisor {
    pub fn new() -> Self {
        Self
    }

    /// Analyze controller bindings against duplicates and Genshin Impact's 16 native PC controller
    /// buttons (read-only polling cannot suppress them).
    pub fn analyze_gamepad_bindings(
        bindings: &BTreeMap<String, String>,
        lang: &str,
        glyph_style: gh_core::gamepad::GamepadGlyphStyle,
    ) -> Value {
        use gh_core::gamepad::{
            GAMEPAD_ACTION_NAMES, GamepadButton, format_gamepad_combo_display,
            normalize_gamepad_combo, parse_gamepad_combo,
        };
        let is_vi = lang.to_ascii_lowercase().starts_with("vi");

        let mut by_combo: HashMap<String, Vec<String>> = HashMap::new();
        let mut used_combos: HashSet<String> = HashSet::new();
        for action in GAMEPAD_ACTION_NAMES {
            if let Some(raw) = bindings.get(action)
                && !raw.trim().is_empty()
            {
                let canon = normalize_gamepad_combo(raw);
                if !canon.is_empty() {
                    used_combos.insert(canon.clone());
                    by_combo.entry(canon).or_default().push(action.to_string());
                }
            }
        }

        let mut actions_out = serde_json::Map::new();
        for action in GAMEPAD_ACTION_NAMES {
            let raw = bindings
                .get(action)
                .map(String::as_str)
                .unwrap_or("")
                .trim();
            if raw.is_empty() {
                actions_out.insert(
                    action.to_string(),
                    json!({
                        "combo": "",
                        "display": "",
                        "ok": true,
                        "conflicts": [],
                        "suggestions": [],
                    }),
                );
                continue;
            }

            let Some(parsed) = parse_gamepad_combo(raw) else {
                actions_out.insert(
                    action.to_string(),
                    json!({
                        "combo": raw,
                        "display": raw,
                        "ok": false,
                        "conflicts": [{
                            "severity": "error",
                            "source": "invalid_binding",
                            "detail": if is_vi {
                                format!("Tổ hợp tay cầm không hợp lệ: {raw}")
                            } else {
                                format!("Invalid gamepad combo: {raw}")
                            },
                        }],
                        "suggestions": [],
                    }),
                );
                continue;
            };

            let canon = parsed.normalized.clone();
            let display = format_gamepad_combo_display(&canon, glyph_style);
            let mut conflicts = Vec::new();

            if let Some(peers) = by_combo.get(&canon) {
                let others: Vec<String> = peers
                    .iter()
                    .filter(|p| p.as_str() != action)
                    .cloned()
                    .collect();
                if !others.is_empty() {
                    let detail = if is_vi {
                        format!("Trùng tổ hợp với hành động: {}", others.join(", "))
                    } else {
                        format!("Duplicate combo shared with: {}", others.join(", "))
                    };
                    conflicts.push(json!({
                        "severity": "error",
                        "source": "duplicate_action",
                        "peers": others,
                        "detail": detail,
                    }));
                }
            }

            let btn_count = parsed.modifiers.len() + 1;
            let has_safe_anchor = btn_count >= 2
                && (parsed.modifiers.contains(&GamepadButton::R3)
                    || parsed.modifiers.contains(&GamepadButton::L3)
                    || parsed.modifiers.contains(&GamepadButton::Touchpad)
                    || parsed.trigger == GamepadButton::Touchpad);

            if btn_count == 1 {
                let single = parsed.trigger.canonical_token();
                if let Some((en_use, vi_use)) = gamepad_btn_in_game_info(single) {
                    let detail = if is_vi {
                        format!(
                            "Tay cầm dùng read-only polling nên nút '{display}' vẫn kích hoạt trong game ({vi_use}). Khuyên dùng tổ hợp R3+ hoặc L3+."
                        )
                    } else {
                        format!(
                            "Controller polling is read-only so '{display}' still triggers in Genshin ({en_use}). Prefer an R3+ or L3+ chord."
                        )
                    };
                    conflicts.push(json!({
                        "severity": "warning",
                        "source": "genshin_controller",
                        "in_game_action": if is_vi { vi_use } else { en_use },
                        "detail": detail,
                    }));
                }
            } else if canon == "r3+lb" {
                let detail = if is_vi {
                    format!(
                        "Tổ hợp '{display}' trùng thao tác giữ LB (Vòng phím tắt) + nhấn R3/RS (Quay lại) trong Genshin. Khuyên đổi sang L3 + RB."
                    )
                } else {
                    format!(
                        "Chord '{display}' conflicts with Genshin's Shortcut Wheel (hold LB + press R3/RS Return). Prefer L3 + RB."
                    )
                };
                conflicts.push(json!({
                    "severity": "warning",
                    "source": "genshin_controller_chord",
                    "detail": detail,
                }));
            } else if !has_safe_anchor {
                let detail = if is_vi {
                    "Tổ hợp không có R3/L3 làm modifier có thể vừa kích hoạt hành động trong game."
                } else {
                    "Chord without an R3/L3 modifier may also trigger in-game actions while pressed."
                };
                conflicts.push(json!({
                    "severity": "info",
                    "source": "genshin_controller_chord",
                    "detail": detail,
                }));
            }

            let ok = conflicts.iter().all(|c| {
                let sev = c.get("severity").and_then(|v| v.as_str()).unwrap_or("info");
                sev == "info"
            });

            let suggestions: Vec<Value> = if !ok {
                SAFE_GAMEPAD_SUGGESTION_POOL
                    .iter()
                    .filter(|cand| !used_combos.contains(**cand))
                    .take(3)
                    .map(|cand| {
                        json!({
                            "combo": *cand,
                            "display": format_gamepad_combo_display(cand, glyph_style),
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            };

            actions_out.insert(
                action.to_string(),
                json!({
                    "combo": canon,
                    "display": display,
                    "ok": ok,
                    "conflicts": conflicts,
                    "suggestions": suggestions,
                }),
            );
        }

        json!({
            "ok": true,
            "actions": actions_out,
        })
    }
}

pub const GENSHIN_CONTROLLER_BUTTONS: &[(&str, &str, &str)] = &[
    ("a", "Jump / Confirm", "Nhảy / Xác nhận"),
    ("b", "Attack / Cancel", "Tấn công / Hủy"),
    ("x", "Interact / Gather", "Tương tác / Nhặt đồ"),
    ("y", "Elemental Burst", "Kỹ năng Nộ (Q)"),
    ("dpad_up", "Party Slot 1", "Đổi nhân vật 1"),
    ("dpad_right", "Party Slot 2", "Đổi nhân vật 2"),
    ("dpad_down", "Party Slot 3", "Đổi nhân vật 3"),
    ("dpad_left", "Party Slot 4", "Đổi nhân vật 4"),
    ("lb", "Shortcut Wheel", "Vòng phím tắt (Tab)"),
    ("rb", "Sprint / Dash", "Chạy nhanh / Lướt"),
    ("lt", "Elemental Sight / Aim", "Góc nhìn Nguyên Tố / Ngắm"),
    ("rt", "Elemental Skill", "Kỹ năng Nguyên Tố (E)"),
    ("view", "Open Map", "Mở Bản đồ (M)"),
    ("menu", "Paimon Menu", "Menu Paimon (Esc)"),
    ("l3", "Navigate Quest", "Dẫn đường nhiệm vụ"),
    ("r3", "Reset Camera", "Đặt lại góc quay"),
];

pub const SAFE_GAMEPAD_SUGGESTION_POOL: &[&str] = &[
    "r3+dpad_up",
    "r3+dpad_down",
    "r3+dpad_right",
    "r3+dpad_left",
    "r3+x",
    "r3+b",
    "r3+a",
    "r3+y",
    "r3+rb",
    "l3+rb",
    "l3+dpad_up",
    "l3+dpad_down",
    "l3+dpad_left",
    "l3+dpad_right",
    "l3+view",
    "l3+menu",
];

fn gamepad_btn_in_game_info(canonical: &str) -> Option<(&'static str, &'static str)> {
    GENSHIN_CONTROLLER_BUTTONS
        .iter()
        .find(|(k, _, _)| *k == canonical)
        .map(|(_, en, vi)| (*en, *vi))
}

impl ConflictAdvisor for LinuxConflictAdvisor {
    fn check_conflicts(&self, _request: &Value) -> CoreResult<Value> {
        Ok(serde_json::json!({ "conflicts": [], "ok": true }))
    }

    fn remap_external(&self, _request: &Value) -> CoreResult<Value> {
        // No external remapping on Linux
        Ok(serde_json::json!({ "ok": true, "skipped": true }))
    }

    fn restore_external(&self, _request: &Value) -> CoreResult<Value> {
        Ok(serde_json::json!({ "ok": true, "skipped": true }))
    }
}
