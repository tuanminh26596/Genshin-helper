//! Read-only `evdev` controller manager for Linux (mirrors `gh-win32::gamepad` API).
//!
//! Strictly read-only — zero synthetic input (`uinput` / `SendInput` / `XTest`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use evdev::{InputEventKind, Key};
use gh_core::gamepad::{
    GamepadButton, GamepadConfig, GamepadGlyphStyle, ParsedGamepadCombo,
    format_gamepad_combo_display, parse_gamepad_combo,
};
use serde::{Deserialize, Serialize};

pub type GamepadActionCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type GamepadControllerConnectedCallback = Arc<dyn Fn() + Send + Sync>;
pub type GamepadForegroundCheck = Arc<dyn Fn() -> bool + Send + Sync>;

const RECORD_TIMEOUT_MS: u64 = 15_000;
const ACTION_RETRIGGER_GUARD_MS: u64 = 120;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectedControllerInfo {
    pub backend: String,
    pub vid_pid: String,
    pub slot: Option<u8>,
    pub protocol: String,
    pub glyph_family: String,
    pub last_event_age_ms: u64,
    pub deadzone: f32,
    pub poll_hz: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamepadRecordStatus {
    pub state: String,
    pub action: Option<String>,
    pub combo: Option<String>,
    pub display: Option<String>,
    pub live_combo: Option<String>,
    pub live_display: Option<String>,
    pub detected_glyph_style: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GamepadTelemetrySnapshot {
    pub enabled: bool,
    pub hud_safe_area: bool,
    pub glyph_style: String,
    pub detected_glyph_style: String,
    pub trigger_threshold: f32,
    pub stick_deadzone: f32,
    pub poll_hz: u32,
    pub foreground_active: bool,
    pub connected_controllers: Vec<ConnectedControllerInfo>,
}

#[derive(Debug, Clone)]
struct CompiledBinding {
    action: String,
    combo: ParsedGamepadCombo,
    latched: bool,
    last_fired_ms: Option<u64>,
}

struct CoreState {
    config: GamepadConfig,
    bindings: Vec<CompiledBinding>,
    recording_action: Option<String>,
    recording_started_ms: u64,
    recording_cancelled: bool,
    recorded_combo: Option<String>,
    recorded_display: Option<String>,
    live_mask: u32,
    poll_hz: u32,
    foreground_active: bool,
    connected: Vec<ConnectedControllerInfo>,
}

impl CoreState {
    fn new(config: GamepadConfig) -> Self {
        let bindings = compile_bindings(&config);
        Self {
            config,
            bindings,
            recording_action: None,
            recording_started_ms: 0,
            recording_cancelled: false,
            recorded_combo: None,
            recorded_display: None,
            live_mask: 0,
            poll_hz: 0,
            foreground_active: false,
            connected: Vec::new(),
        }
    }

    fn resolved_glyph_style(&self) -> GamepadGlyphStyle {
        match GamepadGlyphStyle::from_str_lossy(&self.config.glyph_style) {
            GamepadGlyphStyle::Auto => GamepadGlyphStyle::Xbox,
            other => other,
        }
    }
}

fn compile_bindings(cfg: &GamepadConfig) -> Vec<CompiledBinding> {
    let mut out = Vec::new();
    for (action, raw) in &cfg.bindings {
        if let Some(combo) = parse_gamepad_combo(raw) {
            out.push(CompiledBinding {
                action: action.clone(),
                combo,
                latched: false,
                last_fired_ms: None,
            });
        }
    }
    // Most specific combos (more buttons) first.
    out.sort_by_key(|b| std::cmp::Reverse(b.combo.full_mask.count_ones()));
    out
}

/// Thread-safe Linux `evdev` controller hotkey manager.
pub struct GamepadManager {
    core: Arc<Mutex<CoreState>>,
    on_action: GamepadActionCallback,
    on_controller_connected: Mutex<Option<GamepadControllerConnectedCallback>>,
    foreground_check: Mutex<Option<GamepadForegroundCheck>>,
    running: Arc<AtomicBool>,
    epoch: Arc<Instant>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl GamepadManager {
    pub fn new(config: GamepadConfig, on_action: GamepadActionCallback) -> Arc<Self> {
        Arc::new(Self {
            core: Arc::new(Mutex::new(CoreState::new(config))),
            on_action,
            on_controller_connected: Mutex::new(None),
            foreground_check: Mutex::new(None),
            running: Arc::new(AtomicBool::new(false)),
            epoch: Arc::new(Instant::now()),
            worker: Mutex::new(None),
        })
    }

    pub fn set_on_controller_connected(&self, cb: GamepadControllerConnectedCallback) {
        if let Ok(mut guard) = self.on_controller_connected.lock() {
            *guard = Some(cb);
        }
    }

    pub fn set_foreground_check(&self, check: GamepadForegroundCheck) {
        if let Ok(mut guard) = self.foreground_check.lock() {
            *guard = Some(check);
        }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    pub fn update_config(&self, config: GamepadConfig) {
        if let Ok(mut core) = self.core.lock() {
            core.bindings = compile_bindings(&config);
            core.config = config;
        }
    }

    pub fn start_recording(&self, action: &str) -> Result<(), String> {
        let now_ms = self.now_ms();
        let mut core = self
            .core
            .lock()
            .map_err(|_| "Gamepad state lock poisoned".to_string())?;
        core.recording_action = Some(action.to_owned());
        core.recording_started_ms = now_ms;
        core.recording_cancelled = false;
        core.recorded_combo = None;
        core.recorded_display = None;
        Ok(())
    }

    pub fn cancel_recording(&self) {
        if let Ok(mut core) = self.core.lock() {
            core.recording_cancelled = true;
            core.recording_action = None;
            core.recorded_combo = None;
            core.recorded_display = None;
        }
    }

    pub fn poll_record_status(&self) -> GamepadRecordStatus {
        let now_ms = self.now_ms();
        let Ok(mut core) = self.core.lock() else {
            return GamepadRecordStatus {
                state: "idle".to_owned(),
                action: None,
                combo: None,
                display: None,
                live_combo: None,
                live_display: None,
                detected_glyph_style: "xbox".to_owned(),
            };
        };
        let style = core.resolved_glyph_style();
        if let Some(ref combo) = core.recorded_combo {
            return GamepadRecordStatus {
                state: "captured".to_owned(),
                action: core.recording_action.clone(),
                combo: Some(combo.clone()),
                display: core.recorded_display.clone(),
                live_combo: None,
                live_display: None,
                detected_glyph_style: style.as_str().to_owned(),
            };
        }
        if core.recording_cancelled {
            return GamepadRecordStatus {
                state: "cancelled".to_owned(),
                action: None,
                combo: None,
                display: None,
                live_combo: None,
                live_display: None,
                detected_glyph_style: style.as_str().to_owned(),
            };
        }
        if let Some(action) = core.recording_action.clone() {
            if now_ms.saturating_sub(core.recording_started_ms) >= RECORD_TIMEOUT_MS {
                core.recording_action = None;
                return GamepadRecordStatus {
                    state: "timeout".to_owned(),
                    action: Some(action),
                    combo: None,
                    display: None,
                    live_combo: None,
                    live_display: None,
                    detected_glyph_style: style.as_str().to_owned(),
                };
            }
            let live_combo = mask_to_combo_string(core.live_mask);
            let live_display = live_combo
                .as_deref()
                .map(|c| format_gamepad_combo_display(c, style));
            return GamepadRecordStatus {
                state: "listening".to_owned(),
                action: Some(action),
                combo: None,
                display: None,
                live_combo,
                live_display,
                detected_glyph_style: style.as_str().to_owned(),
            };
        }
        GamepadRecordStatus {
            state: "idle".to_owned(),
            action: None,
            combo: None,
            display: None,
            live_combo: None,
            live_display: None,
            detected_glyph_style: style.as_str().to_owned(),
        }
    }

    pub fn telemetry_snapshot(&self) -> GamepadTelemetrySnapshot {
        let Ok(core) = self.core.lock() else {
            return GamepadTelemetrySnapshot {
                enabled: false,
                hud_safe_area: false,
                glyph_style: "auto".to_owned(),
                detected_glyph_style: "xbox".to_owned(),
                trigger_threshold: 0.45,
                stick_deadzone: 0.20,
                poll_hz: 0,
                foreground_active: false,
                connected_controllers: Vec::new(),
            };
        };
        let style = core.resolved_glyph_style();
        GamepadTelemetrySnapshot {
            enabled: core.config.enabled,
            hud_safe_area: core.config.hud_safe_area,
            glyph_style: core.config.glyph_style.clone(),
            detected_glyph_style: style.as_str().to_owned(),
            trigger_threshold: core.config.trigger_threshold,
            stick_deadzone: core.config.stick_deadzone,
            poll_hz: core.poll_hz,
            foreground_active: core.foreground_active,
            connected_controllers: core.connected.clone(),
        }
    }

    pub fn start(self: &Arc<Self>) {
        if crate::runtime::is_desktop_sandbox_env() {
            return;
        }
        if self.running.swap(true, Ordering::AcqRel) {
            return;
        }
        let this = Arc::clone(self);
        if let Ok(handle) = std::thread::Builder::new()
            .name("gh-linux-gamepad".to_owned())
            .spawn(move || this.worker_loop())
        {
            if let Ok(mut w) = self.worker.lock() {
                *w = Some(handle);
            }
        } else {
            self.running.store(false, Ordering::Release);
        }
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Release);
        if let Ok(mut w) = self.worker.lock()
            && let Some(h) = w.take()
        {
            let _ = h.join();
        }
    }

    fn worker_loop(&self) {
        let mut devices = enumerate_evdev_gamepads();
        if !devices.is_empty()
            && let Ok(guard) = self.on_controller_connected.lock()
            && let Some(cb) = guard.as_ref()
        {
            cb();
        }

        let mut last_rescan = Instant::now();
        let mut mask: u32 = 0;

        while self.running.load(Ordering::Acquire) {
            if last_rescan.elapsed() >= Duration::from_secs(3) {
                let was_empty = devices.is_empty();
                devices = enumerate_evdev_gamepads();
                if was_empty
                    && !devices.is_empty()
                    && let Ok(guard) = self.on_controller_connected.lock()
                    && let Some(cb) = guard.as_ref()
                {
                    cb();
                }
                last_rescan = Instant::now();
            }

            let fg = self
                .foreground_check
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|f| f()))
                .unwrap_or(false);

            let enabled = self
                .core
                .lock()
                .map(|c| c.config.enabled)
                .unwrap_or(false);

            if !enabled || devices.is_empty() {
                if let Ok(mut core) = self.core.lock() {
                    core.foreground_active = fg;
                    core.poll_hz = 0;
                    core.connected.clear();
                }
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }

            for dev in &mut devices {
                if let Ok(events) = dev.device.fetch_events() {
                    for ev in events {
                        if let InputEventKind::Key(code) = ev.kind()
                            && let Some(btn) = evdev_key_to_gamepad_button(code)
                        {
                            let bit = btn.bit();
                            if ev.value() > 0 {
                                mask |= bit;
                            } else {
                                mask &= !bit;
                            }
                        }
                    }
                }
            }

            let now_ms = self.now_ms();
            let mut to_fire: Vec<String> = Vec::new();
            if let Ok(mut core) = self.core.lock() {
                core.foreground_active = fg;
                core.poll_hz = if fg { 60 } else { 4 };
                core.live_mask = mask;
                core.connected = devices
                    .iter()
                    .enumerate()
                    .map(|(i, d)| ConnectedControllerInfo {
                        backend: "evdev".to_owned(),
                        vid_pid: d.vid_pid.clone(),
                        slot: Some(i as u8),
                        protocol: "evdev".to_owned(),
                        glyph_family: "xbox".to_owned(),
                        last_event_age_ms: 0,
                        deadzone: core.config.stick_deadzone,
                        poll_hz: core.poll_hz,
                    })
                    .collect();

                if core.recording_action.is_some() && mask != 0 && core.recorded_combo.is_none() {
                    if let Some(combo_str) = mask_to_combo_string(mask)
                        && parse_gamepad_combo(&combo_str).is_some()
                    {
                        let style = core.resolved_glyph_style();
                        core.recorded_display = Some(format_gamepad_combo_display(&combo_str, style));
                        core.recorded_combo = Some(combo_str);
                    }
                } else if fg {
                    let mut claimed_mask: u32 = 0;
                    for b in &mut core.bindings {
                        let cmask = b.combo.full_mask;
                        let active = (mask & cmask) == cmask;
                        if active && !b.latched && (claimed_mask & cmask) == 0 {
                            let ok_guard = b
                                .last_fired_ms
                                .map(|prev| now_ms.saturating_sub(prev) >= ACTION_RETRIGGER_GUARD_MS)
                                .unwrap_or(true);
                            if ok_guard {
                                to_fire.push(b.action.clone());
                                b.last_fired_ms = Some(now_ms);
                            }
                            claimed_mask |= cmask;
                        }
                        b.latched = active;
                    }
                } else {
                    for b in &mut core.bindings {
                        b.latched = false;
                    }
                }
            }

            for action in to_fire {
                (self.on_action)(&action);
            }

            std::thread::sleep(Duration::from_millis(if fg { 16 } else { 250 }));
        }
    }
}

struct EvdevGamepad {
    device: evdev::Device,
    vid_pid: String,
}

fn enumerate_evdev_gamepads() -> Vec<EvdevGamepad> {
    use std::os::unix::io::AsRawFd;

    let mut out = Vec::new();
    for (_path, dev) in evdev::enumerate() {
        let Some(keys) = dev.supported_keys() else {
            continue;
        };
        if keys.contains(Key::BTN_SOUTH) || keys.contains(Key::BTN_START) {
            let fd = dev.as_raw_fd();
            // SAFETY: valid file descriptor owned by `dev`; setting O_NONBLOCK for polling.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
            let id = dev.input_id();
            let vid_pid = format!("{:04x}:{:04x}", id.vendor(), id.product());
            out.push(EvdevGamepad {
                device: dev,
                vid_pid,
            });
        }
    }
    out
}

fn evdev_key_to_gamepad_button(code: Key) -> Option<GamepadButton> {
    match code {
        Key::BTN_SOUTH => Some(GamepadButton::South),
        Key::BTN_EAST => Some(GamepadButton::East),
        Key::BTN_WEST => Some(GamepadButton::West),
        Key::BTN_NORTH => Some(GamepadButton::North),
        Key::BTN_TL => Some(GamepadButton::Lb),
        Key::BTN_TR => Some(GamepadButton::Rb),
        Key::BTN_TL2 => Some(GamepadButton::Lt),
        Key::BTN_TR2 => Some(GamepadButton::Rt),
        Key::BTN_SELECT => Some(GamepadButton::View),
        Key::BTN_START => Some(GamepadButton::Menu),
        Key::BTN_THUMBL => Some(GamepadButton::L3),
        Key::BTN_THUMBR => Some(GamepadButton::R3),
        Key::BTN_DPAD_UP => Some(GamepadButton::DpadUp),
        Key::BTN_DPAD_DOWN => Some(GamepadButton::DpadDown),
        Key::BTN_DPAD_LEFT => Some(GamepadButton::DpadLeft),
        Key::BTN_DPAD_RIGHT => Some(GamepadButton::DpadRight),
        _ => None,
    }
}

fn mask_to_combo_string(mask: u32) -> Option<String> {
    if mask == 0 {
        return None;
    }
    const ORDERED: [GamepadButton; 16] = [
        GamepadButton::L3,
        GamepadButton::R3,
        GamepadButton::Lb,
        GamepadButton::Rb,
        GamepadButton::Lt,
        GamepadButton::Rt,
        GamepadButton::View,
        GamepadButton::Menu,
        GamepadButton::DpadUp,
        GamepadButton::DpadDown,
        GamepadButton::DpadLeft,
        GamepadButton::DpadRight,
        GamepadButton::South,
        GamepadButton::East,
        GamepadButton::West,
        GamepadButton::North,
    ];
    let parts: Vec<&'static str> = ORDERED
        .iter()
        .filter(|b| (mask & b.bit()) != 0)
        .map(|b| b.canonical_token())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("+"))
    }
}
