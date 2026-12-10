//! Native Wayland overlay window via `zwlr_layer_shell_v1`.
//!
//! Renders premultiplied BGRA8 surfaces (`wl_shm::Format::Argb8888`) at exact
//! `(x, y)` screen coordinates on `Layer::Overlay` with `ExclusiveZone(-1)`,
//! `KeyboardInteractivity::None`, and an empty `wl_region` input mask when
//! click-through (`!edit_mode`).
//!
//! Double-buffers SHM slots and tracks `wl_buffer::release` events so a buffer
//! is never mutated while the compositor is still reading from it, and binds
//! the `wl_output` matching the target monitor on multi-monitor setups.

use crate::{HudError, HudResult};
use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::ptr::null_mut;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1, zwlr_layer_surface_v1,
};

const BTN_LEFT: u32 = 0x110;

#[derive(Debug, Clone)]
pub enum PointerEvent {
    Down { x: f64, y: f64 },
    Motion { x: f64, y: f64 },
    Up,
    Wheel { delta: i16 },
}

struct ShmSlot {
    width: i32,
    height: i32,
    size: usize,
    _fd: OwnedFd,
    ptr: *mut u8,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
}

impl ShmSlot {
    fn destroy(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        if !self.ptr.is_null() && self.size > 0 {
            // SAFETY: `self.ptr` was mapped via `mmap` with `self.size`.
            unsafe {
                libc::munmap(self.ptr.cast(), self.size);
            }
            self.ptr = null_mut();
            self.size = 0;
        }
    }
}

impl Drop for ShmSlot {
    fn drop(&mut self) {
        self.destroy();
    }
}

#[derive(Clone)]
struct OutputEntry {
    global_name: u32,
    output: wl_output::WlOutput,
    xdg_output: Option<zxdg_output_v1::ZxdgOutputV1>,
    geom_x: i32,
    geom_y: i32,
    mode_w: i32,
    mode_h: i32,
    scale: i32,
    logical_x: Option<i32>,
    logical_y: Option<i32>,
    logical_w: Option<i32>,
    logical_h: Option<i32>,
}

impl OutputEntry {
    fn logical_rect(&self) -> (i32, i32, i32, i32) {
        let lx = self.logical_x.unwrap_or(self.geom_x);
        let ly = self.logical_y.unwrap_or(self.geom_y);
        let scale = self.scale.max(1);
        let lw = self.logical_w.unwrap_or_else(|| (self.mode_w / scale).max(1));
        let lh = self.logical_h.unwrap_or_else(|| (self.mode_h / scale).max(1));
        (lx, ly, lw, lh)
    }

    fn contains_point(&self, px: i32, py: i32) -> bool {
        let (lx, ly, lw, lh) = self.logical_rect();
        px >= lx && px < lx + lw && py >= ly && py < ly + lh
    }
}

struct WlState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    xdg_output_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: Vec<OutputEntry>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    configured: bool,
    closed: bool,
    slot_in_use: [bool; 2],
    pointer_x: f64,
    pointer_y: f64,
    pointer_events: Vec<PointerEvent>,
    layer_surface_ref: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
}

// SAFETY: `WlState` is owned exclusively by a single `WaylandOverlay` on the host UI thread.
unsafe impl Send for WlState {}

impl WlState {
    fn new() -> Self {
        Self {
            compositor: None,
            shm: None,
            layer_shell: None,
            xdg_output_mgr: None,
            outputs: Vec::new(),
            seat: None,
            pointer: None,
            configured: false,
            closed: false,
            slot_in_use: [false, false],
            pointer_x: 0.0,
            pointer_y: 0.0,
            pointer_events: Vec::new(),
            layer_surface_ref: None,
        }
    }

