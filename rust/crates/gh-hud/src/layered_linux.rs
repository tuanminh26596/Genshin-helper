//! Linux counterpart of `layered.rs`: same public API, same UI-thread model (posted app
//! messages, timers, handler callbacks, clean close), selected via `#[path]` in `lib.rs`.
//!
//! Frames are shown as Wayland layer-shell overlays (`wayland_presenter`); without a Wayland
//! session they are only kept in memory.

use crate::wayland_presenter::{FrameRef, PointerInput, Presenter};
use crate::{HudError, HudResult};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub use gh_core::{WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_APP, WM_APP_CAPTURE_AFFINITY};

pub const WDA_REFRESH_INTERVAL_MS: u64 = 2000;
pub const WDA_REFRESH_MS: u32 = 2000;
pub const CAPTURE_AFFINITY_MSG: u32 = gh_core::WM_APP_CAPTURE_AFFINITY;
pub const TIMER_ID_WDA_REFRESH: usize = 102;
pub(crate) const WM_APP_HOST_CLOSE: u32 = WM_APP + 0x7F;
pub const OFFSCREEN_TEST_OFFSET: (i32, i32) = (-20_000, -20_000);
/// Upper bound of the Win32 `WM_APP` range; handlers only see messages inside it.
const WM_APP_LAST: u32 = 0xBFFF;
/// Synthetic window ids start high so they never look like a null handle.
const SYNTHETIC_ID_BASE: isize = 0x4748_0000;
const HTCAPTION: u32 = 2;
const HTLEFT: u32 = 10;
const HTRIGHT: u32 = 11;
const HTTOP: u32 = 12;
const HTTOPLEFT: u32 = 13;
const HTTOPRIGHT: u32 = 14;
const HTBOTTOM: u32 = 15;
const HTBOTTOMLEFT: u32 = 16;
const HTBOTTOMRIGHT: u32 = 17;

static INSTANCE_SEQ: AtomicUsize = AtomicUsize::new(1);