    fn resolve_output_for_rect(&self, x: i32, y: i32, w: i32, h: i32) -> Option<(u32, i32, i32)> {
        let cx = x + w / 2;
        let cy = y + h / 2;
        let found = self
            .outputs
            .iter()
            .find(|o| o.contains_point(cx, cy))
            .or_else(|| self.outputs.iter().find(|o| o.contains_point(x, y)));
        found.map(|o| {
            let (ox, oy, _, _) = o.logical_rect();
            (o.global_name, ox, oy)
        })
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WlState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind::<wl_compositor::WlCompositor, _, _>(
                        name,
                        version.min(4),
                        qh,
                        (),
                    ));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind::<wl_shm::WlShm, _, _>(name, 1, qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(
                        registry.bind::<zwlr_layer_shell_v1::ZwlrLayerShellV1, _, _>(
                            name,
                            version.min(4),
                            qh,
                            (),
                        ),
                    );
                }
                "zxdg_output_manager_v1" => {
                    let mgr = registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                        name,
                        version.min(3),
                        qh,
                        (),
                    );
                    for out in &mut state.outputs {
                        if out.xdg_output.is_none() {
                            out.xdg_output = Some(mgr.get_xdg_output(&out.output, qh, out.global_name));
                        }
                    }
                    state.xdg_output_mgr = Some(mgr);
                }
                "wl_output" => {
                    let output = registry.bind::<wl_output::WlOutput, _, _>(
                        name,
                        version.min(4),
                        qh,
                        name,
                    );
                    let xdg_output = state
                        .xdg_output_mgr
                        .as_ref()
                        .map(|mgr| mgr.get_xdg_output(&output, qh, name));
                    state.outputs.push(OutputEntry {
                        global_name: name,
                        output,
                        xdg_output,
                        geom_x: 0,
                        geom_y: 0,
                        mode_w: 1920,
                        mode_h: 1080,
                        scale: 1,
                        logical_x: None,
                        logical_y: None,
                        logical_w: None,
                        logical_h: None,
                    });
                }
                "wl_seat" => {
                    state.seat =
                        Some(registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(5), qh, ()));
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                state.outputs.retain(|o| o.global_name != name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for WlState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(out) = state.outputs.iter_mut().find(|o| o.global_name == *global_name) {
            match event {
                wl_output::Event::Geometry { x, y, .. } => {
                    out.geom_x = x;
                    out.geom_y = y;
                }
                wl_output::Event::Mode {
                    flags,
                    width,
                    height,
                    ..
                } => {
                    if let WEnum::Value(f) = flags
                        && f.contains(wl_output::Mode::Current)
                    {
                        out.mode_w = width;
                        out.mode_h = height;
                    }
                }
                wl_output::Event::Scale { factor } => {
                    out.scale = factor.max(1);
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for WlState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(out) = state.outputs.iter_mut().find(|o| o.global_name == *global_name) {
            match event {
                zxdg_output_v1::Event::LogicalPosition { x, y } => {
                    out.logical_x = Some(x);
                    out.logical_y = Some(y);
                }
                zxdg_output_v1::Event::LogicalSize { width, height } => {
                    out.logical_w = Some(width.max(1));
                    out.logical_h = Some(height.max(1));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, usize> for WlState {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        slot_idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release)
            && *slot_idx < state.slot_in_use.len()
        {
            state.slot_in_use[*slot_idx] = false;
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WlState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
            && caps.contains(wl_seat::Capability::Pointer)
            && state.pointer.is_none()
        {
            state.pointer = Some(seat.get_pointer(qh, ()));
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WlState {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_x = surface_x;
                state.pointer_y = surface_y;
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_x = surface_x;
                state.pointer_y = surface_y;
                state.pointer_events.push(PointerEvent::Motion {
                    x: surface_x,
                    y: surface_y,
                });
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(btn_state),
                ..
            } if button == BTN_LEFT => match btn_state {
                wl_pointer::ButtonState::Pressed => {
                    state.pointer_events.push(PointerEvent::Down {
                        x: state.pointer_x,
                        y: state.pointer_y,
                    });
                }
                wl_pointer::ButtonState::Released => {
                    state.pointer_events.push(PointerEvent::Up);
                }
                _ => {}
            },
            wl_pointer::Event::Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } => {
                // Wayland vertical axis: negative = scroll up (positive Win32 wheel delta)
                let delta = (-value * 12.0).round() as i16;
                if delta != 0 {
                    state.pointer_events.push(PointerEvent::Wheel { delta });
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for WlState {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer_surface.ack_configure(serial);
                state.configured = true;
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.closed = true;
            }
            _ => {}
        }
    }
}

delegate_noop!(WlState: ignore wl_compositor::WlCompositor);
delegate_noop!(WlState: ignore wl_surface::WlSurface);
delegate_noop!(WlState: ignore wl_region::WlRegion);
delegate_noop!(WlState: ignore wl_shm::WlShm);
delegate_noop!(WlState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(WlState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(WlState: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);

fn create_memfd(size: usize) -> std::io::Result<OwnedFd> {
    let name = CString::new("gh-hud-overlay").expect("valid cstr");
    // SAFETY: Standard Linux `memfd_create` + `ftruncate`.
    let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if raw_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: Newly created valid fd.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let rc = unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(fd)
}

fn create_layer_surface_for_output(
    layer_shell: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
    surface: &wl_surface::WlSurface,
    output: Option<&wl_output::WlOutput>,
    namespace: &str,
    qh: &QueueHandle<WlState>,
) -> zwlr_layer_surface_v1::ZwlrLayerSurfaceV1 {
    let ls = layer_shell.get_layer_surface(
        surface,
        output,
        zwlr_layer_shell_v1::Layer::Overlay,
        namespace.to_owned(),
        qh,
        (),
    );
    ls.set_anchor(zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left);
    ls.set_exclusive_zone(-1);
    ls.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    ls.set_size(1, 1);
    ls
}

pub struct WaylandOverlay {
    conn: Connection,
    queue: EventQueue<WlState>,
    state: WlState,
    namespace: String,
    surface: wl_surface::WlSurface,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    bound_output_name: Option<u32>,
    shm_slots: [Option<ShmSlot>; 2],
    last_slot: usize,
    last_rect: Option<(i32, i32, i32, i32)>,
    last_click_through: Option<bool>,
    mapped: bool,
}

impl WaylandOverlay {
    pub fn try_new(namespace: &str) -> Option<Self> {
        std::env::var_os("WAYLAND_DISPLAY")?;
        let conn = Connection::connect_to_env().ok()?;
        let display = conn.display();
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = WlState::new();
        let _registry = display.get_registry(&qh, ());

        if queue.roundtrip(&mut state).is_err() {
            return None;
        }
        // Second roundtrip to receive wl_seat capabilities, wl_output geometry/mode, and xdg_output.
        let _ = queue.roundtrip(&mut state);

        let compositor = state.compositor.as_ref()?.clone();
        let layer_shell = state.layer_shell.as_ref()?.clone();
        let _shm = state.shm.as_ref()?;

        let initial_output = state.outputs.first().map(|o| (o.global_name, o.output.clone()));
        let bound_output_name = initial_output.as_ref().map(|(n, _)| *n);

        let surface = compositor.create_surface(&qh, ());
        let layer_surface = create_layer_surface_for_output(
            &layer_shell,
            &surface,
            initial_output.as_ref().map(|(_, o)| o),
            namespace,
            &qh,
        );

        // Start click-through by default
        let empty_region = compositor.create_region(&qh, ());
        surface.set_input_region(Some(&empty_region));
        empty_region.destroy();

        surface.commit();
        if queue.roundtrip(&mut state).is_err() {
            layer_surface.destroy();
            surface.destroy();
            return None;
        }
        state.layer_surface_ref = Some(layer_surface.clone());

        Some(Self {
            conn,
            queue,
            state,
            namespace: namespace.to_owned(),
            surface,
            layer_surface,
            bound_output_name,
            shm_slots: [None, None],
            last_slot: 1,
            last_rect: None,
            last_click_through: Some(true),
            mapped: false,
        })
    }

    fn rebind_output_if_needed(&mut self, target_name: Option<u32>) -> HudResult<()> {
        if target_name.is_none() || target_name == self.bound_output_name {
            return Ok(());
        }
        let target_out = self
            .state
            .outputs
            .iter()
            .find(|o| Some(o.global_name) == target_name)
            .map(|o| o.output.clone());
        let Some(output) = target_out else {
            return Ok(());
        };
        let Some(layer_shell) = self.state.layer_shell.as_ref().cloned() else {
            return Ok(());
        };

        self.hide();
        self.layer_surface.destroy();
        let qh = self.queue.handle();
        let new_ls = create_layer_surface_for_output(
            &layer_shell,
            &self.surface,
            Some(&output),
            &self.namespace,
            &qh,
        );
        self.surface.commit();
        self.state.configured = false;
        self.state.closed = false;
        self.state.layer_surface_ref = Some(new_ls.clone());
        self.layer_surface = new_ls;
        self.bound_output_name = target_name;
        self.last_rect = None;
        Ok(())
    }

    pub fn set_click_through(&mut self, click_through: bool) {
        if self.last_click_through == Some(click_through) {
            return;
        }
        if click_through {
            if let Some(ref compositor) = self.state.compositor {
                let qh = self.queue.handle();
                let empty = compositor.create_region(&qh, ());
                self.surface.set_input_region(Some(&empty));
                empty.destroy();
            }
        } else {
            self.surface.set_input_region(None);
        }
        self.last_click_through = Some(click_through);
        self.surface.commit();
        let _ = self.conn.flush();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn present(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        bgra: &[u8],
        global_alpha: u8,
        click_through: bool,
    ) -> HudResult<()> {
        if width <= 0 || height <= 0 {
            return Ok(());
        }
        let needed = (width as usize) * (height as usize) * 4;
        if bgra.len() < needed {
            return Err(HudError::InvalidBuffer("bgra buffer too small".into()));
        }

        // Pump any pending `wl_buffer::release` or `wl_output` events first.
        let _ = self.pump_events();

        // Bind to the monitor containing `(x, y, width, height)` and compute output-local margins.
        let resolved = self.state.resolve_output_for_rect(x, y, width, height);
        let (local_x, local_y) = if let Some((out_name, ox, oy)) = resolved {
            self.rebind_output_if_needed(Some(out_name))?;
            (x - ox, y - oy)
        } else {
            (x, y)
        };

        self.set_click_through(click_through);

        if self.last_rect != Some((local_x, local_y, width, height)) {
            self.layer_surface.set_size(width as u32, height as u32);
            self.layer_surface
                .set_margin(local_y.max(0), 0, 0, local_x.max(0));
            self.last_rect = Some((local_x, local_y, width, height));
        }

        // Per zwlr_layer_shell_v1 protocol, a layer surface must be configured
        // (via an unbuffered commit + Configure + ack_configure) before any buffer
        // is attached — both on first show and after hide() unmapped it.
        if !self.state.configured {
            self.surface.commit();
            for _ in 0..3 {
                if self.queue.roundtrip(&mut self.state).is_err() {
                    return Err(HudError::InvalidBuffer(
                        "wayland roundtrip failed during configure".into(),
                    ));
                }
                if self.state.configured || self.state.closed {
                    break;
                }
            }
            if !self.state.configured || self.state.closed {
                return Ok(());
            }
        }

        // Choose a buffer slot that is NOT currently in use by the compositor.
        let preferred = 1 - self.last_slot;
        let slot_idx = if !self.state.slot_in_use[preferred] {
            preferred
        } else if !self.state.slot_in_use[self.last_slot] {
            self.last_slot
        } else {
            // Both buffers are currently held by the compositor; roundtrip once to collect release.
            let _ = self.queue.roundtrip(&mut self.state);
            if !self.state.slot_in_use[preferred] {
                preferred
            } else if !self.state.slot_in_use[self.last_slot] {
                self.last_slot
            } else {
                // Compositor still hasn't released either buffer; skip frame rather than racing SHM.
                return Ok(());
            }
        };

        let need_new_slot = self.shm_slots[slot_idx]
            .as_ref()
            .is_none_or(|s| s.width != width || s.height != height);
        if need_new_slot {
            self.shm_slots[slot_idx] = None;
            let shm = self
                .state
                .shm
                .as_ref()
                .ok_or_else(|| HudError::InvalidBuffer("missing wl_shm".into()))?;
            let fd = create_memfd(needed)
                .map_err(|e| HudError::InvalidBuffer(format!("memfd_create failed: {e}")))?;
            // SAFETY: Valid memfd of `needed` bytes.
            let ptr = unsafe {
                libc::mmap(
                    null_mut(),
                    needed,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(HudError::InvalidBuffer("mmap failed".into()));
            }
            let qh = self.queue.handle();
            let pool = shm.create_pool(fd.as_fd(), needed as i32, &qh, ());
            let buffer = pool.create_buffer(
                0,
                width,
                height,
                width * 4,
                wl_shm::Format::Argb8888,
                &qh,
                slot_idx,
            );
            self.shm_slots[slot_idx] = Some(ShmSlot {
                width,
                height,
                size: needed,
                _fd: fd,
                ptr: ptr.cast(),
                pool,
                buffer,
            });
        }

        if let Some(ref slot) = self.shm_slots[slot_idx] {
            // SAFETY: `slot.ptr` is mapped for `slot.size >= needed` bytes and `!slot_in_use[slot_idx]`.
            let dst = unsafe { std::slice::from_raw_parts_mut(slot.ptr, needed) };
            if global_alpha == 255 {
                dst.copy_from_slice(&bgra[..needed]);
            } else {
                let ga = global_alpha as u16;
                for (d, &s) in dst.iter_mut().zip(&bgra[..needed]) {
                    *d = ((s as u16 * ga + 127) / 255) as u8;
                }
            }
            self.state.slot_in_use[slot_idx] = true;
            self.last_slot = slot_idx;
            self.surface.attach(Some(&slot.buffer), 0, 0);
            self.surface.damage_buffer(0, 0, width, height);
            self.surface.commit();
            self.mapped = true;
            let _ = self.conn.flush();
        }

        let _ = self.queue.dispatch_pending(&mut self.state);
        Ok(())
    }

    pub fn hide(&mut self) {
        if self.mapped {
            self.surface.attach(None, 0, 0);
            self.surface.commit();
            let _ = self.conn.flush();
            self.mapped = false;
            self.state.configured = false;
            self.state.slot_in_use = [false, false];
        }
    }

    pub fn pump_events(&mut self) -> Vec<PointerEvent> {
        let _ = self.conn.flush();
        if let Some(guard) = self.queue.prepare_read() {
            let fd = self.conn.as_fd().as_raw_fd();
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: Valid `pollfd` on stack, 0ms non-blocking poll.
            let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
            if ready > 0 && (pfd.revents & libc::POLLIN) != 0 {
                let _ = guard.read();
            } else {
                drop(guard);
            }
        }
        let _ = self.queue.dispatch_pending(&mut self.state);
        std::mem::take(&mut self.state.pointer_events)
    }
}

impl Drop for WaylandOverlay {
    fn drop(&mut self) {
        self.hide();
        self.shm_slots = [None, None];
        self.layer_surface.destroy();
        self.surface.destroy();
        let _ = self.conn.flush();
    }
}