fn env_flag_truthy(val: Option<&str>) -> bool {
    val.is_some_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// Returns true when `GH_HUD_OFFSCREEN` asks overlays to shift offscreen during tests.
pub fn is_hud_offscreen_env() -> bool {
    env_flag_truthy(std::env::var("GH_HUD_OFFSCREEN").ok().as_deref())
}

/// Computes a clamped DPI scale relative to `base_h`.
#[inline]
pub fn compute_dpi_scale(screen_h: i32, base_h: f32, min_scale: f32, max_scale: f32) -> f32 {
    let h = screen_h.max(1) as f32;
    let base = base_h.max(1.0);
    (h / base).clamp(min_scale, max_scale)
}

/// Shared 1080p-baseline DPI scale (`[0.85, 2.5]`) for overlays.
#[inline]
pub fn compute_dpi_scale_1080(screen_h: i32) -> f32 {
    compute_dpi_scale(screen_h, 1080.0, 0.85, 2.5)
}

/// Shifts default `(0, 0)` overlays offscreen when `GH_HUD_OFFSCREEN` is set; explicit offsets win.
pub fn resolve_screen_offset(configured: (i32, i32), env_offscreen: bool) -> (i32, i32) {
    if configured != (0, 0) {
        configured
    } else if env_offscreen {
        OFFSCREEN_TEST_OFFSET
    } else {
        (0, 0)
    }
}

/// Work area `(left, top, right, bottom)` of the monitor nearest the point, in XWayland coordinates.
pub fn query_monitor_work_area(point_x: i32, point_y: i32) -> (i32, i32, i32, i32) {
    gh_win32::capture::monitor_at(point_x, point_y).map_or((0, 0, 1920, 1080), |m| m.work_area)
}

/// Full bounds `(left, top, right, bottom)` of the monitor nearest the point.
pub fn query_monitor_bounds(point_x: i32, point_y: i32) -> (i32, i32, i32, i32) {
    gh_win32::capture::monitor_at(point_x, point_y).map_or((0, 0, 1920, 1080), |m| m.bounds)
}

/// Configuration for `LayeredWindowHost` (same fields as the Windows host).
#[derive(Debug, Clone)]
pub struct LayeredWindowConfig {
    pub class_prefix: &'static str,
    pub window_title: &'static str,
    pub thread_name: &'static str,
    pub screen_offset: (i32, i32),
    pub enable_wda: bool,
    pub initial_capture_visible: bool,
    pub wda_refresh_ms: u32,
    pub resizable: bool,
    pub clamp_to_monitor: bool,
    pub min_size: (i32, i32),
    pub max_size: (i32, i32),
    pub resize_border_px: i32,
}

impl Default for LayeredWindowConfig {
    fn default() -> Self {
        Self {
            class_prefix: "GenshinHelperLayered",
            window_title: "GenshinHelperHUD",
            thread_name: "GH_LayeredHud",
            screen_offset: (0, 0),
            enable_wda: true,
            initial_capture_visible: false,
            wda_refresh_ms: WDA_REFRESH_MS,
            resizable: false,
            clamp_to_monitor: false,
            min_size: (220, 200),
            max_size: (720, 560),
            resize_border_px: 10,
        }
    }
}

/// Trait implemented by overlay controllers (`toast`, `nav_hud`, `radar_map`, `mmap_overlay`).
/// Must stay identical to the Windows definition in `layered.rs`.
pub trait LayeredHandler: Send + 'static {
    fn on_app_message(
        &mut self,
        _ctx: &mut LayeredWindowCtx<'_>,
        _msg: u32,
        _wparam: usize,
        _lparam: isize,
    ) -> Option<isize> {
        None
    }

    fn on_timer(&mut self, _ctx: &mut LayeredWindowCtx<'_>, _timer_id: usize) {}

    fn on_drag_start(&mut self, _ctx: &mut LayeredWindowCtx<'_>) {}

    fn on_moving(&mut self, _ctx: &mut LayeredWindowCtx<'_>, _window_rect: gh_core::frame::RectI32) {}

    fn on_sizing(&mut self, _ctx: &mut LayeredWindowCtx<'_>, _window_rect: gh_core::frame::RectI32) {}

    fn on_drag_end(&mut self, _ctx: &mut LayeredWindowCtx<'_>, _window_rect: gh_core::frame::RectI32) {}

    fn on_wheel(&mut self, _ctx: &mut LayeredWindowCtx<'_>, _delta: i16, _ctrl_held: bool) {}

    fn on_destroy(&mut self, _ctx: &mut LayeredWindowCtx<'_>) {}
}

pub(crate) fn join_with_timeout(handle: JoinHandle<()>, timeout: Duration) {
    if handle.thread().id() == thread::current().id() {
        return;
    }
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

type PostedMsg = (u32, usize, isize);

struct HostMutable {
    hwnd: isize,
    closed: bool,
    ready_done: bool,
    visible: bool,
    edit_mode: bool,
    screen_offset: (i32, i32),
    surface_size: (i32, i32),
    surface_realloc_count: usize,
    state_seq: u64,
}

struct HostShared {
    state: Mutex<HostMutable>,
    ready_cv: Condvar,
    state_cv: Condvar,
    hwnd_atomic: AtomicIsize,
    closed_atomic: AtomicBool,
    capture_visible: AtomicBool,
    wda_refresh_count: AtomicUsize,
    sender: Mutex<Option<Sender<PostedMsg>>>,
    config: LayeredWindowConfig,
}

impl HostShared {
    fn post(&self, msg: PostedMsg) -> bool {
        self.sender
            .lock()
            .expect("layered sender lock poisoned")
            .as_ref()
            .is_some_and(|tx| tx.send(msg).is_ok())
    }
}

/// Last presented frame: premultiplied RGBA, its screen position and global alpha.
#[derive(Default)]
struct Frame {
    width: i32,
    height: i32,
    pm_rgba: Vec<u8>,
    position: (i32, i32),
    alpha: u8,
    realloc_count: usize,
}

#[derive(Clone, Copy)]
struct PointerDrag {
    hit: u32,
    start_cursor: (i32, i32),
    delta_acc: (f64, f64),
    start_rect: gh_core::frame::RectI32,
    last_rect: gh_core::frame::RectI32,
    offset: (i32, i32),
    bounds: (i32, i32, i32, i32),
}

/// Wayland connection for one HUD window, opened on its first on-screen frame.
enum PresenterSlot {
    Untried,
    Unavailable,
    Ready(Box<Presenter>),
}

struct WindowInner {
    shared: Arc<HostShared>,
    frame: RefCell<Frame>,
    presenter: RefCell<PresenterSlot>,
    /// Frame, position, alpha or visibility changed since the presenter last showed it.
    dirty: Cell<bool>,
    timers: RefCell<BTreeMap<usize, (Duration, Instant)>>,
    visible: Cell<bool>,
    edit_mode: Cell<bool>,
    dragging: Cell<bool>,
    pointer_drag: Cell<Option<PointerDrag>>,
}

/// UI-thread context passed to `LayeredHandler` callbacks.
pub struct LayeredWindowCtx<'a> {
    hwnd: isize,
    inner: &'a WindowInner,
}

impl LayeredWindowCtx<'_> {
    pub const fn hwnd(&self) -> isize {
        self.hwnd
    }

    pub fn raw_hwnd(&self) -> isize {
        self.hwnd
    }

    /// Queues an app message to this window's own UI thread (Windows: `PostMessageW`).
    pub fn post_message(&self, msg: u32, wparam: usize, lparam: isize) -> bool {
        self.inner.shared.post((msg, wparam, lparam))
    }

    pub fn is_visible(&self) -> bool {
        self.inner.visible.get()
    }

    pub fn is_dragging(&self) -> bool {
        self.inner.dragging.get()
    }

    /// Ends an in-flight direct drag/resize (if any), clearing pointer state and
    /// returning the last rect. Mirrors the Windows helper so edit-mode-off can
    /// end a drag instead of leaving it stuck.
    pub fn end_direct_drag(&mut self) -> Option<gh_core::frame::RectI32> {
        let drag = self.inner.pointer_drag.take()?;
        self.inner.dragging.set(false);
        Some(drag.last_rect)
    }

    pub fn is_edit_mode(&self) -> bool {
        self.inner.edit_mode.get()
    }

    pub fn is_click_through(&self) -> bool {
        !self.inner.edit_mode.get()
    }

    pub fn surface_size(&self) -> (i32, i32) {
        let f = self.inner.frame.borrow();
        (f.width, f.height)
    }

    pub fn surface_realloc_count(&self) -> usize {
        self.inner.frame.borrow().realloc_count
    }

    pub fn screen_offset(&self) -> (i32, i32) {
        self.inner.shared.state.lock().expect("layered host lock poisoned").screen_offset
    }

    fn sync_shared_flags(&self) {
        let (size, realloc) = {
            let f = self.inner.frame.borrow();
            ((f.width, f.height), f.realloc_count)
        };
        self.inner.dirty.set(true);
        let mut guard = self.inner.shared.state.lock().expect("layered host lock poisoned");
        guard.visible = self.inner.visible.get();
        guard.edit_mode = self.inner.edit_mode.get();
        guard.surface_size = size;
        guard.surface_realloc_count = realloc;
        guard.state_seq = guard.state_seq.wrapping_add(1);
        drop(guard);
        self.inner.shared.state_cv.notify_all();
    }

    pub fn set_edit_mode(&mut self, enabled: bool) {
        // Disabling edit mode must not drop an in-flight drag here: the drag is
        // ended (exactly once) by its synthetic Release or by the run-loop
        // drain, so the handler still receives the final on_drag_end.
        self.inner.edit_mode.set(enabled);
        self.sync_shared_flags();
    }

    pub fn set_capture_visible(&mut self, visible: bool) {
        self.inner.shared.capture_visible.store(visible, Ordering::Release);
    }

    fn store_frame(&mut self, w: i32, h: i32, pm_rgba: Vec<u8>) -> HudResult<()> {
        let expected = usize::try_from(w).ok().zip(usize::try_from(h).ok()).map(|(w, h)| w * h * 4);
        if w <= 0 || h <= 0 || expected != Some(pm_rgba.len()) {
            return Err(HudError::InvalidBuffer(format!(
                "{w}x{h} frame needs {expected:?} bytes, got {}",
                pm_rgba.len()
            )));
        }
        let mut f = self.inner.frame.borrow_mut();
        if (f.width, f.height) != (w, h) {
            f.realloc_count += 1;
        }
        f.width = w;
        f.height = h;
        f.pm_rgba = pm_rgba;
        Ok(())
    }

    fn present_stored(&mut self, x: i32, y: i32, global_alpha: u8, keep_position: bool) {
        {
            let mut f = self.inner.frame.borrow_mut();
            if !(keep_position && self.inner.visible.get()) {
                let (ox, oy) = self.screen_offset();
                f.position = (x + ox, y + oy);
            }
            f.alpha = global_alpha;
        }
        self.inner.visible.set(true);
        self.sync_shared_flags();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn present_premultiplied_rgba(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        pm_rgba: &[u8],
        global_alpha: u8,
        keep_position: bool,
    ) -> HudResult<()> {
        self.store_frame(w, h, pm_rgba.to_vec())?;
        self.present_stored(x, y, global_alpha, keep_position);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn present_straight_rgba(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        rgba: &[u8],
        global_alpha: u8,
        keep_position: bool,
    ) -> HudResult<()> {
        // Same rounding as the Windows DIB upload: (c * a + 127) / 255.
        let pm: Vec<u8> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| {
                let a = u16::from(p[3]);
                let mul = |c: u8| ((u16::from(c) * a + 127) / 255) as u8;
                [mul(p[0]), mul(p[1]), mul(p[2]), p[3]]
            })
            .collect();
        self.store_frame(w, h, pm)?;
        self.present_stored(x, y, global_alpha, keep_position);
        Ok(())
    }

    pub fn present_alpha(&mut self, global_alpha: u8) -> bool {
        let mut f = self.inner.frame.borrow_mut();
        if f.pm_rgba.is_empty() {
            return false;
        }
        f.alpha = global_alpha;
        self.inner.dirty.set(true);
        true
    }

    pub fn present_position(&mut self, x: i32, y: i32, global_alpha: u8) -> bool {
        let (ox, oy) = self.screen_offset();
        let mut f = self.inner.frame.borrow_mut();
        if f.pm_rgba.is_empty() {
            return false;
        }
        f.position = (x + ox, y + oy);
        f.alpha = global_alpha;
        self.inner.dirty.set(true);
        true
    }

    pub fn hide(&mut self) {
        self.inner.visible.set(false);
        self.sync_shared_flags();
    }

    pub fn hide_and_release_surface(&mut self) {
        let mut f = self.inner.frame.borrow_mut();
        *f = Frame { realloc_count: f.realloc_count, ..Frame::default() };
        drop(f);
        self.inner.visible.set(false);
        self.sync_shared_flags();
    }

    pub fn set_timer(&self, id: usize, interval_ms: u32) {
        let interval = Duration::from_millis(u64::from(interval_ms.max(1)));
        self.inner.timers.borrow_mut().insert(id, (interval, Instant::now() + interval));
    }

    pub fn kill_timer(&self, id: usize) {
        self.inner.timers.borrow_mut().remove(&id);
    }
}

/// Thread-safe overlay host with lazy UI-thread startup and clean shutdown.
pub struct LayeredWindowHost {
    shared: Arc<HostShared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl LayeredWindowHost {
    /// Creates the host without spawning its UI thread yet.
    pub fn new(config: LayeredWindowConfig) -> Self {
        let initial_offset = resolve_screen_offset(config.screen_offset, is_hud_offscreen_env());
        let initial_cap = config.initial_capture_visible;
        Self {
            shared: Arc::new(HostShared {
                state: Mutex::new(HostMutable {
                    hwnd: 0,
                    closed: false,
                    ready_done: false,
                    visible: false,
                    edit_mode: false,
                    screen_offset: initial_offset,
                    surface_size: (0, 0),
                    surface_realloc_count: 0,
                    state_seq: 0,
                }),
                ready_cv: Condvar::new(),
                state_cv: Condvar::new(),
                hwnd_atomic: AtomicIsize::new(0),
                closed_atomic: AtomicBool::new(false),
                capture_visible: AtomicBool::new(initial_cap),
                wda_refresh_count: AtomicUsize::new(0),
                sender: Mutex::new(None),
                config,
            }),
            thread: Mutex::new(None),
        }
    }

    /// Lazily spawns the UI thread; returns its window id once ready.
    pub fn ensure_started<H, F>(&self, make_handler: F) -> Option<isize>
    where
        H: LayeredHandler,
        F: FnOnce() -> H + Send + 'static,
    {
        let mut thread_guard = self.thread.lock().expect("layered thread lock poisoned");
        {
            let guard = self.shared.state.lock().expect("layered host lock poisoned");
            if guard.closed {
                return None;
            }
            if guard.hwnd != 0 {
                return Some(guard.hwnd);
            }
        }
        if thread_guard.as_ref().is_none_or(JoinHandle::is_finished) {
            if let Some(old) = thread_guard.take() {
                let _ = old.join();
            }
            self.shared.state.lock().expect("layered host lock poisoned").ready_done = false;
            let shared = Arc::clone(&self.shared);
            let handle = thread::Builder::new()
                .name(self.shared.config.thread_name.to_owned())
                .spawn(move || ui_thread_main(shared, make_handler))
                .ok()?;
            *thread_guard = Some(handle);
        }
        drop(thread_guard);

        let guard = self.shared.state.lock().expect("layered host lock poisoned");
        let (guard, _) = self
            .shared
            .ready_cv
            .wait_timeout_while(guard, Duration::from_secs(8), |st| !st.ready_done)
            .expect("layered ready wait failed");
        (guard.hwnd != 0).then_some(guard.hwnd)
    }

    pub fn wait_until_state<F>(&self, timeout: Duration, mut pred: F) -> bool
    where
        F: FnMut() -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let seq = self.shared.state.lock().expect("layered host lock poisoned").state_seq;
            if pred() {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let guard = self.shared.state.lock().expect("layered host lock poisoned");
            if guard.state_seq != seq {
                continue;
            }
            let _ = self
                .shared
                .state_cv
                .wait_timeout(guard, remaining)
                .expect("layered host condvar poisoned");
        }
    }

    pub fn post_message(&self, msg: u32, wparam: usize, lparam: isize) -> bool {
        {
            let guard = self.shared.state.lock().expect("layered host lock poisoned");
            if guard.closed || guard.hwnd == 0 {
                return false;
            }
        }
        self.shared.post((msg, wparam, lparam))
    }

    pub fn set_capture_visible(&self, visible: bool) -> bool {
        self.shared.capture_visible.store(visible, Ordering::Release);
        if self.raw_hwnd().is_some() {
            self.post_message(WM_APP_CAPTURE_AFFINITY, 0, 0)
        } else {
            true
        }
    }

    pub fn capture_visible(&self) -> bool {
        self.shared.capture_visible.load(Ordering::Acquire)
    }

    pub fn wda_refresh_count(&self) -> usize {
        self.shared.wda_refresh_count.load(Ordering::Acquire)
    }

    pub fn raw_hwnd(&self) -> Option<isize> {
        let hwnd = self.shared.hwnd_atomic.load(Ordering::Acquire);
        (hwnd != 0).then_some(hwnd)
    }

    pub fn is_visible(&self) -> bool {
        self.shared.state.lock().expect("layered host lock poisoned").visible
    }

    pub fn is_edit_mode(&self) -> bool {
        self.shared.state.lock().expect("layered host lock poisoned").edit_mode
    }

    pub fn is_thread_running(&self) -> bool {
        let guard = self.thread.lock().expect("layered thread lock poisoned");
        guard.as_ref().is_some_and(|h| !h.is_finished())
    }

    pub fn set_screen_offset(&self, offset: (i32, i32)) {
        self.shared.state.lock().expect("layered host lock poisoned").screen_offset = offset;
    }

    pub fn screen_offset(&self) -> (i32, i32) {
        self.shared.state.lock().expect("layered host lock poisoned").screen_offset
    }

    pub fn surface_size(&self) -> (i32, i32) {
        self.shared.state.lock().expect("layered host lock poisoned").surface_size
    }

    pub fn surface_realloc_count(&self) -> usize {
        self.shared.state.lock().expect("layered host lock poisoned").surface_realloc_count
    }

    pub fn close(&self) {
        self.shared.closed_atomic.store(true, Ordering::Release);
        self.shared.state.lock().expect("layered host lock poisoned").closed = true;
        self.shared.post((WM_APP_HOST_CLOSE, 0, 0));
        let handle = self.thread.lock().expect("layered thread lock poisoned").take();
        if let Some(h) = handle {
            join_with_timeout(h, Duration::from_millis(1500));
        }
        self.shared.hwnd_atomic.store(0, Ordering::Release);
        let mut guard = self.shared.state.lock().expect("layered host lock poisoned");
        guard.hwnd = 0;
        guard.visible = false;
    }
}

impl Drop for LayeredWindowHost {
    fn drop(&mut self) {
        self.close();
    }
}

fn ui_thread_main<H, F>(shared: Arc<HostShared>, make_handler: F)
where
    H: LayeredHandler,
    F: FnOnce() -> H,
{
    let (tx, rx) = mpsc::channel::<PostedMsg>();
    *shared.sender.lock().expect("layered sender lock poisoned") = Some(tx);
    let hwnd = SYNTHETIC_ID_BASE + INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed) as isize;
    let inner = WindowInner {
        shared: Arc::clone(&shared),
        frame: RefCell::new(Frame::default()),
        presenter: RefCell::new(PresenterSlot::Untried),
        dirty: Cell::new(false),
        timers: RefCell::new(BTreeMap::new()),
        visible: Cell::new(false),
        edit_mode: Cell::new(false),
        dragging: Cell::new(false),
        pointer_drag: Cell::new(None),
    };
    let mut handler = make_handler();

    let closed_during_startup = {
        let mut guard = shared.state.lock().expect("layered host lock poisoned");
        let closed = guard.closed || shared.closed_atomic.load(Ordering::Acquire);
        if !closed {
            guard.hwnd = hwnd;
            shared.hwnd_atomic.store(hwnd, Ordering::Release);
        }
        guard.ready_done = true;
        shared.ready_cv.notify_all();
        closed
    };

    if !closed_during_startup {
        run_event_loop(&inner, &mut handler, hwnd, &rx);
        let mut ctx = LayeredWindowCtx { hwnd, inner: &inner };
        handler.on_destroy(&mut ctx);
    }

    *shared.sender.lock().expect("layered sender lock poisoned") = None;
    let mut guard = shared.state.lock().expect("layered host lock poisoned");
    guard.hwnd = 0;
    shared.hwnd_atomic.store(0, Ordering::Release);
    guard.visible = false;
    guard.surface_size = (0, 0);
    guard.state_seq = guard.state_seq.wrapping_add(1);
    drop(guard);
    shared.state_cv.notify_all();
}

fn run_event_loop<H: LayeredHandler>(
    inner: &WindowInner,
    handler: &mut H,
    hwnd: isize,
    rx: &mpsc::Receiver<PostedMsg>,
) {
    loop {
        // Edit mode can be switched off while a pointer drag is in progress
        // (edit timeout, explicit edit-mode off, hide). End that drag exactly
        // once with its final rect; a later synthetic Release finds no drag.
        drain_interrupted_drag(inner, handler, hwnd);
        let namespace = shared_namespace(inner);
        let pointer_events = sync_presenter(inner, &namespace);
        if !pointer_events.is_empty() {
            let batch_origin = inner.frame.borrow().position;
            for event in pointer_events {
                handle_pointer_event(inner, handler, hwnd, batch_origin, event);
            }
            // Flush updated margin/size immediately instead of waiting for the next idle tick.
            if inner.dirty.get() {
                let follow_up_origin = inner.frame.borrow().position;
                for event in sync_presenter(inner, &namespace) {
                    handle_pointer_event(inner, handler, hwnd, follow_up_origin, event);
                }
            }
        }
        let next_due = inner.timers.borrow().values().map(|(_, due)| *due).min();
        // With a live surface, wake at least once a second to handle compositor events.
        let idle = if matches!(*inner.presenter.borrow(), PresenterSlot::Ready(_)) {
            if inner.edit_mode.get() {
                Duration::from_millis(16)
            } else {
                Duration::from_secs(1)
            }
        } else {
            Duration::from_secs(3600)
        };
        let wait = next_due.map_or(idle, |d| d.saturating_duration_since(Instant::now()).min(idle));
        match rx.recv_timeout(wait) {
            Ok((WM_APP_HOST_CLOSE, _, _)) | Err(RecvTimeoutError::Disconnected) => return,
            Ok((WM_APP_CAPTURE_AFFINITY, _, _)) => {
                inner.shared.wda_refresh_count.fetch_add(1, Ordering::AcqRel);
            }
            Ok((msg, wparam, lparam)) if (WM_APP..=WM_APP_LAST).contains(&msg) => {
                let mut ctx = LayeredWindowCtx { hwnd, inner };
                let _ = handler.on_app_message(&mut ctx, msg, wparam, lparam);
            }
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
        }
        let now = Instant::now();
        let due: Vec<usize> = inner
            .timers
            .borrow()
            .iter()
            .filter(|(_, (_, at))| *at <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in due {
            // A handler may kill or re-arm timers; only reschedule ones still registered.
            if let Some((interval, at)) = inner.timers.borrow_mut().get_mut(&id) {
                *at = now + *interval;
            } else {
                continue;
            }
            let mut ctx = LayeredWindowCtx { hwnd, inner };
            handler.on_timer(&mut ctx, id);
        }
    }
}

fn shared_namespace(inner: &WindowInner) -> String {
    format!("genshin-helper-{}", inner.shared.config.thread_name.to_ascii_lowercase())
}

/// Pushes the current frame (or its absence) to the Wayland surface, or just handles events.
fn sync_presenter(inner: &WindowInner, namespace: &str) -> Vec<PointerInput> {
    if !inner.dirty.replace(false) {
        if let PresenterSlot::Ready(p) = &mut *inner.presenter.borrow_mut() {
            p.dispatch();
            return p.take_pointer_events();
        }
        return Vec::new();
    }
    let frame = inner.frame.borrow();
    let showing = inner.visible.get() && !frame.pm_rgba.is_empty();
    let mut slot = inner.presenter.borrow_mut();
    // Unit tests of this crate never open overlays on the developer's screen.
    if showing && matches!(*slot, PresenterSlot::Untried) && !cfg!(test) {
        *slot = match Presenter::connect(namespace) {
            Some(p) => PresenterSlot::Ready(Box::new(p)),
            None => PresenterSlot::Unavailable,
        };
    }
    let PresenterSlot::Ready(p) = &mut *slot else { return Vec::new() };
    if showing {
        p.show(&FrameRef {
            width: frame.width,
            height: frame.height,
            pm_rgba: &frame.pm_rgba,
            position: frame.position,
            alpha: frame.alpha,
            edit_mode: inner.edit_mode.get(),
        });
    } else {
        p.hide();
    }
    p.take_pointer_events()
}

fn handle_pointer_event<H: LayeredHandler>(
    inner: &WindowInner,
    handler: &mut H,
    hwnd: isize,
    batch_origin: (i32, i32),
    event: PointerInput,
) {
    // Pointer input only drives drags in edit mode, except that a Release
    // must still end a drag that was in flight when edit mode was switched
    // off (edit timeout, edit-mode off, hide).
    if !inner.edit_mode.get() && inner.pointer_drag.get().is_none() {
        return;
    }

    match event {
        PointerInput::Press { position } => {
            if !inner.edit_mode.get() {
                return;
            }
            if inner.pointer_drag.get().is_some() {
                return;
            }
            let frame = inner.frame.borrow();
            if frame.pm_rgba.is_empty() {
                return;
            }
            let screen_rect = gh_core::frame::RectI32 {
                x: batch_origin.0,
                y: batch_origin.1,
                width: frame.width,
                height: frame.height,
            };
            drop(frame);
            let offset = inner
                .shared
                .state
                .lock()
                .expect("layered host lock poisoned")
                .screen_offset;
            let start_rect = gh_core::frame::RectI32 {
                x: screen_rect.x - offset.0,
                y: screen_rect.y - offset.1,
                ..screen_rect
            };
            let cursor = cursor_screen_position(screen_rect, position);
            let config = &inner.shared.config;
            let hit = if config.resizable {
                compute_resize_hit_test(cursor.0, cursor.1, screen_rect, config.resize_border_px)
            } else {
                HTCAPTION
            };
            let center = (
                start_rect.x + start_rect.width / 2,
                start_rect.y + start_rect.height / 2,
            );
            let bounds = if config.clamp_to_monitor {
                query_monitor_bounds(center.0, center.1)
            } else {
                query_monitor_work_area(center.0, center.1)
            };
            inner.pointer_drag.set(Some(PointerDrag {
                hit,
                start_cursor: cursor,
                delta_acc: (0.0, 0.0),
                start_rect,
                last_rect: start_rect,
                offset,
                bounds,
            }));
            inner.dragging.set(true);
            let mut ctx = LayeredWindowCtx { hwnd, inner };
            handler.on_drag_start(&mut ctx);
        }
        PointerInput::Delta { dx, dy } => {
            if !inner.edit_mode.get() {
                return;
            }
            let Some(mut drag) = inner.pointer_drag.get() else {
                return;
            };
            drag.delta_acc.0 += dx;
            drag.delta_acc.1 += dy;
            let total_dx = drag.delta_acc.0.round() as i32;
            let total_dy = drag.delta_acc.1.round() as i32;
            apply_drag_update(inner, handler, hwnd, drag, total_dx, total_dy);
        }
        PointerInput::Motion { position } => {
            if !inner.edit_mode.get() {
                return;
            }
            let Some(drag) = inner.pointer_drag.get() else {
                return;
            };
            // Decode against `batch_origin` (captured before the batch) so earlier moves in the
            // same batch cannot shift the reference origin and compound deltas.
            let frame = inner.frame.borrow();
            let cursor = cursor_screen_position(
                gh_core::frame::RectI32 {
                    x: batch_origin.0,
                    y: batch_origin.1,
                    width: frame.width,
                    height: frame.height,
                },
                position,
            );
            drop(frame);
            apply_drag_update(
                inner,
                handler,
                hwnd,
                drag,
                cursor.0 - drag.start_cursor.0,
                cursor.1 - drag.start_cursor.1,
            );
        }
        PointerInput::Wheel { delta } => {
            if !inner.edit_mode.get() {
                return;
            }
            if inner.shared.config.resizable && delta != 0 {
                let mut ctx = LayeredWindowCtx { hwnd, inner };
                handler.on_wheel(&mut ctx, delta, false);
            }
        }
        PointerInput::Release => {
            end_active_drag(inner, handler, hwnd);
        }
    }
}

/// Ends the in-flight pointer drag (if any) by delivering the final
/// `on_drag_end` with the drag's last rect.
///
/// Idempotent: no-op when no drag is active, so a synthetic Release arriving
/// after an edit-mode-off/hide fallback cannot double-fire the callback.
fn end_active_drag<H: LayeredHandler>(inner: &WindowInner, handler: &mut H, hwnd: isize) {
    let Some(drag) = inner.pointer_drag.take() else {
        return;
    };
    inner.dragging.set(false);
    // Match Windows callback contracts: resizable hosts report offset-free rects
    // (`WM_LBUTTONUP`), while non-resizable hosts report window rects including
    // `screen_offset` (`WM_EXITSIZEMOVE`), which `NavHandler::on_drag_end` subtracts.
    let end_rect = if inner.shared.config.resizable {
        drag.last_rect
    } else {
        gh_core::frame::RectI32 {
            x: drag.last_rect.x.saturating_add(drag.offset.0),
            y: drag.last_rect.y.saturating_add(drag.offset.1),
            ..drag.last_rect
        }
    };
    let mut ctx = LayeredWindowCtx { hwnd, inner };
    handler.on_drag_end(&mut ctx, end_rect);
}

/// Ends a drag that is still active once edit mode has been switched off or
/// the overlay was hidden, without waiting for the compositor's synthetic
/// Release. No-op otherwise.
fn drain_interrupted_drag<H: LayeredHandler>(inner: &WindowInner, handler: &mut H, hwnd: isize) {
    if inner.pointer_drag.get().is_some() && (!inner.edit_mode.get() || !inner.visible.get()) {
        end_active_drag(inner, handler, hwnd);
    }
}

fn apply_drag_update<H: LayeredHandler>(
    inner: &WindowInner,
    handler: &mut H,
    hwnd: isize,
    mut drag: PointerDrag,
    dx: i32,
    dy: i32,
) {
    let next_rect = apply_pointer_drag(
        drag.hit,
        drag.start_rect,
        dx,
        dy,
        inner.shared.config.min_size,
        inner.shared.config.max_size,
        drag.bounds,
    );
    if next_rect == drag.last_rect {
        inner.pointer_drag.set(Some(drag));
        return;
    }
    drag.last_rect = next_rect;
    inner.pointer_drag.set(Some(drag));
    let mut ctx = LayeredWindowCtx { hwnd, inner };
    if drag.hit == HTCAPTION {
        if !inner.shared.config.resizable {
            let alpha = inner.frame.borrow().alpha;
            let _ = ctx.present_position(next_rect.x, next_rect.y, alpha);
        }
        handler.on_moving(&mut ctx, next_rect);
    } else {
        handler.on_sizing(&mut ctx, next_rect);
    }
}

fn cursor_screen_position(rect: gh_core::frame::RectI32, position: (f64, f64)) -> (i32, i32) {
    (
        rect.x.saturating_add(position.0.round() as i32),
        rect.y.saturating_add(position.1.round() as i32),
    )
}

fn compute_resize_hit_test(
    screen_x: i32,
    screen_y: i32,
    rect: gh_core::frame::RectI32,
    border: i32,
) -> u32 {
    let b = border.max(4);
    let left = screen_x < rect.x + b;
    let right = screen_x >= rect.x + rect.width - b;
    let top = screen_y < rect.y + b;
    let bottom = screen_y >= rect.y + rect.height - b;
    match (left, right, top, bottom) {
        (true, _, true, _) => HTTOPLEFT,
        (_, true, true, _) => HTTOPRIGHT,
        (true, _, _, true) => HTBOTTOMLEFT,
        (_, true, _, true) => HTBOTTOMRIGHT,
        (true, _, _, _) => HTLEFT,
        (_, true, _, _) => HTRIGHT,
        (_, _, true, _) => HTTOP,
        (_, _, _, true) => HTBOTTOM,
        _ => HTCAPTION,
    }
}

fn apply_pointer_drag(
    hit: u32,
    start: gh_core::frame::RectI32,
    dx: i32,
    dy: i32,
    min_size: (i32, i32),
    max_size: (i32, i32),
    bounds: (i32, i32, i32, i32),
) -> gh_core::frame::RectI32 {
    let min_w = min_size.0.max(32);
    let min_h = min_size.1.max(32);
    let max_w = max_size.0.max(min_w);
    let max_h = max_size.1.max(min_h);
    let has_bounds = bounds.2 > bounds.0 && bounds.3 > bounds.1;
    if hit == HTCAPTION {
        let width = start.width.clamp(min_w, max_w);
        let height = start.height.clamp(min_h, max_h);
        let mut x = start.x.saturating_add(dx);
        let mut y = start.y.saturating_add(dy);
        if has_bounds {
            let (left, top, right, bottom) = bounds;
            x = x.clamp(left, (right - width).max(left));
            y = y.clamp(top, (bottom - height).max(top));
        }
        return gh_core::frame::RectI32 {
            x,
            y,
            width,
            height,
        };
    }

    let mut left = start.x;
    let mut top = start.y;
    let mut right = start.x.saturating_add(start.width);
    let mut bottom = start.y.saturating_add(start.height);

    if matches!(hit, HTLEFT | HTTOPLEFT | HTBOTTOMLEFT) {
        let mut new_left = left.saturating_add(dx);
        if has_bounds {
            new_left = new_left.max(bounds.0);
        }
        left = new_left.clamp(right.saturating_sub(max_w), right.saturating_sub(min_w));
    } else if matches!(hit, HTRIGHT | HTTOPRIGHT | HTBOTTOMRIGHT) {
        let mut new_right = right.saturating_add(dx);
        if has_bounds {
            new_right = new_right.min(bounds.2);
        }
        right = new_right.clamp(left.saturating_add(min_w), left.saturating_add(max_w));
    }

    if matches!(hit, HTTOP | HTTOPLEFT | HTTOPRIGHT) {
        let mut new_top = top.saturating_add(dy);
        if has_bounds {
            new_top = new_top.max(bounds.1);
        }
        top = new_top.clamp(bottom.saturating_sub(max_h), bottom.saturating_sub(min_h));
    } else if matches!(hit, HTBOTTOM | HTBOTTOMLEFT | HTBOTTOMRIGHT) {
        let mut new_bottom = bottom.saturating_add(dy);
        if has_bounds {
            new_bottom = new_bottom.min(bounds.3);
        }
        bottom = new_bottom.clamp(top.saturating_add(min_h), top.saturating_add(max_h));
    }

    gh_core::frame::RectI32 {
        x: left,
        y: top,
        width: (right - left).max(min_w),
        height: (bottom - top).max(min_h),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    #[derive(Default)]
    struct Probe {
        msgs: Arc<AtomicU32>,
        ticks: Arc<AtomicU32>,
        destroyed: Arc<AtomicBool>,
    }

    impl LayeredHandler for Probe {
        fn on_app_message(&mut self, ctx: &mut LayeredWindowCtx<'_>, msg: u32, _w: usize, _l: isize) -> Option<isize> {
            if msg == WM_APP + 1 {
                self.msgs.fetch_add(1, Ordering::SeqCst);
                ctx.present_premultiplied_rgba(0, 0, 2, 1, &[0; 8], 255, false).unwrap();
                ctx.set_timer(7, 5);
            }
            Some(0)
        }
        fn on_timer(&mut self, ctx: &mut LayeredWindowCtx<'_>, id: usize) {
            if id == 7 && self.ticks.fetch_add(1, Ordering::SeqCst) >= 2 {
                ctx.kill_timer(7);
            }
        }
        fn on_destroy(&mut self, _ctx: &mut LayeredWindowCtx<'_>) {
            self.destroyed.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn host_dispatches_messages_timers_and_closes() {
        let probe = Probe::default();
        let (msgs, ticks, destroyed) = (probe.msgs.clone(), probe.ticks.clone(), probe.destroyed.clone());
        let host = LayeredWindowHost::new(LayeredWindowConfig::default());
        assert!(!host.post_message(WM_APP + 1, 0, 0), "not started yet");
        let id = host.ensure_started(move || probe).expect("window id");
        assert_eq!(host.raw_hwnd(), Some(id));
        assert!(host.post_message(WM_APP + 1, 0, 0));
        assert!(host.wait_until_state(Duration::from_secs(2), || host.is_visible()));
        assert_eq!(host.surface_size(), (2, 1));
        assert!(host.wait_until_state(Duration::from_secs(2), || ticks.load(Ordering::SeqCst) >= 3));
        thread::sleep(Duration::from_millis(30));
        assert_eq!(ticks.load(Ordering::SeqCst), 3, "killed timer must stop firing");
        assert_eq!(msgs.load(Ordering::SeqCst), 1);
        host.close();
        assert!(destroyed.load(Ordering::SeqCst));
        assert!(!host.is_thread_running() && host.raw_hwnd().is_none());
        assert!(host.ensure_started(Probe::default).is_none(), "closed host never restarts");
    }

    #[test]
    fn rejects_mismatched_frame_buffers() {
        let host = LayeredWindowHost::new(LayeredWindowConfig::default());
        struct Bad(Arc<AtomicBool>);
        impl LayeredHandler for Bad {
            fn on_app_message(&mut self, ctx: &mut LayeredWindowCtx<'_>, _m: u32, _w: usize, _l: isize) -> Option<isize> {
                let err = ctx.present_premultiplied_rgba(0, 0, 4, 4, &[0; 8], 255, false).is_err();
                self.0.store(err, Ordering::SeqCst);
                Some(0)
            }
        }
        let flag = Arc::new(AtomicBool::new(false));
        let f2 = flag.clone();
        host.ensure_started(move || Bad(f2)).unwrap();
        assert!(host.post_message(WM_APP + 2, 0, 0));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !flag.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(flag.load(Ordering::SeqCst), "short buffer must be rejected");
        assert!(!host.is_visible());
    }

    #[test]
    fn every_present_and_hide_call_runs_on_the_ui_thread() {
        // Drives each frame/visibility API once, so a RefCell double-borrow panics here
        // instead of aborting the app (hide_and_release_surface once did).
        let host = LayeredWindowHost::new(LayeredWindowConfig::default());
        struct All(Arc<AtomicBool>);
        impl LayeredHandler for All {
            fn on_app_message(&mut self, ctx: &mut LayeredWindowCtx<'_>, _m: u32, _w: usize, _l: isize) -> Option<isize> {
                ctx.present_premultiplied_rgba(0, 0, 2, 2, &[255; 16], 255, false).unwrap();
                ctx.present_straight_rgba(0, 0, 2, 1, &[255; 8], 200, true).unwrap();
                assert!(ctx.present_alpha(128));
                assert!(ctx.present_position(5, 5, 255));
                ctx.set_edit_mode(true);
                ctx.hide();
                ctx.hide_and_release_surface();
                assert_eq!(ctx.surface_size(), (0, 0));
                assert_eq!(ctx.surface_realloc_count(), 2);
                assert!(!ctx.present_alpha(255), "released surface has no frame");
                self.0.store(true, Ordering::SeqCst);
                Some(0)
            }
        }
        let flag = Arc::new(AtomicBool::new(false));
        let f2 = flag.clone();
        host.ensure_started(move || All(f2)).unwrap();
        assert!(host.post_message(WM_APP + 3, 0, 0));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !flag.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(flag.load(Ordering::SeqCst), "UI thread must survive every call");
        assert!(host.is_thread_running());
    }

    #[test]
    fn edit_drag_moves_and_clamps_overlay_to_monitor() {
        let start = gh_core::frame::RectI32 {
            x: 100,
            y: 200,
            width: 300,
            height: 200,
        };
        let moved = apply_pointer_drag(
            HTCAPTION,
            start,
            1200,
            -300,
            (100, 100),
            (720, 560),
            (0, 0, 1000, 800),
        );
        assert_eq!(
            moved,
            gh_core::frame::RectI32 {
                x: 700,
                y: 0,
                ..start
            }
        );
    }

    fn make_test_inner(
        config: LayeredWindowConfig,
        position: (i32, i32),
        offset: (i32, i32),
    ) -> WindowInner {
        let shared = Arc::new(HostShared {
            state: Mutex::new(HostMutable {
                hwnd: 1,
                closed: false,
                ready_done: true,
                visible: true,
                edit_mode: true,
                screen_offset: offset,
                surface_size: (300, 200),
                surface_realloc_count: 0,
                state_seq: 0,
            }),
            ready_cv: Condvar::new(),
            state_cv: Condvar::new(),
            hwnd_atomic: AtomicIsize::new(1),
            closed_atomic: AtomicBool::new(false),
            capture_visible: AtomicBool::new(false),
            wda_refresh_count: AtomicUsize::new(0),
            sender: Mutex::new(None),
            config,
        });
        WindowInner {
            shared,
            frame: RefCell::new(Frame {
                width: 300,
                height: 200,
                pm_rgba: vec![0; 300 * 200 * 4],
                position,
                alpha: 255,
                realloc_count: 0,
            }),
            presenter: RefCell::new(PresenterSlot::Untried),
            dirty: Cell::new(false),
            timers: RefCell::new(BTreeMap::new()),
            visible: Cell::new(true),
            edit_mode: Cell::new(true),
            dragging: Cell::new(false),
            pointer_drag: Cell::new(None),
        }
    }

    #[test]
    fn edit_resize_respects_size_and_monitor_limits_without_panicking() {
        let start = gh_core::frame::RectI32 {
            x: 100,
            y: 100,
            width: 300,
            height: 200,
        };
        let resized_right = apply_pointer_drag(
            HTRIGHT,
            start,
            900,
            0,
            (220, 180),
            (500, 400),
            (0, 0, 520, 800),
        );
        assert_eq!(
            resized_right,
            gh_core::frame::RectI32 {
                width: 420,
                ..start
            },
            "right edge must clamp to monitor bounds"
        );

        let resized_left = apply_pointer_drag(
            HTLEFT,
            gh_core::frame::RectI32 {
                x: 600,
                y: 100,
                width: 300,
                height: 200,
            },
            -900,
            0,
            (220, 180),
            (500, 400),
            (0, 0, 1000, 800),
        );
        assert_eq!(
            resized_left,
            gh_core::frame::RectI32 {
                x: 400,
                y: 100,
                width: 500,
                height: 200,
            },
            "left edge must clamp to max_size"
        );

        let resized_top = apply_pointer_drag(
            HTTOP,
            gh_core::frame::RectI32 {
                x: 100,
                y: 600,
                width: 300,
                height: 200,
            },
            0,
            -900,
            (220, 180),
            (500, 400),
            (0, 0, 1000, 900),
        );
        assert_eq!(
            resized_top,
            gh_core::frame::RectI32 {
                x: 100,
                y: 400,
                width: 300,
                height: 400,
            },
            "top edge must clamp to max_size"
        );

        // Partially off the left/top edge must never panic on clamp(min, max).
        let off_edge = gh_core::frame::RectI32 {
            x: -500,
            y: -500,
            width: 300,
            height: 200,
        };
        let clamped = apply_pointer_drag(
            HTTOPLEFT,
            off_edge,
            -100,
            -100,
            (220, 180),
            (500, 400),
            (0, 0, 1000, 800),
        );
        assert_eq!(clamped.width, 220);
        assert_eq!(clamped.height, 180);
    }

    #[test]
    fn pointer_drag_moves_the_frame_and_finishes_through_handler_callbacks() {
        let inner = make_test_inner(LayeredWindowConfig::default(), (100, 100), (0, 0));
        #[derive(Default)]
        struct DragCallbacks {
            moving: Arc<Mutex<Option<gh_core::frame::RectI32>>>,
            ended: Arc<Mutex<Option<gh_core::frame::RectI32>>>,
        }
        impl LayeredHandler for DragCallbacks {
            fn on_moving(&mut self, _: &mut LayeredWindowCtx<'_>, rect: gh_core::frame::RectI32) {
                *self.moving.lock().unwrap() = Some(rect);
            }

            fn on_drag_end(&mut self, _: &mut LayeredWindowCtx<'_>, rect: gh_core::frame::RectI32) {
                *self.ended.lock().unwrap() = Some(rect);
            }
        }

        let mut handler = DragCallbacks::default();
        let batch_origin = inner.frame.borrow().position;
        handle_pointer_event(
            &inner,
            &mut handler,
            1,
            batch_origin,
            PointerInput::Press {
                position: (10.0, 10.0),
            },
        );
        assert!(inner.dragging.get());
        handle_pointer_event(
            &inner,
            &mut handler,
            1,
            batch_origin,
            PointerInput::Motion {
                position: (60.0, 50.0),
            },
        );
        // A second motion event in the same batch must still decode against `batch_origin`
        // rather than compounding with the updated `frame.position`.
        handle_pointer_event(
            &inner,
            &mut handler,
            1,
            batch_origin,
            PointerInput::Motion {
                position: (62.0, 50.0),
            },
        );
        let expected = gh_core::frame::RectI32 {
            x: 152,
            y: 140,
            width: 300,
            height: 200,
        };
        assert_eq!(inner.frame.borrow().position, (expected.x, expected.y));
        assert_eq!(*handler.moving.lock().unwrap(), Some(expected));

        handle_pointer_event(&inner, &mut handler, 1, batch_origin, PointerInput::Release);
        assert!(!inner.dragging.get());
        assert_eq!(*handler.ended.lock().unwrap(), Some(expected));
    }

    #[test]
    fn relative_drag_accumulates_subpixels_and_matches_release_offset_contract() {
        #[derive(Default)]
        struct CaptureCallbacks {
            ended: Arc<Mutex<Option<gh_core::frame::RectI32>>>,
            wheel: Arc<Mutex<Option<(i16, bool)>>>,
        }
        impl LayeredHandler for CaptureCallbacks {
            fn on_drag_end(&mut self, _: &mut LayeredWindowCtx<'_>, rect: gh_core::frame::RectI32) {
                *self.ended.lock().unwrap() = Some(rect);
            }
            fn on_wheel(&mut self, _: &mut LayeredWindowCtx<'_>, delta: i16, ctrl_held: bool) {
                *self.wheel.lock().unwrap() = Some((delta, ctrl_held));
            }
        }

        // Non-resizable host (NavMiniHud) must report offset-included rect on Release.
        let non_res = make_test_inner(LayeredWindowConfig::default(), (110, 120), (10, 20));
        let mut h1 = CaptureCallbacks::default();
        handle_pointer_event(
            &non_res,
            &mut h1,
            1,
            (110, 120),
            PointerInput::Press {
                position: (50.0, 50.0),
            },
        );
        for _ in 0..4 {
            handle_pointer_event(
                &non_res,
                &mut h1,
                1,
                (110, 120),
                PointerInput::Delta { dx: 0.4, dy: -0.4 },
            );
        }
        handle_pointer_event(&non_res, &mut h1, 1, (110, 120), PointerInput::Release);
        assert_eq!(
            *h1.ended.lock().unwrap(),
            Some(gh_core::frame::RectI32 {
                x: 112,
                y: 118,
                width: 300,
                height: 200,
            })
        );

        // Resizable host (RadarMap) must report offset-free rect and forward wheel events.
        let res = make_test_inner(
            LayeredWindowConfig {
                resizable: true,
                ..LayeredWindowConfig::default()
            },
            (110, 120),
            (10, 20),
        );
        let mut h2 = CaptureCallbacks::default();
        handle_pointer_event(
            &res,
            &mut h2,
            1,
            (110, 120),
            PointerInput::Press {
                position: (50.0, 50.0),
            },
        );
        handle_pointer_event(
            &res,
            &mut h2,
            1,
            (110, 120),
            PointerInput::Delta { dx: 10.0, dy: 5.0 },
        );
        handle_pointer_event(
            &res,
            &mut h2,
            1,
            (110, 120),
            PointerInput::Wheel { delta: 120 },
        );
        handle_pointer_event(&res, &mut h2, 1, (110, 120), PointerInput::Release);
        assert_eq!(
            *h2.ended.lock().unwrap(),
            Some(gh_core::frame::RectI32 {
                x: 110,
                y: 105,
                width: 300,
                height: 200,
            })
        );
        assert_eq!(*h2.wheel.lock().unwrap(), Some((120, false)));
    }

    #[derive(Default)]
    struct DragAudit {
        drag_starts: usize,
        moves: usize,
        drag_ends: usize,
        last_move: Option<gh_core::frame::RectI32>,
        last_end: Option<gh_core::frame::RectI32>,
    }

    impl LayeredHandler for DragAudit {
        fn on_drag_start(&mut self, _ctx: &mut LayeredWindowCtx<'_>) {
            self.drag_starts += 1;
        }
        fn on_moving(&mut self, _ctx: &mut LayeredWindowCtx<'_>, rect: gh_core::frame::RectI32) {
            self.moves += 1;
            self.last_move = Some(rect);
        }
        fn on_drag_end(&mut self, _ctx: &mut LayeredWindowCtx<'_>, rect: gh_core::frame::RectI32) {
            self.drag_ends += 1;
            self.last_end = Some(rect);
        }
    }

    fn expected_drag_end_rect(
        inner: &WindowInner,
        last_move: gh_core::frame::RectI32,
    ) -> gh_core::frame::RectI32 {
        if inner.shared.config.resizable {
            last_move
        } else {
            let offset = inner
                .shared
                .state
                .lock()
                .expect("layered host lock poisoned")
                .screen_offset;
            gh_core::frame::RectI32 {
                x: last_move.x.saturating_add(offset.0),
                y: last_move.y.saturating_add(offset.1),
                ..last_move
            }
        }
    }

    #[test]
    fn edit_mode_off_while_dragging_delivers_exactly_one_final_drag_end() {
        // Non-resizable host (NavMiniHud-like): the end rect includes the offset.
        let inner = make_test_inner(LayeredWindowConfig::default(), (110, 120), (10, 20));
        let mut handler = DragAudit::default();
        let origin = (110, 120);
        handle_pointer_event(
            &inner,
            &mut handler,
            1,
            origin,
            PointerInput::Press {
                position: (50.0, 50.0),
            },
        );
        handle_pointer_event(
            &inner,
            &mut handler,
            1,
            origin,
            PointerInput::Delta { dx: 10.0, dy: 5.0 },
        );
        assert!(handler.drag_starts > 0);
        assert!(handler.moves > 0);
        let last_move_before = handler
            .last_move
            .expect("drag must have produced a moving rect");
        // Edit mode is switched off while the pointer is still down.
        let mut ctx = LayeredWindowCtx {
            hwnd: 1,
            inner: &inner,
        };
        ctx.set_edit_mode(false);
        assert!(!ctx.is_edit_mode());
        assert!(
            ctx.is_dragging(),
            "edit-mode off must not drop the in-flight drag by itself"
        );
        // Pointer input no longer drives the (interrupted) drag: no further
        // moves and no drag end before the Release arrives.
        let motion = PointerInput::Motion {
            position: (500.0, 500.0),
        };
        let delta = PointerInput::Delta {
            dx: 500.0,
            dy: 500.0,
        };
        handle_pointer_event(&inner, &mut handler, 1, origin, motion);
        handle_pointer_event(&inner, &mut handler, 1, origin, delta);
        assert_eq!(handler.drag_ends, 0, "no drag end before the Release");
        assert_eq!(
            handler.last_move,
            Some(last_move_before),
            "no further moves while click-through"
        );
        // The compositor emits a synthetic Release; the host must still
        // deliver the single final on_drag_end with the last rect.
        handle_pointer_event(&inner, &mut handler, 1, origin, PointerInput::Release);
        assert_eq!(handler.drag_ends, 1, "exactly one on_drag_end");
        let last_move = handler
            .last_move
            .expect("drag must have produced a moving rect");
        assert_eq!(
            handler.last_end,
            Some(expected_drag_end_rect(&inner, last_move)),
            "end rect must use the final drag rect (plus offset for non-resizable)"
        );
        assert!(!ctx.is_dragging(), "dragging state must be cleared");
        assert!(inner.pointer_drag.get().is_none());
        // A later Release (real or synthetic) must not fire again.
        handle_pointer_event(&inner, &mut handler, 1, origin, PointerInput::Release);
        assert_eq!(handler.drag_ends, 1, "no double on_drag_end");
    }

    #[test]
    fn edit_mode_off_without_release_is_drained_with_one_final_drag_end() {
        let inner = make_test_inner(LayeredWindowConfig::default(), (110, 120), (10, 20));
        let mut handler = DragAudit::default();
        let origin = (110, 120);
        handle_pointer_event(
            &inner,
            &mut handler,
            1,
            origin,
            PointerInput::Press {
                position: (50.0, 50.0),
            },
        );
        handle_pointer_event(
            &inner,
            &mut handler,
            1,
            origin,
            PointerInput::Delta { dx: 10.0, dy: 5.0 },
        );
        let mut ctx = LayeredWindowCtx {
            hwnd: 1,
            inner: &inner,
        };
        ctx.set_edit_mode(false);
        // No synthetic Release arrives: the run-loop drain must end the drag.
        drain_interrupted_drag(&inner, &mut handler, 1);
        assert_eq!(
            handler.drag_ends, 1,
            "drain delivers exactly one on_drag_end"
        );
        let last_move = handler
            .last_move
            .expect("drag must have produced a moving rect");
        assert_eq!(
            handler.last_end,
            Some(expected_drag_end_rect(&inner, last_move)),
            "end rect must use the final drag rect"
        );
        assert!(!ctx.is_dragging());
        assert!(inner.pointer_drag.get().is_none());
        // The compositor Release that follows finds no drag and does nothing.
        handle_pointer_event(&inner, &mut handler, 1, origin, PointerInput::Release);
        assert_eq!(handler.drag_ends, 1, "no double on_drag_end");
    }

    #[test]
    fn hide_while_dragging_ends_the_drag_once() {
        let inner = make_test_inner(LayeredWindowConfig::default(), (110, 120), (10, 20));
        let mut handler = DragAudit::default();
        let origin = (110, 120);
        handle_pointer_event(
            &inner,
            &mut handler,
            1,
            origin,
            PointerInput::Press {
                position: (50.0, 50.0),
            },
        );
        handle_pointer_event(
            &inner,
            &mut handler,
            1,
            origin,
            PointerInput::Delta { dx: 10.0, dy: 5.0 },
        );
        // Hiding the overlay while the pointer is down.
        let mut ctx = LayeredWindowCtx {
            hwnd: 1,
            inner: &inner,
        };
        ctx.hide();
        assert!(!ctx.is_visible());
        drain_interrupted_drag(&inner, &mut handler, 1);
        assert_eq!(handler.drag_ends, 1, "hide must end the drag once");
        let last_move = handler
            .last_move
            .expect("drag must have produced a moving rect");
        assert_eq!(
            handler.last_end,
            Some(expected_drag_end_rect(&inner, last_move)),
            "hide must deliver the final drag rect"
        );
        assert!(!ctx.is_dragging());
        assert!(inner.pointer_drag.get().is_none());
    }

    #[test]
    fn release_without_active_drag_fires_no_drag_end() {
        let inner = make_test_inner(LayeredWindowConfig::default(), (110, 120), (10, 20));
        let mut handler = DragAudit::default();
        let mut ctx = LayeredWindowCtx {
            hwnd: 1,
            inner: &inner,
        };
        ctx.set_edit_mode(false);
        handle_pointer_event(&inner, &mut handler, 1, (110, 120), PointerInput::Release);
        assert_eq!(handler.drag_ends, 0, "no active drag means no on_drag_end");
    }
}
